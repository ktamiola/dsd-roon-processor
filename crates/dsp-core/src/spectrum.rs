//! Spectrum analysis used by `dsd-tool analyze` and the verification tests.

use realfft::RealFftPlanner;

/// Convert packed DSD bytes (MSB-first) to +-1.0 samples.
pub fn dsd_bits_to_f64(bytes: &[u8]) -> Vec<f64> {
    let mut out = Vec::with_capacity(bytes.len() * 8);
    for &b in bytes {
        for i in (0..8).rev() {
            out.push(if (b >> i) & 1 == 1 { 1.0 } else { -1.0 });
        }
    }
    out
}

/// Decimate to approximately 88.2 kHz with a -180 dB Kaiser polyphase filter
/// (time domain, so no circular-FFT edge splatter), trimming the filter edge
/// transients. Returns (samples, new_fs).
pub fn decimate_for_analysis(x: &[f64], fs: f64) -> (Vec<f64>, f64) {
    let m = (fs / 88_200.0).round() as usize;
    if m <= 1 {
        return (x.to_vec(), fs);
    }
    let proto = crate::filter_design::design_upsampler(1, fs, 35_000.0, 44_100.0, 180.0);
    let mut rs = crate::fir::RationalResampler::new(&proto, 1, m);
    let mut out = Vec::with_capacity(x.len() / m + 8);
    rs.process(x, &mut out);
    let trim = 8192.min(out.len() / 8);
    let body: Vec<f64> = out[trim..out.len() - trim].to_vec();
    (body, fs / m as f64)
}

pub struct PowerSpectrum {
    /// Bin power, linear, normalized so that a full-scale sine reads ~1.0
    /// summed over its bins.
    pub power: Vec<f64>,
    pub bin_hz: f64,
    pub enbw_bins: f64,
}

