//! REW (Room EQ Wizard) import: parametric EQ text exports and FIR impulse
//! responses (WAV), with resampling to the session rate and automatic headroom.

use crate::biquad::{BiquadChain, BiquadCoeffs};
use crate::filter_design::design_upsampler;
use crate::fir::RationalResampler;
use crate::rates::ratio;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PeqKind {
    Peaking,
    LowShelf,
    HighShelf,
}

#[derive(Debug, Clone, Copy)]
pub struct PeqBand {
    pub kind: PeqKind,
    pub fc: f64,
    pub gain_db: f64,
    pub q: f64,
}

impl PeqBand {
    pub fn coeffs(&self, fs: f64) -> BiquadCoeffs {
        match self.kind {
            PeqKind::Peaking => BiquadCoeffs::peaking(fs, self.fc, self.gain_db, self.q),
            PeqKind::LowShelf => BiquadCoeffs::low_shelf(fs, self.fc, self.gain_db, self.q),
            PeqKind::HighShelf => BiquadCoeffs::high_shelf(fs, self.fc, self.gain_db, self.q),
        }
    }
}

/// Parse REW's generic parametric EQ text export. Lines look like:
///   Filter  1: ON  PK       Fc   52.5 Hz  Gain  -3.20 dB  Q  4.303
///   Filter  2: ON  LS       Fc   100 Hz   Gain   2.00 dB  Q  0.707
/// Unknown or disabled filter types are reported in `skipped`.
pub fn parse_peq_text(text: &str) -> (Vec<PeqBand>, Vec<String>) {
    let mut bands = Vec::new();
    let mut skipped = Vec::new();
    for line in text.lines() {
        let lt = line.trim();
        if !lt.starts_with("Filter") || !lt.contains(':') {
            continue;
        }
        let toks: Vec<&str> = lt.split_whitespace().collect();
        let on_idx = match toks.iter().position(|t| *t == "ON") {
            Some(i) => i,
            None => continue, // OFF or malformed
        };
        let kind_tok = toks.get(on_idx + 1).copied().unwrap_or("");
        let kind = match kind_tok {
            "PK" | "Modal" | "PEQ" => Some(PeqKind::Peaking),
            "LS" | "LSQ" | "LS6" | "LS12" => Some(PeqKind::LowShelf),
            "HS" | "HSQ" | "HS6" | "HS12" => Some(PeqKind::HighShelf),
            "None" => None,
            other => {
                skipped.push(format!("unsupported filter type {other}: {lt}"));
                None
            }
        };
        let Some(kind) = kind else { continue };
        let grab = |key: &str| -> Option<f64> {
            toks.iter()
                .position(|t| t.eq_ignore_ascii_case(key))
                .and_then(|i| toks.get(i + 1))
                .and_then(|v| v.trim_end_matches(',').parse::<f64>().ok())
        };
        let (fc, gain, q) = (grab("Fc"), grab("Gain"), grab("Q"));
        match (fc, gain) {
            (Some(fc), Some(gain_db)) => bands.push(PeqBand {
                kind,
                fc,
                gain_db,
                q: q.unwrap_or(0.707),
            }),
            _ => skipped.push(format!("could not parse: {lt}")),
        }
    }
    (bands, skipped)
}

/// Read a mono impulse response from a WAV file as f64.
pub fn read_ir_wav(path: &Path) -> anyhow::Result<(Vec<f64>, u32)> {
    let mut reader = hound::WavReader::open(path)?;
    let spec = reader.spec();
    anyhow::ensure!(spec.channels >= 1, "empty wav");
    let ch = spec.channels as usize;
    let mut out = Vec::with_capacity(reader.len() as usize / ch);
    match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Float, 32) => {
            for (i, s) in reader.samples::<f32>().enumerate() {
                if i % ch == 0 {
                    out.push(s? as f64);
                }
            }
        }
        (hound::SampleFormat::Int, bits) => {
            let scale = 1.0 / (1i64 << (bits - 1)) as f64;
            for (i, s) in reader.samples::<i32>().enumerate() {
                if i % ch == 0 {
                    out.push(s? as f64 * scale);
                }
            }
        }
        other => anyhow::bail!("unsupported wav format {other:?}"),
    }
    Ok((out, spec.sample_rate))
}

