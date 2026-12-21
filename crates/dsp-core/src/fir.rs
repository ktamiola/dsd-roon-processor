//! Streaming rational polyphase resampler (fs_out = fs_in * L / M).
//!
//! The prototype lowpass runs at the virtual rate fs_in * L and is decomposed
//! into L phases of T taps. Output sample n taps phase q = (n*M) % L at input
//! index i0 = (n*M) / L:
//!
//!   y[n] = sum_t h[t*L + q] * x[i0 - t],  t = 0..T-1
//!
//! Phases are stored reversed so each output is a forward dot product over a
//! contiguous slice of input history (SIMD friendly). Also covers L = M = 1
//! ("conditioner" lowpass for very high input rates) and plain streaming FIR.

pub struct RationalResampler {
    l: usize,
    m: usize,
    taps_per_phase: usize,
    /// phases_rev[q][t'] = h[(T-1-t')*L + q]
    phases_rev: Vec<Vec<f64>>,
    /// Contiguous input history. hist[i] holds global input index base + i.
    hist: Vec<f64>,
    len: usize,
    /// Global input index of hist[0].
    base: i64,
    /// Global input count written so far.
    written: i64,
    /// Next output index.
    next_out: i64,
    group_delay_virtual: usize,
    /// AVX-512 grouped kernel (byte-identical); None = scalar reference.
    #[cfg(target_arch = "x86_64")]
    grouped: Option<crate::simd::fir512::GroupedResampler>,
    /// AVX2 / NEON grouped kernel for the v3 and arm64 tiers (byte-identical).
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    narrow: Option<crate::simd::narrow::GroupedNarrow>,
}

impl RationalResampler {
    pub fn new(proto: &[f64], l: usize, m: usize) -> Self {
        assert!(l >= 1 && m >= 1);
        let taps_per_phase = proto.len().div_ceil(l);
        let mut phases_rev = vec![vec![0.0; taps_per_phase]; l];
        for (k, &h) in proto.iter().enumerate() {
            let q = k % l;
            let t = k / l;
            phases_rev[q][taps_per_phase - 1 - t] = h;
        }
        let cap = (taps_per_phase + 1).next_power_of_two().max(1 << 14);
        let mut s = Self {
            l,
            m,
            taps_per_phase,
            phases_rev,
            hist: vec![0.0; cap],
            len: 0,
            base: 0,
            written: 0,
            next_out: 0,
            group_delay_virtual: (proto.len() - 1) / 2,
            #[cfg(target_arch = "x86_64")]
            grouped: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            narrow: None,
        };
        s.force_kernel(crate::simd::mode() != crate::simd::KernelMode::Scalar);
        // Prefill T-1 zeros as negative history so output starts immediately.
        s.base = -((taps_per_phase as i64) - 1);
        s.len = taps_per_phase - 1;
        s.written = 0;
        s
    }

    /// Test/bench support: force the SIMD kernel on or off (`true` builds the
    /// best kernel for the effective tier: AVX-512 on v4, AVX2 on v3, NEON on
    /// aarch64). Output is byte-identical either way.
    #[doc(hidden)]
    pub fn force_kernel(&mut self, simd: bool) {
        #[cfg(target_arch = "x86_64")]
        {
            self.grouped = (simd && crate::simd::have_avx512()).then(|| {
                crate::simd::fir512::GroupedResampler::new(&self.phases_rev, self.l, self.m)
            });
        }
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            let narrow_fits = {
                #[cfg(target_arch = "x86_64")]
                {
                    self.grouped.is_none() && crate::simd::cpu::tier() >= crate::simd::cpu::Tier::X86V3
                }
                #[cfg(target_arch = "aarch64")]
                {
                    true
                }
            };
            self.narrow = (simd && narrow_fits)
                .then(|| crate::simd::narrow::GroupedNarrow::new(&self.phases_rev, self.l, self.m));
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        let _ = simd;
    }

    pub fn l(&self) -> usize {
        self.l
    }
    pub fn m(&self) -> usize {
        self.m
    }

    /// Group delay of the prototype, in output samples.
    pub fn delay_out_samples(&self) -> f64 {
        self.group_delay_virtual as f64 / self.m as f64
    }

    /// Upper bound of output samples for `n_in` input samples.
    pub fn max_out(&self, n_in: usize) -> usize {
        (n_in * self.l) / self.m + 2
    }

    pub fn process(&mut self, input: &[f64], out: &mut Vec<f64>) {
        // Make room: compact history if needed.
        let t = self.taps_per_phase;
        if self.len + input.len() > self.hist.len() {
            // Oldest sample still needed is for output next_out:
            // i0 = (next_out * m) / l; need from i0 - t + 1.
            let need_from = (self.next_out * self.m as i64).div_euclid(self.l as i64) - t as i64 + 1;
            let drop = (need_from - self.base).max(0) as usize;
            if drop > 0 {
                self.hist.copy_within(drop..self.len, 0);
                self.len -= drop;
                self.base += drop as i64;
            }
            if self.len + input.len() > self.hist.len() {
                let new_cap = (self.len + input.len()).next_power_of_two();
                self.hist.resize(new_cap, 0.0);
            }
        }
        self.hist[self.len..self.len + input.len()].copy_from_slice(input);
        self.len += input.len();
        self.written += input.len() as i64;

        // Produce every output whose newest required input has arrived.
        #[cfg(target_arch = "x86_64")]
        if let Some(g) = self.grouped.as_ref() {
            g.produce(
                &self.phases_rev,
                &self.hist[..self.len],
                self.base,
                self.written,
                &mut self.next_out,
                out,
            );
            return;
        }
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        if let Some(n) = self.narrow.as_ref() {
            n.produce(
                &self.phases_rev,
                &self.hist[..self.len],
                self.base,
                self.written,
                &mut self.next_out,
                out,
            );
            return;
        }
        produce_scalar(
            &self.phases_rev,
            &self.hist[..self.len],
            self.base,
            self.written,
            &mut self.next_out,
            self.l,
            self.m,
            t,
            out,
        );
    }
}

