//! Supervisor: watches the loopback cable state and the runtime settings,
//! builds/tears down DSP sessions, owns the persistent output thread.

use crate::config::{self, Config, RuntimeSettings};
use crate::control;
use crate::loopback::{CaptureFormat, LoopbackCtl, SlaveState};
use crate::metrics::{EngineState, Metrics};
use crate::rt;
use crate::session::{OutputMsg, Session};
use dsp_core::pipeline::{ChainConfig, OutputMode};
use dsp_core::rew::RoomProfile;
use dsp_core::sdm::ModulatorDef;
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
}

fn dac_rate_for(settings: &RuntimeSettings, fs_in: u32) -> (u32, bool) {
    match settings.mode {
        OutputMode::Dsd64 => (176_400, true),
        OutputMode::Dsd128 => (352_800, true),
        OutputMode::Pcm => (
            dsp_core::rates::stage1_target(if fs_in == 0 { 44_100 } else { fs_in }, true),
            false,
        ),
        OutputMode::Passthrough => (if fs_in == 0 { 44_100 } else { fs_in }, false),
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
                println!("dsd-engine {}", env!("CARGO_PKG_VERSION"));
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
        env!("CARGO_PKG_VERSION"),
        settings.mode.id(),
        settings.filter.id(),
        settings.modulator,
        settings.rc_profile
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
    let shared = Arc::new(Shared {
        cfg: cfg.clone(),
        settings: Mutex::new(settings.clone()),
        gen: AtomicU64::new(0),
        metrics: metrics.clone(),
    });

    control::spawn(shared.clone())?;

    let (out_tx, out_rx) = mpsc::channel::<OutputMsg>();
    let (idle_rate, idle_dop) = dac_rate_for(&settings, 0);
    let out_handle = crate::session::spawn_output(cfg.clone(), metrics.clone(), out_rx, idle_rate, idle_dop);

    let ctl = LoopbackCtl::new(&cfg.devices.loopback_ctl, cfg.devices.loopback_cable)?;
    let mut session: Option<Session> = None;
    let mut session_gen = 0u64;
    let mut last_slave: Option<SlaveState> = None;
    let mut last_build_fail = Instant::now() - Duration::from_secs(60);

    tracing::info!("supervisor running");
    while !SHUTDOWN.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(50));

        let slave = match ctl.slave_state() {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("loopback ctl read: {e}");
                continue;
            }
        };
        let gen = shared.gen.load(Ordering::Relaxed);

        if let Some(s) = &session {
            let failed = s.failed.load(Ordering::Relaxed);
            let rate_changed = slave.active && slave.rate != s.fs_in;
            if !slave.active || failed || rate_changed || gen != session_gen {
                metrics.set_state(EngineState::Draining);
                tracing::info!(
                    "stopping session (active={}, failed={failed}, rate_changed={rate_changed}, settings_changed={})",
                    slave.active,
                    gen != session_gen
                );
                session.take().unwrap().stop();
                metrics.set_state(EngineState::Idle);
                // Keep the idle silence format in sync with current settings.
                let st = shared.settings.lock().unwrap().clone();
                let (r, dop) = dac_rate_for(&st, 0);
                let _ = out_tx.send(OutputMsg::Idle { dac_rate: r, dop });
            }
        } else if slave.active
            && Some(slave) == last_slave // stable across two polls
            && last_build_fail.elapsed() > Duration::from_secs(1)
        {
            let st = shared.settings.lock().unwrap().clone();
            match build_session(&cfg, &metrics, &st, &slave, &out_tx) {
                Ok(s) => {
                    metrics.set_state(EngineState::Running);
                    session = Some(s);
                    session_gen = gen;
                }
                Err(e) => {
                    tracing::error!("session build failed: {e}");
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

fn build_session(
    cfg: &Arc<Config>,
    metrics: &Arc<Metrics>,
    st: &RuntimeSettings,
    slave: &SlaveState,
    out_tx: &mpsc::Sender<OutputMsg>,
) -> anyhow::Result<Session> {
    metrics.set_state(EngineState::Starting);
    let format = CaptureFormat::from_raw(slave.format)
        .ok_or_else(|| anyhow::anyhow!("unsupported capture format {}", slave.format))?;
    anyhow::ensure!(slave.channels == 2, "need 2 channels, got {}", slave.channels);
    // The slave-rate ctl clamps at 192 kHz; probe the real negotiated rate.
    let mut slave = *slave;
    match crate::loopback::probe_capture_rate(&cfg.devices.capture, slave.rate) {
        Ok(real) if real != slave.rate => {
            tracing::info!("slave rate ctl said {}, capture negotiates {}", slave.rate, real);
            slave.rate = real;
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("capture rate probe failed ({e}); trusting ctl"),
    }
    anyhow::ensure!(
        dsp_core::rates::SUPPORTED_INPUT_RATES.contains(&slave.rate),
        "unsupported rate {}",
        slave.rate
    );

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

    let room = if st.rc_profile != "off" && st.rc_profile != "bypass" && st.mode != OutputMode::Passthrough {
        match RoomProfile::load(&cfg.room_correction.dir.join(&st.rc_profile), slave.rate) {
            Ok(p) => {
                tracing::info!(
                    "room profile {}: {} PEQ bands, FIR L {:?} R {:?}, headroom {:.1} dB",
                    p.name,
                    p.peq.len(),
                    p.fir_l.as_ref().map(|v| v.len()),
                    p.fir_r.as_ref().map(|v| v.len()),
                    p.headroom_db
                );
                *metrics.notes.lock().unwrap() = p.notes.clone();
                metrics
                    .headroom_cdb
                    .store((p.headroom_db * 100.0) as i64, Ordering::Relaxed);
                Some(p)
            }
            Err(e) => {
                anyhow::bail!("room profile {} failed to load: {e}", st.rc_profile);
            }
        }
    } else {
        metrics.headroom_cdb.store(0, Ordering::Relaxed);
        metrics.notes.lock().unwrap().clear();
        None
    };

    let chain_cfg = ChainConfig {
        fs_in: slave.rate,
        mode: st.mode,
        filter: st.filter,
        level_db: st.level_db,
        pcm_headroom_db: st.pcm_headroom_db,
        modulator,
        room,
        dither_bits: cfg.pcm.dither_bits,
        conv_block: 1024,
    };
    tracing::info!(
        "starting session: {} Hz {} -> {} ({}, {}, rc {})",
        slave.rate,
        format.name(),
        st.mode.id(),
        st.filter.id(),
        st.modulator,
        st.rc_profile
    );
    Session::start(cfg, metrics, chain_cfg, format, out_tx)
}
