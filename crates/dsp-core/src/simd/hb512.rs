//! AVX-512 halfband interpolator kernel (Zen 4).
//!
//! Byte-identical to the scalar reference: 8 consecutive input positions per
//! vector, lane j accumulating the dense-branch dot product in exactly the
//! scalar tap order (broadcast coefficient, shifted unaligned signal loads).
//! The odd (pure-delay) outputs are loaded as a block and interleaved with
//! the dense results via two-source permutes (`vpermt2pd`), storing two
//! 64-byte vectors per 8 inputs. Two octets stay in flight to cover FMA
//! latency.

use core::arch::x86_64::*;

/// Process `count` (multiple of 8) input positions starting at local history
/// index `m0`. For each m: pushes dense(m) then hist[m - center_delay].
///
/// Safety: caller guarantees AVX-512 F/DQ/VL + FMA, `m0 + count <= hist.len()`,
/// `m0 >= t0 - 1` and `m0 >= center_delay` (same preconditions the scalar
/// loop relies on).
#[target_feature(enable = "avx512f,avx512dq,avx512vl,fma")]
pub unsafe fn hb_octets(
    e0_rev: &[f64],
    hist: &[f64],
    m0: usize,
    count: usize,
    center_delay: usize,
    out: &mut Vec<f64>,
) {
    debug_assert_eq!(count % 8, 0);
    let t0 = e0_rev.len();
    let h = hist.as_ptr();
    let c0 = e0_rev.as_ptr();
    // Interleave patterns: lo = [e0,o0,e1,o1,e2,o2,e3,o3], hi = [e4,o4..e7,o7].
    let idx_lo = _mm512_set_epi64(11, 3, 10, 2, 9, 1, 8, 0);
    let idx_hi = _mm512_set_epi64(15, 7, 14, 6, 13, 5, 12, 4);

    out.reserve(2 * count);
    let mut optr = out.as_mut_ptr().add(out.len());
    let mut done = 0usize;

    // Two octets in flight.
    while done + 16 <= count {
        let b0 = m0 + done + 1 - t0;
        let mut acc0 = _mm512_setzero_pd();
        let mut acc1 = _mm512_setzero_pd();
        for s in 0..t0 {
            let c = _mm512_set1_pd(*c0.add(s));
            let x0 = _mm512_loadu_pd(h.add(b0 + s));
            let x1 = _mm512_loadu_pd(h.add(b0 + 8 + s));
            acc0 = _mm512_fmadd_pd(x0, c, acc0);
            acc1 = _mm512_fmadd_pd(x1, c, acc1);
        }
        let o0 = _mm512_loadu_pd(h.add(m0 + done - center_delay));
        let o1 = _mm512_loadu_pd(h.add(m0 + done + 8 - center_delay));
        _mm512_storeu_pd(optr, _mm512_permutex2var_pd(acc0, idx_lo, o0));
        _mm512_storeu_pd(optr.add(8), _mm512_permutex2var_pd(acc0, idx_hi, o0));
        _mm512_storeu_pd(optr.add(16), _mm512_permutex2var_pd(acc1, idx_lo, o1));
        _mm512_storeu_pd(optr.add(24), _mm512_permutex2var_pd(acc1, idx_hi, o1));
        optr = optr.add(32);
        done += 16;
    }
    while done + 8 <= count {
        let b0 = m0 + done + 1 - t0;
        let mut acc = _mm512_setzero_pd();
        for s in 0..t0 {
            let c = _mm512_set1_pd(*c0.add(s));
            let x = _mm512_loadu_pd(h.add(b0 + s));
            acc = _mm512_fmadd_pd(x, c, acc);
        }
        let o = _mm512_loadu_pd(h.add(m0 + done - center_delay));
        _mm512_storeu_pd(optr, _mm512_permutex2var_pd(acc, idx_lo, o));
        _mm512_storeu_pd(optr.add(8), _mm512_permutex2var_pd(acc, idx_hi, o));
        optr = optr.add(16);
        done += 8;
    }
    out.set_len(out.len() + 2 * count);
}