/// Resample an impulse response to `fs_to` (offline, high quality).
pub fn resample_ir(ir: &[f64], fs_from: u32, fs_to: u32) -> Vec<f64> {
    if fs_from == fs_to {
        return ir.to_vec();
    }
    let (l, m) = ratio(fs_from, fs_to);
    let nyq = (fs_from.min(fs_to) as f64) / 2.0;
    let proto = design_upsampler(l, fs_from as f64, 0.90 * nyq, 0.995 * nyq, 160.0);
    let mut rs = RationalResampler::new(&proto, l, m);
    let mut out = Vec::with_capacity(rs.max_out(ir.len()) + 64);
    rs.process(ir, &mut out);
    // Flush the filter tail.
    let flush = vec![0.0; proto.len() / l + m];
    rs.process(&flush, &mut out);
    // The resampled coefficients act as a filter at the new rate: sampling the
    // underlying continuous response at fs_to scales the discrete-time
    // frequency response by fs_to/fs_from, so compensate by m/l.
    let scale = m as f64 / l as f64;
    for v in out.iter_mut() {
        *v *= scale;
    }
    out
}

#[derive(Debug, Clone)]
pub struct RoomProfile {
    pub name: String,
    pub peq: Vec<PeqBand>,
    pub fir_l: Option<Vec<f64>>,
    pub fir_r: Option<Vec<f64>>,
    /// Negative gain (dB) that makes the worst-case boost unity, minus 1 dB.
    pub headroom_db: f64,
    pub notes: Vec<String>,
}

impl RoomProfile {
    pub fn bypass() -> Self {
        Self {
            name: "bypass".into(),
            peq: Vec::new(),
            fir_l: None,
            fir_r: None,
            headroom_db: 0.0,
            notes: Vec::new(),
        }
    }

    pub fn biquads(&self, fs: f64) -> Vec<BiquadCoeffs> {
        self.peq.iter().map(|b| b.coeffs(fs)).collect()
    }

    /// Peak combined magnitude across 10 Hz .. 0.45*fs, log-spaced.
    pub fn peak_gain_db(&self, fs: f64) -> f64 {
        let chain = BiquadChain::new(self.biquads(fs));
        let fir_mag = |taps: &Option<Vec<f64>>, f: f64| -> f64 {
            match taps {
                Some(t) => crate::filter_design::magnitude_db(t, f / fs),
                None => 0.0,
            }
        };
        let mut peak = f64::NEG_INFINITY;
        let n = 1024;
        let fmin: f64 = 10.0;
        let fmax = 0.45 * fs;
        for i in 0..n {
            let f = fmin * (fmax / fmin).powf(i as f64 / (n - 1) as f64);
            let pq = chain.magnitude_db(fs, f);
            let l = pq + fir_mag(&self.fir_l, f);
            let r = pq + fir_mag(&self.fir_r, f);
            peak = peak.max(l).max(r);
        }
        peak.max(0.0)
    }

    /// Load a profile directory for a given session rate.
    ///
    /// Convention: optional one `*.txt` with a REW parametric EQ export
    /// (applied to both channels) and optional per-channel FIR WAVs named
    /// `<anything>_L_<rate>.wav` / `<anything>_R_<rate>.wav`. If the exact
    /// rate is missing the closest available one is resampled at load.
    pub fn load(dir: &Path, fs_in: u32) -> anyhow::Result<Self> {
        let name = dir
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "profile".into());
        let mut peq = Vec::new();
        let mut notes = Vec::new();

