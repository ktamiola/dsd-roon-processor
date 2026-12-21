//! Supervisor: watches the loopback cable state and the runtime settings,
//! builds/tears down DSP sessions, owns the persistent output thread and
//! writes the engine event log (from this non-realtime thread only).

use crate::config::{self, Config, HeadroomMode, RuntimeSettings};
use crate::control;
use crate::input::InputSpec;
use crate::loopback::{LoopbackCtl, SlaveState};
use crate::metrics::{now_epoch, EngineState, Metrics};
use crate::rt;
use crate::session::{check, OutputMsg, Session};
use dsp_core::dsd2pcm::DecimPhase;
use dsp_core::pipeline::{ChainConfig, OutputMode};
use dsp_core::rew::RoomProfile;
use dsp_core::sdm::ModulatorDef;
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

pub static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    SHUTDOWN.store(true, Ordering::Relaxed);
}

pub struct Shared {
    pub cfg: Arc<Config>,
    pub settings: Mutex<RuntimeSettings>,
    pub gen: AtomicU64,
    pub metrics: Arc<Metrics>,
    /// Mirror of settings.keep_dac_open for the output thread.
    pub keep_open: Arc<AtomicBool>,
    /// Display name of the playback DAC: `devices.dac_name`, else the ALSA
    /// card name, else the device string (resolved once at startup).
    pub dac_name: String,
}

fn dac_rate_for(settings: &RuntimeSettings, fs_in: u32) -> (u32, bool) {
    let fs = if fs_in == 0 { 44_100 } else { fs_in };
    match settings.mode {
        OutputMode::Dsd64 => (176_400, true),
        OutputMode::Dsd128 => (352_800, true),
        OutputMode::Pcm => (
            dsp_core::rates::stage1_target(fs, true, settings.pcm_rate.mult()),
            false,
        ),
        OutputMode::Passthrough => (fs, false),
    }
}

/// Dropout and signal counters watched for event generation.
struct CounterWatch {
    last: [u64; 8],
    /// Open coalescing slots: (event seq, accumulated count, last bump).
    open: [Option<(u64, u64, Instant)>; 8],
}

const WATCHED: [(&str, &str); 8] = [
    // (counter name, event kind)
    ("DAC xruns", "dropout"),
    ("capture overruns", "dropout"),
    ("ring underruns", "dropout"),
    ("capture drops", "dropout"),
    ("modulator resets", "dropout"),
    ("modulator overloads", "signal"),
    ("limiter hits", "signal"),
    ("PCM clips", "signal"),
];

impl CounterWatch {
    fn snapshot(m: &Metrics) -> [u64; 8] {
        [
            m.out_xruns.load(Ordering::Relaxed),
            m.cap_overruns.load(Ordering::Relaxed),
            m.ring_underruns.load(Ordering::Relaxed),
            m.drops.load(Ordering::Relaxed),
            m.sdm_resets.load(Ordering::Relaxed),
            m.sdm_overloads.load(Ordering::Relaxed),
            m.limited.load(Ordering::Relaxed),
            m.pcm_clips.load(Ordering::Relaxed),
        ]
    }

    fn new(m: &Metrics) -> Self {
        Self {
            last: Self::snapshot(m),
            open: Default::default(),
        }
    }

    /// Diff the counters and emit/coalesce events. Context describes the
    /// running configuration so later analysis knows what was playing.
    fn poll(&mut self, m: &Metrics, context: &str) {
        let now = Self::snapshot(m);
        for i in 0..8 {
            let cur = now[i];
            let prev = self.last[i];
            // A reset (counter went backwards) just re-bases the watch.
            let delta = cur.saturating_sub(prev);
            if delta > 0 {
                let (name, kind) = WATCHED[i];
                // Coalesce into an open event bumped within the last minute.
                if let Some((seq, count, at)) = self.open[i] {
                    if at.elapsed() < Duration::from_secs(60) {
                        let total = count + delta;
                        let msg = format!("{total} {name}{context}");
                        if m.events.amend(seq, Some(msg), delta) {
                            self.open[i] = Some((seq, total, Instant::now()));
                            self.last[i] = cur;
                            continue;
                        }
                    }
                }
                let msg = format!("{delta} {name}{context}");
                let seq = m.events.push(kind, msg);
                self.open[i] = Some((seq, delta, Instant::now()));
            } else if let Some((_, _, at)) = self.open[i] {
                if at.elapsed() >= Duration::from_secs(60) {
                    self.open[i] = None;
                }
            }
            self.last[i] = cur;
        }
    }
}

