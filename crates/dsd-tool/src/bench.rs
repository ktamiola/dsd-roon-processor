//! `dsd-tool bench`: per-stage realtime factors with engine-sized blocks.
//!
//! Feeds the front chain in 10 ms input chunks and the back chain in <= 4096
//! mid-rate sample chunks, exactly like the engine's capture and sdm threads,
//! so the numbers predict the live per-core load. One untimed warm-up run
//! computes an FNV-1a checksum of the output stream (for byte-identity checks
//! across kernel changes), then `repeat` timed runs report median and min.

use dsp_core::halfband::HalfbandCascade;
use dsp_core::pipeline::{BackChain, ChainConfig, FrontChain};
use dsp_core::rates::DSD128;
use dsp_core::sdm::Modulator;
use serde_json::json;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Sine,
    Silence,
}

impl Signal {
    pub fn from_id(s: &str) -> Option<Self> {
        match s {
            "sine" => Some(Signal::Sine),
            "silence" => Some(Signal::Silence),
            _ => None,
        }
    }
}

pub struct BenchSpec {
    pub seconds: f64,
    pub repeat: usize,
    pub signal: Signal,
    pub json_out: Option<std::path::PathBuf>,
}

const FNV_OFFSET: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

fn fnv1a64(h: u64, bytes: &[u8]) -> u64 {
    let mut h = h;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

fn stats(times: &[f64]) -> (f64, f64) {
    let mut t = times.to_vec();
    t.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = if t.len() % 2 == 1 {
        t[t.len() / 2]
    } else {
        0.5 * (t[t.len() / 2 - 1] + t[t.len() / 2])
    };
    (median, t[0])
}

fn time_block(json: &mut serde_json::Map<String, serde_json::Value>, name: &str, audio_s: f64, times: &[f64]) -> f64 {
    let (med, min) = stats(times);
    json.insert(format!("{name}_s"), json!({ "median": med, "min": min, "runs": times }));
    json.insert(
        format!("{name}_rt"),
        json!({ "median": audio_s / med, "max": audio_s / min }),
    );
    med
}

/// Engine mid-rate chunk bound: the sdm/pcm threads take `n.min(4096)`.
const BACK_CHUNK: usize = 4096;

pub fn run(cfg: &ChainConfig, spec: &BenchSpec, labels: serde_json::Value) -> anyhow::Result<()> {
    anyhow::ensure!(
        cfg.mode != dsp_core::pipeline::OutputMode::Passthrough,
        "bench does not cover passthrough"
    );
    let rate = cfg.fs_in;
    let n_in = (spec.seconds * rate as f64) as usize;
    let audio_s = n_in as f64 / rate as f64;
    let input: Vec<f64> = match spec.signal {
        Signal::Sine => (0..n_in)
            .map(|i| 0.4 * (2.0 * std::f64::consts::PI * 997.0 * i as f64 / rate as f64).sin())
            .collect(),
        Signal::Silence => vec![0.0; n_in],
    };
    // 10 ms capture periods, like the engine (alsa.in_period_ms = 10).
    let in_chunk = (rate as usize / 100).max(1);
    let is_dsd = cfg.mode.is_dsd();

    // ---- Warm-up pass: reference output + checksum + metrics. ----
    let mut mid: Vec<f64> = Vec::new();
    {
        let mut front = FrontChain::new(cfg, 0);
        for ch in input.chunks(in_chunk) {
            front.process(ch, &mut mid);
        }
    }
    let mut back = BackChain::new(cfg, 0)?;
    let (checksum, out_units, sdm_metrics) = if is_dsd {
        let mut bytes: Vec<u8> = Vec::with_capacity(mid.len() * 16 / 8 + 16);
        for ch in mid.chunks(BACK_CHUNK) {
            back.process_dsd(ch, &mut bytes);
        }
        (fnv1a64(FNV_OFFSET, &bytes), bytes.len(), back.sdm_metrics())
    } else {
        let mut pcm: Vec<i32> = Vec::with_capacity(mid.len() + 16);
        for ch in mid.chunks(BACK_CHUNK) {
            back.process_pcm(ch, &mut pcm);
        }
        let mut h = FNV_OFFSET;
        for &v in &pcm {
            h = fnv1a64(h, &v.to_le_bytes());
        }
        (h, pcm.len(), None)
    };

    // Hi-rate signal for the isolated modulator timing (DSD only).
    let hi: Vec<f64> = if is_dsd {
        let stages = if cfg.mode.dsd_rate() == Some(DSD128) { 4 } else { 3 };
        let mut cas = HalfbandCascade::new(stages);
        let mut hi = Vec::with_capacity(mid.len() * 16 + 16);
        for ch in mid.chunks(BACK_CHUNK) {
            cas.process(ch, &mut hi);
        }
        hi
    } else {
        Vec::new()
    };

    // ---- Timed repeats (fresh DSP state each run). ----
    let mut t_front = Vec::new();
    let mut t_stage2 = Vec::new();
    let mut t_sdm = Vec::new();
    let mut t_back = Vec::new();
    for _ in 0..spec.repeat.max(1) {
        {
            let mut front = FrontChain::new(cfg, 0);
            let mut out = Vec::with_capacity(mid.len() + 64);
            let t0 = Instant::now();
            for ch in input.chunks(in_chunk) {
                front.process(ch, &mut out);
            }
            t_front.push(t0.elapsed().as_secs_f64());
        }
        if is_dsd {
            let stages = if cfg.mode.dsd_rate() == Some(DSD128) { 4 } else { 3 };
            {
                let mut cas = HalfbandCascade::new(stages);
                let mut out = Vec::with_capacity(hi.len() + 64);
                let t0 = Instant::now();
                for ch in mid.chunks(BACK_CHUNK) {
                    cas.process(ch, &mut out);
                }
                t_stage2.push(t0.elapsed().as_secs_f64());
            }
            {
                let md = cfg.modulator.as_ref().unwrap();
                let mut sdm = Modulator::new(md, cfg.mode.dsd_rate().unwrap())?;
                let mut bytes = Vec::with_capacity(hi.len() / 8 + 8);
                let t0 = Instant::now();
                sdm.process(&hi, &mut bytes);
                t_sdm.push(t0.elapsed().as_secs_f64());
            }
            {
                let mut back = BackChain::new(cfg, 0)?;
                let mut bytes: Vec<u8> = Vec::with_capacity(out_units + 16);
                let t0 = Instant::now();
                for ch in mid.chunks(BACK_CHUNK) {
                    back.process_dsd(ch, &mut bytes);
                }
                t_back.push(t0.elapsed().as_secs_f64());
            }
        } else {
            let mut back = BackChain::new(cfg, 0)?;
            let mut pcm: Vec<i32> = Vec::with_capacity(out_units + 16);
            let t0 = Instant::now();
            for ch in mid.chunks(BACK_CHUNK) {
                back.process_pcm(ch, &mut pcm);
            }
            t_back.push(t0.elapsed().as_secs_f64());
        }
    }

    let mut j = serde_json::Map::new();
    j.insert("config".into(), labels);
    j.insert("kernels".into(), json!(dsp_core::simd::description()));
    j.insert("audio_seconds".into(), json!(audio_s));
    j.insert("mid_samples".into(), json!(mid.len()));
    j.insert("out_units".into(), json!(out_units));
    j.insert("checksum_fnv1a64".into(), json!(format!("{checksum:016x}")));
    let front_med = time_block(&mut j, "front", audio_s, &t_front);
    if !t_stage2.is_empty() {
        time_block(&mut j, "stage2", audio_s, &t_stage2);
    }
    if !t_sdm.is_empty() {
        time_block(&mut j, "sdm", audio_s, &t_sdm);
    }
    let back_med = time_block(&mut j, "back", audio_s, &t_back);
    // The engine pipelines front and back on different cores: its processing
    // speed is set by the slower of the two. chain_rt is the serial budget.
    j.insert("processing_speed".into(), json!(audio_s / front_med.max(back_med)));
    j.insert("chain_rt_one_core".into(), json!(audio_s / (front_med + back_med)));
    if let Some(m) = sdm_metrics {
        j.insert("sdm_overloads".into(), json!(m.overloads));
        j.insert("sdm_resets".into(), json!(m.resets));
        j.insert("sdm_limited".into(), json!(m.limited));
    }
    let v = serde_json::Value::Object(j);
    let pretty = serde_json::to_string_pretty(&v)?;
    if let Some(path) = &spec.json_out {
        std::fs::write(path, &pretty)?;
    }
    println!("{pretty}");
    Ok(())
}
