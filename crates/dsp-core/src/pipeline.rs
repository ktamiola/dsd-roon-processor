//! Per-channel processing chains, shared by the realtime engine and dsd-tool.
//!
//! The chain is split to match the engine's thread layout:
//!   FrontChain (worker cores): gain -> PEQ biquads -> FIR room correction
//!     (partitioned FFT) -> stage-1 resampler to 352.8k (or 384k for PCM/48k).
//!   BackChain (modulator cores): halfband cascade to the DSD rate -> limiter
//!     -> sigma-delta modulator -> DSD bytes; or TPDF dither -> S32 for PCM.

use crate::biquad::BiquadChain;
use crate::convolution::PartitionedConvolver;
use crate::dither::TpdfDither;
use crate::filter_design::FilterStyle;
use crate::fir::RationalResampler;
use crate::halfband::HalfbandCascade;
use crate::rates::{ratio, stage1_target, DSD128, DSD64};
use crate::rew::RoomProfile;
use crate::sdm::{Limiter, Modulator, ModulatorDef, SdmMetrics};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputMode {
    Dsd64,
    Dsd128,
    Pcm,
    Passthrough,
}

impl OutputMode {
    pub fn id(&self) -> &'static str {
        match self {
            OutputMode::Dsd64 => "dsd64",
            OutputMode::Dsd128 => "dsd128",
            OutputMode::Pcm => "pcm",
            OutputMode::Passthrough => "passthrough",
        }
    }

    pub fn from_id(s: &str) -> Option<Self> {
        match s {
            "dsd64" => Some(OutputMode::Dsd64),
            "dsd128" => Some(OutputMode::Dsd128),
            "pcm" => Some(OutputMode::Pcm),
            "passthrough" => Some(OutputMode::Passthrough),
            _ => None,
        }
    }

    pub fn is_dsd(&self) -> bool {
        matches!(self, OutputMode::Dsd64 | OutputMode::Dsd128)
    }

    pub fn dsd_rate(&self) -> Option<u32> {
        match self {
            OutputMode::Dsd64 => Some(DSD64),
            OutputMode::Dsd128 => Some(DSD128),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub struct ChainConfig {
    pub fs_in: u32,
    pub mode: OutputMode,
    pub filter: FilterStyle,
    /// Modulator input level relative to full modulation, dB (DSD modes only).
    pub level_db: f64,
    /// Headroom for PCM mode, dB (absorbs intersample peaks reconstructed by
    /// the upsampler; the MA3 then does its own PCM-to-DSD conversion).
    pub pcm_headroom_db: f64,
    pub modulator: Option<ModulatorDef>,
    pub room: Option<RoomProfile>,
    pub dither_bits: u32,
    /// PCM mode only: TPDF dither noise shaping (2nd-order) on or off.
    pub pcm_noise_shaping: bool,
    /// PCM mode only: output-rate multiplier over the family base rate
    /// (8 -> 352.8/384 kHz, 4 -> 176.4/192 kHz).
    pub pcm_mult: u32,
    /// Convolution partition / processing block at the input rate.
    pub conv_block: usize,
}

impl ChainConfig {
    /// The PCM rate at the front/back boundary.
    pub fn mid_rate(&self) -> u32 {
        stage1_target(self.fs_in, self.mode == OutputMode::Pcm, self.pcm_mult)
    }

    /// Final rate on the wire (DSD bit rate or PCM sample rate).
    pub fn out_rate(&self) -> u32 {
        match self.mode {
            OutputMode::Dsd64 => DSD64,
            OutputMode::Dsd128 => DSD128,
            OutputMode::Pcm => self.mid_rate(),
            OutputMode::Passthrough => self.fs_in,
        }
    }

    /// Total linear gain applied in the front chain.
    /// - DSD modes: modulation level + room-correction headroom.
    /// - PCM mode: PCM headroom + room-correction headroom (the MA3 does its
    ///   own PCM-to-DSD conversion downstream).
    /// - Passthrough: bit-exact unity.
    pub fn front_gain(&self) -> f64 {
        let rc = self.room.as_ref().map(|r| r.headroom_db).unwrap_or(0.0);
        match self.mode {
            OutputMode::Passthrough => 1.0,
            OutputMode::Pcm => 10f64.powf((self.pcm_headroom_db + rc) / 20.0),
            OutputMode::Dsd64 | OutputMode::Dsd128 => 10f64.powf((self.level_db + rc) / 20.0),
        }
    }
}

pub struct FrontChain {
    gain: f64,
    peq: BiquadChain,
    conv: Option<PartitionedConvolver>,
    stage1: Option<RationalResampler>,
    /// Staging for convolution block framing.
    stage_buf: Vec<f64>,
    conv_block: usize,
    scratch: Vec<f64>,
}

impl FrontChain {
    pub fn new(cfg: &ChainConfig, channel: usize) -> Self {
        let fs = cfg.fs_in;
        let peq = match &cfg.room {
            Some(r) => BiquadChain::new(r.biquads(fs as f64, channel)),
            None => BiquadChain::new(Vec::new()),
        };
        let fir = cfg.room.as_ref().and_then(|r| {
            if channel == 0 {
                r.fir_l.as_ref()
            } else {
                r.fir_r.as_ref()
            }
        });
        let conv = fir.map(|ir| PartitionedConvolver::new(ir, cfg.conv_block));
        let stage1 = if cfg.mode == OutputMode::Passthrough {
            None
        } else {
            let target = cfg.mid_rate();
            let (l, m) = ratio(fs, target);
            if l == 1 && m == 1 && (fs as f64) / 2.0 <= 110_000.0 {
                None
            } else {
                let proto = cfg.filter.design_stage1(fs as f64, l);
                Some(RationalResampler::new(&proto, l, m))
            }
        };
        Self {
            gain: cfg.front_gain(),
            peq,
            conv,
            stage1,
            stage_buf: Vec::with_capacity(4 * cfg.conv_block),
            conv_block: cfg.conv_block,
            scratch: Vec::with_capacity(1 << 16),
        }
    }

    pub fn set_gain(&mut self, g: f64) {
        self.gain = g;
    }

    /// Process input samples, appending mid-rate output to `out`.
    /// With a FIR room filter, output is produced in conv_block granules.
    pub fn process(&mut self, input: &[f64], out: &mut Vec<f64>) {
        self.scratch.clear();
        self.scratch.extend(input.iter().map(|x| x * self.gain));
        if !self.peq.is_empty() {
            self.peq.process_inplace(&mut self.scratch);
        }
        if self.conv.is_some() {
            // Frame into conv blocks via stage_buf.
            self.stage_buf.extend_from_slice(&self.scratch);
            self.scratch.clear();
            let conv = self.conv.as_mut().unwrap();
            let b = self.conv_block;
            let whole = self.stage_buf.len() / b * b;
            for blk in self.stage_buf[..whole].chunks_mut(b) {
                conv.process_block(blk);
            }
            self.scratch.extend_from_slice(&self.stage_buf[..whole]);
            self.stage_buf.copy_within(whole.., 0);
            self.stage_buf.truncate(self.stage_buf.len() - whole);
        }
        match self.stage1.as_mut() {
            Some(rs) => rs.process(&self.scratch, out),
            None => out.extend_from_slice(&self.scratch),
        }
    }
}

pub enum BackChain {
    Dsd {
        cascade: HalfbandCascade,
        limiter: Limiter,
        sdm: Modulator,
        scratch: Vec<f64>,
    },
    Pcm {
        dither: TpdfDither,
    },
}

impl BackChain {
    pub fn new(cfg: &ChainConfig, channel: usize) -> anyhow::Result<Self> {
        match cfg.mode {
            OutputMode::Dsd64 | OutputMode::Dsd128 => {
                let dsd_rate = cfg.mode.dsd_rate().unwrap();
                let stages = if dsd_rate == DSD128 { 4 } else { 3 };
                let def = cfg
                    .modulator
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("DSD mode needs a modulator"))?;
                let sdm = Modulator::new(def, dsd_rate)?;
                let limiter = Limiter::new(sdm.max_input());
                Ok(BackChain::Dsd {
                    cascade: HalfbandCascade::new(stages),
                    limiter,
                    sdm,
                    scratch: Vec::with_capacity(1 << 18),
                })
            }
            OutputMode::Pcm => Ok(BackChain::Pcm {
                dither: TpdfDither::new(
                    cfg.dither_bits,
                    cfg.pcm_noise_shaping,
                    0x5eed + channel as u64,
                ),
            }),
            OutputMode::Passthrough => anyhow::bail!("passthrough has no back chain"),
        }
    }

    /// DSD path: mid-rate f64 in, packed DSD bytes (MSB first) out.
    pub fn process_dsd(&mut self, mid: &[f64], bytes: &mut Vec<u8>) {
        match self {
            BackChain::Dsd {
                cascade,
                limiter,
                sdm,
                scratch,
            } => {
                // Limit at the mid rate (true-peak aware enough at 352.8k),
                // then interpolate and modulate. Tiled in 256-sample sub-blocks
                // so the high-rate buffer (256 * 16 = 4 Ki samples = 32 KB at
                // DSD128) stays in L1/L2; every stage streams, so the output
                // is byte-identical to whole-buffer processing.
                let mut hi = sdm_scratch_hi();
                for chunk in mid.chunks(256) {
                    scratch.clear();
                    scratch.extend_from_slice(chunk);
                    limiter.process_inplace(scratch);
                    hi.clear();
                    cascade.process(scratch, &mut hi);
                    sdm.process(&hi, bytes);
                }
                set_sdm_scratch_hi(hi);
            }
            BackChain::Pcm { .. } => panic!("process_dsd on PCM chain"),
        }
    }

    /// PCM path: mid-rate f64 in, dithered left-justified 24-in-32 out.
    pub fn process_pcm(&mut self, mid: &[f64], out: &mut Vec<i32>) {
        match self {
            BackChain::Pcm { dither } => {
                out.extend(mid.iter().map(|&x| dither.quantize_i32(x)));
            }
            BackChain::Dsd { .. } => panic!("process_pcm on DSD chain"),
        }
    }

    pub fn sdm_metrics(&self) -> Option<SdmMetrics> {
        match self {
            BackChain::Dsd { sdm, limiter, .. } => {
                let mut m = sdm.metrics();
                m.limited += limiter.limited;
                Some(m)
            }
            _ => None,
        }
    }

    /// PCM path: samples clamped at digital full scale so far.
    pub fn pcm_clips(&self) -> Option<u64> {
        match self {
            BackChain::Pcm { dither } => Some(dither.clips()),
            _ => None,
        }
    }
}

// Thread-local high-rate scratch to keep BackChain::process_dsd allocation
// free after warmup without growing the struct's public surface.
use std::cell::RefCell;
thread_local! {
    static SDM_HI: RefCell<Vec<f64>> = RefCell::new(Vec::with_capacity(1 << 18));
}
fn sdm_scratch_hi() -> Vec<f64> {
    SDM_HI.with(|c| std::mem::take(&mut *c.borrow_mut()))
}
fn set_sdm_scratch_hi(v: Vec<f64>) {
    SDM_HI.with(|c| *c.borrow_mut() = v);
}

/// Convenience offline runner for dsd-tool and tests: whole chain for one
/// channel.
pub struct OfflineChannel {
    pub front: FrontChain,
    pub back: BackChain,
    mid: Vec<f64>,
}

impl OfflineChannel {
    pub fn new(cfg: &ChainConfig, channel: usize) -> anyhow::Result<Self> {
        Ok(Self {
            front: FrontChain::new(cfg, channel),
            back: BackChain::new(cfg, channel)?,
            mid: Vec::with_capacity(1 << 18),
        })
    }

    pub fn run_dsd(&mut self, input: &[f64], bytes: &mut Vec<u8>) {
        for chunk in input.chunks(4096) {
            self.mid.clear();
            self.front.process(chunk, &mut self.mid);
            self.back.process_dsd(&self.mid, bytes);
        }
    }

    pub fn run_pcm(&mut self, input: &[f64], out: &mut Vec<i32>) {
        for chunk in input.chunks(4096) {
            self.mid.clear();
            self.front.process(chunk, &mut self.mid);
            self.back.process_pcm(&self.mid, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_modulator() -> ModulatorDef {
        // Simple, unconditionally stable order-2 NTF for structural tests:
        // NTF = (1 - z^-1)^2 as one biquad section.
        ModulatorDef {
            name: "test2".into(),
            order: 2,
            hinf: 4.0,
            max_input: 0.6,
            description: String::new(),
            trellis: None,
            offline_only: false,
            dsd64: Some(crate::sdm::NtfCoeffs {
                fs: DSD64,
                sections: vec![[-2.0, 1.0, 0.0, 0.0]],
                snr_db: None,
            }),
            dsd128: Some(crate::sdm::NtfCoeffs {
                fs: DSD128,
                sections: vec![[-2.0, 1.0, 0.0, 0.0]],
                snr_db: None,
            }),
        }
    }

    #[test]
    fn chain_produces_expected_byte_rate() {
        let cfg = ChainConfig {
            fs_in: 44_100,
            mode: OutputMode::Dsd128,
            filter: FilterStyle::Short,
            level_db: -6.0,
            pcm_headroom_db: -3.0,
            modulator: Some(test_modulator()),
            room: None,
            dither_bits: 24,
            pcm_noise_shaping: true,
            pcm_mult: 8,
            conv_block: 1024,
        };
        let mut ch = OfflineChannel::new(&cfg, 0).unwrap();
        let input: Vec<f64> = (0..44_100)
            .map(|i| 0.5 * (2.0 * std::f64::consts::PI * 1_000.0 * i as f64 / 44_100.0).sin())
            .collect();
        let mut bytes = Vec::new();
        ch.run_dsd(&input, &mut bytes);
        // 1 second -> 5.6448M bits = 705.6 kB (minus small filter latency).
        let expect = 5_644_800 / 8;
        assert!(
            bytes.len() > expect - 4096 && bytes.len() <= expect,
            "bytes {} vs {expect}",
            bytes.len()
        );
    }

    #[test]
    fn front_gain_semantics_per_mode() {
        let mut cfg = ChainConfig {
            fs_in: 44_100,
            mode: OutputMode::Dsd128,
            filter: FilterStyle::Short,
            level_db: -6.0,
            pcm_headroom_db: -3.0,
            modulator: Some(test_modulator()),
            room: None,
            dither_bits: 24,
            pcm_noise_shaping: true,
            pcm_mult: 8,
            conv_block: 1024,
        };
        let db = |g: f64| 20.0 * g.log10();
        assert!((db(cfg.front_gain()) + 6.0).abs() < 1e-9, "dsd uses level_db");
        cfg.mode = OutputMode::Pcm;
        assert!((db(cfg.front_gain()) + 3.0).abs() < 1e-9, "pcm uses pcm_headroom_db");
        cfg.mode = OutputMode::Passthrough;
        assert_eq!(cfg.front_gain(), 1.0, "passthrough is unity");
        // Room-correction headroom stacks on top in both processing modes.
        let mut room = RoomProfile::bypass();
        room.headroom_db = -2.0;
        cfg.room = Some(room);
        cfg.mode = OutputMode::Pcm;
        assert!((db(cfg.front_gain()) + 5.0).abs() < 1e-9, "pcm + rc headroom");
        cfg.mode = OutputMode::Dsd128;
        assert!((db(cfg.front_gain()) + 8.0).abs() < 1e-9, "dsd + rc headroom");
    }

    #[test]
    fn pcm_mode_rates() {
        for (fs_in, want) in [(44_100u32, 352_800u32), (48_000, 384_000), (96_000, 384_000)] {
            let cfg = ChainConfig {
                fs_in,
                mode: OutputMode::Pcm,
                filter: FilterStyle::Short,
                level_db: 0.0,
                pcm_headroom_db: 0.0,
                modulator: None,
                room: None,
                dither_bits: 24,
                pcm_noise_shaping: true,
                pcm_mult: 8,
                conv_block: 1024,
            };
            assert_eq!(cfg.out_rate(), want);
            let mut ch = OfflineChannel::new(&cfg, 0).unwrap();
            let input = vec![0.1f64; fs_in as usize / 10];
            let mut out = Vec::new();
            ch.run_pcm(&input, &mut out);
            let ratio = want as f64 / fs_in as f64;
            let expect = (input.len() as f64 * ratio) as usize;
            assert!(
                (out.len() as i64 - expect as i64).unsigned_abs() < 64,
                "{} vs {}",
                out.len(),
                expect
            );
        }
    }

    #[test]
    fn pcm_x4_rates() {
        for (fs_in, want) in [
            (44_100u32, 176_400u32),
            (48_000, 192_000),
            (96_000, 192_000),
            (176_400, 176_400),
            (352_800, 352_800), // never downsample
        ] {
            let cfg = ChainConfig {
                fs_in,
                mode: OutputMode::Pcm,
                filter: FilterStyle::Short,
                level_db: 0.0,
                pcm_headroom_db: 0.0,
                modulator: None,
                room: None,
                dither_bits: 24,
                pcm_noise_shaping: true,
                pcm_mult: 4,
                conv_block: 1024,
            };
            assert_eq!(cfg.out_rate(), want, "fs_in {fs_in}");
            let mut ch = OfflineChannel::new(&cfg, 0).unwrap();
            let input = vec![0.1f64; fs_in as usize / 10];
            let mut out = Vec::new();
            ch.run_pcm(&input, &mut out);
            let ratio = want as f64 / fs_in as f64;
            let expect = (input.len() as f64 * ratio) as usize;
            assert!(
                (out.len() as i64 - expect as i64).unsigned_abs() < 64,
                "fs_in {fs_in}: {} vs {}",
                out.len(),
                expect
            );
        }
    }

    #[test]
    fn per_channel_peq_is_applied_per_channel() {
        // A profile with a strong L-only low-shelf: channel 0 output level
        // must differ from channel 1 for the same input.
        let mut room = RoomProfile::bypass();
        room.peq_l = vec![crate::rew::PeqBand {
            kind: crate::rew::PeqKind::LowShelf,
            fc: 10_000.0,
            gain_db: -12.0,
            q: 0.707,
        }];
        let cfg = ChainConfig {
            fs_in: 44_100,
            mode: OutputMode::Pcm,
            filter: FilterStyle::Short,
            level_db: 0.0,
            pcm_headroom_db: 0.0,
            modulator: None,
            room: Some(room),
            dither_bits: 24,
            pcm_noise_shaping: true,
            pcm_mult: 8,
            conv_block: 1024,
        };
        let input: Vec<f64> = (0..44_100)
            .map(|i| 0.25 * (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 44_100.0).sin())
            .collect();
        let rms = |v: &[i32]| {
            let s: f64 = v.iter().map(|&x| (x as f64).powi(2)).sum();
            (s / v.len() as f64).sqrt()
        };
        let mut out_l = Vec::new();
        let mut out_r = Vec::new();
        OfflineChannel::new(&cfg, 0).unwrap().run_pcm(&input, &mut out_l);
        OfflineChannel::new(&cfg, 1).unwrap().run_pcm(&input, &mut out_r);
        let (l, r) = (rms(&out_l[100_000..]), rms(&out_r[100_000..]));
        let delta_db = 20.0 * (r / l).log10();
        assert!(delta_db > 10.0, "L shelf must cut ~12 dB, got {delta_db:.1}");
    }

    #[test]
    fn dsd_mode_with_room_correction_block_framing() {
        let mut room = RoomProfile::bypass();
        room.fir_l = Some({
            let mut ir = vec![0.0; 3000];
            ir[0] = 1.0; // identity-ish FIR spanning 3 partitions
            ir
        });
        let cfg = ChainConfig {
            fs_in: 48_000,
            mode: OutputMode::Dsd64,
            filter: FilterStyle::Short,
            level_db: -6.0,
            pcm_headroom_db: -3.0,
            modulator: Some(test_modulator()),
            room: Some(room),
            dither_bits: 24,
            pcm_noise_shaping: true,
            pcm_mult: 8,
            conv_block: 1024,
        };
        let mut ch = OfflineChannel::new(&cfg, 0).unwrap();
        let input = vec![0.2f64; 48_000 / 2];
        let mut bytes = Vec::new();
        ch.run_dsd(&input, &mut bytes);
        assert!(!bytes.is_empty());
    }
}
