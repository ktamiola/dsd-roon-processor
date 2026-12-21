//! Shared engine metrics (lock-free, read by the control socket) and the
//! engine event log (written only by non-realtime threads).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

pub fn now_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum EngineState {
    Idle = 0,
    Starting = 1,
    Running = 2,
    Draining = 3,
}

impl EngineState {
    pub fn name(self) -> &'static str {
        match self {
            EngineState::Idle => "idle",
            EngineState::Starting => "starting",
            EngineState::Running => "running",
            EngineState::Draining => "draining",
        }
    }
}

/// One entry in the engine event log. Coalesced repeats bump `count` and
/// `last_t` instead of flooding the ring.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Event {
    pub seq: u64,
    /// First occurrence, epoch seconds.
    pub t: i64,
    /// Last occurrence (same as `t` unless coalesced).
    pub last_t: i64,
    /// One of: engine | session | error | dropout | signal | settings | maintenance.
    pub kind: String,
    pub msg: String,
    pub count: u64,
}

/// Fixed-size event ring. Writers are the supervisor and control threads
/// only (never the realtime audio threads), so a Mutex is fine.
#[derive(Default)]
pub struct Events {
    next_seq: AtomicU64,
    ring: Mutex<VecDeque<Event>>,
}

pub const EVENTS_CAP: usize = 256;

impl Events {
    pub fn push(&self, kind: &str, msg: impl Into<String>) -> u64 {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let now = now_epoch();
        let ev = Event {
            seq,
            t: now,
            last_t: now,
            kind: kind.into(),
            msg: msg.into(),
            count: 1,
        };
        let mut ring = self.ring.lock().unwrap();
        ring.push_back(ev);
        while ring.len() > EVENTS_CAP {
            ring.pop_front();
        }
        seq
    }

    /// Update a previously pushed event (coalescing); returns false if it
    /// already fell out of the ring.
    pub fn amend(&self, seq: u64, msg: Option<String>, add_count: u64) -> bool {
        let mut ring = self.ring.lock().unwrap();
        if let Some(ev) = ring.iter_mut().find(|e| e.seq == seq) {
            if let Some(m) = msg {
                ev.msg = m;
            }
            ev.count += add_count;
            ev.last_t = now_epoch();
            true
        } else {
            false
        }
    }

    pub fn latest_seq(&self) -> u64 {
        self.next_seq.load(Ordering::Relaxed)
    }

    /// Events with seq > `after`, oldest first, capped at `max`.
    pub fn since(&self, after: u64, max: usize) -> Vec<Event> {
        let ring = self.ring.lock().unwrap();
        ring.iter()
            .filter(|e| e.seq > after)
            .take(max)
            .cloned()
            .collect()
    }
}

#[derive(Default)]
pub struct Metrics {
    pub state: AtomicU32,
    pub fs_in: AtomicU32,
    pub out_rate: AtomicU32,
    /// DAC writei xruns.
    pub out_xruns: AtomicU64,
    /// Loopback capture overruns.
    pub cap_overruns: AtomicU64,
    /// Output ring underruns while a session is live (silence inserted).
    pub ring_underruns: AtomicU64,
    /// Capture-side ring drops (should stay 0 once the clock locks).
    pub drops: AtomicU64,
    pub sdm_overloads: AtomicU64,
    pub sdm_resets: AtomicU64,
    pub limited: AtomicU64,
    /// PCM-mode samples clamped at digital full scale.
    pub pcm_clips: AtomicU64,
    /// Digital-silence gaps in Roon's stream (seeks, skips, pauses) whose
    /// edges the capture thread faded. Not a health counter.
    pub stream_gaps: AtomicU64,
    /// Current rate-shift control value (100000 = nominal).
    pub rate_shift: AtomicI64,
    /// Queued audio (DAC buffer + output rings) in DAC frames.
    pub queued_frames: AtomicI64,
    /// Busy parts-per-million per pinned thread (EMA), indexed
    /// [workerL, workerR, sdmL, sdmR, output, capture]. PPM so that
    /// processing-speed factors stay meaningful up to ~1000x realtime.
    /// The capture slot counts format conversion and DSD decoding, not the
    /// blocking read.
    pub busy_ppm: [AtomicU32; 6],
    /// Worst raw 0.5 s busy window since the session started (not EMA).
    pub busy_peak_ppm: [AtomicU32; 6],
    pub sessions: AtomicU64,
    /// Headroom applied for the active room profile, dB*100.
    pub headroom_cdb: AtomicI64,
    /// Engine start, epoch seconds.
    pub started_at: AtomicI64,
    /// When the health counters were last reset, epoch seconds.
    pub counters_since: AtomicI64,
    /// Human-readable notes from the last session build (profile load etc).
    pub notes: Mutex<Vec<String>>,
    /// Last fatal/build error, cleared by the next successful session.
    pub last_error: Mutex<Option<String>>,
    /// Current session descriptor (JSON) while one is live.
    pub session_info: Mutex<Option<serde_json::Value>>,
    /// Summary of the previous session (JSON).
    pub last_session: Mutex<Option<serde_json::Value>>,
    /// Active room-correction details (JSON) for status reports.
    pub rc_info: Mutex<serde_json::Value>,
    /// Engine event log.
    pub events: Events,
    /// Live waveform envelope ring (written by the capture thread).
    pub levels: LevelsBuf,
}

