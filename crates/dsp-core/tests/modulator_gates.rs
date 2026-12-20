//! Acceptance gates for the SNR-gated modulator changes (run with --release):
//!
//! - EF look-ahead vs sequential EF: a long bit-identical prefix (the block
//!   recursion computes the same loop filter; a misaligned table would
//!   diverge within tens of samples), in-band SNR within tolerance at -6 and
//!   -60 dBFS, zero overloads/resets, no new idle tones in digital silence.
//! - Trellis v2 (keyed selection) vs v1: SNR within tolerance, zero resets.
//!
//! On SNR tolerance: after the first borderline quantizer flip (|y| within
//! ~1e-13 of zero, roughly once per 1e6..1e7 samples) the two bitstreams are
//! different realizations of the same noise process, and a single Welch
//! estimate of a -180 dBFS in-band floor has a run-to-run spread of ~0.1 dB
//! at these durations. The automated gate is 0.45 dB; the formal 0.3 dB
//! check is done on the longer before/after SNR matrix (bench/REPORT.md).

use dsp_core::sdm::{EfLookaheadSdm, ErrorFeedbackSdm, ModulatorDef, TrellisSdm, TrellisV2};
use dsp_core::spectrum;
use std::path::PathBuf;

fn modulators_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../modulators")
}

fn defs() -> Vec<ModulatorDef> {
    ModulatorDef::load_dir(&modulators_dir()).expect("load modulators")
}

/// Feed a 997 Hz tone of `seconds` through `process` in 1M-sample chunks
/// (bounds peak memory at long durations).
fn run_tone(
    mut process: impl FnMut(&[f64], &mut Vec<u8>),
    rate: u32,
    seconds: f64,
    amp: f64,
) -> Vec<u8> {
    let n = (seconds * rate as f64) as usize;
    let mut bytes = Vec::with_capacity(n / 8 + 1);
    let mut buf = Vec::with_capacity(1 << 20);
    let mut i = 0usize;
    while i < n {
        let end = (i + (1 << 20)).min(n);
        buf.clear();
        buf.extend((i..end).map(|k| {
            amp * (2.0 * std::f64::consts::PI * 997.0 * k as f64 / rate as f64).sin()
        }));
        process(&buf, &mut bytes);
        i = end;
    }
    bytes
}

fn snr_of(bytes: &[u8], rate: u32, seg: usize) -> f64 {
    let bits = spectrum::dsd_bits_to_f64(bytes);
    let settle = (rate / 8) as usize;
    spectrum::analyze_tone(&bits[settle..], rate as f64, 997.0, (20.0, 20_000.0), seg).snr_db
}

/// The block recursion must track the sequential reference exactly until a
/// borderline quantizer decision flips; require a long identical prefix.
#[test]
fn ef_lookahead_prefix_equivalence() {
    if cfg!(debug_assertions) {
        eprintln!("skipped in debug builds; run cargo test --release");
        return;
    }
    const MIN_PREFIX_SAMPLES: usize = 65_536;
    for def in defs().iter().filter(|d| d.trellis.is_none()) {
        for rate in [dsp_core::rates::DSD64, dsp_core::rates::DSD128] {
            let Some(_) = def.coeffs_for(rate) else { continue };
            let amp = 0.4 * def.max_input;
            let mut ef = ErrorFeedbackSdm::new(def, rate).unwrap();
            let mut la = EfLookaheadSdm::new(def, rate).unwrap();
            let be = run_tone(|x, b| ef.process(x, b), rate, 0.5, amp);
            let bl = run_tone(|x, b| la.process(x, b), rate, 0.5, amp);
            assert_eq!(be.len(), bl.len());
            let first = be.iter().zip(bl.iter()).position(|(a, b)| a != b);
            let prefix = first.map(|i| i * 8).unwrap_or(be.len() * 8);
            eprintln!("{} @ {rate}: identical prefix {prefix} samples", def.name);
            assert!(
                prefix >= MIN_PREFIX_SAMPLES,
                "{} at {rate}: look-ahead diverged after only {prefix} samples",
                def.name
            );
            assert_eq!(la.metrics.overloads, 0, "{} overloads", def.name);
            assert_eq!(la.metrics.resets, 0, "{} resets", def.name);
        }
    }
}

