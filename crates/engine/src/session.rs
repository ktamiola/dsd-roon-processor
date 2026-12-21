//! A running DSP session: capture -> per-channel workers -> per-channel
//! modulators -> (persistent) output thread, connected by lock-free SPSC
//! rings. The output thread lives across sessions so the DAC never closes and
//! the DoP marker phase stays continuous.

use crate::config::Config;
use crate::loopback::{CaptureFormat, LoopbackCtl};
use crate::metrics::{BusyMeter, Metrics};
use crate::rt;
use alsa::pcm::{Access, Format, HwParams, PCM};
use alsa::{Direction, ValueOr};
use dsp_core::declick::Declicker;
use dsp_core::dop::DopPacker;
use dsp_core::pipeline::{BackChain, ChainConfig, FrontChain, OutputMode};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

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
    pcm: PCM,
    rate: u32,
    period: usize,
    buffer: usize,
}

fn open_dac(cfg: &Config, rate: u32) -> anyhow::Result<Dac> {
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
        pcm,
        rate,
        period,
        buffer,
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
        if let Err(e) = d.pcm.drain() {
            tracing::debug!("DAC drain before close: {e}");
        }
    }
}

struct ClockPi {
    integ: f64,
    last_write: Instant,
    current: i64,
}

impl ClockPi {
    fn new() -> Self {
        Self {
            integ: 0.0,
            last_write: Instant::now(),
            current: 100_000,
        }
    }

    fn reset(&mut self) {
        self.integ = 0.0;
    }

    /// err_frames > 0 means more audio queued than the target (the loopback
    /// clock runs fast relative to the DAC) -> slow the cable down.
    /// snd-aloop stretches the cable's period by rate_shift/100000, so values
    /// above 100000 slow the cable and values below speed it up.
    fn update(
        &mut self,
        cfg: &Config,
        ctl: Option<&LoopbackCtl>,
        err_frames: f64,
        dt_s: f64,
        metrics: &Metrics,
    ) {
        let Some(ctl) = ctl else { return };
        self.integ = (self.integ + cfg.clock.ki * err_frames * dt_s)
            .clamp(-(cfg.clock.max_shift as f64), cfg.clock.max_shift as f64);
        let adj = cfg.clock.kp * err_frames + self.integ;
        let target = 100_000 + (adj.clamp(-(cfg.clock.max_shift as f64), cfg.clock.max_shift as f64)) as i64;
        if target != self.current && self.last_write.elapsed().as_millis() >= 200 {
            if let Err(e) = ctl.set_rate_shift(target) {
                tracing::warn!("rate shift write: {e}");
            } else {
                self.current = target;
                metrics.rate_shift.store(target, Ordering::Relaxed);
            }
            self.last_write = Instant::now();
        }
    }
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
    let mut pi = ClockPi::new();

