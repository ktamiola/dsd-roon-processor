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
        // "NaN" and "inf" parse as valid f64s; a band carrying them would
        // poison the biquad coefficients, so they are rejected here along
        // with non-positive frequencies and Qs.
        match (fc, gain) {
            (Some(fc), Some(gain_db)) => {
                let q = q.unwrap_or(0.707);
                if !fc.is_finite() || fc <= 0.0 || !gain_db.is_finite() || !q.is_finite() || q <= 0.0 {
                    skipped.push(format!("non-finite or out-of-range values: {lt}"));
                } else {
                    bands.push(PeqBand { kind, fc, gain_db, q });
                }
            }
            _ => skipped.push(format!("could not parse: {lt}")),
        }
    }
    (bands, skipped)
}

/// Longest impulse response accepted, seconds. Room-correction FIRs are a
/// fraction of this; anything longer is a mistake or an attack on memory.
pub const IR_MAX_SECONDS: u32 = 10;

/// Read a mono impulse response from a WAV file as f64.
///
/// The header fields are untrusted (profiles can be hand-made): the sample
/// rate must be in the engine's range, the duration within IR_MAX_SECONDS,
/// and the allocation never exceeds what the file can actually hold.
pub fn read_ir_wav(path: &Path) -> anyhow::Result<(Vec<f64>, u32)> {
    let file_bytes = std::fs::metadata(path)?.len();
    let mut reader = hound::WavReader::open(path)?;
    let spec = reader.spec();
    anyhow::ensure!(spec.channels >= 1, "empty wav");
    anyhow::ensure!(
        (8_000..=768_000).contains(&spec.sample_rate),
        "unsupported wav sample rate {}",
        spec.sample_rate
    );
    anyhow::ensure!(
        reader.duration() <= IR_MAX_SECONDS * spec.sample_rate,
        "impulse response longer than {IR_MAX_SECONDS} s ({} frames at {} Hz)",
        reader.duration(),
        spec.sample_rate
    );
    let ch = spec.channels as usize;
    // Capacity hint bounded by what the file can physically contain, so a
    // lying data-chunk size cannot force the allocation on its own.
    let bytes_per = (spec.bits_per_sample as u64 / 8).max(1);
    let cap = (reader.len() as u64 / ch as u64).min(file_bytes / bytes_per) as usize;
    let mut out = Vec::with_capacity(cap);
    match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Float, 32) => {
            for (i, s) in reader.samples::<f32>().enumerate() {
                if i % ch == 0 {
                    out.push(s? as f64);
                }
            }
        }
        (hound::SampleFormat::Int, bits) => {
            anyhow::ensure!((8..=32).contains(&bits), "unsupported int wav bit depth {bits}");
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

/// Where a channel's FIR came from (for status reports and the extension UI).
#[derive(Debug, Clone, serde::Serialize)]
pub struct FirInfo {
    pub file: String,
    pub file_rate: u32,
    /// Tap count at the session rate (after any resampling).
    pub taps: usize,
    pub resampled: bool,
    /// Position of the IR's absolute peak at the session rate, ms.
    pub peak_ms: f64,
}

/// Channel classification from a file stem: `_L`/`left` tokens and friends.
/// `None` means no (or contradictory) channel marker: treat as shared.
pub fn channel_from_stem(stem: &str) -> Option<char> {
    let up = stem.to_uppercase();
    let mut l = false;
    let mut r = false;
    for tok in up.split(|c: char| !c.is_ascii_alphanumeric()) {
        match tok {
            "L" | "LEFT" => l = true,
            "R" | "RIGHT" => r = true,
            _ => {}
        }
    }
    match (l, r) {
        (true, false) => Some('L'),
        (false, true) => Some('R'),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct RoomProfile {
    pub name: String,
    pub peq_l: Vec<PeqBand>,
    pub peq_r: Vec<PeqBand>,
    pub peq_src_l: Option<String>,
    pub peq_src_r: Option<String>,
    pub fir_l: Option<Vec<f64>>,
    pub fir_r: Option<Vec<f64>>,
    pub fir_info_l: Option<FirInfo>,
    pub fir_info_r: Option<FirInfo>,
    /// Negative gain (dB) that makes the worst-case boost unity, minus 1 dB.
    pub headroom_db: f64,
    pub notes: Vec<String>,
}

impl RoomProfile {
    pub fn bypass() -> Self {
        Self {
            name: "bypass".into(),
            peq_l: Vec::new(),
            peq_r: Vec::new(),
            peq_src_l: None,
            peq_src_r: None,
            fir_l: None,
            fir_r: None,
            fir_info_l: None,
            fir_info_r: None,
            headroom_db: 0.0,
            notes: Vec::new(),
        }
    }

    pub fn peq(&self, channel: usize) -> &[PeqBand] {
        if channel == 0 { &self.peq_l } else { &self.peq_r }
    }

    pub fn biquads(&self, fs: f64, channel: usize) -> Vec<BiquadCoeffs> {
        self.peq(channel).iter().map(|b| b.coeffs(fs)).collect()
    }

    /// Strip the actual correction (PEQ + FIR) but keep the headroom, name
    /// and source info: a level-matched A/B bypass. The output level then
    /// matches the corrected path exactly outside the corrected bands.
    pub fn strip_correction(&mut self) {
        self.peq_l.clear();
        self.peq_r.clear();
        self.fir_l = None;
        self.fir_r = None;
        self.notes.push("bypassed (level-matched A/B)".into());
    }

    /// Peak combined magnitude across 10 Hz .. 0.45*fs, log-spaced.
    pub fn peak_gain_db(&self, fs: f64) -> f64 {
        let chain_l = BiquadChain::new(self.biquads(fs, 0));
        let chain_r = BiquadChain::new(self.biquads(fs, 1));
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
            let l = chain_l.magnitude_db(fs, f) + fir_mag(&self.fir_l, f);
            let r = chain_r.magnitude_db(fs, f) + fir_mag(&self.fir_r, f);
            peak = peak.max(l).max(r);
        }
        peak.max(0.0)
    }

    /// Load a profile directory for a given session rate.
    ///
    /// Convention: optional REW parametric EQ text exports (one shared `.txt`
    /// for both channels, or per-channel files marked `_L`/`_R`/`left`/
    /// `right` in the name) and optional per-channel FIR WAVs named
    /// `<anything>_L_<rate>.wav` / `<anything>_R_<rate>.wav`. If the exact
    /// rate is missing the closest available one is resampled at load.
    /// Dotfiles and non-txt/wav files (e.g. `profile.json`) are ignored.
    /// Files are visited in name order, so loading is deterministic.
    pub fn load(dir: &Path, fs_in: u32) -> anyhow::Result<Self> {
        let name = dir
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "profile".into());
        let mut notes = Vec::new();

        let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                !p.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .starts_with('.')
            })
            .collect();
        paths.sort();

        // (channel-or-shared, bands, file name); first match per slot wins.
        let mut peq_specific: [Option<(Vec<PeqBand>, String)>; 2] = [None, None];
        let mut peq_shared: Option<(Vec<PeqBand>, String)> = None;
        let mut wavs: Vec<(char, u32, PathBuf)> = Vec::new();

        for p in &paths {
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            let fname = p.file_name().unwrap().to_string_lossy().into_owned();
            if ext == "txt" {
                let text = std::fs::read_to_string(p)?;
                let (bands, skipped) = parse_peq_text(&text);
                notes.extend(skipped);
                if bands.is_empty() {
                    continue;
                }
                match channel_from_stem(stem) {
                    Some('L') if peq_specific[0].is_none() => {
                        peq_specific[0] = Some((bands, fname));
                    }
                    Some('R') if peq_specific[1].is_none() => {
                        peq_specific[1] = Some((bands, fname));
                    }
                    None if peq_shared.is_none() => peq_shared = Some((bands, fname)),
                    _ => notes.push(format!("peq: ignoring extra file {fname}")),
                }
            } else if ext == "wav" {
                let up = stem.to_uppercase();
                let parts: Vec<&str> = up.rsplitn(3, '_').collect();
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

        let take = |slot: Option<(Vec<PeqBand>, String)>| match slot {
            Some((bands, file)) => (bands, Some(file)),
            None => (Vec::new(), None),
        };
        let (peq_l, peq_src_l) = take(peq_specific[0].take().or_else(|| peq_shared.clone()));
        let (peq_r, peq_src_r) = take(peq_specific[1].take().or(peq_shared));
        if let Some(f) = &peq_src_l {
            notes.push(format!("peq L: {f} ({} bands)", peq_l.len()));
        }
        if let Some(f) = &peq_src_r {
            if peq_src_l.as_deref() == Some(f.as_str()) {
                // Shared file: single note.
                let last = notes.last_mut().unwrap();
                *last = format!("peq: {f} ({} bands, both channels)", peq_l.len());
            } else {
                notes.push(format!("peq R: {f} ({} bands)", peq_r.len()));
            }
        }

        let mut load_ch = |ch: char| -> anyhow::Result<(Option<Vec<f64>>, Option<FirInfo>)> {
            let mut cands: Vec<&(char, u32, PathBuf)> =
                wavs.iter().filter(|(c, _, _)| *c == ch).collect();
            if cands.is_empty() {
                return Ok((None, None));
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
            let fname = path.file_name().unwrap().to_string_lossy().into_owned();
            if file_rate != fs_in {
                notes.push(format!("fir {ch}: resampled {} -> {} ({})", file_rate, fs_in, fname));
            }
            let peak_at = ir
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
                .map(|(i, _)| i)
                .unwrap_or(0);
            let info = FirInfo {
                file: fname,
                file_rate,
                taps: ir.len(),
                resampled: file_rate != fs_in,
                peak_ms: peak_at as f64 * 1000.0 / fs_in as f64,
            };
            Ok((Some(ir), Some(info)))
        };

        let (fir_l, fir_info_l) = load_ch('L')?;
        let (fir_r, fir_info_r) = load_ch('R')?;

        let mut profile = Self {
            name,
            peq_l,
            peq_r,
            peq_src_l,
            peq_src_r,
            fir_l,
            fir_r,
            fir_info_l,
            fir_info_r,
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
        let band = PeqBand {
            kind: PeqKind::Peaking,
            fc: 63.0,
            gain_db: 5.0,
            q: 3.0,
        };
        let mut profile = RoomProfile::bypass();
        profile.peq_l = vec![band];
        profile.peq_r = vec![band];
        let peak = profile.peak_gain_db(48_000.0);
        assert!((peak - 5.0).abs() < 0.1, "peak {peak}");
        // A boost on one channel only must still dominate the headroom.
        profile.peq_r = vec![PeqBand {
            kind: PeqKind::Peaking,
            fc: 120.0,
            gain_db: 9.0,
            q: 2.0,
        }];
        let peak = profile.peak_gain_db(48_000.0);
        assert!((peak - 9.0).abs() < 0.2, "peak {peak}");
    }

    #[test]
    fn strip_correction_keeps_headroom() {
        let mut profile = RoomProfile::bypass();
        profile.peq_l = vec![PeqBand {
            kind: PeqKind::Peaking,
            fc: 63.0,
            gain_db: 5.0,
            q: 3.0,
        }];
        profile.fir_l = Some(vec![1.0, 0.5]);
        profile.headroom_db = -6.0;
        profile.strip_correction();
        assert!(profile.peq_l.is_empty() && profile.fir_l.is_none());
        assert_eq!(profile.headroom_db, -6.0);
    }

    #[test]
    fn channel_tokens() {
        assert_eq!(channel_from_stem("peq_L"), Some('L'));
        assert_eq!(channel_from_stem("living room left"), Some('L'));
        assert_eq!(channel_from_stem("Right-eq"), Some('R'));
        assert_eq!(channel_from_stem("filter_R_48000"), Some('R'));
        assert_eq!(channel_from_stem("peq"), None);
        assert_eq!(channel_from_stem("l and r"), None, "contradictory tokens are shared");
        assert_eq!(channel_from_stem("ultra"), None, "tokens, not substrings");
    }

    #[test]
    fn per_channel_peq_files() {
        let dir = std::env::temp_dir().join(format!("rew-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |n: &str, body: &str| std::fs::write(dir.join(n), body).unwrap();
        write(
            "peq_L.txt",
            "Filter  1: ON  PK       Fc    52.5 Hz  Gain  -3.20 dB  Q  4.303\n",
        );
        write(
            "peq_R.txt",
            "Filter  1: ON  PK       Fc    80.0 Hz  Gain  -2.00 dB  Q  2.000\n\
             Filter  2: ON  LS       Fc    90.0 Hz  Gain   1.00 dB  Q  0.707\n",
        );
        // Dotfiles and json must be ignored.
        write(".hidden.txt", "Filter  1: ON  PK  Fc 1 Hz  Gain 20 dB  Q 1\n");
        std::fs::write(dir.join("profile.json"), "{}").unwrap();

        let p = RoomProfile::load(&dir, 48_000).unwrap();
        assert_eq!(p.peq_l.len(), 1);
        assert_eq!(p.peq_r.len(), 2);
        assert_eq!(p.peq_src_l.as_deref(), Some("peq_L.txt"));
        assert_eq!(p.peq_src_r.as_deref(), Some("peq_R.txt"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn shared_peq_applies_to_both() {
        let dir = std::env::temp_dir().join(format!("rew-test-shared-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("room.txt"),
            "Filter  1: ON  PK       Fc    52.5 Hz  Gain  -3.20 dB  Q  4.303\n",
        )
        .unwrap();
        let p = RoomProfile::load(&dir, 44_100).unwrap();
        assert_eq!(p.peq_l.len(), 1);
        assert_eq!(p.peq_r.len(), 1);
        assert_eq!(p.peq_src_l.as_deref(), Some("room.txt"));
        assert_eq!(p.peq_src_r.as_deref(), Some("room.txt"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn peq_rejects_non_finite_values() {
        // "NaN"/"inf" parse as f64; they must land in `skipped`, not bands.
        let text = "Filter  1: ON  PK  Fc  NaN Hz  Gain  -3.0 dB  Q  1.0\n\
                    Filter  2: ON  PK  Fc  100 Hz  Gain  inf dB  Q  1.0\n\
                    Filter  3: ON  PK  Fc  -50 Hz  Gain  2.0 dB  Q  1.0\n\
                    Filter  4: ON  PK  Fc  100 Hz  Gain  2.0 dB  Q  0\n\
                    Filter  5: ON  PK  Fc  100 Hz  Gain  2.0 dB  Q  1.0\n";
        let (bands, skipped) = parse_peq_text(text);
        assert_eq!(bands.len(), 1, "{bands:?}");
        assert_eq!(skipped.len(), 4, "{skipped:?}");
    }

    fn write_wav(path: &Path, rate: u32, frames: usize) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: rate,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        for _ in 0..frames {
            w.write_sample(0.1f32).unwrap();
        }
        w.finalize().unwrap();
    }

    #[test]
    fn ir_wav_rejects_hostile_headers() {
        let dir = std::env::temp_dir().join(format!("rew-test-hdr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // Sample rate outside the engine's range.
        let bad_rate = dir.join("bad-rate.wav");
        write_wav(&bad_rate, 4_000, 16);
        let err = read_ir_wav(&bad_rate).unwrap_err().to_string();
        assert!(err.contains("sample rate"), "{err}");

        // Duration above IR_MAX_SECONDS (small file, low rate).
        let too_long = dir.join("too-long.wav");
        write_wav(&too_long, 8_000, 8_000 * (IR_MAX_SECONDS as usize) + 1);
        let err = read_ir_wav(&too_long).unwrap_err().to_string();
        assert!(err.contains("longer than"), "{err}");

        // A data chunk that lies about its size: the allocation is clamped
        // to the real file size and the short read is just the real data.
        let lying = dir.join("lying.wav");
        write_wav(&lying, 48_000, 16);
        let mut bytes = std::fs::read(&lying).unwrap();
        // data chunk size lives in the last 4 bytes before the samples
        // (offset 40 for a canonical 44-byte header).
        bytes[40..44].copy_from_slice(&(u32::MAX / 2).to_le_bytes());
        std::fs::write(&lying, &bytes).unwrap();
        match read_ir_wav(&lying) {
            Ok((ir, rate)) => {
                assert_eq!(rate, 48_000);
                assert!(ir.len() <= 16, "clamped read, got {} samples", ir.len());
            }
            Err(e) => {
                // hound may reject the inconsistent header outright; both
                // outcomes keep memory bounded.
                let msg = e.to_string();
                assert!(!msg.is_empty(), "{msg}");
            }
        }

        // Valid input still loads.
        let good = dir.join("good.wav");
        write_wav(&good, 48_000, 64);
        let (ir, rate) = read_ir_wav(&good).unwrap();
        assert_eq!((ir.len(), rate), (64, 48_000));

        std::fs::remove_dir_all(&dir).ok();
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
