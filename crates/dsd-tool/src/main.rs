//! dsd-tool: offline runner for the DSD engine pipeline.
//!
//!   render   WAV -> DSF (or WAV for PCM mode) through the exact chain
//!   analyze  generate a tone, run the chain, report in-band SNR/spurs
//!   bench    real-time factor per stage on this machine
//!   filters  validate a REW room-correction profile

mod bench;
mod dsf;

use clap::{Parser, Subcommand};
use dsp_core::filter_design::FilterStyle;
use dsp_core::pipeline::{ChainConfig, OfflineChannel, OutputMode};
use dsp_core::rew::RoomProfile;
use dsp_core::sdm::ModulatorDef;
use dsp_core::spectrum;
use std::path::PathBuf;
use std::time::Instant;

#[derive(Parser)]
#[command(name = "dsd-tool", about = "Offline tools for the DSD Roon processor")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Render a WAV file to DSF (DSD modes) or WAV (PCM mode).
    Render {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value = "dsd128")]
        mode: String,
        #[arg(long, default_value = "sinc-long-lp")]
        filter: String,
        #[arg(long, default_value = "crfb7")]
        modulator: String,
        #[arg(long, default_value_t = -6.0, allow_negative_numbers = true)]
        level_db: f64,
        /// Room correction profile directory (optional).
        #[arg(long)]
        rc: Option<PathBuf>,
        #[arg(long, default_value = "modulators")]
        modulator_dir: PathBuf,
    },
    /// Generate a tone, run the full chain and analyze the DSD spectrum.
    Analyze {
        #[arg(long, default_value_t = 1000.0)]
        freq: f64,
        #[arg(long, default_value_t = -6.0, allow_negative_numbers = true)]
        level_db: f64,
        #[arg(long, default_value_t = 44100)]
        rate: u32,
        #[arg(long, default_value_t = 4.0)]
        seconds: f64,
        #[arg(long, default_value = "dsd128")]
        mode: String,
        #[arg(long, default_value = "sinc-long-lp")]
        filter: String,
        #[arg(long, default_value = "crfb7")]
        modulator: String,
        #[arg(long, default_value = "modulators")]
        modulator_dir: PathBuf,
        /// Write the averaged spectrum to a CSV for scripts/plot.py.
        #[arg(long)]
        csv: Option<PathBuf>,
        /// Analyze an existing DSF file instead of generating a tone.
        #[arg(long)]
        input: Option<PathBuf>,
    },
    /// Benchmark each stage; prints real-time factors (median over --repeat).
    Bench {
        #[arg(long, default_value_t = 44100)]
        rate: u32,
        #[arg(long, default_value = "dsd128")]
        mode: String,
        #[arg(long, default_value = "sinc-long-lp")]
        filter: String,
        #[arg(long, default_value = "crfb7")]
        modulator: String,
        #[arg(long, default_value = "modulators")]
        modulator_dir: PathBuf,
        #[arg(long, default_value_t = 4.0)]
        seconds: f64,
        /// Timed runs (after one untimed warm-up); median and min reported.
        #[arg(long, default_value_t = 5)]
        repeat: usize,
        /// Room correction profile directory (optional).
        #[arg(long)]
        rc: Option<PathBuf>,
        /// Test signal: sine (997 Hz at -8 dBFS) or silence.
        #[arg(long, default_value = "sine")]
        signal: String,
        /// Kernel selection: auto | scalar | exact.
        #[arg(long, default_value = "auto")]
        kernels: String,
        /// Also write the JSON report to this path.
        #[arg(long)]
        json_out: Option<PathBuf>,
    },
    /// Validate a REW profile directory.
    Filters {
        #[arg(long)]
        profile: PathBuf,
        #[arg(long, default_value_t = 44100)]
        rate: u32,
        /// Report every supported input rate (44.1k..384k) in one JSON object.
        #[arg(long, default_value_t = false)]
        all_rates: bool,
    },
}

fn load_modulator(dir: &PathBuf, name: &str) -> anyhow::Result<ModulatorDef> {
    let defs = ModulatorDef::load_dir(dir)?;
    defs.into_iter()
        .find(|d| d.name == name)
        .ok_or_else(|| anyhow::anyhow!("modulator {name} not found in {}", dir.display()))
}

