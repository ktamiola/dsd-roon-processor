//! FIR design: Kaiser-windowed sinc prototypes, halfband interpolation filters,
//! and a cepstral minimum-phase transform.

use std::f64::consts::PI;

/// Modified Bessel function of the first kind, order zero (series expansion).
pub fn i0(x: f64) -> f64 {
    let mut sum = 1.0f64;
    let mut term = 1.0f64;
    let half_x = x / 2.0;
    for k in 1..64 {
        term *= (half_x / k as f64) * (half_x / k as f64);
        sum += term;
        if term < sum * 1e-21 {
            break;
        }
    }
    sum
}

/// Kaiser window beta for a given stopband attenuation in dB.
pub fn kaiser_beta(atten_db: f64) -> f64 {
    if atten_db > 50.0 {
        0.1102 * (atten_db - 8.7)
    } else if atten_db >= 21.0 {
        0.5842 * (atten_db - 21.0).powf(0.4) + 0.07886 * (atten_db - 21.0)
    } else {
        0.0
    }
}

/// Estimated Kaiser filter length for attenuation `atten_db` and a
/// transition width `delta_f_hz` at sampling rate `fs_hz`.
pub fn kaiser_length(atten_db: f64, delta_f_hz: f64, fs_hz: f64) -> usize {
    let delta_omega = 2.0 * PI * delta_f_hz / fs_hz;
    let n = (atten_db - 7.95) / (2.285 * delta_omega);
    n.ceil() as usize + 1
}

/// Windowed-sinc lowpass. `fc_norm` is the cutoff in cycles/sample (0..0.5),
/// placed at the middle of the transition band. DC gain is normalized to 1.
pub fn lowpass_kaiser(num_taps: usize, fc_norm: f64, beta: f64) -> Vec<f64> {
    assert!(num_taps >= 3);
    let c = (num_taps - 1) as f64 / 2.0;
    let denom = i0(beta);
    let mut taps = Vec::with_capacity(num_taps);
    for n in 0..num_taps {
        let t = n as f64 - c;
        let sinc = if t.abs() < 1e-12 {
            2.0 * fc_norm
        } else {
            (2.0 * PI * fc_norm * t).sin() / (PI * t)
        };
        let r = 2.0 * n as f64 / (num_taps - 1) as f64 - 1.0;
        let w = i0(beta * (1.0 - r * r).max(0.0).sqrt()) / denom;
        taps.push(sinc * w);
    }
    let dc: f64 = taps.iter().sum();
    for t in taps.iter_mut() {
        *t /= dc;
    }
    taps
}

/// Design the stage-1 interpolation prototype for upsampling by `l`.
/// The filter runs at the virtual rate `fs_in * l`; passband and stopband are
/// given in Hz. Gain `l` is baked in (zero-stuffing compensation).
/// Length is rounded up to a multiple of `2*l` (plus one) so the polyphase
/// decomposition is even and the group delay is an integer number of
/// virtual-rate samples.
pub fn design_upsampler(l: usize, fs_in: f64, pass_hz: f64, stop_hz: f64, atten_db: f64) -> Vec<f64> {
    let fs_virtual = fs_in * l as f64;
    let beta = kaiser_beta(atten_db);
    let mut n = kaiser_length(atten_db, stop_hz - pass_hz, fs_virtual);
    // Round to a multiple of 2l + 1 taps (odd length, symmetric).
    let two_l = 2 * l.max(1);
    n = n.div_ceil(two_l) * two_l + 1;
    let fc = (pass_hz + stop_hz) / 2.0 / fs_virtual;
    let mut taps = lowpass_kaiser(n, fc, beta);
    for t in taps.iter_mut() {
        *t *= l as f64;
    }
    taps
}

