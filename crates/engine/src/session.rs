//! A running DSP session: capture -> per-channel workers -> per-channel
//! modulators -> (persistent) output thread, connected by lock-free SPSC
//! rings. The output thread lives across sessions so the DAC never closes and
//! the DoP marker phase stays continuous.

use crate::clock::{self, ClockTrim};
use crate::config::Config;
use crate::input::{InputKind, InputSpec};
use crate::loopback::{CaptureFormat, LoopbackCtl};
use crate::metrics::{BusyMeter, Metrics};
use crate::rt;
use alsa::pcm::{Access, Format, HwParams, PCM};
use alsa::{Direction, ValueOr};
use dsp_core::declick::Declicker;
use dsp_core::dop::DopPacker;
use dsp_core::dsd2pcm::{BitOrder, DecimPhase};
use dsp_core::dsd_input::{Confirmation, DopContainer, DopWatch, DsdStereoDecoder, DOP_DETECT_FRAMES};
use dsp_core::pipeline::{BackChain, ChainConfig, FrontChain, OutputMode};
use rtrb::{Consumer, Producer, RingBuffer};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Result of the native-DSD packing check, packed into one atomic for the
/// supervisor: state in bits 0..8, packing in 8..16, margin (0.1 dB) above.
pub mod check {
    use super::*;
    pub const NONE: u64 = 0;
    pub const PENDING: u64 = 1;
    pub const CONFIRMED: u64 = 2;
    pub const ASSUMED: u64 = 3;

    pub fn encode(c: &Confirmation) -> u64 {
        let state = if c.assumed { ASSUMED } else { CONFIRMED };
        let packing = c.packing.reversed_words as u64 | ((c.packing.bits == BitOrder::LsbFirst) as u64) << 1;
        let margin = if c.margin_db.is_finite() {
            (c.margin_db * 10.0).round().clamp(0.0, 65_534.0) as u64
        } else {
            65_535
        };
        state | packing << 8 | margin << 16
    }

    /// (state, ALSA packing?, description) for a value from `encode`.
    pub fn describe(v: u64, format: &str) -> (u64, bool, String) {
        let state = v & 0xFF;
        let reversed = (v >> 8) & 1 == 1;
        let lsb = (v >> 9) & 1 == 1;
        let margin = (v >> 16) & 0xFFFF;
        let order = match (reversed, lsb) {
            (false, false) => "ALSA order",
            (true, false) => "reversed byte order",
            (false, true) => "LSB-first bits",
            (true, true) => "reversed bytes, LSB-first bits",
        };
        let alsa = !reversed && !lsb;
        let text = match state {
            CONFIRMED if margin == 65_535 => format!("{format} in {order}"),
            CONFIRMED => format!(
                "{format} in {order} (other packings {:.0} dB noisier)",
                margin as f64 / 10.0
            ),
            ASSUMED => format!("{format}: no packing stood out after 0.5 s of audio; assuming ALSA order"),
            PENDING => "waiting for audio to confirm the packing".into(),
            _ => String::new(),
        };
        (state, alsa, text)
    }
}

/// Flags the capture thread raises for the supervisor.
#[derive(Default)]
pub struct CaptureFlags {
    /// DoP markers appeared in a PCM stream (rebuild as DSD).
    pub dop_seen: AtomicBool,
    /// A DoP stream stopped carrying markers (rebuild as PCM).
    pub dop_lost: AtomicBool,
    /// Native-DSD packing check (see `check`).
    pub check: AtomicU64,
}

pub enum OutputStream {
    Dsd { l: Consumer<u8>, r: Consumer<u8> },
    Pcm { l: Consumer<i32>, r: Consumer<i32> },
}

pub struct OutputSpec {
    pub stream: OutputStream,
    pub dac_rate: u32,
    pub dop: bool,
    pub prefill_frames: usize,
}

pub enum OutputMsg {
    New(OutputSpec),
    /// Change the idle format (mode switched while stopped).
    Idle { dac_rate: u32, dop: bool },
    Quit,
}

/// Spawn the persistent output thread. It owns the DAC and the loopback
/// rate-shift control (clock sync PI). `keep_open` mirrors the
/// keep_dac_open setting: when false, the DAC is released after ~30 s idle
/// so the MA3 is free for other inputs.
pub fn spawn_output(
    cfg: Arc<Config>,
    metrics: Arc<Metrics>,
    rx: mpsc::Receiver<OutputMsg>,
    initial_rate: u32,
    initial_dop: bool,
    keep_open: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("output".into())
        .spawn(move || {
            rt::setup_thread(
                "output",
                Some(cfg.threads.io_core),
                cfg.threads.rt.then_some(74),
            );
            output_main(cfg, metrics, rx, initial_rate, initial_dop, keep_open);
        })
        .expect("spawn output")
}

struct Dac {
    sink: Sink,
    rate: u32,
    period: usize,
}

enum Sink {
    Alsa(PCM),
    /// `playback = "file:<path>"`: raw S32_LE frames written in real time
    /// (silent end-to-end tests on a spare loopback cable).
    File(FileSink),
}

struct FileSink {
    w: std::io::BufWriter<std::fs::File>,
    t0: Instant,
    written: u64,
    /// Frames the sink may run ahead of real time, like a DAC buffer.
    buffer: u64,
}

impl FileSink {
    fn played(&self, rate: u32) -> u64 {
        (self.t0.elapsed().as_secs_f64() * rate as f64) as u64
    }
}