/// Averaged (Welch) power spectrum with a Hann window.
pub fn welch(x: &[f64], fs: f64, seg_len: usize) -> PowerSpectrum {
    assert!(seg_len.is_power_of_two());
    let mut planner = RealFftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(seg_len);
    let hop = seg_len / 2;
    let window: Vec<f64> = (0..seg_len)
        .map(|i| {
            let w = std::f64::consts::PI * i as f64 / seg_len as f64;
            let s = w.sin();
            s * s
        })
        .collect();
    let coh_gain: f64 = window.iter().sum::<f64>() / seg_len as f64; // 0.5
    let mut power = vec![0.0f64; seg_len / 2 + 1];
    let mut buf = fft.make_input_vec();
    let mut spec = fft.make_output_vec();
    let mut scratch = fft.make_scratch_vec();
    let mut segments = 0usize;
    let mut pos = 0usize;
    while pos + seg_len <= x.len() {
        for (b, (xv, wv)) in buf.iter_mut().zip(x[pos..].iter().zip(window.iter())) {
            *b = xv * wv;
        }
        fft.process_with_scratch(&mut buf, &mut spec, &mut scratch).unwrap();
        for (p, s) in power.iter_mut().zip(spec.iter()) {
            *p += s.norm_sqr();
        }
        segments += 1;
        pos += hop;
    }
    assert!(segments > 0, "signal shorter than segment");
    // Normalization so that summing main-lobe bins of a sine of amplitude A
    // reads A^2 (i.e. 0 dB for a full-scale sine) and summing noise bins reads
    // noise power relative to the full-scale sine power. Both carry the same
    // combined ENBW / reference factor of 0.75 for a Hann window.
    let norm = (seg_len as f64 * coh_gain / 2.0).powi(2) * 2.0 * 0.75;
    for p in power.iter_mut() {
        *p /= norm * segments as f64;
    }
    // Hann ENBW = 1.5 bins.
    PowerSpectrum {
        power,
        bin_hz: fs / seg_len as f64,
        enbw_bins: 1.5,
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ToneAnalysis {
    pub signal_db: f64,
    pub noise_db: f64,
    pub snr_db: f64,
    pub band: (f64, f64),
    pub spurs: Vec<(f64, f64)>,
    pub thd_db: Option<f64>,
}

/// Least-squares fit of cos/sin/DC at a known frequency (exact over any
/// window length, unlike a naive correlation which is biased by
/// O(1/(N sin w)) for non-integer cycle counts). Returns (a_cos, b_sin).
fn fit_tone(x: &[f64], fs: f64, f0: f64) -> (f64, f64) {
    let w = 2.0 * std::f64::consts::PI * f0 / fs;
    let n = x.len() as f64;
    let (mut scc, mut sss, mut scs, mut sc, mut ss) = (0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64);
    let (mut rc, mut rs, mut r1) = (0.0f64, 0.0f64, 0.0f64);
    for (i, &v) in x.iter().enumerate() {
        let p = w * i as f64;
        let (si, co) = p.sin_cos();
        scc += co * co;
        sss += si * si;
        scs += co * si;
        sc += co;
        ss += si;
        rc += v * co;
        rs += v * si;
        r1 += v;
    }
    // Solve [scc scs sc; scs sss ss; sc ss n] [a b d]^T = [rc rs r1]^T.
    let m = [[scc, scs, sc], [scs, sss, ss], [sc, ss, n]];
    let det = |m: &[[f64; 3]; 3]| -> f64 {
        m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
            - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
            + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
    };
    let d0 = det(&m);
    if d0.abs() < 1e-9 {
        return (2.0 * rc / n, 2.0 * rs / n);
    }
    let mut ma = m;
    ma[0][0] = rc;
    ma[1][0] = rs;
    ma[2][0] = r1;
    let mut mb = m;
    mb[0][1] = rc;
    mb[1][1] = rs;
    mb[2][1] = r1;
    (det(&ma) / d0, det(&mb) / d0)
}

/// Analyze a tone at `f0` within `band`. High-rate signals (DSD streams) are
/// first decimated to 88.2 kHz with a -180 dB polyphase filter: without this,
/// the huge out-of-band shaped noise floors both the least-squares tone fit
/// (through the 6 dB/octave Dirichlet skirt of the implicit rectangular
/// window) and the Welch bins (through the Hann skirt). The tone and its low
/// harmonics are then removed coherently and the residual measured. Powers in
/// dB relative to a full-scale sine.
pub fn analyze_tone(x: &[f64], fs: f64, f0: f64, band: (f64, f64), seg_len: usize) -> ToneAnalysis {
    let (mut resid, fs) = decimate_for_analysis(x, fs);
    let seg_len = seg_len.min(1 << 13);

    // Subtract the fundamental and harmonics coherently.
    let (a1, b1) = fit_tone(&resid, fs, f0);
    let amp = (a1 * a1 + b1 * b1).sqrt();
    let mut thd_power = 0.0f64;
    let mut h = 1.0f64;
    while h * f0 < band.1 * 1.4 && h <= 5.0 {
        let (a, b) = if h == 1.0 {
            (a1, b1)
        } else {
            fit_tone(&resid, fs, h * f0)
        };
        if h > 1.0 {
            thd_power += (a * a + b * b) / amp.max(1e-30).powi(2);
        }
        let w = 2.0 * std::f64::consts::PI * h * f0 / fs;
        for (n, v) in resid.iter_mut().enumerate() {
            let p = w * n as f64;
            *v -= a * p.cos() + b * p.sin();
        }
        h += 1.0;
    }
    let mean = resid.iter().sum::<f64>() / resid.len() as f64;
    resid.iter_mut().for_each(|v| *v -= mean);

    let ps = welch(&resid, fs, seg_len);
    let lo = ((band.0 / ps.bin_hz).round() as usize).max(1);
    let hi = ((band.1 / ps.bin_hz).round() as usize).min(ps.power.len() - 1);
    let noise: f64 = ps.power[lo..=hi].iter().sum();

    // Spurs: strongest 5 bins well above the band median (residual spectrum).
    let mut band_power: Vec<(usize, f64)> = (lo..=hi).map(|i| (i, ps.power[i])).collect();
    band_power.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
    let median = band_power.get(band_power.len() / 2).map(|x| x.1).unwrap_or(1e-30);
    let mut spurs: Vec<(f64, f64)> = Vec::new();
    for &(i, p) in band_power.iter().take(5) {
        if p > median * 100.0 {
            spurs.push((i as f64 * ps.bin_hz, 10.0 * p.max(1e-300).log10()));
        }
    }

    let signal_db = 20.0 * amp.max(1e-300).log10();
    let noise_db = 10.0 * noise.max(1e-300).log10();
    ToneAnalysis {
        signal_db,
        noise_db,
        snr_db: signal_db - noise_db,
        band,
        spurs,
        thd_db: if thd_power > 0.0 {
            Some(10.0 * thd_power.log10())
        } else {
            None
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tone_snr_of_clean_sine_with_noise() {
        let fs = 44_100.0;
        let n = 1 << 18;
        let mut seed = 7u64;
        let mut rngf = move || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
        };
        // -60 dB white noise over full band -> in 20..20k the SNR vs FS sine
        // is known analytically: noise power = (1e-3)^2/3 * (band fraction).
        let x: Vec<f64> = (0..n)
            .map(|i| {
                (2.0 * std::f64::consts::PI * 1_000.0 * i as f64 / fs).sin() * 0.5
                    + rngf() * 1e-3
            })
            .collect();
        let a = analyze_tone(&x, fs, 1_000.0, (20.0, 20_000.0), 1 << 14);
        // Signal: 0.5 amplitude -> -6.02 dB
        assert!((a.signal_db + 6.02).abs() < 0.1, "signal {}", a.signal_db);
        // Noise: var = 1e-6/3 total, fraction of band = (20000-20)/22050.
        let expect_noise = 10.0 * ((1e-6 / 3.0) * (19_980.0 / 22_050.0) / 0.5f64).log10();
        assert!(
            (a.noise_db - expect_noise).abs() < 1.0,
            "noise {} vs {}",
            a.noise_db,
            expect_noise
        );
    }

    #[test]
    fn dsd_bit_expansion() {
        let v = dsd_bits_to_f64(&[0b1010_0000]);
        assert_eq!(&v[..4], &[1.0, -1.0, 1.0, -1.0]);
        assert_eq!(v.len(), 8);
    }
}