/// The exact build: the package version plus the git commit deploy.sh built
/// from, "-dirty" when the tree had uncommitted changes ("0.3.3+2e8482d").
pub fn version() -> String {
    match option_env!("DSD_ENGINE_BUILD") {
        Some(build) if !build.is_empty() => format!("{}+{build}", env!("CARGO_PKG_VERSION")),
        _ => env!("CARGO_PKG_VERSION").to_string(),
    }
}

pub fn run() -> anyhow::Result<()> {
    // --config <path>
    let mut config_path = std::path::PathBuf::from("/etc/dsd-engine/engine.toml");
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--config" => {
                config_path = args.next().map(Into::into).unwrap_or(config_path);
            }
            "--version" => {
                println!("dsd-engine {}", version());
                return Ok(());
            }
            "--probe-dac" => {
                // What the DAC accepts (JSON): used by dsd-engine-setup.
                let dev = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--probe-dac needs an ALSA device, e.g. hw:CARD=Decoder,DEV=0"))?;
                println!("{}", serde_json::to_string_pretty(&crate::session::probe_dac_json(&dev))?);
                return Ok(());
            }
            other => anyhow::bail!("unknown argument {other}"),
        }
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cfg = Arc::new(config::load_config(&config_path)?);
    let settings = config::load_state(&cfg)?;
    tracing::info!(
        "dsd-engine {} starting: mode {}, filter {}, modulator {}, rc {}",
        version(),
        settings.mode.id(),
        settings.filter.id(),
        settings.modulator,
        settings.rc_profile
    );
    tracing::info!(
        "cpu: {} ({})",
        dsp_core::simd::cpu::profile().summary(),
        dsp_core::simd::description()
    );

    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }

    if cfg.threads.rt {
        rt::mlockall();
    }
    rt::pin_to_core(cfg.threads.io_core);

    let metrics = Arc::new(Metrics::default());
    metrics.started_at.store(now_epoch(), Ordering::Relaxed);
    metrics.counters_since.store(now_epoch(), Ordering::Relaxed);
    let keep_open = Arc::new(AtomicBool::new(settings.keep_dac_open));
    let dac_name = if !cfg.devices.dac_name.is_empty() {
        cfg.devices.dac_name.clone()
    } else {
        crate::session::card_display_name(&cfg.devices.playback)
            .unwrap_or_else(|| cfg.devices.playback.clone())
    };
    tracing::info!("DAC: {} ({})", dac_name, cfg.devices.playback);
    let shared = Arc::new(Shared {
        cfg: cfg.clone(),
        settings: Mutex::new(settings.clone()),
        gen: AtomicU64::new(0),
        metrics: metrics.clone(),
        keep_open: keep_open.clone(),
        dac_name,
    });

    control::spawn(shared.clone())?;

    let (out_tx, out_rx) = mpsc::channel::<OutputMsg>();
    let (idle_rate, idle_dop) = dac_rate_for(&settings, 0);
    let out_handle = crate::session::spawn_output(
        cfg.clone(),
        metrics.clone(),
        out_rx,
        idle_rate,
        idle_dop,
        keep_open.clone(),
    );

    let (kern, kern_src) = control::effective_kernels(&settings);
    metrics.events.push(
        "engine",
        format!(
            "dsd-engine {} started ({} mode, {} filter, kernels {} from {})",
            version(),
            settings.mode.id(),
            settings.filter.id(),
            kern,
            kern_src
        ),
    );

    let ctl = LoopbackCtl::new(&cfg.devices.loopback_ctl, cfg.devices.loopback_cable)?;
    let mut session: Option<Session> = None;
    let mut session_started: Option<Instant> = None;
    let mut session_gen = 0u64;
    let mut last_slave: Option<SlaveState> = None;
    let mut last_build_fail = Instant::now() - Duration::from_secs(60);
    // Coalescing slot for repeated build failures (retried every second
    // while the stream stays up): (event seq, message, last bump).
    let mut open_error: Option<(u64, String, Instant)> = None;
    let mut watch = CounterWatch::new(&metrics);
    let mut last_watch = Instant::now();
    // (format, rate) on which a PCM session saw DoP markers: the next session
    // on those controls decodes DoP.
    let mut dop_hint: Option<(i32, u32)> = None;
    // Packing-check result already logged for the current session.
    let mut check_logged = check::NONE;
    let mut session_label = String::new();

    tracing::info!("supervisor running");
    while !SHUTDOWN.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(50));

        // Counter diffing -> coalesced events, every ~250 ms.
        if last_watch.elapsed() >= Duration::from_millis(250) {
            last_watch = Instant::now();
            let context = {
                let st = shared.settings.lock().unwrap();
                if session.is_some() {
                    let rc = if st.rc_profile == "off" {
                        String::new()
                    } else {
                        format!(", rc {}", st.rc_profile)
                    };
                    format!(
                        " ({} -> {}, {}{}{})",
                        session_label,
                        st.mode.id(),
                        st.filter.id(),
                        if st.mode.is_dsd() {
                            format!(", {}", st.modulator)
                        } else {
                            String::new()
                        },
                        rc
                    )
                } else {
                    " (idle)".to_string()
                }
            };
            watch.poll(&metrics, &context);
        }

        let slave = match ctl.slave_state() {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("loopback ctl read: {e}");
                continue;
            }
        };
        let gen = shared.gen.load(Ordering::Relaxed);

        if let Some(s) = &session {
            // Native DSD: report the packing check once it concludes.
            let chk = s.flags.check.load(Ordering::Relaxed);
            if chk != check_logged && (chk & 0xFF) >= check::CONFIRMED {
                check_logged = chk;
                let (state, alsa, text) = check::describe(chk, s.input.format_name());
                let kind = if state == check::CONFIRMED && alsa { "session" } else { "signal" };
                tracing::info!("DSD stream check: {text}");
                metrics.events.push(kind, format!("DSD stream check: {text}"));
                if let Some(info) = metrics.session_info.lock().unwrap().as_mut() {
                    if let Some(src) = info.get_mut("source").and_then(|v| v.as_object_mut()) {
                        src.insert("check".into(), json!(text));
                        src.insert("check_ok".into(), json!(state == check::CONFIRMED));
                    }
                }
            }
            let failed = s.failed.load(Ordering::Relaxed);
            let dop_seen = s.flags.dop_seen.load(Ordering::Relaxed);
            let dop_lost = s.flags.dop_lost.load(Ordering::Relaxed);
            let format_changed = slave.active && slave.format != s.input.ctl_format;
            let rate_changed = slave.active && slave.rate != s.input.ctl_rate;
            if !slave.active || failed || format_changed || rate_changed || gen != session_gen {
                let reason = if dop_seen {
                    "DoP detected"
                } else if dop_lost {
                    "DoP ended"
                } else if failed {
                    "session failed"
                } else if format_changed {
                    "format change"
                } else if rate_changed {
                    "rate change"
                } else if gen != session_gen {
                    "settings change"
                } else {
                    "stream ended"
                };
                if dop_seen {
                    dop_hint = Some((s.input.ctl_format, s.input.ctl_rate));
                } else if dop_lost {
                    dop_hint = None;
                }
                metrics.set_state(EngineState::Draining);
                tracing::info!(
                    "stopping session (active={}, reason={reason}, settings_changed={})",
                    slave.active,
                    gen != session_gen
                );
                let stopped = session.take().unwrap();
                let fs_in = stopped.fs_in;
                let mode = stopped.mode;
                stopped.stop();
                metrics.set_state(EngineState::Idle);
                let duration_s = session_started
                    .take()
                    .map(|t| t.elapsed().as_secs())
                    .unwrap_or(0);
                let last = {
                    let mut info = metrics
                        .session_info
                        .lock()
                        .unwrap()
                        .take()
                        .unwrap_or_else(|| json!({}));
                    if let Some(o) = info.as_object_mut() {
                        o.insert("ended_at".into(), json!(now_epoch()));
                        o.insert("duration_s".into(), json!(duration_s));
                        o.insert("reason".into(), json!(reason));
                    }
                    info
                };
                *metrics.last_session.lock().unwrap() = Some(last);
                metrics.events.push(
                    "session",
                    format!(
                        "session ended after {} ({} -> {}, {})",
                        human_duration(duration_s),
                        session_label,
                        mode.id(),
                        reason
                    ),
                );
                // Keep the idle silence format in sync with current settings,
                // in the last stream's rate family: a pause or a skip must
                // not make the MA3 re-lock.
                let st = shared.settings.lock().unwrap().clone();
                let (r, dop) = dac_rate_for(&st, fs_in);
                let _ = out_tx.send(OutputMsg::Idle { dac_rate: r, dop });
            }
        } else if slave.active
            && Some(slave) == last_slave // stable across two polls
            && last_build_fail.elapsed() > Duration::from_secs(1)
        {
            let st = shared.settings.lock().unwrap().clone();
            let dop = dop_hint == Some((slave.format, slave.rate));
            match build_session(&cfg, &metrics, &st, &slave, dop, &out_tx) {
                Ok(s) => {
                    metrics.set_state(EngineState::Running);
                    *metrics.last_error.lock().unwrap() = None;
                    open_error = None;
                    session_started = Some(Instant::now());
                    check_logged = check::NONE;
                    session_label = s.input.label();
                    let rc_desc = if st.rc_profile == "off" {
                        "rc off".to_string()
                    } else if st.rc_bypass {
                        format!("rc {} (A/B bypass)", st.rc_profile)
                    } else {
                        format!("rc {}", st.rc_profile)
                    };
                    let (kern, _) = control::effective_kernels(&st);
                    *metrics.session_info.lock().unwrap() = Some(json!({
                        "started_at": now_epoch(),
                        "fs_in": s.fs_in,
                        "source": s.input.json(),
                        "mode": st.mode.id(),
                        "filter": st.filter.id(),
                        "modulator": if st.mode.is_dsd() { Some(st.modulator.clone()) } else { None },
                        "rc_profile": st.rc_profile,
                        "rc_bypass": st.rc_bypass,
                        "kernels": kern,
                    }));
                    metrics.events.push(
                        "session",
                        format!(
                            "session started: {} -> {} ({}, {}{})",
                            session_label,
                            st.mode.id(),
                            st.filter.id(),
                            if st.mode.is_dsd() {
                                format!("{}, ", st.modulator)
                            } else {
                                String::new()
                            },
                            rc_desc
                        ),
                    );
                    session = Some(s);
                    session_gen = gen;
                }
                Err(e) => {
                    tracing::error!("session build failed: {e}");
                    *metrics.last_error.lock().unwrap() = Some(e.to_string());
                    let msg = format!("session build failed: {e}");
                    // The build retries every second while the stream stays
                    // up: coalesce identical failures into one event.
                    let coalesced = match &open_error {
                        Some((seq, prev, at))
                            if *prev == msg && at.elapsed() < Duration::from_secs(60) =>
                        {
                            metrics.events.amend(*seq, None, 1)
                        }
                        _ => false,
                    };
                    if coalesced {
                        if let Some((_, _, at)) = open_error.as_mut() {
                            *at = Instant::now();
                        }
                    } else {
                        let seq = metrics.events.push("error", msg.clone());
                        open_error = Some((seq, msg, Instant::now()));
                    }
                    last_build_fail = Instant::now();
                }
            }
        }
        last_slave = Some(slave);
    }

    tracing::info!("shutting down");
    if let Some(s) = session.take() {
        s.stop();
    }
    let _ = out_tx.send(OutputMsg::Quit);
    let _ = out_handle.join();
    let _ = std::fs::remove_file(&cfg.control.socket);
    Ok(())
}

