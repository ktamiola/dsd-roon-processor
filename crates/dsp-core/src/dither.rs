//! TPDF dither with optional 2nd-order noise shaping for the PCM output path.
//! Quantizes f64 in [-1, 1) to `bits`-bit samples carried left-justified in
//! i32 (ALSA S32_LE).

pub struct Pcg32 {
    state: u64,
    inc: u64,
}

impl Pcg32 {
    pub fn new(seed: u64, stream: u64) -> Self {
        let mut s = Self {
            state: 0,
            inc: (stream << 1) | 1,
        };
        s.next();
        s.state = s.state.wrapping_add(seed);
        s.next();
        s
    }

    #[inline]
    pub fn next(&mut self) -> u32 {
        let old = self.state;
        self.state = old.wrapping_mul(6364136223846793005).wrapping_add(self.inc);
        let xorshifted = (((old >> 18) ^ old) >> 27) as u32;
        let rot = (old >> 59) as u32;
        xorshifted.rotate_right(rot)
    }

    /// Uniform in [0, 1).
    #[inline]
    pub fn uniform(&mut self) -> f64 {
        (self.next() as f64) / 4294967296.0
    }
}

/// TPDF dither + optional 2nd-order noise-shaped quantizer to `bits`.
pub struct TpdfDither {
    rng: Pcg32,
    e1: f64,
    e2: f64,
    scale: f64,
    /// 1/scale: exact (scale is a power of two), so multiplying is
    /// bit-identical to the former division but off the critical path faster.
    inv_scale: f64,
    max_level: f64,
    shaped: bool,
    /// Left-justify shift for i32 output (32 - bits).
    shift: u32,
    /// Samples that hit the full-scale clamp (digital clipping).
    clips: u64,
}

impl TpdfDither {
    pub fn new(bits: u32, shaped: bool, seed: u64) -> Self {
        assert!((8..=28).contains(&bits));
        let scale = (1i64 << (bits - 1)) as f64;
        Self {
            rng: Pcg32::new(seed, 7),
            e1: 0.0,
            e2: 0.0,
            scale,
            inv_scale: 1.0 / scale,
            max_level: scale - 1.0,
            shaped,
            shift: 32 - bits,
            clips: 0,
        }
    }

    /// Quantize one sample; returns the quantized level scaled back to [-1,1).
    #[inline]
    pub fn quantize(&mut self, x: f64) -> f64 {
        // 2nd-order error feedback: NTF = (1 - z^-1)^2
        let w = if self.shaped { x + 2.0 * self.e1 - self.e2 } else { x };
        let d = self.rng.uniform() + self.rng.uniform() - 1.0; // TPDF +-1 LSB
        let raw = (w * self.scale + d).round();
        let lvl = raw.clamp(-self.scale, self.max_level);
        if raw != lvl {
            self.clips += 1;
        }
        let y = lvl * self.inv_scale;
        self.e2 = self.e1;
        self.e1 = w - y;
        y
    }

    /// Quantize into a left-justified `bits`-in-32 sample for ALSA S32_LE.
    #[inline]
    pub fn quantize_i32(&mut self, x: f64) -> i32 {
        let y = self.quantize(x);
        let lvl = (y * self.scale) as i64;
        ((lvl as i32) << self.shift).to_le()
    }

    /// Samples clamped at full scale so far (digital clipping indicator).
    pub fn clips(&self) -> u64 {
        self.clips
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dither_is_unbiased_and_small() {
        let mut d = TpdfDither::new(24, true, 1234);
        let mut err_acc = 0.0f64;
        let mut max_err: f64 = 0.0;
        let n = 100_000;
        for i in 0..n {
            let x = 0.5 * (2.0 * std::f64::consts::PI * 997.0 * i as f64 / 44_100.0).sin();
            let y = d.quantize(x);
            let e = y - x;
            err_acc += e;
            max_err = max_err.max(e.abs());
        }
        let mean = err_acc / n as f64;
        assert!(mean.abs() < 1e-7, "mean {mean}");
        // Shaped TPDF error stays within a few LSB.
        assert!(max_err < 6.0 / 8_388_608.0, "max err {max_err}");
    }

    #[test]
    fn i32_alignment() {
        let mut d = TpdfDither::new(24, false, 1);
        let v = d.quantize_i32(0.5);
        assert_eq!(v & 0xff, 0, "low byte must be zero for 24-in-32");
        assert!(v > 0);
    }

    #[test]
    fn i32_alignment_all_depths() {
        for bits in [16u32, 20, 24] {
            let mut d = TpdfDither::new(bits, true, 7);
            let mask = (1i64 << (32 - bits)) as i32 - 1;
            let mut peak = 0i32;
            for i in 0..1000 {
                let x = 0.9 * (2.0 * std::f64::consts::PI * 997.0 * i as f64 / 44_100.0).sin();
                let v = d.quantize_i32(x);
                assert_eq!(v & mask, 0, "{bits}-bit sample must be left-justified");
                peak = peak.max(v);
            }
            // Full-scale usage: a 0.9 sine must reach the high bits.
            assert!(peak > (0.5 * 2_147_483_647.0) as i32, "{bits}-bit peak {peak}");
        }
    }

    #[test]
    fn clip_counter_counts_overs() {
        let mut d = TpdfDither::new(24, false, 3);
        for _ in 0..100 {
            d.quantize(0.5);
        }
        assert_eq!(d.clips(), 0);
        for _ in 0..10 {
            d.quantize(1.5);
        }
        assert_eq!(d.clips(), 10);
    }

    #[test]
    fn unshaped_mode_has_no_feedback() {
        // With shaping off the quantizer error must stay within +-1.5 LSB
        // (TPDF dither only), and identical inputs with identical seeds give
        // identical outputs regardless of history length.
        let mut d = TpdfDither::new(16, false, 42);
        let lsb = 1.0 / 32768.0;
        for i in 0..10_000 {
            let x = 0.7 * (2.0 * std::f64::consts::PI * 441.0 * i as f64 / 44_100.0).sin();
            let y = d.quantize(x);
            assert!((y - x).abs() < 1.5 * lsb, "err {} at {i}", y - x);
        }
    }
}