impl Dac {
    /// Frames queued ahead of the converter.
    fn delay(&self) -> i64 {
        match &self.sink {
            Sink::Alsa(pcm) => pcm.delay().unwrap_or(0).max(0),
            Sink::File(f) => f.written.saturating_sub(f.played(self.rate)).min(f.buffer) as i64,
        }
    }

    /// Write interleaved frames, blocking like a full DAC buffer. Returns
    /// true when the device must be reopened.
    fn write(&mut self, buf: &[i32], metrics: &Metrics) -> bool {
        let rate = self.rate;
        match &mut self.sink {
            Sink::Alsa(pcm) => match pcm.io_i32() {
                Ok(io) => {
                    if let Err(e) = io.writei(buf) {
                        metrics.out_xruns.fetch_add(1, Ordering::Relaxed);
                        tracing::warn!("DAC write error ({e}); recovering");
                        if pcm.try_recover(e, true).is_err() {
                            tracing::error!("DAC recover failed; reopening");
                            return true;
                        }
                    }
                    false
                }
                Err(e) => {
                    tracing::error!("DAC io: {e}");
                    true
                }
            },
            Sink::File(f) => {
                let bytes: Vec<u8> = buf.iter().flat_map(|v| v.to_le_bytes()).collect();
                if let Err(e) = f.w.write_all(&bytes) {
                    tracing::error!("file sink: {e}");
                    return true;
                }
                f.written += (buf.len() / 2) as u64;
                let ahead = f.written.saturating_sub(f.played(rate));
                if ahead > f.buffer {
                    std::thread::sleep(Duration::from_secs_f64((ahead - f.buffer) as f64 / rate as f64));
                }
                false
            }
        }
    }
}

fn open_dac(cfg: &Config, rate: u32) -> anyhow::Result<Dac> {
    if let Some(path) = cfg.devices.playback.strip_prefix("file:") {
        let period = cfg.alsa.out_period_frames as usize;
        let buffer = (period * cfg.alsa.out_periods as usize) as u64;
        let f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
        tracing::info!("DAC open: file sink {path}, {rate} Hz S32_LE, period {period}, buffer {buffer}");
        return Ok(Dac {
            sink: Sink::File(FileSink {
                w: std::io::BufWriter::with_capacity(1 << 20, f),
                t0: Instant::now(),
                written: 0,
                buffer,
            }),
            rate,
            period,
        });
    }
    let pcm = PCM::new(&cfg.devices.playback, Direction::Playback, false)?;
    let period;
    let buffer;
    {
        let hwp = HwParams::any(&pcm)?;
        hwp.set_channels(2)?;
        hwp.set_rate(rate, ValueOr::Nearest)?;
        hwp.set_format(Format::S32LE)?;
        hwp.set_access(Access::RWInterleaved)?;
        hwp.set_period_size_near(cfg.alsa.out_period_frames as i64, ValueOr::Nearest)?;
        hwp.set_buffer_size_near((cfg.alsa.out_period_frames * cfg.alsa.out_periods) as i64)?;
        pcm.hw_params(&hwp)?;
        // A DAC limited to a lower rate would otherwise play slowed-down
        // audio: "Nearest" accepts whatever the hardware offers.
        let got = hwp.get_rate()?;
        anyhow::ensure!(
            got == rate,
            "DAC does not support {rate} Hz (offered {got} Hz); \
             for a 192 kHz-limited DAC set pcm_rate = \"x4\""
        );
        period = hwp.get_period_size()? as usize;
        buffer = hwp.get_buffer_size()? as usize;
    }
    {
        let swp = pcm.sw_params_current()?;
        swp.set_start_threshold((buffer / 2) as i64)?;
        pcm.sw_params(&swp)?;
    }
    tracing::info!("DAC open: {rate} Hz S32_LE, period {period}, buffer {buffer}");
    Ok(Dac {
        sink: Sink::Alsa(pcm),
        rate,
        period,
    })
}

/// The ALSA card name behind a device string ("hw:CARD=Decoder,DEV=0" ->
/// "MA-3 DAC with MQA Decoder"); None for file sinks and lookup failures.
pub fn card_display_name(device: &str) -> Option<String> {
    if device.starts_with("file:") {
        return None;
    }
    // "hw:CARD=Decoder,DEV=0" -> ctl name "hw:CARD=Decoder".
    let ctl_name = device.split(',').next().unwrap_or(device);
    let ctl = alsa::ctl::Ctl::new(ctl_name, false).ok()?;
    let info = ctl.card_info().ok()?;
    info.get_name().ok().map(|s| s.to_string())
}