impl Metrics {
    pub fn set_state(&self, s: EngineState) {
        self.state.store(s as u32, Ordering::Relaxed);
    }

    pub fn state(&self) -> EngineState {
        match self.state.load(Ordering::Relaxed) {
            1 => EngineState::Starting,
            2 => EngineState::Running,
            3 => EngineState::Draining,
            _ => EngineState::Idle,
        }
    }

    /// Zero the health counters (dropouts + signal) and stamp the reset time.
    pub fn reset_counters(&self) {
        for c in [
            &self.out_xruns,
            &self.cap_overruns,
            &self.ring_underruns,
            &self.drops,
            &self.sdm_overloads,
            &self.sdm_resets,
            &self.limited,
            &self.pcm_clips,
        ] {
            c.store(0, Ordering::Relaxed);
        }
        self.counters_since.store(now_epoch(), Ordering::Relaxed);
    }

    /// Reset the worst-window busy peaks (at session start).
    pub fn reset_busy_peaks(&self) {
        for p in &self.busy_peak_ppm {
            p.store(0, Ordering::Relaxed);
        }
    }
}

pub const LEVELS_SLOTS: usize = 256;

/// Single-writer, multi-reader, lock-free envelope ring for the live
/// waveform stream. The capture thread writes one point per ALSA period
/// (~10 ms): per-channel min/max as f32 bits in atomics. Readers snapshot
/// everything newer than their last sequence number; a reader lagging more
/// than the ring length simply loses the oldest points. Torn reads are
/// theoretically possible for a reader ~2.5 s behind and are visually
/// harmless (a single bogus envelope column).
pub struct LevelsBuf {
    seq: AtomicU64,
    slots: Vec<[AtomicU32; 4]>,
}

impl Default for LevelsBuf {
    fn default() -> Self {
        Self {
            seq: AtomicU64::new(0),
            slots: (0..LEVELS_SLOTS).map(|_| Default::default()).collect(),
        }
    }
}

impl LevelsBuf {
    /// Called from the capture thread only (single writer).
    pub fn push(&self, min_l: f32, max_l: f32, min_r: f32, max_r: f32) {
        let seq = self.seq.load(Ordering::Relaxed);
        let slot = &self.slots[(seq % LEVELS_SLOTS as u64) as usize];
        slot[0].store(min_l.to_bits(), Ordering::Relaxed);
        slot[1].store(max_l.to_bits(), Ordering::Relaxed);
        slot[2].store(min_r.to_bits(), Ordering::Relaxed);
        slot[3].store(max_r.to_bits(), Ordering::Relaxed);
        self.seq.store(seq + 1, Ordering::Release);
    }

    pub fn seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    /// Append points newer than `last_seq` (oldest first) and return the new
    /// sequence. Capped below the ring length to stay clear of the writer.
    pub fn read_since(&self, last_seq: u64, out: &mut Vec<[f32; 4]>) -> u64 {
        let seq = self.seq.load(Ordering::Acquire);
        if seq <= last_seq {
            return seq;
        }
        let n = (seq - last_seq).min(LEVELS_SLOTS as u64 - 8);
        for back in (0..n).rev() {
            let s = seq - 1 - back;
            let slot = &self.slots[(s % LEVELS_SLOTS as u64) as usize];
            out.push([
                f32::from_bits(slot[0].load(Ordering::Relaxed)),
                f32::from_bits(slot[1].load(Ordering::Relaxed)),
                f32::from_bits(slot[2].load(Ordering::Relaxed)),
                f32::from_bits(slot[3].load(Ordering::Relaxed)),
            ]);
        }
        seq
    }
}

/// Tracks the busy fraction of a processing thread with an EMA.
pub struct BusyMeter {
    slot: usize,
    busy_ns: u64,
    window_start: std::time::Instant,
    ema_frac: f64,
}

impl BusyMeter {
    pub fn new(slot: usize) -> Self {
        Self {
            slot,
            busy_ns: 0,
            window_start: std::time::Instant::now(),
            ema_frac: 0.0,
        }
    }

    pub fn add_busy(&mut self, dur: std::time::Duration) {
        self.busy_ns += dur.as_nanos() as u64;
    }

    pub fn maybe_publish(&mut self, metrics: &Metrics) {
        let elapsed = self.window_start.elapsed();
        if elapsed.as_millis() >= 500 {
            let frac = self.busy_ns as f64 / elapsed.as_nanos() as f64;
            self.ema_frac = 0.6 * self.ema_frac + 0.4 * frac;
            metrics.busy_ppm[self.slot].store((self.ema_frac * 1e6) as u32, Ordering::Relaxed);
            // Worst raw window (for the "worst 0.5 s" speed figure).
            metrics.busy_peak_ppm[self.slot].fetch_max((frac * 1e6) as u32, Ordering::Relaxed);
            self.busy_ns = 0;
            self.window_start = std::time::Instant::now();
        }
    }
}