fn read_wav_stereo(path: &PathBuf) -> anyhow::Result<(Vec<f64>, Vec<f64>, u32)> {
    let mut reader = hound::WavReader::open(path)?;
    let spec = reader.spec();
    let ch = spec.channels as usize;
    anyhow::ensure!(ch >= 1 && ch <= 2, "need mono or stereo");
    let mut l = Vec::new();
    let mut r = Vec::new();
    match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Float, 32) => {
            for (i, s) in reader.samples::<f32>().enumerate() {
                let v = s? as f64;
                if i % ch == 0 {
                    l.push(v)
                } else {
                    r.push(v)
                }
            }
        }
        (hound::SampleFormat::Int, bits) => {
            let scale = 1.0 / (1i64 << (bits - 1)) as f64;
            for (i, s) in reader.samples::<i32>().enumerate() {
                let v = s? as f64 * scale;
                if i % ch == 0 {
                    l.push(v)
                } else {
                    r.push(v)
                }
            }
        }
        other => anyhow::bail!("unsupported wav format {other:?}"),
    }
    if ch == 1 {
        r = l.clone();
    }
    Ok((l, r, spec.sample_rate))
}

fn build_cfg(
    fs_in: u32,
    mode: &str,
    filter: &str,
    modulator: Option<ModulatorDef>,
    level_db: f64,
    room: Option<RoomProfile>,
) -> anyhow::Result<ChainConfig> {
    Ok(ChainConfig {
        fs_in,
        mode: OutputMode::from_id(mode).ok_or_else(|| anyhow::anyhow!("bad mode {mode}"))?,
        filter: FilterStyle::from_id(filter).ok_or_else(|| anyhow::anyhow!("bad filter {filter}"))?,
        level_db,
        // Offline tools render PCM at unity (no intersample-peak concern on file output).
        pcm_headroom_db: 0.0,
        modulator,
        room,
        dither_bits: 24,
        pcm_noise_shaping: true,
        pcm_mult: 8,
        conv_block: 1024,
    })
}

