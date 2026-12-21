//! Unix-socket control server: newline-delimited JSON.
//!
//! Commands:
//!   {"cmd":"status"}                        -> full status object
//!   {"cmd":"list"}                          -> available options
//!   {"cmd":"set","key":"...","value":...}   -> change one setting
//!   {"cmd":"set","values":{...}}            -> change several settings with
//!                                              a single pipeline rebuild
//!   {"cmd":"events","since":N}              -> event log entries after seq N
//!   {"cmd":"reset_counters"}                -> zero the health counters
//!   {"cmd":"reload"}                        -> rebuild the session (profile
//!                                              files changed on disk)
//!   {"cmd":"subscribe"}                     -> status pushed every 2 s
//!   {"cmd":"levels"}                        -> live waveform envelope stream

use crate::config::{self, HeadroomMode, PcmRate, RuntimeSettings};
use crate::engine::{Shared, SHUTDOWN};
use crate::metrics::now_epoch;
use dsp_core::filter_design::FilterStyle;
use dsp_core::pipeline::OutputMode;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// A request is one JSON line; anything longer is not a legitimate client.
const MAX_LINE_BYTES: u64 = 64 * 1024;
/// The extension plus a handful of socat sessions; beyond that, refuse
/// (each client is a thread with a locked stack).
const MAX_CLIENTS: usize = 16;