/// Halfband interpolation filter (for 2x upsampling), length `n` with
/// n % 4 == 3. Every second tap away from the center is exactly zero and the
/// center tap is exactly 1.0 after the 2x interpolation gain.
pub fn halfband(n: usize, beta: f64) -> Vec<f64> {
    assert!(n % 4 == 3, "halfband length must be 3 mod 4");
    let c = (n - 1) / 2;
    let denom = i0(beta);
    let mut taps = vec![0.0; n];
    for (i, tap) in taps.iter_mut().enumerate() {
        let t = i as f64 - c as f64;
        let sinc = if t.abs() < 1e-12 {
            0.5
        } else {
            (0.5 * PI * t).sin() / (PI * t)
        };
        let r = 2.0 * i as f64 / (n - 1) as f64 - 1.0;
        let w = i0(beta * (1.0 - r * r).max(0.0).sqrt()) / denom;
        *tap = sinc * w;
    }
    // Force the structural zeros and center exactly, then apply 2x gain.
    for (i, tap) in taps.iter_mut().enumerate() {
        let d = i as isize - c as isize;
        if d != 0 && d % 2 == 0 {
            *tap = 0.0;
        }
        *tap *= 2.0;
    }
    taps[c] = 1.0;
    taps
}

/// Complex frequency response of an FIR at normalized frequency f (cycles/sample).
pub fn freqz(taps: &[f64], f_norm: f64) -> (f64, f64) {
    let w = 2.0 * PI * f_norm;
    let mut re = 0.0;
    let mut im = 0.0;
    for (n, &t) in taps.iter().enumerate() {
        re += t * (w * n as f64).cos();
        im -= t * (w * n as f64).sin();
    }
    (re, im)
}

pub fn magnitude_db(taps: &[f64], f_norm: f64) -> f64 {
    let (re, im) = freqz(taps, f_norm);
    10.0 * (re * re + im * im).max(1e-300).log10()
}

/// Minimum-phase transform via the real cepstrum. Keeps the magnitude response
/// (floored at `floor_db`) and returns a filter of the same length.
pub fn minimum_phase(taps: &[f64], floor_db: f64) -> Vec<f64> {
    use rustfft::{num_complex::Complex, FftPlanner};
    let n_fft = (taps.len() * 8).next_power_of_two();
    let mut planner = FftPlanner::<f64>::new();
    let fwd = planner.plan_fft_forward(n_fft);
    let inv = planner.plan_fft_inverse(n_fft);

    let mut buf: Vec<Complex<f64>> = taps
        .iter()
        .map(|&t| Complex::new(t, 0.0))
        .chain(std::iter::repeat(Complex::new(0.0, 0.0)))
        .take(n_fft)
        .collect();
    fwd.process(&mut buf);

    let floor = 10.0f64.powf(floor_db / 20.0);
    // log|H|
    let mut cep: Vec<Complex<f64>> = buf
        .iter()
        .map(|c| Complex::new(c.norm().max(floor).ln(), 0.0))
        .collect();
    inv.process(&mut cep);
    for c in cep.iter_mut() {
        *c /= n_fft as f64;
    }
    // Fold the cepstrum: keep c[0], double 1..n/2, zero the rest.
    let half = n_fft / 2;
    for (i, c) in cep.iter_mut().enumerate() {
        if i == 0 || i == half {
            // keep
        } else if i < half {
            *c *= 2.0;
        } else {
            *c = Complex::new(0.0, 0.0);
        }
    }
    fwd.process(&mut cep);
    let mut spec: Vec<Complex<f64>> = cep.iter().map(|c| c.exp()).collect();
    inv.process(&mut spec);
    let mut out: Vec<f64> = spec.iter().take(taps.len()).map(|c| c.re / n_fft as f64).collect();
    // Renormalize DC to match the original.
    let dc_orig: f64 = taps.iter().sum();
    let dc_new: f64 = out.iter().sum();
    if dc_new.abs() > 1e-12 {
        let g = dc_orig / dc_new;
        for t in out.iter_mut() {
            *t *= g;
        }
    }
    out
}

