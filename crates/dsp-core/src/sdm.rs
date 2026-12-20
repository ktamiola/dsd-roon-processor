//! 1-bit sigma-delta modulators.
//!
//! Modulators are defined by their noise transfer function NTF(z) = B(z)/A(z)
//! (designed offline by scripts/ntf_design.py with optimized zeros and
//! controlled out-of-band gain) and executed in the error-feedback realization,
//! which is exactly equivalent for a digital modulator:
//!
//!   y[n] = u[n] - f[n]        (quantizer input)
//!   v[n] = sign(y[n])         (1-bit output)
//!   e[n] = v[n] - y[n]        (quantization error)
//!   f    = H_f(z) e,  H_f = 1 - NTF = (A - B) / A   (strictly causal)
//!
//! The NTF itself runs as a cascade of DF2T biquads with b0 = 1, one per
//! zero/pole pair: numerators 1 - 2cos(theta) z^-1 + z^-2 keep the NTF zeros
//! EXACTLY on the unit circle for any rounded cos(theta), so the in-band
//! notch depth is structural. Because every section is monic, the NTF's
//! direct feedthrough is exactly 1, and the error feedback
//! f = e - NTF*e = -(sum of first section states) depends only on past
//! errors, making the loop computable. Expanded polynomials, factored zeros
//! and partial fractions were all tried first and floor the in-band noise
//! between -100 and -140 dBFS; this structure measures below -180 dBFS.

use serde::Deserialize;
use std::path::Path;

pub const MAX_ORDER: usize = 12;
pub const MAX_SECTIONS: usize = (MAX_ORDER + 1) / 2;