        let mut wavs: Vec<(char, u32, PathBuf)> = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let p = entry?.path();
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
            if ext == "txt" {
                let text = std::fs::read_to_string(&p)?;
                let (bands, skipped) = parse_peq_text(&text);
                if !bands.is_empty() && peq.is_empty() {
                    peq = bands;
                    notes.push(format!("peq: {} ({} bands)", p.file_name().unwrap().to_string_lossy(), peq.len()));
                }
                notes.extend(skipped);
            } else if ext == "wav" {
                let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_uppercase();
                let parts: Vec<&str> = stem.rsplitn(3, '_').collect();
                // parts[0] = rate, parts[1] = channel
                if parts.len() >= 2 {
                    if let Ok(rate) = parts[0].parse::<u32>() {
                        let ch = parts[1].chars().next().unwrap_or(' ');
                        if ch == 'L' || ch == 'R' {
                            wavs.push((ch, rate, p.clone()));
                        }
                    }
                }
            }
        }

        let mut load_ch = |ch: char| -> anyhow::Result<Option<Vec<f64>>> {
            let mut cands: Vec<&(char, u32, PathBuf)> =
                wavs.iter().filter(|(c, _, _)| *c == ch).collect();
            if cands.is_empty() {
                return Ok(None);
            }
            // Prefer exact rate, then same family, then highest rate.
            cands.sort_by_key(|(_, r, _)| {
                let exact = (*r != fs_in) as u32;
                let fam = (crate::rates::is_44k1_family(*r) != crate::rates::is_44k1_family(fs_in)) as u32;
                (exact, fam, u32::MAX - *r)
            });
            let (_, rate, path) = cands[0];
            let (ir, file_rate) = read_ir_wav(path)?;
            anyhow::ensure!(file_rate == *rate || *rate == 0, "rate in filename differs from wav header");
            let ir = resample_ir(&ir, file_rate, fs_in);
            if file_rate != fs_in {
                notes.push(format!(
                    "fir {ch}: resampled {} -> {} ({})",
                    file_rate,
                    fs_in,
                    path.file_name().unwrap().to_string_lossy()
                ));
            }
            Ok(Some(ir))
        };

        let fir_l = load_ch('L')?;
        let fir_r = load_ch('R')?;

        let mut profile = Self {
            name,
            peq,
            fir_l,
            fir_r,
            headroom_db: 0.0,
            notes,
        };
        let peak = profile.peak_gain_db(fs_in as f64);
        profile.headroom_db = -(peak + 1.0).max(0.0);
        Ok(profile)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rew_generic_export() {
        let text = "\
Filter Settings file

Room EQ V5.31.3
Dated: Dec 20, 2026

Notes:

Equaliser: Generic
Filter  1: ON  PK       Fc    52.5 Hz  Gain  -3.20 dB  Q  4.303
Filter  2: ON  LS       Fc    90.0 Hz  Gain   2.00 dB  Q  0.707
Filter  3: ON  HS       Fc  9000.0 Hz  Gain  -1.50 dB  Q  0.707
Filter  4: OFF PK       Fc   100.0 Hz  Gain  -1.00 dB  Q  1.000
Filter  5: ON  None
";
        let (bands, skipped) = parse_peq_text(text);
        assert_eq!(bands.len(), 3);
        assert_eq!(bands[0].kind, PeqKind::Peaking);
        assert!((bands[0].fc - 52.5).abs() < 1e-9);
        assert!((bands[0].gain_db + 3.2).abs() < 1e-9);
        assert!((bands[0].q - 4.303).abs() < 1e-9);
        assert_eq!(bands[1].kind, PeqKind::LowShelf);
        assert_eq!(bands[2].kind, PeqKind::HighShelf);
        assert!(skipped.is_empty(), "{skipped:?}");
    }

    #[test]
    fn headroom_covers_boost() {
        let profile = RoomProfile {
            name: "t".into(),
            peq: vec![PeqBand {
                kind: PeqKind::Peaking,
                fc: 63.0,
                gain_db: 5.0,
                q: 3.0,
            }],
            fir_l: None,
            fir_r: None,
            headroom_db: 0.0,
            notes: vec![],
        };
        let peak = profile.peak_gain_db(48_000.0);
        assert!((peak - 5.0).abs() < 0.1, "peak {peak}");
    }

    #[test]
    fn ir_resample_preserves_response() {
        // A simple lowpass IR designed at 48k, resampled to 44.1k, should keep
        // its magnitude response on the overlapping band.
        let ir48 = crate::filter_design::lowpass_kaiser(401, 2_000.0 / 48_000.0, 10.0);
        let ir441 = resample_ir(&ir48, 48_000, 44_100);
        for f_hz in [100.0f64, 1_000.0, 1_800.0] {
            let a = crate::filter_design::magnitude_db(&ir48, f_hz / 48_000.0);
            let b = crate::filter_design::magnitude_db(&ir441, f_hz / 44_100.0);
            assert!((a - b).abs() < 0.1, "at {f_hz}: {a} vs {b}");
        }
    }
}