/// What a DAC accepts, for `dsd-engine --probe-dac` and the setup script:
/// S32_LE support and each engine output rate, probed with fresh hw params
/// so one refusal does not taint the next test.
pub fn probe_dac_json(device: &str) -> serde_json::Value {
    use serde_json::json;
    let pcm = match PCM::new(device, Direction::Playback, false) {
        Ok(p) => p,
        Err(e) => {
            return json!({
                "device": device,
                "ok": false,
                "error": format!("cannot open {device}: {e}"),
                "hint": "if dsd-engine is running it holds the DAC: sudo systemctl stop dsd-engine",
            });
        }
    };
    let s32 = (|| -> anyhow::Result<()> {
        let hwp = HwParams::any(&pcm)?;
        hwp.set_channels(2)?;
        hwp.set_format(Format::S32LE)?;
        Ok(())
    })()
    .is_ok();
    let mut rates = serde_json::Map::new();
    let mut max_rate = 0u32;
    for rate in [44_100u32, 176_400, 192_000, 352_800, 384_000, 705_600, 768_000] {
        let ok = (|| -> anyhow::Result<bool> {
            let hwp = HwParams::any(&pcm)?;
            hwp.set_channels(2)?;
            if s32 {
                hwp.set_format(Format::S32LE)?;
            }
            hwp.set_rate(rate, ValueOr::Nearest)?;
            Ok(hwp.get_rate()? == rate)
        })()
        .unwrap_or(false);
        if ok {
            max_rate = max_rate.max(rate);
        }
        rates.insert(rate.to_string(), serde_json::Value::Bool(ok));
    }
    let r = |v: u32| rates.get(&v.to_string()).and_then(|v| v.as_bool()).unwrap_or(false);
    json!({
        "device": device,
        "ok": true,
        "card_name": card_display_name(device),
        "s32_le": s32,
        "rates": rates,
        "max_rate": max_rate,
        // The engine's PCM output rates per family multiplier.
        "pcm_x8": r(352_800) && r(384_000),
        "pcm_x4": r(176_400) && r(192_000),
        // DSD over DoP needs the carrier PCM rate.
        "dop": { "dsd64": r(176_400), "dsd128": r(352_800) },
    })
}

/// Silence the DAC plays after it (re)opens before a stream may start: the
/// MA3 re-locks to a new rate during it.
const RESYNC_MS: usize = 100;

/// Close the DAC only after it has played what it holds (the end of the last
/// stream's fade-out, then silence): the MA3's USB stream must never stop
/// mid-waveform.
fn close_dac(dac: &mut Option<Dac>) {
    if let Some(d) = dac.take() {
        match d.sink {
            Sink::Alsa(pcm) => {
                if let Err(e) = pcm.drain() {
                    tracing::debug!("DAC drain before close: {e}");
                }
            }
            Sink::File(mut f) => {
                let _ = f.w.flush();
            }
        }
    }
}

/// snd-aloop stretches the cable's period by rate_shift/100000, so values
/// above 100000 slow the cable and values below speed it up.
fn set_rate_shift(ctl: Option<&LoopbackCtl>, metrics: &Metrics, shift: i64) {
    let Some(ctl) = ctl else { return };
    match ctl.set_rate_shift(shift) {
        Ok(()) => metrics.rate_shift.store(shift, Ordering::Relaxed),
        Err(e) => tracing::warn!("rate shift write: {e}"),
    }
}

/// Moves whenever audio was lost or silence inserted, i.e. the queue jumped.
fn dropouts(m: &Metrics) -> u64 {
    m.out_xruns.load(Ordering::Relaxed)
        + m.cap_overruns.load(Ordering::Relaxed)
        + m.ring_underruns.load(Ordering::Relaxed)
        + m.drops.load(Ordering::Relaxed)
}

