//! Every CPU dispatch tier must produce byte-identical output.
//!
//! `cpu_dispatch!` compiles the portable bodies once per tier (x86-64-v4 /
//! v3 / the build baseline; NEON is the aarch64 baseline) and the hand
//! kernels engage at tier v4. `f64::mul_add` is a fused multiply-add in every
//! clone (and in libm), so no tier may change a single output bit. This test
//! forces each tier the machine supports and compares whole streams,
//! modulator state and metrics against the baseline tier.
//!
//! On the Zen 4 server all three x86 tiers run; on an Apple Silicon dev
//! machine only the NEON baseline exists and the test degenerates to a
//! self-check. One test function: the tier override is process-global.

use dsp_core::dsd2pcm::{BitOrder, DecimPhase, DsdDecimator, DsdRate};
use dsp_core::filter_design::{design_upsampler, halfband_cascade_specs};
use dsp_core::fir::RationalResampler;
use dsp_core::halfband::HalfbandStage;
use dsp_core::sdm::{EfLookaheadSdm, ErrorFeedbackSdm, ModulatorDef, TrellisSdm, TrellisV2};
use dsp_core::simd::cpu::{self, Tier};
use std::path::PathBuf;

fn modulators_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../modulators")
}

fn lcg(seed: &mut u64) -> f64 {
    *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    ((*seed >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
}

fn chunk_pattern() -> Vec<usize> {
    vec![1, 7, 8, 63, 441, 1000, 4096, 3, 16, 2048]
}

fn eq_bits(a: f64, b: f64) -> bool {
    a.to_bits() == b.to_bits() || (a == 0.0 && b == 0.0)
}

fn compare_f64(name: &str, tier: Tier, a: &[f64], b: &[f64]) {
    assert_eq!(a.len(), b.len(), "{name} tier {}: length mismatch", tier.id());
    for (i, (x, y)) in a.iter().zip(b.iter()).enumerate() {
        assert!(
            eq_bits(*x, *y),
            "{name} tier {}: mismatch at {i}: {x:?} vs {y:?}",
            tier.id()
        );
    }
}

/// A 997 Hz tone with noise, in the streaming chunk pattern.
fn tone_chunks(amp: f64, seed0: u64, iters: usize) -> Vec<Vec<f64>> {
    let mut seed = seed0;
    chunk_pattern()
        .iter()
        .cycle()
        .take(iters)
        .map(|&chunk| {
            (0..chunk)
                .map(|i| {
                    let tone = amp * (2.0 * std::f64::consts::PI * 997.0 * i as f64 / 2_822_400.0).sin();
                    tone + 0.05 * lcg(&mut seed)
                })
                .collect()
        })
        .collect()
}

fn supported_tiers() -> Vec<Tier> {
    [Tier::Base, Tier::X86V3, Tier::X86V4]
        .into_iter()
        .filter(|&t| t <= cpu::profile().max_tier)
        .collect()
}

#[test]
fn all_tiers_byte_identical() {
    let tiers = supported_tiers();
    eprintln!(
        "cpu: {}; tiers under test: {:?}",
        cpu::profile().summary(),
        tiers.iter().map(|t| t.id()).collect::<Vec<_>>()
    );

    // ---- stage-1 resampler (integer and rational ratios)
    let mut fir_ref: Vec<Vec<f64>> = Vec::new();
    for (ti, &tier) in tiers.iter().enumerate() {
        cpu::force_tier(Some(tier));
        let mut outs = Vec::new();
        for &(l, m, fs, pass, stop) in &[
            (8usize, 1usize, 44_100.0, 19_000.0, 22_050.0),
            (147, 20, 48_000.0, 20_000.0, 24_000.0),
        ] {
            let proto = design_upsampler(l, fs, pass, stop, 110.0);
            let mut rs = RationalResampler::new(&proto, l, m);
            let mut seed = 0xfeed_0001u64 ^ l as u64;
            let mut out = Vec::new();
            for &chunk in chunk_pattern().iter().cycle().take(30) {
                let input: Vec<f64> = (0..chunk).map(|_| lcg(&mut seed)).collect();
                rs.process(&input, &mut out);
            }
            assert!(!out.is_empty());
            outs.push(out);
        }
        if ti == 0 {
            fir_ref = outs;
        } else {
            for (k, out) in outs.iter().enumerate() {
                compare_f64(&format!("resampler case {k}"), tier, out, &fir_ref[k]);
            }
        }
    }

    // ---- halfband stages
    let mut hb_ref: Vec<Vec<f64>> = Vec::new();
    for (ti, &tier) in tiers.iter().enumerate() {
        cpu::force_tier(Some(tier));
        let mut outs = Vec::new();
        for &(n, beta) in halfband_cascade_specs().iter().take(2) {
            let mut st = HalfbandStage::new(n, beta);
            let mut seed = 0xbead_0002u64 ^ n as u64;
            let mut out = Vec::new();
            for &chunk in chunk_pattern().iter().cycle().take(25) {
                let input: Vec<f64> = (0..chunk).map(|_| lcg(&mut seed)).collect();
                st.process(&input, &mut out);
            }
            outs.push(out);
        }
        if ti == 0 {
            hb_ref = outs;
        } else {
            for (k, out) in outs.iter().enumerate() {
                compare_f64(&format!("halfband case {k}"), tier, out, &hb_ref[k]);
            }
        }
    }

    // ---- DSD decimator (byte tables + x2 decimators)
    let mut dec_ref: Vec<f64> = Vec::new();
    for (ti, &tier) in tiers.iter().enumerate() {
        cpu::force_tier(Some(tier));
        let r = DsdRate::from_bit_rate(2_822_400).unwrap();
        let mut d = DsdDecimator::new(r, BitOrder::MsbFirst, DecimPhase::Minimum);
        let mut seed = 0xd5d_0003u64;
        let mut out = Vec::new();
        for (it, &chunk) in chunk_pattern().iter().cycle().take(40).enumerate() {
            let bytes: Vec<u8> = (0..chunk * 3)
                .map(|_| match it % 9 {
                    4 => 0x69,
                    7 => 0x00,
                    _ => (lcg(&mut seed).to_bits() >> 40) as u8,
                })
                .collect();
            d.process(&bytes, &mut out);
        }
        assert!(out.len() > 500);
        if ti == 0 {
            dec_ref = out;
        } else {
            compare_f64("dsd decimator", tier, &out, &dec_ref);
        }
    }

    // ---- modulators (EF block path incl. asm, look-ahead, trellis v1/v2)
    let defs = ModulatorDef::load_dir(&modulators_dir()).unwrap();
    let crfb7 = defs.iter().find(|d| d.name == "crfb7").unwrap().clone();
    let trellis = defs.iter().find(|d| d.name == "trellis7-m4").unwrap().clone();
    let input = tone_chunks(0.3, 0xabc, 50);
    let hot = tone_chunks(1.4, 0xdef, 40); // drives the overload/limiter paths

    let mut mod_ref: Vec<(Vec<u8>, u64, u64, u64)> = Vec::new();
    for (ti, &tier) in tiers.iter().enumerate() {
        cpu::force_tier(Some(tier));
        let mut results: Vec<(Vec<u8>, u64, u64, u64)> = Vec::new();

        let mut ef = ErrorFeedbackSdm::new(&crfb7, dsp_core::rates::DSD64).unwrap();
        let mut bytes = Vec::new();
        for blk in input.iter().chain(hot.iter()) {
            ef.process(blk, &mut bytes);
        }
        results.push((bytes, ef.metrics.overloads, ef.metrics.resets, ef.metrics.limited));

        let mut ef_ref = ErrorFeedbackSdm::new(&crfb7, dsp_core::rates::DSD64).unwrap();
        let mut bytes = Vec::new();
        for blk in input.iter().chain(hot.iter()) {
            ef_ref.process_scalar_reference(blk, &mut bytes);
        }
        results.push((bytes, ef_ref.metrics.overloads, ef_ref.metrics.resets, ef_ref.metrics.limited));

        let mut la = EfLookaheadSdm::new(&crfb7, dsp_core::rates::DSD64).unwrap();
        let mut bytes = Vec::new();
        for blk in input.iter().chain(hot.iter()) {
            la.process(blk, &mut bytes);
        }
        results.push((bytes, la.metrics.overloads, la.metrics.resets, la.metrics.limited));

        let mut t1 = TrellisSdm::new(&trellis, dsp_core::rates::DSD64).unwrap();
        let mut bytes = Vec::new();
        for blk in &input {
            t1.process(blk, &mut bytes);
        }
        results.push((bytes, t1.metrics.overloads, t1.metrics.resets, t1.metrics.limited));

        let mut t2 = TrellisV2::new(&trellis, dsp_core::rates::DSD64).unwrap();
        let mut bytes = Vec::new();
        for blk in &input {
            t2.process(blk, &mut bytes);
        }
        results.push((bytes, t2.metrics.overloads, t2.metrics.resets, t2.metrics.limited));

        if ti == 0 {
            mod_ref = results;
        } else {
            let names = ["EF block", "EF scalar reference", "EF look-ahead", "trellis v1", "trellis v2"];
            for (k, (bytes, ov, rs, lim)) in results.iter().enumerate() {
                assert_eq!(bytes, &mod_ref[k].0, "{} bytes diverged on tier {}", names[k], tier.id());
                assert_eq!(*ov, mod_ref[k].1, "{} overloads (tier {})", names[k], tier.id());
                assert_eq!(*rs, mod_ref[k].2, "{} resets (tier {})", names[k], tier.id());
                assert_eq!(*lim, mod_ref[k].3, "{} limited (tier {})", names[k], tier.id());
            }
        }
    }

    cpu::force_tier(None);
}

/// The suggested thread layout is well-formed on every machine.
#[test]
fn suggested_threads_are_sane() {
    let l = cpu::suggest_threads();
    assert_eq!(l.worker_cores.len(), 2);
    assert_eq!(l.sdm_cores.len(), 2);
    let toml = l.to_toml();
    assert!(toml.contains("[threads]") && toml.contains("io_core"));
    eprintln!("suggested layout:\n{toml}");
}