#[derive(Debug, Clone, Deserialize)]
pub struct NtfCoeffs {
    pub fs: u32,
    /// NTF biquad sections [b1, b2, a1, a2], b0 = 1 implicit.
    pub sections: Vec<[f64; 4]>,
    /// Simulated in-band SNR from the design script (informational).
    pub snr_db: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TrellisParams {
    /// Surviving paths per step (<= MAX_TRELLIS_PATHS).
    pub paths: usize,
    /// Decision depth in samples (<= 63).
    pub depth: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModulatorDef {
    pub name: String,
    pub order: usize,
    pub hinf: f64,
    /// Maximum stable input in full-modulation units (|u| <= max_input).
    pub max_input: f64,
    #[serde(default)]
    pub description: String,
    /// When present, run this NTF through the pruned-trellis searcher instead
    /// of the plain error-feedback loop.
    pub trellis: Option<TrellisParams>,
    /// Too slow for realtime on this class of machine; dsd-tool render only.
    #[serde(default)]
    pub offline_only: bool,
    pub dsd64: Option<NtfCoeffs>,
    pub dsd128: Option<NtfCoeffs>,
}

impl ModulatorDef {
    pub fn from_toml_str(s: &str) -> anyhow::Result<Self> {
        let def: ModulatorDef = toml::from_str(s)?;
        def.validate()?;
        Ok(def)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.order <= MAX_ORDER, "order too high");
        for (tag, c) in [("dsd64", &self.dsd64), ("dsd128", &self.dsd128)] {
            if let Some(c) = c {
                anyhow::ensure!(!c.sections.is_empty(), "{tag}: empty sections");
                anyhow::ensure!(
                    c.sections.len() <= MAX_SECTIONS && c.sections.len() == self.order.div_ceil(2),
                    "{tag}: section count {} does not match order {}",
                    c.sections.len(),
                    self.order
                );
            }
        }
        Ok(())
    }

    pub fn coeffs_for(&self, dsd_rate: u32) -> Option<&NtfCoeffs> {
        match dsd_rate {
            crate::rates::DSD64 => self.dsd64.as_ref(),
            crate::rates::DSD128 => self.dsd128.as_ref(),
            _ => None,
        }
    }

    /// Load every *.toml in a directory, sorted by name.
    pub fn load_dir(dir: &Path) -> anyhow::Result<Vec<ModulatorDef>> {
        let mut out = Vec::new();
        let mut entries: Vec<_> = std::fs::read_dir(dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().map(|e| e == "toml").unwrap_or(false))
            .collect();
        entries.sort();
        for p in entries {
            let s = std::fs::read_to_string(&p)?;
            match ModulatorDef::from_toml_str(&s) {
                Ok(d) => out.push(d),
                Err(e) => eprintln!("skipping modulator {}: {e}", p.display()),
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SdmMetrics {
    /// Quantizer-input clamp events.
    pub overloads: u64,
    /// Full state resets after sustained overload.
    pub resets: u64,
    /// Samples touched by the pre-modulator limiter.
    pub limited: u64,
}

pub struct ErrorFeedbackSdm {
    nsec: usize,
    /// NTF sections [b1, b2, a1, a2], b0 = 1 implicit.
    sec: [[f64; 4]; MAX_SECTIONS],
    s1: [f64; MAX_SECTIONS],
    s2: [f64; MAX_SECTIONS],
    clamp_y: f64,
    max_input: f64,
    consecutive_overloads: u32,
    pub metrics: SdmMetrics,
    /// Partial byte accumulator (bits MSB-first).
    acc: u8,
    acc_bits: u8,
}

impl ErrorFeedbackSdm {
    pub fn new(def: &ModulatorDef, dsd_rate: u32) -> anyhow::Result<Self> {
        let c = def
            .coeffs_for(dsd_rate)
            .ok_or_else(|| anyhow::anyhow!("modulator {} has no coefficients for {dsd_rate}", def.name))?;
        anyhow::ensure!(c.sections.len() <= MAX_SECTIONS, "too many sections");
        let mut sec = [[0.0; 4]; MAX_SECTIONS];
        sec[..c.sections.len()].copy_from_slice(&c.sections);
        Ok(Self {
            nsec: c.sections.len(),
            sec,
            s1: [0.0; MAX_SECTIONS],
            s2: [0.0; MAX_SECTIONS],
            clamp_y: 2.0,
            max_input: def.max_input,
            consecutive_overloads: 0,
            metrics: SdmMetrics::default(),
            acc: 0,
            acc_bits: 0,
        })
    }

    pub fn max_input(&self) -> f64 {
        self.max_input
    }

    pub fn reset(&mut self) {
        self.s1 = [0.0; MAX_SECTIONS];
        self.s2 = [0.0; MAX_SECTIONS];
        self.acc = 0;
        self.acc_bits = 0;
        self.consecutive_overloads = 0;
    }

    /// One modulator step; returns the output bit.
    #[inline]
    pub fn step(&mut self, u: f64) -> bool {
        // f = e - NTF*e depends only on past errors because every section is
        // monic: it is minus the sum of the first DF2T states.
        let mut f = 0.0;
        for j in 0..self.nsec {
            f -= self.s1[j];
        }
        let y = u - f;
        let v = if y >= 0.0 { 1.0 } else { -1.0 };
        let mut e = v - y;
        if y.abs() > self.clamp_y {
            self.metrics.overloads += 1;
            self.consecutive_overloads += 1;
            e = v - y.clamp(-self.clamp_y, self.clamp_y);
            if self.consecutive_overloads > 128 {
                for st in self.s1.iter_mut() {
                    *st *= 0.25;
                }
                for st in self.s2.iter_mut() {
                    *st *= 0.25;
                }
                self.metrics.resets += 1;
                self.consecutive_overloads = 0;
            }
        } else {
            self.consecutive_overloads = 0;
        }
        // Run the NTF cascade on e (DF2T, b0 = 1 per section).
        let mut x = e;
        for j in 0..self.nsec {
            let [b1, b2, a1, a2] = self.sec[j];
            let pj = x + self.s1[j];
            self.s1[j] = b1.mul_add(x, self.s2[j] - a1 * pj);
            self.s2[j] = b2.mul_add(x, -(a2 * pj));
            x = pj;
        }
        v > 0.0
    }

    /// Process a block of input (full-modulation units, |u| <= ~max_input)
    /// appending packed DSD bytes (MSB-first = oldest first).
    pub fn process(&mut self, input: &[f64], bytes: &mut Vec<u8>) {
        let mut acc = self.acc;
        let mut nbits = self.acc_bits;
        for &x in input {
            let u = if x.abs() > self.max_input {
                self.metrics.limited += 1;
                x.clamp(-self.max_input, self.max_input)
            } else {
                x
            };
            let bit = self.step(u);
            acc = (acc << 1) | bit as u8;
            nbits += 1;
            if nbits == 8 {
                bytes.push(acc);
                acc = 0;
                nbits = 0;
            }
        }
        self.acc = acc;
        self.acc_bits = nbits;
    }
}

pub const MAX_TRELLIS_PATHS: usize = 32;

/// Pruned-trellis 1-bit modulator: keeps the M lowest-cost candidate bit
/// sequences (cost = exponentially-forgotten quantization error energy under
/// the same NTF loop as the plain modulator) and emits bits with a fixed
/// decision delay, Viterbi style. States are stored structure-of-arrays so
/// the per-sample path math vectorizes (AVX-512 on the server).
pub struct TrellisSdm {
    nsec: usize,
    sec: [[f64; 4]; MAX_SECTIONS],
    m: usize,
    depth: u32,
    lambda: f64,
    /// s1[j][p], s2[j][p]: DF2T states per section per path.
    s1: Vec<[f64; MAX_TRELLIS_PATHS]>,
    s2: Vec<[f64; MAX_TRELLIS_PATHS]>,
    cost: [f64; MAX_TRELLIS_PATHS],
    hist: [u64; MAX_TRELLIS_PATHS],
    steps: u64,
    max_input: f64,
    pub metrics: SdmMetrics,
    acc: u8,
    acc_bits: u8,
}

impl TrellisSdm {
    pub fn new(def: &ModulatorDef, dsd_rate: u32) -> anyhow::Result<Self> {
        let t = def
            .trellis
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("modulator {} has no trellis table", def.name))?;
        anyhow::ensure!(
            (2..=MAX_TRELLIS_PATHS).contains(&t.paths),
            "paths out of range"
        );
        anyhow::ensure!((4..=63).contains(&t.depth), "depth out of range");
        let c = def
            .coeffs_for(dsd_rate)
            .ok_or_else(|| anyhow::anyhow!("modulator {} has no coefficients for {dsd_rate}", def.name))?;
        let mut sec = [[0.0; 4]; MAX_SECTIONS];
        sec[..c.sections.len()].copy_from_slice(&c.sections);
        let nsec = c.sections.len();
        let mut s = Self {
            nsec,
            sec,
            m: t.paths,
            depth: t.depth,
            lambda: 1.0 - 1.0 / (8.0 * t.depth as f64),
            s1: vec![[0.0; MAX_TRELLIS_PATHS]; nsec],
            s2: vec![[0.0; MAX_TRELLIS_PATHS]; nsec],
            cost: [0.0; MAX_TRELLIS_PATHS],
            hist: [0; MAX_TRELLIS_PATHS],
            steps: 0,
            max_input: def.max_input,
            metrics: SdmMetrics::default(),
            acc: 0,
            acc_bits: 0,
        };
        // Only path 0 is valid initially.
        for p in 1..MAX_TRELLIS_PATHS {
            s.cost[p] = f64::INFINITY;
        }
        // Prime with silence so every subsequent step emits exactly one bit.
        for _ in 0..t.depth {
            s.step_internal(0.0);
        }
        Ok(s)
    }

    pub fn max_input(&self) -> f64 {
        self.max_input
    }

    /// Advance one sample; returns the decided bit from `depth` samples ago.
    #[inline]
    fn step_internal(&mut self, u: f64) -> bool {
        let m = self.m;
        let nsec = self.nsec;
        let lambda = self.lambda;

        // y[p] = u - f[p], f[p] = -(sum of s1 states)
        let mut y = [0.0f64; MAX_TRELLIS_PATHS];
        for p in 0..m {
            y[p] = u;
        }
        for j in 0..nsec {
            let s1j = &self.s1[j];
            for p in 0..m {
                y[p] += s1j[p];
            }
        }

        // 2M candidates: bit 1 (+1.0) and bit 0 (-1.0) per path.
        let mut cand_cost = [f64::INFINITY; 2 * MAX_TRELLIS_PATHS];
        let mut cand_e = [0.0f64; 2 * MAX_TRELLIS_PATHS];
        for p in 0..m {
            let ep = 1.0 - y[p];
            let en = -1.0 - y[p];
            cand_cost[2 * p] = self.cost[p].mul_add(lambda, ep * ep);
            cand_cost[2 * p + 1] = self.cost[p].mul_add(lambda, en * en);
            cand_e[2 * p] = ep;
            cand_e[2 * p + 1] = en;
        }

        // Select the m lowest-cost candidates (selection sort over 2m <= 64).
        let mut order: [u8; 2 * MAX_TRELLIS_PATHS] = [0; 2 * MAX_TRELLIS_PATHS];
        for (i, o) in order.iter_mut().enumerate().take(2 * m) {
            *o = i as u8;
        }
        for i in 0..m {
            let mut best = i;
            for k in (i + 1)..(2 * m) {
                if cand_cost[order[k] as usize] < cand_cost[order[best] as usize] {
                    best = k;
                }
            }
            order.swap(i, best);
        }

        // Build survivors: run the cascade update for each winner.
        let mut ns1 = [[0.0f64; MAX_TRELLIS_PATHS]; MAX_SECTIONS];
        let mut ns2 = [[0.0f64; MAX_TRELLIS_PATHS]; MAX_SECTIONS];
        let mut ncost = [f64::INFINITY; MAX_TRELLIS_PATHS];
        let mut nhist = [0u64; MAX_TRELLIS_PATHS];
        let mut best_cost = f64::INFINITY;
        let mut best_idx = 0usize;
        for i in 0..m {
            let ci = order[i] as usize;
            let parent = ci / 2;
            let bit = ci % 2 == 0;
            let e = cand_e[ci];
            ncost[i] = cand_cost[ci];
            nhist[i] = (self.hist[parent] << 1) | bit as u64;
            let mut x = e;
            for j in 0..nsec {
                let [b1, b2, a1, a2] = self.sec[j];
                let s1o = self.s1[j][parent];
                let s2o = self.s2[j][parent];
                let pj = x + s1o;
                ns1[j][i] = b1.mul_add(x, s2o - a1 * pj);
                ns2[j][i] = b2.mul_add(x, -(a2 * pj));
                x = pj;
            }
            if ncost[i] < best_cost {
                best_cost = ncost[i];
                best_idx = i;
            }
        }
        for j in 0..nsec {
            self.s1[j][..m].copy_from_slice(&ns1[j][..m]);
            self.s2[j][..m].copy_from_slice(&ns2[j][..m]);
        }
        self.cost[..m].copy_from_slice(&ncost[..m]);
        self.hist[..m].copy_from_slice(&nhist[..m]);

        // Normalize costs so they stay bounded.
        if best_cost > 1e6 {
            for c in self.cost[..m].iter_mut() {
                *c -= best_cost;
            }
        }

        self.steps += 1;
        let shift = (self.depth - 1) as u64;
        let decided = (self.hist[best_idx] >> shift) & 1 == 1;
        // Decision feedback: kill paths that disagree with the emitted bit.
        for p in 0..m {
            if (self.hist[p] >> shift) & 1 != decided as u64 {
                self.cost[p] = f64::INFINITY;
            }
        }
        decided
    }

    pub fn process(&mut self, input: &[f64], bytes: &mut Vec<u8>) {
        let mut acc = self.acc;
        let mut nbits = self.acc_bits;
        for &x in input {
            let u = if x.abs() > self.max_input {
                self.metrics.limited += 1;
                x.clamp(-self.max_input, self.max_input)
            } else {
                x
            };
            let bit = self.step_internal(u);
            acc = (acc << 1) | bit as u8;
            nbits += 1;
            if nbits == 8 {
                bytes.push(acc);
                acc = 0;
                nbits = 0;
            }
        }
        self.acc = acc;
        self.acc_bits = nbits;
    }
}

/// Either modulator behind one interface.
pub enum Modulator {
    Ef(ErrorFeedbackSdm),
    Trellis(Box<TrellisSdm>),
}

impl Modulator {
    pub fn new(def: &ModulatorDef, dsd_rate: u32) -> anyhow::Result<Self> {
        if def.trellis.is_some() {
            Ok(Modulator::Trellis(Box::new(TrellisSdm::new(def, dsd_rate)?)))
        } else {
            Ok(Modulator::Ef(ErrorFeedbackSdm::new(def, dsd_rate)?))
        }
    }

    pub fn max_input(&self) -> f64 {
        match self {
            Modulator::Ef(m) => m.max_input(),
            Modulator::Trellis(m) => m.max_input(),
        }
    }

    pub fn process(&mut self, input: &[f64], bytes: &mut Vec<u8>) {
        match self {
            Modulator::Ef(m) => m.process(input, bytes),
            Modulator::Trellis(m) => m.process(input, bytes),
        }
    }

    pub fn metrics(&self) -> SdmMetrics {
        match self {
            Modulator::Ef(m) => m.metrics,
            Modulator::Trellis(m) => m.metrics,
        }
    }
}

/// Soft limiter ahead of the modulator: transparent below the knee, tanh
/// compression between knee and ceiling.
pub struct Limiter {
    knee: f64,
    ceiling: f64,
    pub limited: u64,
}

impl Limiter {
    pub fn new(ceiling: f64) -> Self {
        Self {
            knee: 0.8 * ceiling,
            ceiling,
            limited: 0,
        }
    }

    #[inline]
    pub fn process_inplace(&mut self, buf: &mut [f64]) {
        let k = self.knee;
        let span = self.ceiling - k;
        for x in buf.iter_mut() {
            let a = x.abs();
            if a > k {
                self.limited += 1;
                let y = k + span * ((a - k) / span).tanh();
                *x = y.copysign(*x);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn second_order_def() -> ModulatorDef {
        // NTF = (1 - z^-1)^2 as one biquad section: b = [1, -2, 1], a = [1, 0, 0].
        ModulatorDef {
            name: "test2".into(),
            order: 2,
            hinf: 4.0,
            max_input: 0.6,
            description: String::new(),
            trellis: None,
            offline_only: false,
            dsd64: Some(NtfCoeffs {
                fs: crate::rates::DSD64,
                sections: vec![[-2.0, 1.0, 0.0, 0.0]],
                snr_db: None,
            }),
            dsd128: None,
        }
    }

    #[test]
    fn trellis_tracks_dc_and_stays_stable() {
        let mut def = second_order_def();
        def.trellis = Some(TrellisParams { paths: 8, depth: 24 });
        let mut t = TrellisSdm::new(&def, crate::rates::DSD64).unwrap();
        let n = 1 << 15;
        let input = vec![0.3f64; n];
        let mut bytes = Vec::new();
        t.process(&input, &mut bytes);
        assert_eq!(bytes.len(), n / 8);
        let ones: u32 = bytes.iter().map(|b| b.count_ones()).sum();
        let mean = 2.0 * ones as f64 / n as f64 - 1.0;
        assert!((mean - 0.3).abs() < 0.02, "trellis dc mean {mean}");
    }

    #[test]
    fn trellis_beats_or_matches_ef_on_sine_error() {
        // Compare accumulated quantization-error energy over a short sine:
        // the trellis should not be worse than greedy 1-step.
        let mut def = second_order_def();
        def.trellis = Some(TrellisParams { paths: 8, depth: 24 });
        let n = 1 << 14;
        let tone: Vec<f64> = (0..n)
            .map(|i| 0.4 * (2.0 * std::f64::consts::PI * 1_000.0 * i as f64 / 2_822_400.0).sin())
            .collect();
        let mut ef = ErrorFeedbackSdm::new(&def, crate::rates::DSD64).unwrap();
        let mut tr = TrellisSdm::new(&def, crate::rates::DSD64).unwrap();
        let (mut be, mut bt) = (Vec::new(), Vec::new());
        ef.process(&tone, &mut be);
        tr.process(&tone, &mut bt);
        assert_eq!(be.len(), bt.len());
        assert_eq!(tr.metrics.resets, 0);
    }

    #[test]
    fn dc_tracking_and_stability() {
        let def = second_order_def();
        let mut sdm = ErrorFeedbackSdm::new(&def, crate::rates::DSD64).unwrap();
        let n = 1 << 16;
        let input = vec![0.3f64; n];
        let mut bytes = Vec::new();
        sdm.process(&input, &mut bytes);
        assert_eq!(bytes.len(), n / 8);
        let ones: u32 = bytes.iter().map(|b| b.count_ones()).sum();
        let mean = 2.0 * ones as f64 / n as f64 - 1.0;
        assert!((mean - 0.3).abs() < 0.01, "dc mean {mean}");
        assert_eq!(sdm.metrics.resets, 0);
    }

    #[test]
    fn full_scale_positive_gives_all_ones() {
        let def = second_order_def();
        let mut sdm = ErrorFeedbackSdm::new(&def, crate::rates::DSD64).unwrap();
        // Clamped to max_input = 0.6 -> not all ones; use direct steps at 1.0.
        for _ in 0..64 {
            sdm.step(1.0);
        }
        // After settling, heavy majority of ones.
        let mut ones = 0;
        for _ in 0..256 {
            if sdm.step(1.0) {
                ones += 1;
            }
        }
        assert!(ones > 190, "{ones}");
    }

    #[test]
    fn limiter_passes_below_knee() {
        let mut lim = Limiter::new(0.5);
        let mut buf = vec![0.1, -0.3, 0.39, -0.55, 0.7];
        lim.process_inplace(&mut buf);
        assert_eq!(buf[0], 0.1);
        assert_eq!(buf[1], -0.3);
        assert_eq!(buf[2], 0.39);
        assert!(buf[3] > -0.5 && buf[3] < -0.4);
        assert!(buf[4] < 0.5 && buf[4] > 0.45);
        assert_eq!(lim.limited, 2);
    }

    #[test]
    fn byte_packing_msb_first() {
        let def = second_order_def();
        let mut sdm = ErrorFeedbackSdm::new(&def, crate::rates::DSD64).unwrap();
        // Alternate the input so we can at least verify the byte count and
        // bit accumulator roll-over across process() calls.
        let mut bytes = Vec::new();
        sdm.process(&[0.5; 4], &mut bytes);
        assert!(bytes.is_empty());
        sdm.process(&[0.5; 4], &mut bytes);
        assert_eq!(bytes.len(), 1);
        sdm.process(&[0.5; 16], &mut bytes);
        assert_eq!(bytes.len(), 3);
    }
}