fn output_main(
    cfg: Arc<Config>,
    metrics: Arc<Metrics>,
    rx: mpsc::Receiver<OutputMsg>,
    initial_rate: u32,
    initial_dop: bool,
    keep_open: Arc<AtomicBool>,
) {
    let mut packer = DopPacker::new();
    let mut frame_buf: Vec<i32> = Vec::with_capacity(16384);
    let mut byte_l: Vec<u8> = Vec::with_capacity(16384);
    let mut byte_r: Vec<u8> = Vec::with_capacity(16384);
    let mut pcm_l: Vec<i32> = Vec::with_capacity(16384);
    let mut pcm_r: Vec<i32> = Vec::with_capacity(16384);
    let mut busy = BusyMeter::new(4);

    let ctl = match LoopbackCtl::new(&cfg.devices.loopback_ctl, cfg.devices.loopback_cable) {
        Ok(c) => Some(c),
        Err(e) => {
            tracing::warn!("loopback ctl unavailable ({e}); clock sync disabled");
            None
        }
    };
    let mut trim = ClockTrim::new(
        cfg.clock.time_constant_s,
        cfg.clock.max_ppm,
        Duration::from_millis(cfg.clock.update_ms),
    );
    // The control outlives the process: drop a trim left by a previous run.
    set_rate_shift(ctl.as_ref(), &metrics, clock::NOMINAL);
    let mut last_dropouts = dropouts(&metrics);

    let mut dac: Option<Dac> = None;
    // Coalesced "DAC open failed" event: (message, event seq).
    let mut open_err: Option<(String, u64)> = None;
    let mut idle_rate = initial_rate;
    let mut idle_dop = initial_dop;
    let mut idle_dirty = false;
    let mut active: Option<OutputSpec> = None;
    // The next session's stream. Its predecessor is stopped before it is
    // built, so what is left in the active rings is that session's faded-out
    // tail: it plays to the end before the switch.
    let mut pending: Option<OutputSpec> = None;
    let mut prefilling = true;
    // Silence still owed to the DAC since it (re)opened; no stream starts
    // before it has been played.
    let mut resync_left = 0usize;
    // DAC idle-release state (keep_dac_open = false).
    let mut idle_since = Instant::now();
    let mut released = false;
    const RELEASE_AFTER: Duration = Duration::from_secs(30);

    'outer: loop {
        // Collect control messages: blocking (with timeout) while parked with
        // the DAC released, non-blocking otherwise.
        let mut msgs: Vec<OutputMsg> = Vec::new();
        if released && active.is_none() {
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(m) => msgs.push(m),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break 'outer,
            }
        }
        while let Ok(m) = rx.try_recv() {
            msgs.push(m);
        }
        for msg in msgs {
            match msg {
                OutputMsg::Quit => break 'outer,
                OutputMsg::Idle { dac_rate, dop } => {
                    idle_rate = dac_rate;
                    idle_dop = dop;
                    idle_dirty = true;
                }
                OutputMsg::New(spec) => pending = Some(spec),
            }
        }
        if active.is_none() {
            if let Some(spec) = pending.take() {
                idle_rate = spec.dac_rate;
                idle_dop = spec.dop;
                idle_dirty = false;
                if dac.as_ref().is_some_and(|d| d.rate != spec.dac_rate) {
                    close_dac(&mut dac); // reopened below
                }
                set_rate_shift(ctl.as_ref(), &metrics, trim.start(spec.dac_rate));
                prefilling = true;
                active = Some(spec);
            } else if idle_dirty {
                idle_dirty = false;
                if dac.as_ref().is_some_and(|d| d.rate != idle_rate) {
                    close_dac(&mut dac);
                }
            }
        }

        // Idle DAC release: with keep_dac_open off, free the MA3 after 30 s
        // of silence so its other inputs become selectable.
        if active.is_some() {
            idle_since = Instant::now();
            released = false;
        } else if keep_open.load(Ordering::Relaxed) {
            released = false;
        } else if idle_since.elapsed() >= RELEASE_AFTER {
            if dac.take().is_some() {
                tracing::info!("DAC released after idle timeout (keep_dac_open off)");
            }
            if !released {
                released = true;
                metrics.queued_frames.store(0, Ordering::Relaxed);
            }
            continue 'outer; // parked: loop back to the blocking receive
        }

        // (Re)open the DAC as needed.
        if dac.is_none() {
            match open_dac(&cfg, active.as_ref().map(|s| s.dac_rate).unwrap_or(idle_rate)) {
                Ok(d) => {
                    resync_left = d.rate as usize * RESYNC_MS / 1000;
                    dac = Some(d);
                    if let Some((_, seq)) = open_err.take() {
                        metrics.events.amend(seq, None, 0);
                        metrics.events.push("engine", "DAC opened after earlier open failures");
                    }
                }
                Err(e) => {
                    // Surface it in the extension's event log, coalesced so
                    // the 1 s retry loop does not flood the ring.
                    let msg = format!("DAC open failed ({}): {e}", cfg.devices.playback);
                    match &open_err {
                        Some((m, seq)) if *m == msg => {
                            metrics.events.amend(*seq, None, 1);
                        }
                        _ => {
                            let seq = metrics.events.push("error", msg.clone());
                            open_err = Some((msg, seq));
                        }
                    }
                    tracing::error!("DAC open failed: {e}; retrying in 1s");
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    continue;
                }
            }
        }
        let (period, dac_rate) = {
            let d = dac.as_ref().unwrap();
            (d.period, d.rate)
        };
        let dop_now = active.as_ref().map(|s| s.dop).unwrap_or(idle_dop);

        // Figure out how many frames are ready from the session rings.
        let t0 = Instant::now();
        let mut wrote_stream = false;
        let mut session_over = false;
        if let Some(spec) = active.as_mut() {
            let avail_frames = match &spec.stream {
                OutputStream::Dsd { l, r } => l.slots().min(r.slots()) / 2,
                OutputStream::Pcm { l, r } => l.slots().min(r.slots()),
            };
            let ended = match &spec.stream {
                OutputStream::Dsd { l, r } => l.is_abandoned() && r.is_abandoned(),
                OutputStream::Pcm { l, r } => l.is_abandoned() && r.is_abandoned(),
            };
            if prefilling && resync_left == 0 && (avail_frames >= spec.prefill_frames || ended) {
                prefilling = false;
                tracing::info!("output: stream started ({} frames buffered)", avail_frames);
            }
            if !prefilling && avail_frames >= period {
                frame_buf.clear();
                match &mut spec.stream {
                    OutputStream::Dsd { l, r } => {
                        byte_l.clear();
                        byte_r.clear();
                        pop_bytes(l, period * 2, &mut byte_l);
                        pop_bytes(r, period * 2, &mut byte_r);
                        packer.pack(&byte_l, &byte_r, &mut frame_buf);
                    }
                    OutputStream::Pcm { l, r } => {
                        pcm_l.clear();
                        pcm_r.clear();
                        pop_i32(l, period, &mut pcm_l);
                        pop_i32(r, period, &mut pcm_r);
                        for (a, b) in pcm_l.iter().zip(pcm_r.iter()) {
                            frame_buf.push(*a);
                            frame_buf.push(*b);
                        }
                    }
                }
                wrote_stream = true;
            } else if !prefilling && ended && avail_frames < period {
                session_over = true;
            } else if !prefilling && !ended {
                // Live session but the ring ran dry: insert silence.
                metrics.ring_underruns.fetch_add(1, Ordering::Relaxed);
            }

            // Clock trim: queued audio = rings + DAC fill.
            let dac_delay = dac.as_ref().unwrap().delay() as f64;
            let queued = avail_frames as f64 + dac_delay;
            metrics
                .queued_frames
                .store(queued as i64, Ordering::Relaxed);
            if !prefilling && !ended {
                let now_dropouts = dropouts(&metrics);
                if now_dropouts != last_dropouts {
                    last_dropouts = now_dropouts;
                    trim.rebase();
                }
                let queued_ms = queued * 1000.0 / dac_rate as f64;
                if let Some(shift) = trim.sample(queued_ms, Instant::now()) {
                    set_rate_shift(ctl.as_ref(), &metrics, shift);
                }
            }
        }

        if session_over {
            let rate = active.take().map_or(0, |s| s.dac_rate);
            set_rate_shift(ctl.as_ref(), &metrics, trim.stop());
            tracing::info!(
                "output: stream ended (clock trim {:+.0} ppm)",
                trim.learned_ppm(rate)
            );
            idle_since = Instant::now();
        }

        if !wrote_stream {
            // Silence (DoP-wrapped DSD silence keeps the MA3 locked to DSD).
            frame_buf.clear();
            if dop_now {
                packer.silence(period, &mut frame_buf);
            } else {
                frame_buf.resize(period * 2, 0);
            }
        }
        resync_left = resync_left.saturating_sub(period);
        busy.add_busy(t0.elapsed());
        busy.maybe_publish(&metrics);

        let need_reopen = dac.as_mut().unwrap().write(&frame_buf, &metrics);
        if need_reopen {
            dac = None;
            trim.rebase();
        }
    }
    set_rate_shift(ctl.as_ref(), &metrics, clock::NOMINAL);
    tracing::info!("output thread exiting");
}