/// Styles for the stage-1 upsampler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FilterStyle {
    /// Steep linear phase: pass 0.966*nyq -> stop 1.0*nyq, 180 dB.
    SincLongLp,
    /// Apodizing linear phase: pass 0.904*nyq -> stop 0.98*nyq, 180 dB.
    ApodizingLp,
    /// Apodizing minimum phase (the Craven/Meridian recipe): stopband reached
    /// just below Nyquist nulls the source ADC's ringing, minimum phase has no
    /// pre-response of its own. 170 dB design.
    ApodizingMp,
    /// Minimum phase version of the steep filter, 170 dB design.
    Minphase,
    /// Short, low-ringing: pass 0.85*nyq -> stop 1.0*nyq, 120 dB.
    Short,
}

impl FilterStyle {
    pub const ALL: [FilterStyle; 5] = [
        FilterStyle::SincLongLp,
        FilterStyle::ApodizingLp,
        FilterStyle::ApodizingMp,
        FilterStyle::Minphase,
        FilterStyle::Short,
    ];

    pub fn id(&self) -> &'static str {
        match self {
            FilterStyle::SincLongLp => "sinc-long-lp",
            FilterStyle::ApodizingLp => "apodizing-lp",
            FilterStyle::ApodizingMp => "apodizing-mp",
            FilterStyle::Minphase => "minphase",
            FilterStyle::Short => "short",
        }
    }

    pub fn from_id(s: &str) -> Option<FilterStyle> {
        FilterStyle::ALL.iter().copied().find(|f| f.id() == s)
    }

    fn fractions(&self) -> (f64, f64, f64) {
        // (pass_frac, stop_frac, atten_db) relative to input Nyquist
        match self {
            FilterStyle::SincLongLp => (0.966, 1.0, 180.0),
            FilterStyle::ApodizingLp => (0.904, 0.98, 180.0),
            FilterStyle::ApodizingMp => (0.904, 0.98, 170.0),
            FilterStyle::Minphase => (0.966, 1.0, 170.0),
            FilterStyle::Short => (0.85, 1.0, 120.0),
        }
    }

    pub fn is_minimum_phase(&self) -> bool {
        matches!(self, FilterStyle::ApodizingMp | FilterStyle::Minphase)
    }

    /// Design the stage-1 prototype for a given input rate and L.
    /// Content is band-limited to ~100 kHz for very high input rates.
    pub fn design_stage1(&self, fs_in: f64, l: usize) -> Vec<f64> {
        let nyq = fs_in / 2.0;
        let (pass_frac, stop_frac, atten) = self.fractions();
        let (pass, stop) = if nyq <= 110_000.0 {
            (pass_frac * nyq, stop_frac * nyq)
        } else {
            (100_000.0, 120_000.0)
        };
        let taps = design_upsampler(l, fs_in, pass, stop, atten);
        if self.is_minimum_phase() {
            minimum_phase(&taps, -190.0)
        } else {
            taps
        }
    }
}