static CLIENTS: AtomicUsize = AtomicUsize::new(0);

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
                Ok((mut stream, _)) => {
                    if CLIENTS.fetch_add(1, Ordering::AcqRel) >= MAX_CLIENTS {
                        CLIENTS.fetch_sub(1, Ordering::AcqRel);
                        stream.set_write_timeout(Some(Duration::from_secs(2))).ok();
                        let _ = writeln!(stream, "{}", json!({"ok": false, "error": "too many control clients"}));
                        continue;
                    }
                    let shared = shared.clone();
                    let spawned = std::thread::Builder::new()
                        .name("control-client".into())
                        .stack_size(256 * 1024)
                        .spawn(move || {
                            client(stream, shared);
                            CLIENTS.fetch_sub(1, Ordering::AcqRel);
                        });
                    if spawned.is_err() {
                        CLIENTS.fetch_sub(1, Ordering::AcqRel);
                    }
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
    // Replies and the subscribe/levels streams must not block forever on a
    // peer that stops reading (the timeout is on the socket, so the cloned
    // writer inherits it).
    stream.set_write_timeout(Some(Duration::from_secs(10))).ok();
    let mut writer = match stream.try_clone() {
        Ok(w) => w,
        Err(_) => return,
    };
    // Each line is read through a `take` limit, so a client cannot grow the
    // buffer beyond MAX_LINE_BYTES however much it sends.
    let mut reader = BufReader::new(stream).take(MAX_LINE_BYTES);
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    loop {
        buf.clear();
        reader.set_limit(MAX_LINE_BYTES);
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break, // EOF
            Ok(_) => {
                if buf.last() != Some(&b'\n') && buf.len() as u64 >= MAX_LINE_BYTES {
                    let _ = writeln!(writer, "{}", json!({"ok": false, "error": "request line too long"}));
                    break;
                }
            }
            Err(_) => break,
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(line) {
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
            // Either {"key","value"} or {"values":{k:v,...}}; several keys
            // are validated together and applied with one rebuild.
            let mut changes: Vec<(String, Value)> = Vec::new();
            if let Some(vals) = req.get("values").and_then(|v| v.as_object()) {
                for (k, v) in vals {
                    changes.push((k.clone(), v.clone()));
                }
            } else {
                let key = req.get("key").and_then(|k| k.as_str()).unwrap_or("");
                changes.push((key.to_string(), req.get("value").cloned().unwrap_or(Value::Null)));
            }
            Some(match apply_changes(shared, &changes) {
                Ok(changed) => json!({"ok": true, "changed": changed}),
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            })
        }
        Some("events") => {
            let since = req.get("since").and_then(|v| v.as_u64()).unwrap_or(0);
            let events = shared.metrics.events.since(since, 64);
            Some(json!({
                "ok": true,
                "seq": shared.metrics.events.latest_seq(),
                "events": events,
            }))
        }
        Some("reset_counters") => {
            shared.metrics.reset_counters();
            shared
                .metrics
                .events
                .push("maintenance", "health counters reset");
            tracing::info!("health counters reset");
            Some(json!({"ok": true}))
        }
        Some("reload") => {
            // Rebuild the session with unchanged settings (e.g. after a room
            // profile's files were replaced on disk).
            shared.gen.fetch_add(1, Ordering::Relaxed);
            shared
                .metrics
                .events
                .push("maintenance", "session reload requested");
            Some(json!({"ok": true}))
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

/// The kernel mode that will actually be used, and where it comes from.
/// A valid DSD_KERNELS environment variable (systemd unit) wins; otherwise
/// the runtime setting applies.
pub fn effective_kernels(st: &RuntimeSettings) -> (&'static str, &'static str) {
    if let Ok(v) = std::env::var("DSD_KERNELS") {
        if let Some(m) = dsp_core::simd::KernelMode::from_id(v.trim()) {
            return (m.id(), "env");
        }
    }
    let m = dsp_core::simd::KernelMode::from_id(&st.kernels).unwrap_or(dsp_core::simd::KernelMode::Auto);
    (m.id(), "settings")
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
    let peak_ppm: Vec<u32> = m
        .busy_peak_ppm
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
    let speed_val = |ppm: u32| -> Value {
        if running {
            Value::from(speed_of(ppm))
        } else {
            Value::Null
        }
    };
    let stage_speed = json!({
        "front_l": speed_val(busy_ppm[0]),
        "front_r": speed_val(busy_ppm[1]),
        "back_l": speed_val(busy_ppm[2]),
        "back_r": speed_val(busy_ppm[3]),
        "capture": speed_val(busy_ppm[5]),
    });
    // Worst 0.5 s window since session start: the lowest momentary speed.
    let stage_peak = json!({
        "front_l": speed_val(peak_ppm[0]),
        "front_r": speed_val(peak_ppm[1]),
        "back_l": speed_val(peak_ppm[2]),
        "back_r": speed_val(peak_ppm[3]),
        "capture": speed_val(peak_ppm[5]),
    });
    // Pipelined stages: front L/R, back L/R and the capture thread (which
    // decodes DSD sources).
    let slowest = |ppm: &[u32]| [ppm[0], ppm[1], ppm[2], ppm[3], ppm[5]].into_iter().max().unwrap_or(0);
    let processing_speed = if running {
        Value::from(speed_of(slowest(&busy_ppm)))
    } else {
        Value::Null
    };
    let processing_speed_min = if running {
        Value::from(speed_of(slowest(&peak_ppm)))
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
    let (kern_mode, kern_source) = effective_kernels(&st);
    let started_at = m.started_at.load(Ordering::Relaxed);
    json!({
        "version": crate::engine::version(),
        "state": state.name(),
        "fs_in": fs_in,
        "out_rate": out_rate,
        "mode": st.mode.id(),
        "filter": st.filter.id(),
        "modulator": st.modulator,
        "rc_profile": st.rc_profile,
        "rc_bypass": st.rc_bypass,
        "rc_headroom_mode": st.rc_headroom_mode.id(),
        "rc_headroom_db": st.rc_headroom_db,
        "level_db": st.level_db,
        "pcm_headroom_db": st.pcm_headroom_db,
        "pcm_dither_bits": st.pcm_dither_bits,
        "pcm_noise_shaping": st.pcm_noise_shaping,
        "pcm_rate": st.pcm_rate.id(),
        "kernels_setting": st.kernels,
        "kernels": {
            "mode": kern_mode,
            "source": kern_source,
            "avx512": dsp_core::simd::have_avx512(),
        },
        "cpu": {
            "vendor": dsp_core::simd::cpu::profile().vendor.name(),
            "uarch": dsp_core::simd::cpu::profile().uarch,
            "model": dsp_core::simd::cpu::profile().brand,
            "tier": dsp_core::simd::cpu::tier().id(),
        },
        "dac": {
            "name": shared.dac_name,
            "device": shared.cfg.devices.playback,
        },
        "keep_dac_open": st.keep_dac_open,
        "headroom_db": m.headroom_cdb.load(Ordering::Relaxed) as f64 / 100.0,
        "rc": m.rc_info.lock().unwrap().clone(),
        "processing_speed": processing_speed,
        "processing_speed_min": processing_speed_min,
        "stage_speed": stage_speed,
        "stage_peak": stage_peak,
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
        "pcm_clips": m.pcm_clips.load(Ordering::Relaxed),
        "stream_gaps": m.stream_gaps.load(Ordering::Relaxed),
        "busy_pct": {"worker_l": busy[0], "worker_r": busy[1], "sdm_l": busy[2], "sdm_r": busy[3], "output": busy[4], "capture": busy[5]},
        "sessions": m.sessions.load(Ordering::Relaxed),
        // What the loopback carries now: PCM, native DSD or DoP.
        "source": m.session_info.lock().unwrap().as_ref().and_then(|s| s.get("source").cloned()),
        "session": m.session_info.lock().unwrap().clone(),
        "last_session": m.last_session.lock().unwrap().clone(),
        "started_at": started_at,
        "uptime_s": (now_epoch() - started_at).max(0),
        "counters_since": m.counters_since.load(Ordering::Relaxed),
        "last_error": m.last_error.lock().unwrap().clone(),
        "event_seq": m.events.latest_seq(),
        "cores": {
            "io": shared.cfg.threads.io_core,
            "workers": shared.cfg.threads.worker_cores,
            "sdm": shared.cfg.threads.sdm_cores,
        },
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
                        "description": d.description,
                        "offline_only": d.offline_only,
                        "snr_dsd64": d.dsd64.as_ref().and_then(|c| c.snr_db),
                        "snr_dsd128": d.dsd128.as_ref().and_then(|c| c.snr_db),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let mut profiles = vec!["off".to_string()];
    if let Ok(rd) = std::fs::read_dir(&shared.cfg.room_correction.dir) {
        let mut dirs: Vec<String> = rd
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| e.file_name().to_str().map(String::from))
            // Dot-directories are importer staging / trash areas.
            .filter(|n| !n.starts_with('.'))
            .collect();
        dirs.sort();
        profiles.extend(dirs);
    }
    json!({
        "modes": ["dsd64", "dsd128", "pcm", "passthrough"],
        "filters": filters,
        "modulators": modulators,
        "profiles": profiles,
        "pcm_rates": ["x8", "x4"],
        "pcm_dither_bits": [24, 20, 16],
        "kernel_modes": ["auto", "exact", "scalar"],
    })
}

/// Validate and apply one key on a settings copy. Returns true if the value
/// actually changed.
fn apply_one(st: &mut RuntimeSettings, shared: &Arc<Shared>, key: &str, value: &Value) -> anyhow::Result<bool> {
    let str_val = || {
        value
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("{key}: string expected"))
    };
    let num_val = || {
        value
            .as_f64()
            .ok_or_else(|| anyhow::anyhow!("{key}: number expected"))
    };
    let bool_val = || -> anyhow::Result<bool> {
        if let Some(b) = value.as_bool() {
            Ok(b)
        } else if let Some(s) = value.as_str() {
            match s {
                "true" => Ok(true),
                "false" => Ok(false),
                _ => anyhow::bail!("{key}: bool expected"),
            }
        } else {
            anyhow::bail!("{key}: bool expected")
        }
    };
    match key {
        "output.mode" | "mode" => {
            let v = str_val()?;
            let new = OutputMode::from_id(v).ok_or_else(|| anyhow::anyhow!("unknown mode {v}"))?;
            Ok(std::mem::replace(&mut st.mode, new) != new)
        }
        "upsampling.filter" | "filter" => {
            let v = str_val()?;
            let new =
                FilterStyle::from_id(v).ok_or_else(|| anyhow::anyhow!("unknown filter {v}"))?;
            Ok(std::mem::replace(&mut st.filter, new) != new)
        }
        "modulator.name" | "modulator" => {
            let v = str_val()?;
            let defs = dsp_core::sdm::ModulatorDef::load_dir(&shared.cfg.modulator.dir)?;
            anyhow::ensure!(defs.iter().any(|d| d.name == v), "unknown modulator {v}");
            Ok(std::mem::replace(&mut st.modulator, v.to_string()) != v)
        }
        "room_correction.profile" | "rc_profile" => {
            let mut v = str_val()?;
            // Back-compat: the old pseudo-profile maps to the bypass toggle.
            if v == "bypass" {
                v = "off";
            }
            if v != "off" {
                // A single plain directory name only: "../..", absolute
                // paths or dotfiles would make the engine load correction
                // filters from an arbitrary (e.g. guest-writable) directory.
                anyhow::ensure!(config::is_plain_profile_name(v), "invalid profile name {v}");
                let dir = shared.cfg.room_correction.dir.join(v);
                anyhow::ensure!(dir.is_dir(), "no profile directory {}", dir.display());
            }
            Ok(std::mem::replace(&mut st.rc_profile, v.to_string()) != v)
        }
        "rc_bypass" => {
            let v = bool_val()?;
            Ok(std::mem::replace(&mut st.rc_bypass, v) != v)
        }
        "rc_headroom_mode" => {
            let v = str_val()?;
            let new = HeadroomMode::from_id(v)
                .ok_or_else(|| anyhow::anyhow!("rc_headroom_mode must be auto or manual"))?;
            Ok(std::mem::replace(&mut st.rc_headroom_mode, new) != new)
        }
        "rc_headroom_db" => {
            let v = num_val()?;
            anyhow::ensure!(
                (-24.0..=0.0).contains(&v),
                "rc_headroom_db out of range [-24, 0]"
            );
            let changed = (st.rc_headroom_db - v).abs() > 1e-9;
            st.rc_headroom_db = v;
            Ok(changed)
        }
        "output.level_db" | "level_db" => {
            let v = num_val()?;
            anyhow::ensure!((-20.0..=0.0).contains(&v), "level_db out of range [-20, 0]");
            let changed = (st.level_db - v).abs() > 1e-9;
            st.level_db = v;
            Ok(changed)
        }
        "output.pcm_headroom_db" | "pcm_headroom_db" => {
            let v = num_val()?;
            anyhow::ensure!(
                (-12.0..=0.0).contains(&v),
                "pcm_headroom_db out of range [-12, 0]"
            );
            let changed = (st.pcm_headroom_db - v).abs() > 1e-9;
            st.pcm_headroom_db = v;
            Ok(changed)
        }
        "pcm_dither_bits" => {
            let v = num_val()? as u32;
            anyhow::ensure!(
                matches!(v, 16 | 20 | 24),
                "pcm_dither_bits must be 16, 20 or 24"
            );
            Ok(std::mem::replace(&mut st.pcm_dither_bits, v) != v)
        }
        "pcm_noise_shaping" => {
            let v = bool_val()?;
            Ok(std::mem::replace(&mut st.pcm_noise_shaping, v) != v)
        }
        "pcm_rate" => {
            let v = str_val()?;
            let new =
                PcmRate::from_id(v).ok_or_else(|| anyhow::anyhow!("pcm_rate must be x8 or x4"))?;
            Ok(std::mem::replace(&mut st.pcm_rate, new) != new)
        }
        "kernels" => {
            let v = str_val()?;
            anyhow::ensure!(
                dsp_core::simd::KernelMode::from_id(v).is_some(),
                "kernels must be auto, exact or scalar"
            );
            Ok(std::mem::replace(&mut st.kernels, v.to_string()) != v)
        }
        "output.keep_dac_open" | "keep_dac_open" => {
            let v = bool_val()?;
            Ok(std::mem::replace(&mut st.keep_dac_open, v) != v)
        }
        other => anyhow::bail!("unknown key {other}"),
    }
}

/// Validate every change on a copy, then swap, persist and rebuild once.
fn apply_changes(shared: &Arc<Shared>, changes: &[(String, Value)]) -> anyhow::Result<Vec<String>> {
    let mut st = shared.settings.lock().unwrap();
    let mut next = st.clone();
    let mut changed = Vec::new();
    for (key, value) in changes {
        if apply_one(&mut next, shared, key, value)? {
            changed.push(key.clone());
        }
    }
    if changed.is_empty() {
        return Ok(changed);
    }
    let summary: Vec<String> = changed
        .iter()
        .map(|k| {
            let v = match k.as_str() {
                "mode" => next.mode.id().to_string(),
                "filter" => next.filter.id().to_string(),
                "modulator" => next.modulator.clone(),
                "rc_profile" => next.rc_profile.clone(),
                "rc_bypass" => next.rc_bypass.to_string(),
                "rc_headroom_mode" => next.rc_headroom_mode.id().to_string(),
                "rc_headroom_db" => format!("{}", next.rc_headroom_db),
                "level_db" => format!("{}", next.level_db),
                "pcm_headroom_db" => format!("{}", next.pcm_headroom_db),
                "pcm_dither_bits" => next.pcm_dither_bits.to_string(),
                "pcm_noise_shaping" => next.pcm_noise_shaping.to_string(),
                "pcm_rate" => next.pcm_rate.id().to_string(),
                "kernels" => next.kernels.clone(),
                "keep_dac_open" => next.keep_dac_open.to_string(),
                _ => "?".into(),
            };
            format!("{k}={v}")
        })
        .collect();
    config::save_state(&next);
    *st = next.clone();
    drop(st);
    shared
        .keep_open
        .store(next.keep_dac_open, Ordering::Relaxed);
    shared.gen.fetch_add(1, Ordering::Relaxed);
    let msg = format!("settings: {}", summary.join(", "));
    shared.metrics.events.push("settings", msg.clone());
    tracing::info!("{msg}");
    Ok(changed)
}