fn pop_bytes(c: &mut Consumer<u8>, n: usize, out: &mut Vec<u8>) {
    if let Ok(chunk) = c.read_chunk(n) {
        let (a, b) = chunk.as_slices();
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        chunk.commit_all();
    }
}

fn pop_i32(c: &mut Consumer<i32>, n: usize, out: &mut Vec<i32>) {
    if let Ok(chunk) = c.read_chunk(n) {
        let (a, b) = chunk.as_slices();
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        chunk.commit_all();
    }
}

/// A live capture/processing session.
pub struct Session {
    pub input: InputSpec,
    /// Rate of the PCM entering the DSP chain (the source rate for PCM, the
    /// decimator's output for DSD).
    pub fs_in: u32,
    pub mode: OutputMode,
    stop: Arc<AtomicBool>,
    pub failed: Arc<AtomicBool>,
    pub flags: Arc<CaptureFlags>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Session {
    pub fn out_rate(cfg_chain: &ChainConfig) -> u32 {
        match cfg_chain.mode {
            OutputMode::Dsd64 => 176_400,
            OutputMode::Dsd128 => 352_800,
            OutputMode::Pcm => cfg_chain.mid_rate(),
            OutputMode::Passthrough => cfg_chain.fs_in,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start(
        cfg: &Arc<Config>,
        metrics: &Arc<Metrics>,
        chain_cfg: ChainConfig,
        input: InputSpec,
        phase: DecimPhase,
        output_tx: &mpsc::Sender<OutputMsg>,
    ) -> anyhow::Result<Session> {
        let fs_in = chain_cfg.fs_in;
        debug_assert_eq!(fs_in, input.chain_rate());
        let mode = chain_cfg.mode;
        tracing::info!("kernels: {}", dsp_core::simd::description());
        let stop = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let flags = Arc::new(CaptureFlags::default());

        // Rings: capture -> worker (f64), worker -> sdm (f64 at mid rate),
        // sdm -> output (DSD bytes or PCM i32).
        let (cap_pl, cap_cl) = RingBuffer::<f64>::new(1 << 16);
        let (cap_pr, cap_cr) = RingBuffer::<f64>::new(1 << 16);
        let (mid_pl, mid_cl) = RingBuffer::<f64>::new(1 << 18);
        let (mid_pr, mid_cr) = RingBuffer::<f64>::new(1 << 18);

        let passthrough = mode == OutputMode::Passthrough;
        let dac_rate = Self::out_rate(&chain_cfg);
        let dop = mode.is_dsd();

        // Prefill: ~80 ms of output.
        let prefill_frames = (dac_rate as usize * 80) / 1000;

        let mut threads = Vec::new();

        // Output rings + back-end threads.
        let stream = if dop {
            let (out_pl, out_cl) = RingBuffer::<u8>::new(1 << 18);
            let (out_pr, out_cr) = RingBuffer::<u8>::new(1 << 18);
            for (ch, (mid_c, out_p)) in [(0usize, (mid_cl, out_pl)), (1, (mid_cr, out_pr))] {
                let chain_cfg = chain_cfg.clone();
                let core = cfg.threads.sdm_cores.get(ch).copied();
                let rt_on = cfg.threads.rt;
                let metrics = metrics.clone();
                let failed = failed.clone();
                threads.push(
                    std::thread::Builder::new()
                        .name(format!("sdm{ch}"))
                        .spawn(move || {
                            rt::setup_thread(&format!("sdm{ch}"), core, rt_on.then_some(30));
                            sdm_thread_dsd(ch, chain_cfg, mid_c, out_p, metrics, failed);
                        })?,
                );
            }
            OutputStream::Dsd { l: out_cl, r: out_cr }
        } else {
            let (out_pl, out_cl) = RingBuffer::<i32>::new(1 << 18);
            let (out_pr, out_cr) = RingBuffer::<i32>::new(1 << 18);
            for (ch, (mid_c, out_p)) in [(0usize, (mid_cl, out_pl)), (1, (mid_cr, out_pr))] {
                let chain_cfg = chain_cfg.clone();
                let core = cfg.threads.sdm_cores.get(ch).copied();
                let rt_on = cfg.threads.rt;
                let metrics = metrics.clone();
                let failed = failed.clone();
                threads.push(
                    std::thread::Builder::new()
                        .name(format!("pcmq{ch}"))
                        .spawn(move || {
                            rt::setup_thread(&format!("pcmq{ch}"), core, rt_on.then_some(30));
                            sdm_thread_pcm(ch, chain_cfg, mid_c, out_p, passthrough, metrics, failed);
                        })?,
                );
            }
            OutputStream::Pcm { l: out_cl, r: out_cr }
        };

        // Worker threads (front chain).
        for (ch, (cap_c, mid_p)) in [(0usize, (cap_cl, mid_pl)), (1, (cap_cr, mid_pr))] {
            let chain_cfg = chain_cfg.clone();
            let core = cfg.threads.worker_cores.get(ch).copied();
            let rt_on = cfg.threads.rt;
            let metrics = metrics.clone();
            threads.push(
                std::thread::Builder::new()
                    .name(format!("worker{ch}"))
                    .spawn(move || {
                        rt::setup_thread(&format!("worker{ch}"), core, rt_on.then_some(25));
                        worker_thread(ch, chain_cfg, cap_c, mid_p, metrics);
                    })?,
            );
        }

        // Capture thread (also decodes DSD: about 1% of the io core per
        // channel at DSD512 with the AVX-512 kernels).
        {
            let cfg2 = cfg.clone();
            let metrics = metrics.clone();
            let stop = stop.clone();
            let failed = failed.clone();
            let flags = flags.clone();
            threads.push(
                std::thread::Builder::new()
                    .name("capture".into())
                    .spawn(move || {
                        rt::setup_thread("capture", Some(cfg2.threads.io_core), cfg2.threads.rt.then_some(72));
                        if let Err(e) = capture_thread(
                            &cfg2,
                            input,
                            fs_in,
                            phase,
                            !passthrough,
                            cap_pl,
                            cap_pr,
                            &stop,
                            &metrics,
                            &flags,
                        ) {
                            tracing::warn!("capture ended: {e}");
                            failed.store(true, Ordering::Relaxed);
                        }
                    })?,
            );
        }

        output_tx
            .send(OutputMsg::New(OutputSpec {
                stream,
                dac_rate,
                dop,
                prefill_frames,
            }))
            .map_err(|_| anyhow::anyhow!("output thread gone"))?;

        metrics.reset_busy_peaks();
        metrics.sessions.fetch_add(1, Ordering::Relaxed);
        metrics.fs_in.store(fs_in, Ordering::Relaxed);
        metrics.out_rate.store(
            if dop { chain_cfg.out_rate() } else { dac_rate },
            Ordering::Relaxed,
        );

        Ok(Session {
            input,
            fs_in,
            mode,
            stop,
            failed,
            flags,
            threads,
        })
    }

    /// Request a fade-out and join all session threads.
    pub fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads {
            let name = t.thread().name().unwrap_or("?").to_string();
            if t.join().is_err() {
                tracing::error!("session thread {name} panicked");
            }
        }
    }
}

/// How the capture thread turns raw frames into the chain's PCM.
enum Decoder {
    /// PCM; 24/32-bit streams are watched for DoP markers.
    Pcm {
        format: CaptureFormat,
        dop: Option<DopWatch>,
    },
    Dsd(Box<DsdStereoDecoder>),
}

#[allow(clippy::too_many_arguments)]
fn capture_thread(
    cfg: &Config,
    input: InputSpec,
    chain_rate: u32,
    phase: DecimPhase,
    declick_gaps: bool,
    mut prod_l: Producer<f64>,
    mut prod_r: Producer<f64>,
    stop: &AtomicBool,
    metrics: &Metrics,
    flags: &CaptureFlags,
) -> anyhow::Result<()> {
    let rate = input.frame_rate;
    let pcm = PCM::new(&cfg.devices.capture, Direction::Capture, false)?;
    let period_frames;
    {
        let hwp = HwParams::any(&pcm)?;
        hwp.set_channels(2)?;
        hwp.set_rate(rate, ValueOr::Nearest)?;
        hwp.set_format(input.alsa_format())?;
        hwp.set_access(Access::RWInterleaved)?;
        let want = (rate as u64 * cfg.alsa.in_period_ms as u64 / 1000) as i64;
        hwp.set_period_size_near(want, ValueOr::Nearest)?;
        hwp.set_buffer_size_near(want * 6)?;
        pcm.hw_params(&hwp)?;
        period_frames = hwp.get_period_size()? as usize;
    }
    pcm.start()?;
    tracing::info!(
        "capture open: {rate} Hz {} 2ch, period {period_frames} ({})",
        input.format_name(),
        input.label()
    );

    let mut decoder = match input.kind {
        InputKind::Pcm(format) => Decoder::Pcm {
            format,
            dop: DopContainer::from_alsa(input.ctl_format).map(DopWatch::new),
        },
        InputKind::Native(n) => {
            flags.check.store(check::PENDING, Ordering::Relaxed);
            Decoder::Dsd(Box::new(
                DsdStereoDecoder::native(n, rate, phase).ok_or_else(|| anyhow::anyhow!("no DSD decoder for {}", input.label()))?,
            ))
        }
        InputKind::Dop(_, c) => Decoder::Dsd(Box::new(
            DsdStereoDecoder::dop(c, rate, phase).ok_or_else(|| anyhow::anyhow!("no DoP decoder for {}", input.label()))?,
        )),
    };
    let frame_bytes = input.frame_bytes();
    // A DoP stream counts as ended after 10 ms of non-zero frames without
    // markers (PCM music); digital silence and short glitches decode as DSD
    // silence instead of rebuilding the session.
    let dop_lost_frames = (rate / 100) as usize;
    let mut raw = vec![0u8; period_frames * frame_bytes];
    // Session fade-in/out, plus fades around Roon's seek/skip silence.
    let mut declick = Declicker::new(chain_rate, declick_gaps);
    let block = (period_frames * chain_rate as usize / rate as usize + 8).max(declick.latency());
    let mut l = Vec::with_capacity(block);
    let mut r = Vec::with_capacity(block);
    let mut busy = BusyMeter::new(5);
    let io = pcm.io_bytes();

    let result = loop {
        if stop.load(Ordering::Relaxed) {
            break Ok(());
        }
        let res = io.readi(&mut raw);
        let frames = match res {
            Ok(n) => n,
            Err(e) if e.errno() == libc::EPIPE => {
                metrics.cap_overruns.fetch_add(1, Ordering::Relaxed);
                if pcm.try_recover(e, true).is_err() {
                    break Err(anyhow::anyhow!("capture overrun unrecoverable"));
                }
                pcm.start().ok();
                declick.splice();
                continue;
            }
            // Slave closed / params changed (pcm_notify) / device gone.
            Err(e) => break Err(anyhow::anyhow!("capture read: {e}")),
        };
        if frames == 0 {
            continue;
        }
        let t0 = Instant::now();
        let bytes = &mut raw[..frames * frame_bytes];

        l.clear();
        r.clear();
        match &mut decoder {
            Decoder::Pcm { format, dop } => {
                // Roon set to DoP for this zone: the frames are DSD, never
                // play them as PCM (the watch mutes them) and rebuild the
                // session as a DSD one.
                if let Some(w) = dop {
                    if w.scan(bytes) {
                        flags.dop_seen.store(true, Ordering::Relaxed);
                        break Err(anyhow::anyhow!("DoP markers in the PCM stream"));
                    }
                }
                format.to_f64(bytes, &mut l, &mut r);
            }
            Decoder::Dsd(dec) => {
                let rep = dec.decode(bytes, &mut l, &mut r);
                if let Some(c) = rep.confirmed {
                    flags.check.store(check::encode(&c), Ordering::Relaxed);
                }
                if rep.dop_bad_run >= dop_lost_frames.max(DOP_DETECT_FRAMES) {
                    flags.dop_lost.store(true, Ordering::Relaxed);
                    break Err(anyhow::anyhow!("DoP markers stopped"));
                }
            }
        }
        if l.is_empty() {
            continue;
        }

        let gaps_before = declick.gaps();
        declick.process(&mut l, &mut r);
        let new_gaps = declick.gaps() - gaps_before;
        if new_gaps > 0 {
            metrics.stream_gaps.fetch_add(new_gaps, Ordering::Relaxed);
        }

        // Envelope point for the live waveform stream (one per period).
        {
            let mut mn_l = f64::INFINITY;
            let mut mx_l = f64::NEG_INFINITY;
            let mut mn_r = f64::INFINITY;
            let mut mx_r = f64::NEG_INFINITY;
            for (a, b) in l.iter().zip(r.iter()) {
                mn_l = mn_l.min(*a);
                mx_l = mx_l.max(*a);
                mn_r = mn_r.min(*b);
                mx_r = mx_r.max(*b);
            }
            metrics
                .levels
                .push(mn_l as f32, mx_l as f32, mn_r as f32, mx_r as f32);
        }

        push_f64(&mut prod_l, &l, metrics);
        push_f64(&mut prod_r, &r, metrics);
        busy.add_busy(t0.elapsed());
        busy.maybe_publish(metrics);
    };

    l.clear();
    r.clear();
    declick.drain(&mut l, &mut r);
    push_f64(&mut prod_l, &l, metrics);
    push_f64(&mut prod_r, &r, metrics);
    tracing::debug!("capture faded out");
    result
}

fn push_f64(p: &mut Producer<f64>, data: &[f64], metrics: &Metrics) {
    match p.write_chunk_uninit(data.len()) {
        Ok(chunk) => {
            chunk.fill_from_iter(data.iter().copied());
        }
        Err(_) => {
            metrics.drops.fetch_add(data.len() as u64, Ordering::Relaxed);
        }
    }
}

fn worker_thread(
    ch: usize,
    chain_cfg: ChainConfig,
    mut cap: Consumer<f64>,
    mut mid: Producer<f64>,
    metrics: Arc<Metrics>,
) {
    let mut front = FrontChain::new(&chain_cfg, ch);
    let mut busy = BusyMeter::new(ch);
    let mut inbuf = Vec::with_capacity(8192);
    let mut outbuf = Vec::with_capacity(1 << 16);
    loop {
        let n = cap.slots();
        if n == 0 {
            if cap.is_abandoned() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_micros(500));
            continue;
        }
        let take = n.min(4096);
        inbuf.clear();
        if let Ok(chunk) = cap.read_chunk(take) {
            let (a, b) = chunk.as_slices();
            inbuf.extend_from_slice(a);
            inbuf.extend_from_slice(b);
            chunk.commit_all();
        }
        let t0 = Instant::now();
        outbuf.clear();
        front.process(&inbuf, &mut outbuf);
        busy.add_busy(t0.elapsed());
        busy.maybe_publish(&metrics);
        // Push with backpressure.
        let mut off = 0;
        while off < outbuf.len() {
            let free = mid.slots();
            if free == 0 {
                if mid.is_abandoned() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_micros(500));
                continue;
            }
            let n = free.min(outbuf.len() - off);
            if let Ok(chunk) = mid.write_chunk_uninit(n) {
                chunk.fill_from_iter(outbuf[off..off + n].iter().copied());
                off += n;
            }
        }
    }
    tracing::debug!("worker{ch} done");
}