#[test]
fn ef_lookahead_snr_gate() {
    if cfg!(debug_assertions) {
        eprintln!("skipped in debug builds; run cargo test --release");
        return;
    }
    for def in defs().iter().filter(|d| d.trellis.is_none()) {
        for rate in [dsp_core::rates::DSD64, dsp_core::rates::DSD128] {
            let Some(_) = def.coeffs_for(rate) else { continue };
            for level_db in [-6.0f64, -60.0] {
                let amp = 10f64.powf(level_db / 20.0) * def.max_input;
                let mut ef = ErrorFeedbackSdm::new(def, rate).unwrap();
                let mut la = EfLookaheadSdm::new(def, rate).unwrap();
                let be = run_tone(|x, b| ef.process(x, b), rate, 6.0, amp);
                let bl = run_tone(|x, b| la.process(x, b), rate, 6.0, amp);
                let snr_ef = snr_of(&be, rate, 1 << 18);
                let snr_la = snr_of(&bl, rate, 1 << 18);
                let delta = (snr_la - snr_ef).abs();
                eprintln!(
                    "{} {rate} {level_db} dB: EF {snr_ef:.2} dB, LA {snr_la:.2} dB (delta {delta:.3})",
                    def.name
                );
                assert!(
                    delta <= 0.45,
                    "{} at {rate}, {level_db} dBFS: SNR delta {delta:.3} dB (EF {snr_ef:.2}, LA {snr_la:.2})",
                    def.name
                );
                assert_eq!(la.metrics.overloads, 0, "{} LA overloads", def.name);
                assert_eq!(la.metrics.resets, 0, "{} LA resets", def.name);
                assert_eq!(ef.metrics.overloads, 0, "{} EF overloads", def.name);
            }
        }
    }
}

#[test]
fn ef_lookahead_silence_no_new_idle_tones() {
    if cfg!(debug_assertions) {
        eprintln!("skipped in debug builds; run cargo test --release");
        return;
    }
    for def in defs().iter().filter(|d| d.trellis.is_none()) {
        let rate = dsp_core::rates::DSD128;
        let Some(_) = def.coeffs_for(rate) else { continue };
        let x = vec![0.0f64; rate as usize];
        let mut ef = ErrorFeedbackSdm::new(def, rate).unwrap();
        let mut la = EfLookaheadSdm::new(def, rate).unwrap();
        let (mut be, mut bl) = (Vec::new(), Vec::new());
        ef.process(&x, &mut be);
        la.process(&x, &mut bl);
        let peak_db = |bytes: &[u8]| {
            let bits = spectrum::dsd_bits_to_f64(bytes);
            let ps = spectrum::welch(&bits[(rate / 8) as usize..], rate as f64, 1 << 19);
            let hi_bin = (20_000.0 / ps.bin_hz) as usize;
            ps.power[1..hi_bin]
                .iter()
                .fold(f64::MIN, |m, &p| m.max(10.0 * p.max(1e-30).log10()))
        };
        let (pe, pl) = (peak_db(&be), peak_db(&bl));
        eprintln!("{}: silence in-band peak EF {pe:.1} dB, LA {pl:.1} dB", def.name);
        assert!(
            pl <= pe + 1.0,
            "{}: look-ahead raised the silence in-band peak: {pe:.1} -> {pl:.1} dB",
            def.name
        );
    }
}

#[test]
fn trellis_v2_snr_gate() {
    if cfg!(debug_assertions) {
        eprintln!("skipped in debug builds; run cargo test --release");
        return;
    }
    for def in defs().iter().filter(|d| d.trellis.is_some()) {
        for rate in [dsp_core::rates::DSD64, dsp_core::rates::DSD128] {
            let Some(_) = def.coeffs_for(rate) else { continue };
            for level_db in [-6.0f64, -60.0] {
                let amp = 10f64.powf(level_db / 20.0) * def.max_input;
                let mut v1 = TrellisSdm::new(def, rate).unwrap();
                let mut v2 = TrellisV2::new(def, rate).unwrap();
                let b1 = run_tone(|x, b| v1.process(x, b), rate, 2.0, amp);
                let b2 = run_tone(|x, b| v2.process(x, b), rate, 2.0, amp);
                let s1 = snr_of(&b1, rate, 1 << 18);
                let s2 = snr_of(&b2, rate, 1 << 18);
                let delta = (s2 - s1).abs();
                eprintln!(
                    "{} {rate} {level_db} dB: v1 {s1:.2} dB, v2 {s2:.2} dB (delta {delta:.3})",
                    def.name
                );
                assert!(
                    delta <= 0.45,
                    "{} at {rate}, {level_db} dBFS: SNR delta {delta:.3} dB (v1 {s1:.2}, v2 {s2:.2})",
                    def.name
                );
                assert_eq!(v2.metrics.resets, 0, "{} v2 resets", def.name);
            }
        }
    }
}
