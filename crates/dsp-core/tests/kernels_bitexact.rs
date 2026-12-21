//! Bit-exactness of the optimized kernels against their scalar references.
//!
//! Every comparison treats +0.0 and -0.0 as equal (zero-padding FMA terms in
//! the grouped resampler may flip the sign of an exact-zero accumulator; the
//! difference is unobservable downstream).

use dsp_core::filter_design::{design_upsampler, halfband_cascade_specs, halfband};
use dsp_core::fir::RationalResampler;
use dsp_core::halfband::HalfbandStage;
use dsp_core::sdm::{ErrorFeedbackSdm, ModulatorDef, NtfCoeffs, TrellisParams, TrellisV2};

fn eq_bits(a: f64, b: f64) -> bool {
    a.to_bits() == b.to_bits() || (a == 0.0 && b == 0.0)
}

fn lcg(seed: &mut u64) -> f64 {
    *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    ((*seed >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
}

fn chunk_pattern() -> Vec<usize> {
    vec![1, 7, 8, 63, 441, 1000, 4096, 3, 16, 2048]
}

fn compare_streams(name: &str, a: &[f64], b: &[f64]) {
    assert_eq!(a.len(), b.len(), "{name}: length mismatch");
    for (i, (x, y)) in a.iter().zip(b.iter()).enumerate() {
        assert!(eq_bits(*x, *y), "{name}: mismatch at {i}: {x:?} ({:#x}) vs {y:?} ({:#x})", x.to_bits(), y.to_bits());
    }
}

#[test]
fn resampler_bitexact_all_ratios() {
    if !dsp_core::simd::have_avx512() {
        eprintln!("skipped: no AVX-512 on this machine");
        return;
    }
    // (l, m, fs_in, pass, stop, atten): every supported conversion family.
    let cases: &[(usize, usize, f64, f64, f64, f64)] = &[
        (8, 1, 44_100.0, 19_000.0, 22_050.0, 120.0),
        (4, 1, 88_200.0, 38_000.0, 44_100.0, 110.0),
        (2, 1, 176_400.0, 76_000.0, 88_200.0, 110.0),
        (1, 1, 352_800.0, 100_000.0, 140_000.0, 100.0),
        (147, 20, 48_000.0, 20_000.0, 24_000.0, 100.0),
        (147, 40, 96_000.0, 40_000.0, 48_000.0, 100.0),
        (147, 80, 192_000.0, 80_000.0, 96_000.0, 100.0),
        (147, 160, 384_000.0, 100_000.0, 150_000.0, 100.0),
    ];
    for &(l, m, fs, pass, stop, atten) in cases {
        let proto = design_upsampler(l, fs, pass, stop, atten);
        let mut simd = RationalResampler::new(&proto, l, m);
        simd.force_kernel(true);
        let mut scal = RationalResampler::new(&proto, l, m);
        scal.force_kernel(false);
        let mut seed = 0x1234_5678u64 ^ (l as u64) << 8 ^ m as u64;
        let (mut oa, mut ob) = (Vec::new(), Vec::new());
        for (it, &chunk) in chunk_pattern().iter().cycle().take(40).enumerate() {
            let input: Vec<f64> = (0..chunk)
                .map(|_| {
                    if it % 7 == 3 {
                        0.0
                    } else {
                        lcg(&mut seed)
                    }
                })
                .collect();
            simd.process(&input, &mut oa);
            scal.process(&input, &mut ob);
        }
        assert!(!oa.is_empty(), "no output for l={l} m={m}");
        compare_streams(&format!("resampler l={l} m={m}"), &oa, &ob);
    }
}

#[test]
fn halfband_bitexact_all_stages() {
    if !dsp_core::simd::have_avx512() {
        eprintln!("skipped: no AVX-512 on this machine");
        return;
    }
    for (n, beta) in halfband_cascade_specs() {
        // Sanity: the design is unchanged.
        assert_eq!(halfband(n, beta).len(), n);
        let mut simd = HalfbandStage::new(n, beta);
        simd.force_kernel(true);
        let mut scal = HalfbandStage::new(n, beta);
        scal.force_kernel(false);
        let mut seed = 0xdead_beefu64 ^ n as u64;
        let (mut oa, mut ob) = (Vec::new(), Vec::new());
        for &chunk in chunk_pattern().iter().cycle().take(30) {
            let input: Vec<f64> = (0..chunk).map(|_| lcg(&mut seed)).collect();
            simd.process(&input, &mut oa);
            scal.process(&input, &mut ob);
        }
        compare_streams(&format!("halfband n={n}"), &oa, &ob);
    }
}

/// DSD-to-PCM decimator: byte-table stage (integer, padded-row vpaddq) and
/// the x2 decimators (FMA lanes) against the scalar reference, every rate
/// and phase, with idle and DC runs mixed into random bytes.
#[test]
fn dsd_decimator_bitexact_all_rates() {
    use dsp_core::dsd2pcm::{BitOrder, DecimPhase, DsdDecimator, DsdRate};
    if !dsp_core::simd::have_avx512() {
        eprintln!("skipped: no AVX-512 on this machine");
        return;
    }
    for rate in [2_822_400u32, 5_644_800, 11_289_600, 22_579_200, 3_072_000, 24_576_000] {
        let r = DsdRate::from_bit_rate(rate).unwrap();
        for phase in [DecimPhase::Linear, DecimPhase::Minimum] {
            for bits in [BitOrder::MsbFirst, BitOrder::LsbFirst] {
                let mut simd = DsdDecimator::new(r, bits, phase);
                simd.force_kernel(true);
                let mut scal = DsdDecimator::new(r, bits, phase);
                scal.force_kernel(false);
                let mut seed = rate as u64 ^ 0xa5a5;
                let (mut oa, mut ob) = (Vec::new(), Vec::new());
                for (it, &chunk) in chunk_pattern().iter().cycle().take(60).enumerate() {
                    let bytes: Vec<u8> = (0..chunk * r.mult as usize * 3)
                        .map(|_| match it % 9 {
                            4 => 0x69,
                            7 => 0x00,
                            _ => (lcg(&mut seed).to_bits() >> 40) as u8,
                        })
                        .collect();
                    simd.process(&bytes, &mut oa);
                    scal.process(&bytes, &mut ob);
                }
                assert!(oa.len() > 1000);
                compare_streams(&format!("dsd decimator {} {phase:?} {bits:?}", r.label()), &oa, &ob);
            }
        }
    }
}

fn order7_def() -> ModulatorDef {
    // crfb7 DSD64 sections (same values as modulators/crfb7.toml).
    let sections = vec![
        [-1.0, 0.0, -0.8339723334378629, 0.0],
        [-1.9996031319316019, 1.0, -1.6934772339094941, 0.7214643812531701],
        [-1.9986751988816913, 1.0, -1.76936807582516, 0.7986094281265764],
        [-1.9978298366295812, 1.0, -1.8918817072101999, 0.9231477739505118],
    ];
    ModulatorDef {
        name: "test7".into(),
        order: 7,
        hinf: 1.5,
        max_input: 0.469,
        description: String::new(),
        trellis: None,
        offline_only: false,
        dsd64: Some(NtfCoeffs {
            fs: dsp_core::rates::DSD64,
            sections,
            snr_db: None,
        }),
        dsd128: None,
    }
}

/// The restructured error-feedback block path must match the original
/// per-sample loop bit for bit, including limiter counts, overloads and
/// resets. Portable: runs on every architecture.
#[test]
fn ef_block_path_matches_reference() {
    let def = order7_def();
    // Raise max_input to let large inputs through to the quantizer so the
    // overload clamp and reset paths run too.
    for (amp, max_in) in [(0.3, 0.469), (0.45, 0.469), (1.4, 2.5)] {
        let mut def = def.clone();
        def.max_input = max_in;
        let mut a = ErrorFeedbackSdm::new(&def, dsp_core::rates::DSD64).unwrap();
        let mut b = ErrorFeedbackSdm::new(&def, dsp_core::rates::DSD64).unwrap();
        let mut seed = 42u64;
        let (mut ba, mut bb) = (Vec::new(), Vec::new());
        for &chunk in chunk_pattern().iter().cycle().take(60) {
            let input: Vec<f64> = (0..chunk)
                .map(|i| {
                    let tone = amp * (2.0 * std::f64::consts::PI * 997.0 * i as f64 / 2_822_400.0).sin();
                    tone + 0.05 * lcg(&mut seed)
                })
                .collect();
            a.process(&input, &mut ba); // auto mode -> block path
            b.process_scalar_reference(&input, &mut bb);
        }
        assert_eq!(ba, bb, "EF block path diverged (amp {amp})");
        assert_eq!(a.metrics.overloads, b.metrics.overloads, "overloads");
        assert_eq!(a.metrics.resets, b.metrics.resets, "resets");
        assert_eq!(a.metrics.limited, b.metrics.limited, "limited");
    }
}

/// The hand-scheduled EF asm block must match the original per-sample loop
/// bit for bit, including the limiter, overload and reset bookkeeping.
#[test]
fn ef_asm_block_matches_reference() {
    if !dsp_core::simd::have_avx512() {
        eprintln!("skipped: no AVX-512 on this machine");
        return;
    }
    let def = order7_def(); // 4 sections; crfb5/crfb9 cover 3/5 in gates
    for (amp, max_in) in [(0.3, 0.469), (0.45, 0.469), (1.4, 2.5)] {
        let mut def = def.clone();
        def.max_input = max_in;
        let mut a = ErrorFeedbackSdm::new(&def, dsp_core::rates::DSD64).unwrap();
        a.force_asm(true);
        let mut b = ErrorFeedbackSdm::new(&def, dsp_core::rates::DSD64).unwrap();
        let mut seed = 99u64;
        let (mut ba, mut bb) = (Vec::new(), Vec::new());
        for &chunk in chunk_pattern().iter().cycle().take(60) {
            let input: Vec<f64> = (0..chunk)
                .map(|i| {
                    let tone = amp * (2.0 * std::f64::consts::PI * 997.0 * i as f64 / 2_822_400.0).sin();
                    tone + 0.05 * lcg(&mut seed)
                })
                .collect();
            a.process(&input, &mut ba);
            b.process_scalar_reference(&input, &mut bb);
        }
        assert_eq!(ba, bb, "EF asm block diverged (amp {amp})");
        assert_eq!(a.metrics.overloads, b.metrics.overloads, "overloads");
        assert_eq!(a.metrics.resets, b.metrics.resets, "resets");
        assert_eq!(a.metrics.limited, b.metrics.limited, "limited");
    }
}

/// The AVX-512 trellis v2 kernel must match the scalar v2 reference bit for
/// bit: output bytes and the full core state (costs, histories, sections).
#[test]
fn trellis_v2_simd_matches_scalar() {
    if !dsp_core::simd::have_avx512() {
        eprintln!("skipped: no AVX-512 on this machine");
        return;
    }
    for paths in [4usize, 8, 16] {
        let mut def = order7_def();
        def.trellis = Some(TrellisParams { paths, depth: 24 });
        let mut simd = TrellisV2::new(&def, dsp_core::rates::DSD64).unwrap();
        simd.force_kernel(true);
        let mut scal = TrellisV2::new(&def, dsp_core::rates::DSD64).unwrap();
        scal.force_kernel(false);
        let mut seed = 7u64 ^ paths as u64;
        let (mut ba, mut bb) = (Vec::new(), Vec::new());
        for &chunk in chunk_pattern().iter().cycle().take(40) {
            let input: Vec<f64> = (0..chunk)
                .map(|i| {
                    0.35 * (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 2_822_400.0).sin()
                        + 0.05 * lcg(&mut seed)
                })
                .collect();
            simd.process(&input, &mut ba);
            scal.process(&input, &mut bb);
        }
        assert_eq!(ba, bb, "trellis v2 simd diverged (m={paths})");
        for p in 0..paths {
            assert!(
                simd.core.cost[p].to_bits() == scal.core.cost[p].to_bits()
                    || (simd.core.cost[p].is_infinite() && scal.core.cost[p].is_infinite()),
                "cost[{p}] mismatch (m={paths}): {} vs {}",
                simd.core.cost[p],
                scal.core.cost[p]
            );
            assert_eq!(simd.core.hist[p], scal.core.hist[p], "hist[{p}] (m={paths})");
            for j in 0..simd.core.nsec {
                assert!(
                    eq_bits(simd.core.s1[j][p], scal.core.s1[j][p]),
                    "s1[{j}][{p}] mismatch (m={paths})"
                );
                assert!(
                    eq_bits(simd.core.s2[j][p], scal.core.s2[j][p]),
                    "s2[{j}][{p}] mismatch (m={paths})"
                );
            }
        }
        assert_eq!(simd.metrics.limited, scal.metrics.limited);
    }
}