fn sdm_thread_dsd(
    ch: usize,
    chain_cfg: ChainConfig,
    mut mid: Consumer<f64>,
    mut out: Producer<u8>,
    metrics: Arc<Metrics>,
    _failed: Arc<AtomicBool>,
) {
    let mut back = match BackChain::new(&chain_cfg, ch) {
        Ok(b) => b,
        Err(e) => {
            tracing::error!("sdm{ch} build: {e}");
            return;
        }
    };
    let mut busy = BusyMeter::new(2 + ch);
    let mut inbuf = Vec::with_capacity(8192);
    let mut bytes = Vec::with_capacity(1 << 17);
    // Session-cumulative counters from the modulator: publish deltas so both
    // channels add up and counts survive across sessions (until reset).
    let mut last_m = dsp_core::sdm::SdmMetrics::default();
    loop {
        let n = mid.slots();
        if n == 0 {
            if mid.is_abandoned() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_micros(500));
            continue;
        }
        let take = n.min(4096);
        inbuf.clear();
        if let Ok(chunk) = mid.read_chunk(take) {
            let (a, b) = chunk.as_slices();
            inbuf.extend_from_slice(a);
            inbuf.extend_from_slice(b);
            chunk.commit_all();
        }
        let t0 = Instant::now();
        bytes.clear();
        back.process_dsd(&inbuf, &mut bytes);
        busy.add_busy(t0.elapsed());
        busy.maybe_publish(&metrics);
        if let Some(m) = back.sdm_metrics() {
            metrics
                .sdm_overloads
                .fetch_add(m.overloads.saturating_sub(last_m.overloads), Ordering::Relaxed);
            metrics
                .sdm_resets
                .fetch_add(m.resets.saturating_sub(last_m.resets), Ordering::Relaxed);
            metrics
                .limited
                .fetch_add(m.limited.saturating_sub(last_m.limited), Ordering::Relaxed);
            last_m = m;
        }
        let mut off = 0;
        while off < bytes.len() {
            let free = out.slots();
            if free == 0 {
                if out.is_abandoned() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_micros(500));
                continue;
            }
            let n = free.min(bytes.len() - off);
            if let Ok(chunk) = out.write_chunk_uninit(n) {
                chunk.fill_from_iter(bytes[off..off + n].iter().copied());
                off += n;
            }
        }
    }
    tracing::debug!("sdm{ch} done");
}