crate::simd::cpu_dispatch! {
    /// Portable output loop, compiled per CPU tier so `mul_add` stays one FMA
    /// instruction. The grouped kernels take over in `process` when
    /// constructed (AVX-512 on tier v4, AVX2/NEON via `simd::narrow` on v3
    /// and aarch64); this is the tail/realign path and the v2 baseline.
    fn produce_scalar(
        phases_rev: &[Vec<f64>],
        hist: &[f64],
        base: i64,
        written: i64,
        next_out: &mut i64,
        l: usize,
        m: usize,
        t: usize,
        out: &mut Vec<f64>,
    ) {
        _ => {
            loop {
                let j = *next_out * m as i64;
                let i0 = j.div_euclid(l as i64);
                if i0 >= written {
                    break;
                }
                let q = j.rem_euclid(l as i64) as usize;
                let start = (i0 - base) as usize + 1 - t;
                let seg = &hist[start..start + t];
                let ph = &phases_rev[q];
                let mut acc = 0.0f64;
                for (a, b) in seg.iter().zip(ph.iter()) {
                    acc = a.mul_add(*b, acc);
                }
                out.push(acc);
                *next_out += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter_design::design_upsampler;
    use std::f64::consts::PI;

    #[test]
    fn impulse_reproduces_prototype() {
        let proto = design_upsampler(4, 48_000.0, 18_000.0, 24_000.0, 100.0);
        let mut rs = RationalResampler::new(&proto, 4, 1);
        let mut input = vec![0.0f64; 4096];
        input[0] = 1.0;
        let mut out = Vec::new();
        rs.process(&input, &mut out);
        for (n, &y) in out.iter().enumerate().take(proto.len()) {
            assert!(
                (y - proto[n]).abs() < 1e-12,
                "impulse mismatch at {n}: {y} vs {}",
                proto[n]
            );
        }
    }

    fn sine_test(fs_in: f64, l: usize, m: usize, f0: f64, atten: f64) {
        let proto = design_upsampler(l, fs_in, 0.44 * fs_in, 0.5 * fs_in, atten);
        let gd = (proto.len() - 1) as f64 / 2.0;
        let mut rs = RationalResampler::new(&proto, l, m);
        let n_in = 16_384usize;
        let input: Vec<f64> = (0..n_in).map(|i| (2.0 * PI * f0 * i as f64 / fs_in).sin()).collect();
        let mut out = Vec::new();
        // Feed in uneven chunks to exercise streaming.
        let mut idx = 0;
        for chunk in [1usize, 7, 128, 1000, 4096, 11152] {
            let end = (idx + chunk).min(n_in);
            rs.process(&input[idx..end], &mut out);
            idx = end;
        }
        rs.process(&input[idx..], &mut out);
        // Compare against the ideal delayed sine, away from edges.
        let start = (2.0 * gd / m as f64) as usize;
        let end = out.len() - (2.0 * gd / m as f64) as usize - 2;
        let mut err_acc = 0.0;
        let mut count = 0;
        for n in start..end {
            // Output n corresponds to input time (n*m - gd) / l samples.
            let tin = (n as f64 * m as f64 - gd) / l as f64;
            let ideal = (2.0 * PI * f0 * tin / fs_in).sin();
            err_acc += (out[n] - ideal) * (out[n] - ideal);
            count += 1;
        }
        let rms = (err_acc / count as f64).sqrt();
        assert!(rms < 2e-5, "rms err {rms} for l={l} m={m}");
        let expect = (n_in * l) as f64 / m as f64;
        assert!(
            (out.len() as f64 - expect).abs() <= 1.0,
            "len {} vs {expect}",
            out.len()
        );
    }

    #[test]
    fn integer_upsample_8x() {
        sine_test(44_100.0, 8, 1, 1_000.0, 140.0);
    }

    #[test]
    fn rational_48k_to_352k8() {
        sine_test(48_000.0, 147, 20, 1_000.0, 140.0);
    }

    #[test]
    fn rational_decimating_384k_to_352k8() {
        sine_test(384_000.0, 147, 160, 10_000.0, 140.0);
    }

    #[test]
    fn conditioner_passthrough_filter() {
        // L = M = 1: plain streaming FIR.
        let proto = design_upsampler(1, 352_800.0, 100_000.0, 120_000.0, 120.0);
        let mut rs = RationalResampler::new(&proto, 1, 1);
        let mut out = Vec::new();
        let input: Vec<f64> = (0..8192).map(|i| (2.0 * PI * 1_000.0 * i as f64 / 352_800.0).sin()).collect();
        rs.process(&input, &mut out);
        assert_eq!(out.len(), 8192);
        let gd = (proto.len() - 1) / 2;
        for n in (2 * gd)..(out.len() - 2 * gd) {
            let ideal = (2.0 * PI * 1_000.0 * (n - gd) as f64 / 352_800.0).sin();
            assert!((out[n] - ideal).abs() < 1e-4);
        }
    }
}