fn human_duration(s: u64) -> String {
    if s >= 3600 {
        format!("{}h {:02}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

fn build_session(
    cfg: &Arc<Config>,
    metrics: &Arc<Metrics>,
    st: &RuntimeSettings,
    slave: &SlaveState,
    dop: bool,
    out_tx: &mpsc::Sender<OutputMsg>,
) -> anyhow::Result<Session> {
    metrics.set_state(EngineState::Starting);
    anyhow::ensure!(slave.channels == 2, "need 2 channels, got {}", slave.channels);
    // Probe the negotiated rate; the controls are declared with max 192 kHz
    // (they read the real value on this kernel, but don't rely on it).
    let frame_rate = match crate::loopback::probe_capture_rate(&cfg.devices.capture, slave.rate) {
        Ok(real) => {
            if real != slave.rate {
                tracing::info!("slave rate ctl said {}, capture negotiates {}", slave.rate, real);
            }
            real
        }
        Err(e) => {
            tracing::warn!("capture rate probe failed ({e}); trusting ctl");
            slave.rate
        }
    };
    let input = InputSpec::new(slave.format, slave.rate, frame_rate, dop)?;
    let chain_rate = input.chain_rate();
    // DSD's final decimation filter follows the upsampler's phase choice.
    let phase = if st.filter.is_minimum_phase() {
        DecimPhase::Minimum
    } else {
        DecimPhase::Linear
    };

    // Kernel selection for this session (env DSD_KERNELS wins; set_mode is
    // honoured by every chain constructed after this call).
    let (kern, kern_src) = control::effective_kernels(st);
    if kern_src == "settings" {
        if let Some(m) = dsp_core::simd::KernelMode::from_id(kern) {
            dsp_core::simd::set_mode(m);
        }
    }

    let modulator = if st.mode.is_dsd() {
        let defs = ModulatorDef::load_dir(&cfg.modulator.dir)?;
        let def = defs
            .into_iter()
            .find(|d| d.name == st.modulator)
            .ok_or_else(|| anyhow::anyhow!("modulator {} not found", st.modulator))?;
        anyhow::ensure!(
            !def.offline_only,
            "modulator {} is offline-only (too slow for realtime); use dsd-tool render",
            def.name
        );
        Some(def)
    } else {
        None
    };

    let room = if st.rc_profile != "off" && st.mode != OutputMode::Passthrough {
        match RoomProfile::load(&cfg.room_correction.dir.join(&st.rc_profile), chain_rate) {
            Ok(mut p) => {
                let auto_headroom = p.headroom_db;
                let peak_gain = p.peak_gain_db(chain_rate as f64);
                let mut clip_risk = false;
                if st.rc_headroom_mode == HeadroomMode::Manual {
                    p.headroom_db = st.rc_headroom_db.clamp(-24.0, 0.0);
                    // Boosts above the manual headroom can clip/limit.
                    clip_risk = peak_gain + p.headroom_db > 0.05;
                    if clip_risk {
                        p.notes.push(format!(
                            "manual headroom {:.1} dB is less than the profile's peak boost {:.1} dB: peaks may clip or hit the limiter",
                            p.headroom_db, peak_gain
                        ));
                    }
                }
                if st.rc_bypass {
                    p.strip_correction();
                }
                tracing::info!(
                    "room profile {}: {}/{} PEQ bands, FIR L {:?} R {:?}, headroom {:.1} dB (auto {:.1}){}",
                    p.name,
                    p.peq_l.len(),
                    p.peq_r.len(),
                    p.fir_l.as_ref().map(|v| v.len()),
                    p.fir_r.as_ref().map(|v| v.len()),
                    p.headroom_db,
                    auto_headroom,
                    if st.rc_bypass { " [A/B bypass]" } else { "" }
                );
                *metrics.notes.lock().unwrap() = p.notes.clone();
                metrics
                    .headroom_cdb
                    .store((p.headroom_db * 100.0) as i64, Ordering::Relaxed);
                let fir = |i: &Option<dsp_core::rew::FirInfo>| match i {
                    Some(i) => json!({
                        "file": i.file,
                        "file_rate": i.file_rate,
                        "taps": i.taps,
                        "resampled": i.resampled,
                        "peak_ms": (i.peak_ms * 100.0).round() / 100.0,
                    }),
                    None => serde_json::Value::Null,
                };
                *metrics.rc_info.lock().unwrap() = json!({
                    "profile": p.name,
                    "bypass": st.rc_bypass,
                    "rate": chain_rate,
                    "applied_headroom_db": (p.headroom_db * 100.0).round() / 100.0,
                    "auto_headroom_db": (auto_headroom * 100.0).round() / 100.0,
                    "peak_gain_db": (peak_gain * 100.0).round() / 100.0,
                    "clip_risk": clip_risk,
                    "peq_l_bands": p.peq_l.len(),
                    "peq_r_bands": p.peq_r.len(),
                    "peq_l_src": p.peq_src_l,
                    "peq_r_src": p.peq_src_r,
                    "fir_l": fir(&p.fir_info_l),
                    "fir_r": fir(&p.fir_info_r),
                });
                Some(p)
            }
            Err(e) => {
                anyhow::bail!("room profile {} failed to load: {e}", st.rc_profile);
            }
        }
    } else {
        metrics.headroom_cdb.store(0, Ordering::Relaxed);
        metrics.notes.lock().unwrap().clear();
        *metrics.rc_info.lock().unwrap() = serde_json::Value::Null;
        None
    };

    let chain_cfg = ChainConfig {
        fs_in: chain_rate,
        mode: st.mode,
        filter: st.filter,
        level_db: st.level_db,
        pcm_headroom_db: st.pcm_headroom_db,
        modulator,
        room,
        dither_bits: st.pcm_dither_bits,
        pcm_noise_shaping: st.pcm_noise_shaping,
        pcm_mult: st.pcm_rate.mult(),
        conv_block: 1024,
    };
    tracing::info!(
        "starting session: {} ({} at {} Hz{}) -> {} ({}, {}, rc {}{}, kernels {})",
        input.label(),
        input.format_name(),
        frame_rate,
        if input.is_dsd() {
            format!(", decoded to {chain_rate} Hz, {phase:?} phase")
        } else {
            String::new()
        },
        st.mode.id(),
        st.filter.id(),
        st.modulator,
        st.rc_profile,
        if st.rc_bypass { " bypass" } else { "" },
        kern,
    );
    Session::start(cfg, metrics, chain_cfg, input, phase, out_tx)
}