fn sdm_thread_pcm(
    ch: usize,
    chain_cfg: ChainConfig,
    mut mid: Consumer<f64>,
    mut out: Producer<i32>,
    passthrough: bool,
    metrics: Arc<Metrics>,
    _failed: Arc<AtomicBool>,
) {
    let mut back = if passthrough {
        None
    } else {
        match BackChain::new(&chain_cfg, ch) {
            Ok(b) => Some(b),
            Err(e) => {
                tracing::error!("pcmq{ch} build: {e}");
                return;
            }
        }
    };
    let mut busy = BusyMeter::new(2 + ch);
    let mut inbuf = Vec::with_capacity(8192);
    let mut samples = Vec::with_capacity(8192);
    // Dither clip counter is session-cumulative: publish deltas.
    let mut last_clips = 0u64;
    loop {
        let n = mid.slots();
        if n == 0 {
            if mid.is_abandoned() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_micros(500));
            continue;
        }
        let take = n.min(4096);
        inbuf.clear();
        if let Ok(chunk) = mid.read_chunk(take) {
            let (a, b) = chunk.as_slices();
            inbuf.extend_from_slice(a);
            inbuf.extend_from_slice(b);
            chunk.commit_all();
        }
        let t0 = Instant::now();
        samples.clear();
        match back.as_mut() {
            Some(b) => b.process_pcm(&inbuf, &mut samples),
            None => {
                // Bit-exact passthrough: inputs were normalized by 2^31.
                samples.extend(inbuf.iter().map(|&x| {
                    (x * 2_147_483_648.0).round().clamp(-2_147_483_648.0, 2_147_483_647.0) as i32
                }));
            }
        }
        busy.add_busy(t0.elapsed());
        busy.maybe_publish(&metrics);
        if let Some(c) = back.as_ref().and_then(|b| b.pcm_clips()) {
            metrics
                .pcm_clips
                .fetch_add(c.saturating_sub(last_clips), Ordering::Relaxed);
            last_clips = c;
        }
        let mut off = 0;
        while off < samples.len() {
            let free = out.slots();
            if free == 0 {
                if out.is_abandoned() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_micros(500));
                continue;
            }
            let n = free.min(samples.len() - off);
            if let Ok(chunk) = out.write_chunk_uninit(n) {
                chunk.fill_from_iter(samples[off..off + n].iter().copied());
                off += n;
            }
        }
    }
    tracing::debug!("pcmq{ch} done");
}