    let mut dac: Option<Dac> = None;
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
    let mut last_iter = Instant::now();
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
                pi.reset();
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
                }
                Err(e) => {
                    tracing::error!("DAC open failed: {e}; retrying in 1s");
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    continue;
                }
            }
        }
        let d = dac.as_ref().unwrap();
        let period = d.period;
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

            // Clock PI: queued audio = rings + DAC fill vs target.
            let dac_delay = d.pcm.delay().unwrap_or(0).max(0) as f64;
            let target =
                spec.prefill_frames as f64 + (d.buffer / 2) as f64;
            let queued = avail_frames as f64 + dac_delay;
            metrics
                .queued_frames
                .store(queued as i64, Ordering::Relaxed);
            let dt = last_iter.elapsed().as_secs_f64();
            if !prefilling && !ended {
                pi.update(&cfg, ctl.as_ref(), queued - target, dt, &metrics);
            }
        }
        last_iter = Instant::now();

        if session_over {
            tracing::info!("output: stream ended");
            active = None;
            idle_since = Instant::now();
            if let Some(c) = &ctl {
                let _ = c.set_rate_shift(100_000);
                metrics.rate_shift.store(100_000, Ordering::Relaxed);
            }
            pi.reset();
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

        let mut need_reopen = false;
        {
            let d = dac.as_ref().unwrap();
            match d.pcm.io_i32() {
                Ok(io) => {
                    if let Err(e) = io.writei(&frame_buf) {
                        metrics.out_xruns.fetch_add(1, Ordering::Relaxed);
                        tracing::warn!("DAC write error ({e}); recovering");
                        if d.pcm.try_recover(e, true).is_err() {
                            tracing::error!("DAC recover failed; reopening");
                            need_reopen = true;
                        }
                    }
                }
                Err(e) => {
                    tracing::error!("DAC io: {e}");
                    need_reopen = true;
                }
            }
        }
        if need_reopen {
            dac = None;
        }
    }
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
    pub fs_in: u32,
    pub mode: OutputMode,
    stop: Arc<AtomicBool>,
    pub failed: Arc<AtomicBool>,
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
        capture_format: CaptureFormat,
        output_tx: &mpsc::Sender<OutputMsg>,
    ) -> anyhow::Result<Session> {
        let fs_in = chain_cfg.fs_in;
        let mode = chain_cfg.mode;
        tracing::info!("kernels: {}", dsp_core::simd::description());
        let stop = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));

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

        // Capture thread.
        {
            let cfg2 = cfg.clone();
            let metrics = metrics.clone();
            let stop = stop.clone();
            let failed = failed.clone();
            threads.push(
                std::thread::Builder::new()
                    .name("capture".into())
                    .spawn(move || {
                        rt::setup_thread("capture", Some(cfg2.threads.io_core), cfg2.threads.rt.then_some(72));
                        if let Err(e) = capture_thread(
                            &cfg2,
                            fs_in,
                            capture_format,
                            !passthrough,
                            cap_pl,
                            cap_pr,
                            &stop,
                            &metrics,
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
            fs_in,
            mode,
            stop,
            failed,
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

#[allow(clippy::too_many_arguments)]
fn capture_thread(
    cfg: &Config,
    rate: u32,
    format: CaptureFormat,
    declick_gaps: bool,
    mut prod_l: Producer<f64>,
    mut prod_r: Producer<f64>,
    stop: &AtomicBool,
    metrics: &Metrics,
) -> anyhow::Result<()> {
    let pcm = PCM::new(&cfg.devices.capture, Direction::Capture, false)?;
    let period_frames;
    {
        let hwp = HwParams::any(&pcm)?;
        hwp.set_channels(2)?;
        hwp.set_rate(rate, ValueOr::Nearest)?;
        hwp.set_format(format.alsa_format())?;
        hwp.set_access(Access::RWInterleaved)?;
        let want = (rate as u64 * cfg.alsa.in_period_ms as u64 / 1000) as i64;
        hwp.set_period_size_near(want, ValueOr::Nearest)?;
        hwp.set_buffer_size_near(want * 6)?;
        pcm.hw_params(&hwp)?;
        period_frames = hwp.get_period_size()? as usize;
    }
    pcm.start()?;
    tracing::info!(
        "capture open: {rate} Hz {} 2ch, period {period_frames}",
        format.name()
    );

    let mut raw_i32 = vec![0i32; period_frames * 2];
    let mut raw_i16 = vec![0i16; period_frames * 2];
    let mut raw_f32 = vec![0f32; period_frames * 2];
    // Session fade-in/out, plus fades around Roon's seek/skip silence.
    let mut declick = Declicker::new(rate, declick_gaps);
    let mut l = Vec::with_capacity(period_frames.max(declick.latency()));
    let mut r = Vec::with_capacity(period_frames.max(declick.latency()));

    let result = loop {
        if stop.load(Ordering::Relaxed) {
            break Ok(());
        }
        let res = match format {
            CaptureFormat::S16le => pcm.io_i16().and_then(|io| io.readi(&mut raw_i16)),
            CaptureFormat::S24le | CaptureFormat::S32le => {
                pcm.io_i32().and_then(|io| io.readi(&mut raw_i32))
            }
            CaptureFormat::FloatLe => pcm.io_f32().and_then(|io| io.readi(&mut raw_f32)),
        };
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

        l.clear();
        r.clear();
        match format {
            CaptureFormat::S16le => {
                for f in 0..frames {
                    l.push(raw_i16[2 * f] as f64 / 32768.0);
                    r.push(raw_i16[2 * f + 1] as f64 / 32768.0);
                }
            }
            CaptureFormat::S24le => {
                for f in 0..frames {
                    l.push(raw_i32[2 * f] as f64 / 8_388_608.0);
                    r.push(raw_i32[2 * f + 1] as f64 / 8_388_608.0);
                }
            }
            CaptureFormat::S32le => {
                for f in 0..frames {
                    l.push(raw_i32[2 * f] as f64 / 2_147_483_648.0);
                    r.push(raw_i32[2 * f + 1] as f64 / 2_147_483_648.0);
                }
            }
            CaptureFormat::FloatLe => {
                for f in 0..frames {
                    l.push(raw_f32[2 * f] as f64);
                    r.push(raw_f32[2 * f + 1] as f64);
                }
            }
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
            for i in 0..frames {
                mn_l = mn_l.min(l[i]);
                mx_l = mx_l.max(l[i]);
                mn_r = mn_r.min(r[i]);
                mx_r = mx_r.max(r[i]);
            }
            metrics
                .levels
                .push(mn_l as f32, mx_l as f32, mn_r as f32, mx_r as f32);
        }

        push_f64(&mut prod_l, &l, metrics);
        push_f64(&mut prod_r, &r, metrics);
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