/// Half-band cascade specs: (length, beta). Designed for content <= ~110 kHz
/// with >= 180 dB image attenuation at each stage.
pub fn halfband_cascade_specs() -> [(usize, f64); 4] {
    let beta = kaiser_beta(180.0);
    [(67, beta), (35, beta), (31, beta), (27, beta)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kaiser_lowpass_meets_spec() {
        // 44.1k -> 352.8k steep filter
        let taps = design_upsampler(8, 44_100.0, 21_300.0, 22_050.0, 180.0);
        let fs_virtual = 352_800.0;
        // DC gain = l
        let dc: f64 = taps.iter().sum();
        assert!((dc - 8.0).abs() < 1e-9, "dc gain {dc}");
        // Passband ripple at a few points
        for f in [1_000.0, 10_000.0, 20_000.0, 21_000.0] {
            let db = magnitude_db(&taps, f / fs_virtual) - 20.0 * 8.0f64.log10();
            assert!(db.abs() < 0.01, "passband at {f}: {db} dB");
        }
        // Stopband
        for f in [22_500.0, 44_100.0, 100_000.0, 170_000.0] {
            let db = magnitude_db(&taps, f / fs_virtual) - 20.0 * 8.0f64.log10();
            assert!(db < -175.0, "stopband at {f}: {db} dB");
        }
    }

    #[test]
    fn halfband_structure_and_spec() {
        for (n, beta) in halfband_cascade_specs() {
            let taps = halfband(n, beta);
            let c = (n - 1) / 2;
            assert_eq!(taps[c], 1.0);
            for (i, &t) in taps.iter().enumerate() {
                let d = i as isize - c as isize;
                if d != 0 && d % 2 == 0 {
                    assert_eq!(t, 0.0, "structural zero at {i}");
                }
            }
            // DC gain 2 (interpolator), good attenuation at 0.5 - eps handled
            // by cascade analysis in halfband.rs tests.
            let dc: f64 = taps.iter().sum();
            assert!((dc - 2.0).abs() < 1e-6, "dc {dc} for n={n}");
        }
    }

    #[test]
    fn halfband_hb1_attenuation() {
        // HB1: 352.8k -> 705.6k, pass 110k, stop 242.8k
        let (n, beta) = halfband_cascade_specs()[0];
        let taps = halfband(n, beta);
        let fs_out = 705_600.0;
        for f in [250_000.0, 280_000.0, 352_800.0 - 1_000.0] {
            let db = magnitude_db(&taps, f / fs_out) - 20.0 * 2.0f64.log10();
            assert!(db < -170.0, "hb1 stop at {f}: {db}");
        }
        for f in [1_000.0, 50_000.0, 100_000.0] {
            let db = magnitude_db(&taps, f / fs_out) - 20.0 * 2.0f64.log10();
            assert!(db.abs() < 0.001, "hb1 pass at {f}: {db}");
        }
    }

    #[test]
    fn apodizing_mp_meets_spec() {
        // 44.1k -> 352.8k: flat through the audio band, stopband below the
        // source Nyquist, energy front-loaded (minimum phase, no pre-ring).
        let taps = FilterStyle::ApodizingMp.design_stage1(44_100.0, 8);
        let fs_virtual = 352_800.0;
        let ref_db = 20.0 * 8.0f64.log10();
        for f in [1_000.0, 10_000.0, 15_000.0, 18_000.0] {
            let db = magnitude_db(&taps, f / fs_virtual) - ref_db;
            assert!(db.abs() < 0.05, "passband at {f}: {db} dB");
        }
        // Apodizing: stopband reached before and at the source Nyquist.
        for f in [0.99 * 22_050.0, 22_050.0, 44_100.0, 100_000.0] {
            let db = magnitude_db(&taps, f / fs_virtual) - ref_db;
            assert!(db < -160.0, "stopband at {f}: {db} dB");
        }
        // Minimum phase: energy concentrated at the front.
        let n = taps.len();
        let head: f64 = taps[..n / 4].iter().map(|x| x * x).sum();
        let total: f64 = taps.iter().map(|x| x * x).sum();
        assert!(head / total > 0.9, "head energy {}", head / total);
        // And listed/roundtrips through its id.
        assert_eq!(FilterStyle::from_id("apodizing-mp"), Some(FilterStyle::ApodizingMp));
        assert_eq!(FilterStyle::ALL.len(), 5);
    }

    #[test]
    fn minimum_phase_preserves_magnitude() {
        let taps = design_upsampler(2, 44_100.0, 18_000.0, 22_050.0, 120.0);
        let mp = minimum_phase(&taps, -140.0);
        assert_eq!(mp.len(), taps.len());
        for f in [0.01, 0.05, 0.1, 0.18] {
            let a = magnitude_db(&taps, f);
            let b = magnitude_db(&mp, f);
            assert!((a - b).abs() < 0.1, "mag mismatch at {f}: {a} vs {b}");
        }
        // Energy concentrated at the front (minimum phase)
        let n = mp.len();
        let head: f64 = mp[..n / 4].iter().map(|x| x * x).sum();
        let total: f64 = mp.iter().map(|x| x * x).sum();
        assert!(head / total > 0.9, "head energy {}", head / total);
    }
}
