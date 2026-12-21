//! 2x halfband interpolator stages and the stage-2 cascade
//! (352.8 kHz -> 2.8224 / 5.6448 MHz).

use crate::filter_design::{halfband, halfband_cascade_specs};

/// One 2x interpolation stage built from a halfband filter.
///
/// Polyphase: even outputs come from the dense branch (the odd-distance taps),
/// odd outputs are a pure delay through the center tap. Each input sample
/// produces exactly two output samples.
pub struct HalfbandStage {
    /// Dense branch, reversed for forward dot products.
    e0_rev: Vec<f64>,
    /// Delay (in input samples) of the center-tap branch.
    center_delay: usize,
    hist: Vec<f64>,
    len: usize,
    /// Number of input samples consumed so far (global index of next input).
    consumed: usize,
    /// Use the byte-identical AVX-512 octet kernel.
    #[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
    simd: bool,
    /// Use the byte-identical AVX2 / NEON kernel (v3 and arm64 tiers).
    #[cfg_attr(not(any(target_arch = "x86_64", target_arch = "aarch64")), allow(dead_code))]
    narrow: bool,
}

impl HalfbandStage {
    pub fn new(n: usize, beta: f64) -> Self {
        let taps = halfband(n, beta);
        let c = (n - 1) / 2; // odd
        // Even-indexed taps form the dense branch e0[t] = h[2t].
        let t0 = n.div_ceil(2);
        let mut e0_rev = vec![0.0; t0];
        for t in 0..t0 {
            e0_rev[t0 - 1 - t] = taps[2 * t];
        }
        let center_delay = (c - 1) / 2;
        let cap = (t0 * 4).next_power_of_two().max(1 << 12);
        let mut s = Self {
            e0_rev,
            center_delay,
            hist: vec![0.0; cap],
            len: 0,
            consumed: 0,
            simd: crate::simd::simd_enabled(),
            narrow: crate::simd::narrow_enabled(),
        };
        // Prefill t0-1 zeros so processing can start immediately.
        s.len = t0 - 1;
        s
    }

    /// Test/bench support: force the SIMD kernel on or off (`true` picks the
    /// effective tier's kernel; byte-identical either way).
    #[doc(hidden)]
    pub fn force_kernel(&mut self, simd: bool) {
        self.simd = simd && crate::simd::have_avx512();
        self.narrow = simd && !self.simd && {
            #[cfg(target_arch = "x86_64")]
            {
                crate::simd::cpu::tier() >= crate::simd::cpu::Tier::X86V3
            }
            #[cfg(target_arch = "aarch64")]
            {
                true
            }
            #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
            {
                false
            }
        };
    }

    pub fn taps_dense(&self) -> usize {
        self.e0_rev.len()
    }

    /// Delay in output samples: the dense branch center sits at (t0-1)/...;
    /// in practice the stage delay equals c at the output rate.
    pub fn process(&mut self, input: &[f64], out: &mut Vec<f64>) {
        let t0 = self.e0_rev.len();
        if self.len + input.len() > self.hist.len() {
            // Keep the most recent t0-1 + center span samples.
            let keep = (t0 - 1).max(self.center_delay + 1);
            let drop = self.len - keep.min(self.len);
            if drop > 0 {
                self.hist.copy_within(drop..self.len, 0);
                self.len -= drop;
            }
            if self.len + input.len() > self.hist.len() {
                self.hist.resize((self.len + input.len()).next_power_of_two(), 0.0);
            }
        }
        self.hist[self.len..self.len + input.len()].copy_from_slice(input);

        // For each new input sample at local index m (relative so that the
        // newest history element is the current sample), produce two outputs.
        let first_m = self.len; // local index of the first new sample
        self.len += input.len();
        #[allow(unused_mut)]
        let mut m = first_m;
        #[cfg(target_arch = "x86_64")]
        if self.simd {
            let octets = (self.len - m) / 8 * 8;
            if octets > 0 {
                unsafe {
                    crate::simd::hb512::hb_octets(
                        &self.e0_rev,
                        &self.hist[..self.len],
                        m,
                        octets,
                        self.center_delay,
                        out,
                    );
                }
                m += octets;
            }
        }
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        if self.narrow {
            m += unsafe {
                crate::simd::narrow::hb_narrow(
                    &self.e0_rev,
                    &self.hist[..self.len],
                    m,
                    self.len - m,
                    self.center_delay,
                    out,
                )
            };
        }
        hb_scalar(&self.e0_rev, &self.hist[..self.len], m, self.len, self.center_delay, out);
        self.consumed += input.len();
    }
}

