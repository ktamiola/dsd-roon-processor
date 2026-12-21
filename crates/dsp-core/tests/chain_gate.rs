//! Offline verification gate from the plan: a 1 kHz tone at -6 dBFS through
//! the full 44.1k -> DSD128 chain must show >= 130 dB in-band SNR (20 Hz -
//! 20 kHz), no overloads and no resets. Run with --release (skipped in debug:
//! the 5.6 MHz simulation is too slow unoptimized).

use dsp_core::filter_design::FilterStyle;
use dsp_core::pipeline::{ChainConfig, OfflineChannel, OutputMode};
use dsp_core::sdm::ModulatorDef;
use dsp_core::spectrum;
use std::path::PathBuf;

fn modulators_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../modulators")
}

#[test]
fn full_chain_snr_gate_dsd128() {
    if cfg!(debug_assertions) {
        eprintln!("skipped in debug builds; run cargo test --release");
        return;
    }
    let defs = ModulatorDef::load_dir(&modulators_dir()).expect("load modulators");
    let md = defs
        .into_iter()
        .find(|d| d.name == "crfb7")
        .expect("crfb7 present");

    let cfg = ChainConfig {
        fs_in: 44_100,
        mode: OutputMode::Dsd128,
        filter: FilterStyle::SincLongLp,
        level_db: -6.0,
        pcm_headroom_db: -3.0,
        modulator: Some(md),
        room: None,
        dither_bits: 24,
        pcm_noise_shaping: true,
        pcm_mult: 8,
        conv_block: 1024,
    };
    let seconds = 3.0;
    let n = (seconds * 44_100.0) as usize;
    let tone: Vec<f64> = (0..n)
        .map(|i| 0.5 * (2.0 * std::f64::consts::PI * 1_000.0 * i as f64 / 44_100.0).sin())
        .collect();
    let mut ch = OfflineChannel::new(&cfg, 0).unwrap();
    let mut bytes = Vec::new();
    ch.run_dsd(&tone, &mut bytes);

    let bits = spectrum::dsd_bits_to_f64(&bytes);
    let settle = 5_644_800 / 4;
    let a = spectrum::analyze_tone(&bits[settle..], 5_644_800.0, 1_000.0, (20.0, 20_000.0), 1 << 20);

    let m = ch.back.sdm_metrics().unwrap();
    eprintln!(
        "gate: signal {:.1} dB, noise {:.1} dB, SNR {:.1} dB, overloads {}, resets {}, limited {}",
        a.signal_db, a.noise_db, a.snr_db, m.overloads, m.resets, m.limited
    );
    // Signal is -6 dBFS source * -6 dB modulation level = -12 dB.
    assert!((a.signal_db + 12.04).abs() < 0.3, "signal level {}", a.signal_db);
    assert!(a.snr_db >= 130.0, "SNR gate failed: {:.1} dB", a.snr_db);
    assert_eq!(m.overloads, 0, "overloads");
    assert_eq!(m.resets, 0, "resets");
    assert_eq!(m.limited, 0, "limiter touched a -6 dBFS tone");
}

#[test]
fn all_modulators_stable_at_max_input() {
    if cfg!(debug_assertions) {
        return;
    }
    let defs = ModulatorDef::load_dir(&modulators_dir()).expect("load modulators");
    assert!(defs.len() >= 3, "expected 3 modulators, got {}", defs.len());
    for def in &defs {
        for rate in [dsp_core::rates::DSD64, dsp_core::rates::DSD128] {
            let mut sdm = dsp_core::sdm::ErrorFeedbackSdm::new(def, rate).unwrap();
            let n = rate as usize / 2;
            let amp = def.max_input;
            let mut bytes = Vec::new();
            let tone: Vec<f64> = (0..n)
                .map(|i| amp * (2.0 * std::f64::consts::PI * 997.0 * i as f64 / rate as f64).sin())
                .collect();
            sdm.process(&tone, &mut bytes);
            assert_eq!(
                sdm.metrics.resets, 0,
                "{} at {} unstable at max_input {}",
                def.name, rate, amp
            );
        }
    }
}
