//! RBJ cookbook biquads for REW parametric EQ, direct form II transposed.

use std::f64::consts::PI;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BiquadCoeffs {
    pub b0: f64,
    pub b1: f64,
    pub b2: f64,
    pub a1: f64,
    pub a2: f64,
}

impl BiquadCoeffs {
    pub fn peaking(fs: f64, fc: f64, gain_db: f64, q: f64) -> Self {
        let a = 10.0f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * fc / fs;
        let alpha = w0.sin() / (2.0 * q);
        let cosw = w0.cos();
        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * cosw;
        let b2 = 1.0 - alpha * a;
        let a0 = 1.0 + alpha / a;
        let a1 = -2.0 * cosw;
        let a2 = 1.0 - alpha / a;
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        }
    }

    pub fn low_shelf(fs: f64, fc: f64, gain_db: f64, q: f64) -> Self {
        let a = 10.0f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * fc / fs;
        let cosw = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
        let b0 = a * ((a + 1.0) - (a - 1.0) * cosw + two_sqrt_a_alpha);
        let b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cosw);
        let b2 = a * ((a + 1.0) - (a - 1.0) * cosw - two_sqrt_a_alpha);
        let a0 = (a + 1.0) + (a - 1.0) * cosw + two_sqrt_a_alpha;
        let a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cosw);
        let a2 = (a + 1.0) + (a - 1.0) * cosw - two_sqrt_a_alpha;
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        }
    }

    pub fn high_shelf(fs: f64, fc: f64, gain_db: f64, q: f64) -> Self {
        let a = 10.0f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * fc / fs;
        let cosw = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
        let b0 = a * ((a + 1.0) + (a - 1.0) * cosw + two_sqrt_a_alpha);
        let b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cosw);
        let b2 = a * ((a + 1.0) + (a - 1.0) * cosw - two_sqrt_a_alpha);
        let a0 = (a + 1.0) - (a - 1.0) * cosw + two_sqrt_a_alpha;
        let a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cosw);
        let a2 = (a + 1.0) - (a - 1.0) * cosw - two_sqrt_a_alpha;
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        }
    }

    /// Magnitude response in dB at frequency f.
    pub fn magnitude_db(&self, fs: f64, f: f64) -> f64 {
        let w = 2.0 * PI * f / fs;
        let (c1, s1) = (w.cos(), w.sin());
        let (c2, s2) = ((2.0 * w).cos(), (2.0 * w).sin());
        let nr = self.b0 + self.b1 * c1 + self.b2 * c2;
        let ni = -(self.b1 * s1 + self.b2 * s2);
        let dr = 1.0 + self.a1 * c1 + self.a2 * c2;
        let di = -(self.a1 * s1 + self.a2 * s2);
        10.0 * ((nr * nr + ni * ni) / (dr * dr + di * di)).max(1e-300).log10()
    }
}

#[derive(Debug, Clone, Default)]
pub struct BiquadChain {
    coeffs: Vec<BiquadCoeffs>,
    state: Vec<(f64, f64)>,
}

impl BiquadChain {
    pub fn new(coeffs: Vec<BiquadCoeffs>) -> Self {
        let state = vec![(0.0, 0.0); coeffs.len()];
        Self { coeffs, state }
    }

    pub fn is_empty(&self) -> bool {
        self.coeffs.is_empty()
    }

    pub fn coeffs(&self) -> &[BiquadCoeffs] {
        &self.coeffs
    }

    pub fn process_inplace(&mut self, buf: &mut [f64]) {
        for (c, st) in self.coeffs.iter().zip(self.state.iter_mut()) {
            let (mut s1, mut s2) = *st;
            for x in buf.iter_mut() {
                let xin = *x;
                let y = c.b0 * xin + s1;
                s1 = c.b1 * xin - c.a1 * y + s2;
                s2 = c.b2 * xin - c.a2 * y;
                *x = y;
            }
            *st = (s1, s2);
        }
    }

    pub fn magnitude_db(&self, fs: f64, f: f64) -> f64 {
        self.coeffs.iter().map(|c| c.magnitude_db(fs, f)).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peaking_gain_at_fc() {
        let c = BiquadCoeffs::peaking(48_000.0, 1_000.0, -4.5, 4.0);
        assert!((c.magnitude_db(48_000.0, 1_000.0) + 4.5).abs() < 1e-9);
        assert!(c.magnitude_db(48_000.0, 20.0).abs() < 0.05);
        assert!(c.magnitude_db(48_000.0, 20_000.0).abs() < 0.05);
    }

    #[test]
    fn shelf_gains() {
        let ls = BiquadCoeffs::low_shelf(44_100.0, 100.0, 3.0, 0.707);
        assert!((ls.magnitude_db(44_100.0, 5.0) - 3.0).abs() < 0.05);
        assert!(ls.magnitude_db(44_100.0, 10_000.0).abs() < 0.05);
        let hs = BiquadCoeffs::high_shelf(44_100.0, 8_000.0, -2.0, 0.707);
        assert!((hs.magnitude_db(44_100.0, 20_000.0) + 2.0).abs() < 0.1);
        assert!(hs.magnitude_db(44_100.0, 50.0).abs() < 0.05);
    }

    #[test]
    fn chain_filters_signal() {
        let mut ch = BiquadChain::new(vec![BiquadCoeffs::peaking(48_000.0, 1_000.0, -12.0, 8.0)]);
        let mut buf: Vec<f64> = (0..48_000)
            .map(|i| (2.0 * std::f64::consts::PI * 1_000.0 * i as f64 / 48_000.0).sin())
            .collect();
        ch.process_inplace(&mut buf);
        let rms: f64 = (buf[24_000..40_000].iter().map(|x| x * x).sum::<f64>() / 16_000.0).sqrt();
        let expect = 10.0f64.powf(-12.0 / 20.0) / 2.0f64.sqrt();
        assert!((rms - expect).abs() / expect < 0.02, "rms {rms} vs {expect}");
    }
}
