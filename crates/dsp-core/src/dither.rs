//! TPDF dither with 2nd-order noise shaping for the PCM output path.
//! Quantizes f64 in [-1, 1) to 24-bit samples carried left-justified in i32.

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

/// TPDF dither + 2nd-order noise-shaped quantizer to `bits` (default 24).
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
        }
    }

    /// Quantize one sample; returns the quantized level scaled back to [-1,1).
    #[inline]
    pub fn quantize(&mut self, x: f64) -> f64 {
        // 2nd-order error feedback: NTF = (1 - z^-1)^2
        let w = if self.shaped { x + 2.0 * self.e1 - self.e2 } else { x };
        let d = self.rng.uniform() + self.rng.uniform() - 1.0; // TPDF +-1 LSB
        let lvl = (w * self.scale + d).round().clamp(-self.scale, self.max_level);
        let y = lvl * self.inv_scale;
        self.e2 = self.e1;
        self.e1 = w - y;
        y
    }

    /// Quantize into a left-justified 24-in-32 sample for ALSA S32_LE.
    #[inline]
    pub fn quantize_i32(&mut self, x: f64) -> i32 {
        let y = self.quantize(x);
        let lvl = (y * self.scale) as i64;
        ((lvl as i32) << 8).to_le() // 24-bit left-justified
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
}
