//! Unix-socket control server: newline-delimited JSON.
//!
//! Commands:
//!   {"cmd":"status"}                        -> full status object
//!   {"cmd":"list"}                          -> available options
//!   {"cmd":"set","key":"...","value":...}   -> change a setting
//!   {"cmd":"subscribe"}                     -> status pushed every 2 s

use crate::config;
use crate::engine::{Shared, SHUTDOWN};
use dsp_core::filter_design::FilterStyle;
use dsp_core::pipeline::OutputMode;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

pub fn spawn(shared: Arc<Shared>) -> anyhow::Result<()> {
    let path = shared.cfg.control.socket.clone();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).ok();
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    listener.set_nonblocking(true)?;
    // Group-writable so the Roon extension (same user/group) can connect.
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o660)).ok();
    tracing::info!("control socket at {}", path.display());

    std::thread::Builder::new()
        .name("control".into())
        .spawn(move || loop {
            if SHUTDOWN.load(Ordering::Relaxed) {
                break;
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    let shared = shared.clone();
                    std::thread::Builder::new()
                        .name("control-client".into())
                        .spawn(move || client(stream, shared))
                        .ok();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => {
                    tracing::warn!("control accept: {e}");
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        })?;
    Ok(())
}

fn client(stream: UnixStream, shared: Arc<Shared>) {
    stream.set_read_timeout(Some(Duration::from_secs(600))).ok();
    let mut writer = match stream.try_clone() {
        Ok(w) => w,
        Err(_) => return,
    };
    let reader = BufReader::new(stream);
    for line in reader.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(req) => handle(&req, &shared, &mut writer),
            Err(e) => Some(json!({"ok": false, "error": format!("bad json: {e}")})),
        };
        if let Some(r) = reply {
            if writeln!(writer, "{r}").is_err() {
                break;
            }
        }
    }
}

fn handle(req: &Value, shared: &Arc<Shared>, writer: &mut UnixStream) -> Option<Value> {
    match req.get("cmd").and_then(|c| c.as_str()) {
        Some("status") | Some("metrics") => Some(json!({"ok": true, "status": status(shared)})),
        Some("list") => Some(json!({"ok": true, "options": list(shared)})),
        Some("set") => {
            let key = req.get("key").and_then(|k| k.as_str()).unwrap_or("");
            let value = req.get("value").cloned().unwrap_or(Value::Null);
            Some(match apply_set(shared, key, &value) {
                Ok(()) => json!({"ok": true}),
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            })
        }
        Some("subscribe") => {
            loop {
                if SHUTDOWN.load(Ordering::Relaxed) {
                    break;
                }
                let msg = json!({"ok": true, "status": status(shared)});
                if writeln!(writer, "{msg}").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_secs(2));
            }
            None
        }
        Some("levels") => {
            // Low-latency envelope stream for the dashboard waveform:
            // batches every 25 ms, heartbeat every 500 ms when quiet.
            let mut last_seq = shared.metrics.levels.seq();
            let mut points: Vec<[f32; 4]> = Vec::with_capacity(64);
            let mut last_send = std::time::Instant::now();
            loop {
                if SHUTDOWN.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
                points.clear();
                last_seq = shared.metrics.levels.read_since(last_seq, &mut points);
                let heartbeat_due = last_send.elapsed().as_millis() >= 500;
                if points.is_empty() && !heartbeat_due {
                    continue;
                }
                let p: Vec<Vec<f64>> = points
                    .iter()
                    .map(|q| {
                        q.iter()
                            .map(|v| (f64::from(*v) * 10_000.0).round() / 10_000.0)
                            .collect()
                    })
                    .collect();
                let msg = json!({
                    "s": last_seq,
                    "state": shared.metrics.state().name(),
                    "r": shared.metrics.fs_in.load(Ordering::Relaxed),
                    "p": p,
                });
                if writeln!(writer, "{msg}").is_err() {
                    break;
                }
                last_send = std::time::Instant::now();
            }
            None
        }
        _ => Some(json!({"ok": false, "error": "unknown cmd"})),
    }
}

