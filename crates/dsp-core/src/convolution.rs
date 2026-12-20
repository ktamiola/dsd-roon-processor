//! Uniformly partitioned FFT convolution (overlap-save with a frequency-domain
//! delay line). Used for room-correction FIR filters.

use realfft::num_complex::Complex;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use std::sync::Arc;

pub struct PartitionedConvolver {
    block: usize,
    parts: usize,
    fwd: Arc<dyn RealToComplex<f64>>,
    inv: Arc<dyn ComplexToReal<f64>>,
    /// Filter partition spectra, parts x (block+1) bins.
    h: Vec<Vec<Complex<f64>>>,
    /// Frequency-domain delay line: ring of input spectra.
    fdl: Vec<Vec<Complex<f64>>>,
    fdl_pos: usize,
    /// Time-domain input window [prev | cur], length 2*block.
    window: Vec<f64>,
    acc: Vec<Complex<f64>>,
    time_out: Vec<f64>,
    fft_scratch_f: Vec<Complex<f64>>,
    fft_scratch_i: Vec<Complex<f64>>,
    spec_in: Vec<Complex<f64>>,
}

impl PartitionedConvolver {
    pub fn new(ir: &[f64], block: usize) -> Self {
        assert!(block.is_power_of_two());
        let parts = ir.len().div_ceil(block).max(1);
        let mut planner = RealFftPlanner::<f64>::new();
        let fwd = planner.plan_fft_forward(2 * block);
        let inv = planner.plan_fft_inverse(2 * block);
        let bins = block + 1;

        let mut h = Vec::with_capacity(parts);
        let mut tbuf = fwd.make_input_vec();
        for p in 0..parts {
            tbuf.iter_mut().for_each(|x| *x = 0.0);
            let seg = &ir[p * block..ir.len().min((p + 1) * block)];
            tbuf[..seg.len()].copy_from_slice(seg);
            let mut spec = fwd.make_output_vec();
            let mut scratch = fwd.make_scratch_vec();
            fwd.process_with_scratch(&mut tbuf, &mut spec, &mut scratch)
                .expect("fft");
            h.push(spec);
        }
        let fdl = (0..parts).map(|_| vec![Complex::new(0.0, 0.0); bins]).collect();
        let fft_scratch_f = fwd.make_scratch_vec();
        let fft_scratch_i = inv.make_scratch_vec();
        Self {
            block,
            parts,
            h,
            fdl,
            fdl_pos: 0,
            window: vec![0.0; 2 * block],
            acc: vec![Complex::new(0.0, 0.0); bins],
            time_out: vec![0.0; 2 * block],
            spec_in: vec![Complex::new(0.0, 0.0); bins],
            fwd,
            inv,
            fft_scratch_f,
            fft_scratch_i,
        }
    }

    pub fn block(&self) -> usize {
        self.block
    }
    pub fn partitions(&self) -> usize {
        self.parts
    }

    /// Process exactly one block in-place: `buf.len() == self.block`.
    pub fn process_block(&mut self, buf: &mut [f64]) {
        assert_eq!(buf.len(), self.block);
        let b = self.block;
        // Slide window: [prev | cur]
        self.window.copy_within(b..2 * b, 0);
        self.window[b..].copy_from_slice(buf);

        // FFT of the window into the FDL slot (newest).
        self.fdl_pos = (self.fdl_pos + self.parts - 1) % self.parts;
        let mut tin = std::mem::take(&mut self.time_out); // reuse as scratch
        tin.copy_from_slice(&self.window);
        self.fwd
            .process_with_scratch(&mut tin, &mut self.spec_in, &mut self.fft_scratch_f)
            .expect("fft");
        self.time_out = tin;
        self.fdl[self.fdl_pos].copy_from_slice(&self.spec_in);

        // Multiply-accumulate across partitions.
        for a in self.acc.iter_mut() {
            *a = Complex::new(0.0, 0.0);
        }
        for p in 0..self.parts {
            let x = &self.fdl[(self.fdl_pos + p) % self.parts];
            let hp = &self.h[p];
            for ((a, xv), hv) in self.acc.iter_mut().zip(x.iter()).zip(hp.iter()) {
                *a += xv * hv;
            }
        }
        let mut spec = std::mem::take(&mut self.spec_in);
        spec.copy_from_slice(&self.acc);
        self.inv
            .process_with_scratch(&mut spec, &mut self.time_out, &mut self.fft_scratch_i)
            .expect("ifft");
        self.spec_in = spec;
        // Overlap-save: keep the second half, normalize.
        let scale = 1.0 / (2.0 * b as f64);
        for (dst, src) in buf.iter_mut().zip(self.time_out[b..].iter()) {
            *dst = src * scale;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn direct_conv(x: &[f64], h: &[f64]) -> Vec<f64> {
        let mut y = vec![0.0; x.len()];
        for n in 0..x.len() {
            let kmax = h.len().min(n + 1);
            let mut acc = 0.0;
            for k in 0..kmax {
                acc += h[k] * x[n - k];
            }
            y[n] = acc;
        }
        y
    }

    fn lcg(seed: &mut u64) -> f64 {
        *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((*seed >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
    }

    #[test]
    fn matches_direct_convolution() {
        let block = 256;
        let mut seed = 42u64;
        let ir: Vec<f64> = (0..900).map(|_| lcg(&mut seed) * 0.1).collect(); // 3.5 partitions
        let x: Vec<f64> = (0..block * 10).map(|_| lcg(&mut seed)).collect();
        let want = direct_conv(&x, &ir);

        let mut conv = PartitionedConvolver::new(&ir, block);
        assert_eq!(conv.partitions(), 4);
        let mut got = Vec::new();
        for chunk in x.chunks(block) {
            let mut b = chunk.to_vec();
            conv.process_block(&mut b);
            got.extend_from_slice(&b);
        }
        let peak = want.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        for (i, (g, w)) in got.iter().zip(want.iter()).enumerate() {
            assert!((g - w).abs() < 1e-10 * peak.max(1.0), "mismatch at {i}: {g} vs {w}");
        }
    }
}
