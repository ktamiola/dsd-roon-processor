//! Bit-exactness of the narrow (AVX2 / NEON) kernels against the scalar
//! reference: the stage-1 grouped resampler and the halfband interpolator.
//!
//! On aarch64 (Apple Silicon dev machine, arm64 CI under QEMU) the NEON
//! kernels are the natural tier and run as-is. On x86-64 machines with AVX2
//! the test forces tier v3 so the AVX2 kernels build even when the machine
//! has AVX-512 (the Zen 4 server). One test function: the tier override is
//! process-global.

use dsp_core::filter_design::{design_upsampler, halfband, halfband_cascade_specs};
use dsp_core::fir::RationalResampler;
use dsp_core::halfband::HalfbandStage;
use dsp_core::simd::cpu::{self, Tier};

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
        assert!(
            eq_bits(*x, *y),
            "{name}: mismatch at {i}: {x:?} ({:#x}) vs {y:?} ({:#x})",
            x.to_bits(),
            y.to_bits()
        );
    }
}

/// The tier under which the narrow kernels build on this machine, or None.
fn narrow_tier() -> Option<Tier> {
    #[cfg(target_arch = "aarch64")]
    {
        Some(Tier::Base)
    }
    #[cfg(target_arch = "x86_64")]
    {
        (cpu::profile().max_tier >= Tier::X86V3).then_some(Tier::X86V3)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        None
    }
}

#[test]
fn narrow_kernels_bitexact() {
    let Some(tier) = narrow_tier() else {
        eprintln!("skipped: no narrow kernel tier on this machine");
        return;
    };
    cpu::force_tier(Some(tier));
    eprintln!(
        "cpu: {}; forcing tier {} (narrow width {})",
        cpu::profile().summary(),
        tier.id(),
        dsp_core::simd::narrow::W,
    );

    // ---- stage-1 resampler, every supported conversion family.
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
        let mut vec_rs = RationalResampler::new(&proto, l, m);
        vec_rs.force_kernel(true); // narrow kernel at the forced tier
        let mut scal = RationalResampler::new(&proto, l, m);
        scal.force_kernel(false);
        let mut seed = 0x51de_c0deu64 ^ ((l as u64) << 8) ^ m as u64;
        let (mut oa, mut ob) = (Vec::new(), Vec::new());
        for (it, &chunk) in chunk_pattern().iter().cycle().take(40).enumerate() {
            let input: Vec<f64> = (0..chunk)
                .map(|_| if it % 7 == 3 { 0.0 } else { lcg(&mut seed) })
                .collect();
            vec_rs.process(&input, &mut oa);
            scal.process(&input, &mut ob);
        }
        assert!(!oa.is_empty(), "no output for l={l} m={m}");
        compare_streams(&format!("narrow resampler l={l} m={m}"), &oa, &ob);
    }

    // ---- halfband stages, every cascade spec.
    for (n, beta) in halfband_cascade_specs() {
        assert_eq!(halfband(n, beta).len(), n);
        let mut vec_hb = HalfbandStage::new(n, beta);
        vec_hb.force_kernel(true);
        let mut scal = HalfbandStage::new(n, beta);
        scal.force_kernel(false);
        let mut seed = 0x0db5_0123u64 ^ n as u64;
        let (mut oa, mut ob) = (Vec::new(), Vec::new());
        for &chunk in chunk_pattern().iter().cycle().take(30) {
            let input: Vec<f64> = (0..chunk).map(|_| lcg(&mut seed)).collect();
            vec_hb.process(&input, &mut oa);
            scal.process(&input, &mut ob);
        }
        compare_streams(&format!("narrow halfband n={n}"), &oa, &ob);
    }

    cpu::force_tier(None);
}