fn status(shared: &Arc<Shared>) -> Value {
    let m = &shared.metrics;
    let st = shared.settings.lock().unwrap().clone();
    let state = m.state();
    let fs_in = m.fs_in.load(Ordering::Relaxed);
    let out_rate = m.out_rate.load(Ordering::Relaxed);
    let shift = m.rate_shift.load(Ordering::Relaxed);
    let busy_ppm: Vec<u32> = m
        .busy_ppm
        .iter()
        .map(|b| b.load(Ordering::Relaxed))
        .collect();
    // Busy percentages with 0.1 % resolution.
    let busy: Vec<f64> = busy_ppm
        .iter()
        .map(|&b| (b as f64 / 1000.0).round() / 10.0)
        .collect();
    // Processing speed: how many times faster than realtime each pipelined
    // stage runs (1e6 / busy ppm), bounded by the slowest stage. Equivalent
    // of Roon's own "Processing speed: Nx". Capped at 999.9.
    let speed_of = |ppm: u32| -> f64 {
        let s = if ppm == 0 {
            999.9
        } else {
            (1e6 / ppm as f64).min(999.9)
        };
        (s * 10.0).round() / 10.0
    };
    let running = state == crate::metrics::EngineState::Running;
    let stage_speed = json!({
        "front_l": speed_of(busy_ppm[0]),
        "front_r": speed_of(busy_ppm[1]),
        "back_l": speed_of(busy_ppm[2]),
        "back_r": speed_of(busy_ppm[3]),
    });
    let processing_speed = if running {
        let max_ppm = busy_ppm[..4].iter().copied().max().unwrap_or(0);
        Value::from(speed_of(max_ppm))
    } else {
        Value::Null
    };
    let dac_rate = match st.mode {
        OutputMode::Dsd64 => 176_400u32,
        OutputMode::Dsd128 => 352_800,
        _ => out_rate.max(1),
    };
    let queued_ms =
        m.queued_frames.load(Ordering::Relaxed) as f64 * 1000.0 / dac_rate.max(1) as f64;
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "state": state.name(),
        "fs_in": fs_in,
        "out_rate": out_rate,
        "mode": st.mode.id(),
        "filter": st.filter.id(),
        "modulator": st.modulator,
        "rc_profile": st.rc_profile,
        "level_db": st.level_db,
        "pcm_headroom_db": st.pcm_headroom_db,
        "keep_dac_open": st.keep_dac_open,
        "headroom_db": m.headroom_cdb.load(Ordering::Relaxed) as f64 / 100.0,
        "processing_speed": processing_speed,
        "stage_speed": stage_speed,
        "rate_shift": shift,
        "rate_shift_ppm": (shift - 100_000) * 10,
        "queued_ms": queued_ms,
        "out_xruns": m.out_xruns.load(Ordering::Relaxed),
        "cap_overruns": m.cap_overruns.load(Ordering::Relaxed),
        "ring_underruns": m.ring_underruns.load(Ordering::Relaxed),
        "drops": m.drops.load(Ordering::Relaxed),
        "sdm_overloads": m.sdm_overloads.load(Ordering::Relaxed),
        "sdm_resets": m.sdm_resets.load(Ordering::Relaxed),
        "limited": m.limited.load(Ordering::Relaxed),
        "busy_pct": {"worker_l": busy[0], "worker_r": busy[1], "sdm_l": busy[2], "sdm_r": busy[3], "output": busy[4]},
        "sessions": m.sessions.load(Ordering::Relaxed),
        "notes": m.notes.lock().unwrap().clone(),
    })
}

fn list(shared: &Arc<Shared>) -> Value {
    let filters: Vec<&str> = FilterStyle::ALL.iter().map(|f| f.id()).collect();
    let modulators: Vec<Value> = dsp_core::sdm::ModulatorDef::load_dir(&shared.cfg.modulator.dir)
        .map(|defs| {
            defs.iter()
                .map(|d| {
                    json!({
                        "name": d.name,
                        "order": d.order,
                        "hinf": d.hinf,
                        "max_input": d.max_input,
                        "offline_only": d.offline_only,
                        "snr_dsd64": d.dsd64.as_ref().and_then(|c| c.snr_db),
                        "snr_dsd128": d.dsd128.as_ref().and_then(|c| c.snr_db),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let mut profiles = vec!["off".to_string(), "bypass".to_string()];
    if let Ok(rd) = std::fs::read_dir(&shared.cfg.room_correction.dir) {
        for e in rd.flatten() {
            if e.path().is_dir() {
                if let Some(n) = e.file_name().to_str() {
                    profiles.push(n.to_string());
                }
            }
        }
    }
    json!({
        "modes": ["dsd64", "dsd128", "pcm", "passthrough"],
        "filters": filters,
        "modulators": modulators,
        "profiles": profiles,
    })
}

fn apply_set(shared: &Arc<Shared>, key: &str, value: &Value) -> anyhow::Result<()> {
    let mut st = shared.settings.lock().unwrap();
    match key {
        "output.mode" | "mode" => {
            let v = value.as_str().ok_or_else(|| anyhow::anyhow!("string expected"))?;
            st.mode = OutputMode::from_id(v).ok_or_else(|| anyhow::anyhow!("unknown mode {v}"))?;
        }
        "upsampling.filter" | "filter" => {
            let v = value.as_str().ok_or_else(|| anyhow::anyhow!("string expected"))?;
            st.filter =
                FilterStyle::from_id(v).ok_or_else(|| anyhow::anyhow!("unknown filter {v}"))?;
        }
        "modulator.name" | "modulator" => {
            let v = value.as_str().ok_or_else(|| anyhow::anyhow!("string expected"))?;
            let defs = dsp_core::sdm::ModulatorDef::load_dir(&shared.cfg.modulator.dir)?;
            anyhow::ensure!(defs.iter().any(|d| d.name == v), "unknown modulator {v}");
            st.modulator = v.to_string();
        }
        "room_correction.profile" | "rc_profile" => {
            let v = value.as_str().ok_or_else(|| anyhow::anyhow!("string expected"))?;
            if v != "off" && v != "bypass" {
                let dir = shared.cfg.room_correction.dir.join(v);
                anyhow::ensure!(dir.is_dir(), "no profile directory {}", dir.display());
            }
            st.rc_profile = v.to_string();
        }
        "output.level_db" | "level_db" => {
            let v = value.as_f64().ok_or_else(|| anyhow::anyhow!("number expected"))?;
            anyhow::ensure!((-20.0..=0.0).contains(&v), "level_db out of range [-20, 0]");
            st.level_db = v;
        }
        "output.pcm_headroom_db" | "pcm_headroom_db" => {
            let v = value.as_f64().ok_or_else(|| anyhow::anyhow!("number expected"))?;
            anyhow::ensure!(
                (-12.0..=0.0).contains(&v),
                "pcm_headroom_db out of range [-12, 0]"
            );
            st.pcm_headroom_db = v;
        }
        "output.keep_dac_open" | "keep_dac_open" => {
            st.keep_dac_open = value
                .as_bool()
                .ok_or_else(|| anyhow::anyhow!("bool expected"))?;
        }
        other => anyhow::bail!("unknown key {other}"),
    }
    config::save_state(&st);
    drop(st);
    shared.gen.fetch_add(1, Ordering::Relaxed);
    tracing::info!("setting changed: {key} = {value}");
    Ok(())
}