crate::simd::cpu_dispatch! {
    /// Portable halfband outputs for inputs `from..to`, compiled per CPU tier
    /// (FMA on x86 v3/v4, NEON baseline on ARM). The vector kernels handle
    /// whole octets/quads/pairs first (AVX-512 on v4, AVX2/NEON via
    /// `simd::narrow` on v3 and aarch64); this is the tail path.
    fn hb_scalar(
        e0_rev: &[f64],
        hist: &[f64],
        from: usize,
        to: usize,
        center_delay: usize,
        out: &mut Vec<f64>,
    ) {
        _ => {
            let t0 = e0_rev.len();
            for m in from..to {
                // y_even = dense dot over x[m - t0 + 1 ..= m]
                let seg = &hist[m + 1 - t0..=m];
                let mut acc = 0.0f64;
                for (a, b) in seg.iter().zip(e0_rev.iter()) {
                    acc = a.mul_add(*b, acc);
                }
                out.push(acc);
                // y_odd = x[m - center_delay]
                out.push(hist[m - center_delay]);
            }
        }
    }
}

/// Stage-2: cascade of halfband stages taking 352.8 kHz to the DSD rate.
/// 3 stages -> 2.8224 MHz (DSD64), 4 stages -> 5.6448 MHz (DSD128).
pub struct HalfbandCascade {
    stages: Vec<HalfbandStage>,
    scratch: Vec<Vec<f64>>,
}

impl HalfbandCascade {
    pub fn new(num_stages: usize) -> Self {
        let specs = halfband_cascade_specs();
        assert!(num_stages <= specs.len());
        let stages: Vec<HalfbandStage> = specs[..num_stages]
            .iter()
            .map(|&(n, beta)| HalfbandStage::new(n, beta))
            .collect();
        let scratch = vec![Vec::with_capacity(1 << 17), Vec::with_capacity(1 << 17)];
        Self { stages, scratch }
    }

    pub fn factor(&self) -> usize {
        1 << self.stages.len()
    }

    pub fn process(&mut self, input: &[f64], out: &mut Vec<f64>) {
        let n = self.stages.len();
        if n == 0 {
            out.extend_from_slice(input);
            return;
        }
        if n == 1 {
            self.stages[0].process(input, out);
            return;
        }
        // Ping-pong between two owned scratch buffers.
        let mut a = std::mem::take(&mut self.scratch[0]);
        let mut b = std::mem::take(&mut self.scratch[1]);
        a.clear();
        self.stages[0].process(input, &mut a);
        for i in 1..n {
            if i == n - 1 {
                self.stages[i].process(&a, out);
            } else {
                b.clear();
                self.stages[i].process(&a, &mut b);
                std::mem::swap(&mut a, &mut b);
            }
        }
        self.scratch[0] = a;
        self.scratch[1] = b;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    #[test]
    fn cascade_sine_dsd128_rate() {
        let fs_in = 352_800.0;
        let f0 = 10_000.0;
        let mut cas = HalfbandCascade::new(4);
        assert_eq!(cas.factor(), 16);
        let n_in = 8_192usize;
        let input: Vec<f64> = (0..n_in).map(|i| (2.0 * PI * f0 * i as f64 / fs_in).sin()).collect();
        let mut out = Vec::new();
        for chunk in input.chunks(1_000) {
            cas.process(chunk, &mut out);
        }
        assert_eq!(out.len(), n_in * 16);
        let fs_out = fs_in * 16.0;
        // Total delay at the output rate: sum over stages of center index c_i
        // scaled by the remaining upsampling factor.
        let specs = crate::filter_design::halfband_cascade_specs();
        let mut delay = 0.0f64;
        for (i, &(n, _)) in specs.iter().enumerate().take(4) {
            let c = ((n - 1) / 2) as f64;
            delay += c * (1 << (4 - 1 - i)) as f64;
        }
        let start = (4.0 * delay) as usize;
        let end = out.len() - start;
        let mut err = 0.0;
        let mut cnt = 0;
        for n in start..end {
            let ideal = (2.0 * PI * f0 * (n as f64 - delay) / fs_out).sin();
            err += (out[n] - ideal) * (out[n] - ideal);
            cnt += 1;
        }
        let rms = (err / cnt as f64).sqrt();
        assert!(rms < 1e-6, "cascade rms err {rms}");
    }

    #[test]
    fn single_stage_dc() {
        let mut st = HalfbandStage::new(67, crate::filter_design::kaiser_beta(180.0));
        let input = vec![1.0f64; 4096];
        let mut out = Vec::new();
        st.process(&input, &mut out);
        assert_eq!(out.len(), 8192);
        // After settling, DC passes at unity.
        for &y in &out[2048..6000] {
            assert!((y - 1.0).abs() < 1e-9, "dc {y}");
        }
    }
}