/// One rate's worth of `filters` report.
fn filters_report_for(profile_dir: &PathBuf, rate: u32) -> serde_json::Value {
    match RoomProfile::load(profile_dir, rate) {
        Ok(p) => {
            let fir = |info: &Option<dsp_core::rew::FirInfo>| match info {
                Some(i) => serde_json::json!({
                    "file": i.file,
                    "file_rate": i.file_rate,
                    "taps": i.taps,
                    "resampled": i.resampled,
                    "peak_ms": (i.peak_ms * 100.0).round() / 100.0,
                }),
                None => serde_json::Value::Null,
            };
            serde_json::json!({
                "ok": true,
                "fir_l": fir(&p.fir_info_l),
                "fir_r": fir(&p.fir_info_r),
                "peq_l_bands": p.peq_l.len(),
                "peq_r_bands": p.peq_r.len(),
                "peq_l_src": p.peq_src_l,
                "peq_r_src": p.peq_src_r,
                "peak_gain_db": (p.peak_gain_db(rate as f64) * 100.0).round() / 100.0,
                "headroom_db": (p.headroom_db * 100.0).round() / 100.0,
                "notes": p.notes,
            })
        }
        Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
    }
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().cmd {
        Cmd::Render {
            input,
            output,
            mode,
            filter,
            modulator,
            level_db,
            rc,
            modulator_dir,
        } => {
            let (l, r, fs) = read_wav_stereo(&input)?;
            let needs_mod = mode.starts_with("dsd");
            let md = if needs_mod {
                Some(load_modulator(&modulator_dir, &modulator)?)
            } else {
                None
            };
            let room = match rc {
                Some(dir) => Some(RoomProfile::load(&dir, fs)?),
                None => None,
            };
            let cfg = build_cfg(fs, &mode, &filter, md, level_db, room)?;
            let t0 = Instant::now();
            if cfg.mode.is_dsd() {
                let mut cl = OfflineChannel::new(&cfg, 0)?;
                let mut cr = OfflineChannel::new(&cfg, 1)?;
                let (mut bl, mut br) = (Vec::new(), Vec::new());
                std::thread::scope(|s| {
                    s.spawn(|| cl.run_dsd(&l, &mut bl));
                    s.spawn(|| cr.run_dsd(&r, &mut br));
                });
                let n = bl.len().min(br.len());
                dsf::write_dsf(&output, cfg.out_rate(), &bl[..n], &br[..n])?;
            } else {
                let mut cl = OfflineChannel::new(&cfg, 0)?;
                let mut cr = OfflineChannel::new(&cfg, 1)?;
                let (mut ol, mut or) = (Vec::new(), Vec::new());
                std::thread::scope(|s| {
                    s.spawn(|| cl.run_pcm(&l, &mut ol));
                    s.spawn(|| cr.run_pcm(&r, &mut or));
                });
                let spec = hound::WavSpec {
                    channels: 2,
                    sample_rate: cfg.out_rate(),
                    bits_per_sample: 32,
                    sample_format: hound::SampleFormat::Int,
                };
                let mut w = hound::WavWriter::create(&output, spec)?;
                for (a, b) in ol.iter().zip(or.iter()) {
                    w.write_sample(*a)?;
                    w.write_sample(*b)?;
                }
                w.finalize()?;
            }
            let dt = t0.elapsed().as_secs_f64();
            let audio_s = l.len() as f64 / fs as f64;
            eprintln!(
                "rendered {:.1}s in {:.1}s ({:.1}x realtime, channels in parallel)",
                audio_s,
                dt,
                audio_s / dt
            );
        }
        Cmd::Analyze {
            freq,
            level_db,
            rate,
            seconds,
            mode,
            filter,
            modulator,
            modulator_dir,
            csv,
            input,
        } => {
            let (bits, out_rate, metrics) = if let Some(path) = input {
                let (fs, lb, _rb) = dsf::read_dsf(&path)?;
                (spectrum::dsd_bits_to_f64(&lb), fs, None)
            } else {
                let md = load_modulator(&modulator_dir, &modulator)?;
                // --level-db is the source tone level in dBFS; the chain runs
                // at the engine's default -6 dB modulation mapping.
                let cfg = build_cfg(rate, &mode, &filter, Some(md), -6.0, None)?;
                let n = (seconds * rate as f64) as usize;
                let amp = 10f64.powf(level_db / 20.0);
                let tone: Vec<f64> = (0..n)
                    .map(|i| amp * (2.0 * std::f64::consts::PI * freq * i as f64 / rate as f64).sin())
                    .collect();
                let mut ch = OfflineChannel::new(&cfg, 0)?;
                let mut bytes = Vec::new();
                ch.run_dsd(&tone, &mut bytes);
                let metrics = ch.back.sdm_metrics();
                (spectrum::dsd_bits_to_f64(&bytes), cfg.out_rate(), metrics)
            };
            // Skip the settle, analyze the rest.
            let settle = (out_rate as usize) / 4;
            let x = &bits[settle.min(bits.len() / 4)..];
            let seg = 1usize << 20;
            let a = spectrum::analyze_tone(x, out_rate as f64, freq, (20.0, 20_000.0), seg);
            if let Some(csv_path) = csv {
                let ps = spectrum::welch(x, out_rate as f64, seg);
                let mut s = String::from("# freq_hz,power_db\n");
                for (i, p) in ps.power.iter().enumerate() {
                    s.push_str(&format!("{:.2},{:.2}\n", i as f64 * ps.bin_hz, 10.0 * p.max(1e-30).log10()));
                }
                std::fs::write(&csv_path, s)?;
            }
            let report = serde_json::json!({
                "mode": mode,
                "filter": filter,
                "modulator": modulator,
                "input_rate": rate,
                "out_rate": out_rate,
                "tone_hz": freq,
                "tone_db": level_db,
                "signal_db": a.signal_db,
                "inband_noise_db": a.noise_db,
                "snr_db": a.snr_db,
                "thd_db": a.thd_db,
                "spurs": a.spurs,
                "sdm": metrics.map(|m| serde_json::json!({
                    "overloads": m.overloads, "resets": m.resets, "limited": m.limited
                })),
            });
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Cmd::Bench {
            rate,
            mode,
            filter,
            modulator,
            modulator_dir,
            seconds,
            repeat,
            rc,
            signal,
            kernels,
            json_out,
        } => {
            let km = dsp_core::simd::KernelMode::from_id(&kernels)
                .ok_or_else(|| anyhow::anyhow!("bad kernels {kernels}"))?;
            dsp_core::simd::set_mode(km);
            let sig = bench::Signal::from_id(&signal)
                .ok_or_else(|| anyhow::anyhow!("bad signal {signal}"))?;
            let md = if mode.starts_with("dsd") {
                Some(load_modulator(&modulator_dir, &modulator)?)
            } else {
                None
            };
            let room = match &rc {
                Some(dir) => Some(RoomProfile::load(dir, rate)?),
                None => None,
            };
            let cfg = build_cfg(rate, &mode, &filter, md, -6.0, room)?;
            let labels = serde_json::json!({
                "rate_in": rate,
                "mode": mode,
                "filter": filter,
                "modulator": if mode.starts_with("dsd") { Some(modulator.clone()) } else { None },
                "rc": rc.as_ref().map(|p| p.display().to_string()),
                "signal": signal,
                "seconds": seconds,
                "repeat": repeat,
                "kernels_requested": kernels,
            });
            bench::run(
                &cfg,
                &bench::BenchSpec {
                    seconds,
                    repeat,
                    signal: sig,
                    json_out,
                },
                labels,
            )?;
        }
        Cmd::Filters {
            profile,
            rate,
            all_rates,
        } => {
            let name = profile
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "profile".into());
            let rates: Vec<u32> = if all_rates {
                dsp_core::rates::SUPPORTED_INPUT_RATES.to_vec()
            } else {
                vec![rate]
            };
            let mut by_rate = serde_json::Map::new();
            for r in rates {
                by_rate.insert(r.to_string(), filters_report_for(&profile, r));
            }
            let report = serde_json::json!({ "name": name, "rates": by_rate });
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
    }
    Ok(())
}
