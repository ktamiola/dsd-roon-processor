//! AVX-512 kernels for DSD-to-PCM decimation (Zen 4).
//!
//! Byte-table stage: eight consecutive outputs share their input bytes, and
//! each byte's padded table row holds its contributions to all of them side
//! by side, so one unaligned 512-bit integer load per byte adds the right
//! group to each lane: 23 `vpaddq` per 8 outputs instead of 128 scalar table
//! reads, no gathers. Integer adds are exact, so the result matches the
//! scalar reference bit for bit in any order.
//!
//! x2 decimators: lanes are 8 consecutive outputs over the even/odd split
//! history, each lane running the scalar reference's exact operation
//! sequence (broadcast coefficient, unaligned history loads, FMA), so they
//! are bit-identical too. Four octets (32 outputs) stay in flight to cover
//! Zen 4's 4-cycle FMA latency.

use core::arch::x86_64::*;

const INV_Q: f64 = 1.0 / (1u64 << 60) as f64;

/// Byte-table stage: `count` (a multiple of 8) outputs. Output i reads
/// `buf[i ..= i + 15]` (newest last); `rows` holds 256 padded rows of 32
/// lanes (see `dsd2pcm::padded_rows`).
///
/// # Safety
/// AVX-512 F/DQ required; `buf` must hold `count + 15` bytes and `out` room
/// for `count` values.
#[target_feature(enable = "avx512f,avx512dq")]
pub unsafe fn byte_stage(rows: *const i64, buf: *const u8, count: usize, out: *mut f64) {
    debug_assert_eq!(count % 8, 0);
    let scale = _mm512_set1_pd(INV_Q);
    let mut i = 0usize;
    // Two octets in flight: bytes i..i+30 feed outputs i..i+15. The byte r
    // positions after i lands at lane offset 23 - r of octet 0 (r <= 22) and
    // 31 - r of octet 1 (r >= 8).
    while i + 16 <= count {
        let b = buf.add(i);
        let mut a0 = _mm512_setzero_si512();
        let mut a1 = _mm512_setzero_si512();
        let mut c0 = _mm512_setzero_si512();
        let mut c1 = _mm512_setzero_si512();
        for r in 0..8usize {
            let row = rows.add(*b.add(r) as usize * 32);
            if r % 2 == 0 {
                a0 = _mm512_add_epi64(a0, _mm512_loadu_epi64(row.add(23 - r)));
            } else {
                c0 = _mm512_add_epi64(c0, _mm512_loadu_epi64(row.add(23 - r)));
            }
        }
        for r in 8..23usize {
            let row = rows.add(*b.add(r) as usize * 32);
            if r % 2 == 0 {
                a0 = _mm512_add_epi64(a0, _mm512_loadu_epi64(row.add(23 - r)));
                a1 = _mm512_add_epi64(a1, _mm512_loadu_epi64(row.add(31 - r)));
            } else {
                c0 = _mm512_add_epi64(c0, _mm512_loadu_epi64(row.add(23 - r)));
                c1 = _mm512_add_epi64(c1, _mm512_loadu_epi64(row.add(31 - r)));
            }
        }
        for r in 23..31usize {
            let row = rows.add(*b.add(r) as usize * 32);
            if r % 2 == 0 {
                a1 = _mm512_add_epi64(a1, _mm512_loadu_epi64(row.add(31 - r)));
            } else {
                c1 = _mm512_add_epi64(c1, _mm512_loadu_epi64(row.add(31 - r)));
            }
        }
        let y0 = _mm512_mul_pd(_mm512_cvtepi64_pd(_mm512_add_epi64(a0, c0)), scale);
        let y1 = _mm512_mul_pd(_mm512_cvtepi64_pd(_mm512_add_epi64(a1, c1)), scale);
        _mm512_storeu_pd(out.add(i), y0);
        _mm512_storeu_pd(out.add(i + 8), y1);
        i += 16;
    }
    if i < count {
        let b = buf.add(i);
        let mut a0 = _mm512_setzero_si512();
        for r in 0..23usize {
            let row = rows.add(*b.add(r) as usize * 32);
            a0 = _mm512_add_epi64(a0, _mm512_loadu_epi64(row.add(23 - r)));
        }
        _mm512_storeu_pd(out.add(i), _mm512_mul_pd(_mm512_cvtepi64_pd(a0), scale));
    }
}

/// Split `blocks` 64-byte blocks of interleaved stereo DSD frames into 32
/// left and 32 right bytes each, in time order, with one VBMI byte permute
/// (`vpermb`) per block; `perm` comes from `dsd_input::unpack_perm`.
///
/// # Safety
/// AVX-512 F/BW/VBMI required; `raw` must hold 64 * blocks bytes, `l` and
/// `r` room for 32 * blocks bytes each.
#[target_feature(enable = "avx512f,avx512bw,avx512vbmi")]
pub unsafe fn unpack_vbmi(perm: &[u8; 64], raw: *const u8, blocks: usize, l: *mut u8, r: *mut u8) {
    let idx = _mm512_loadu_si512(perm.as_ptr() as *const _);
    for k in 0..blocks {
        let v = _mm512_loadu_si512(raw.add(64 * k) as *const _);
        let p = _mm512_permutexvar_epi8(idx, v);
        _mm256_storeu_si256(l.add(32 * k) as *mut __m256i, _mm512_castsi512_si256(p));
        _mm256_storeu_si256(r.add(32 * k) as *mut __m256i, _mm512_extracti64x4_epi64::<1>(p));
    }
}

/// Split `pairs` (x[2k], x[2k+1]) into `e` and `o`: two `vpermt2pd` per 16
/// inputs.
///
/// # Safety
/// AVX-512 F; `x` must hold 2 * pairs values, `e` and `o` room for `pairs`.
#[target_feature(enable = "avx512f")]
pub unsafe fn deinterleave(x: *const f64, pairs: usize, e: *mut f64, o: *mut f64) {
    let ie = _mm512_set_epi64(14, 12, 10, 8, 6, 4, 2, 0);
    let io = _mm512_set_epi64(15, 13, 11, 9, 7, 5, 3, 1);
    let mut k = 0usize;
    while k + 8 <= pairs {
        let a = _mm512_loadu_pd(x.add(2 * k));
        let b = _mm512_loadu_pd(x.add(2 * k + 8));
        _mm512_storeu_pd(e.add(k), _mm512_permutex2var_pd(a, ie, b));
        _mm512_storeu_pd(o.add(k), _mm512_permutex2var_pd(a, io, b));
        k += 8;
    }
    while k < pairs {
        *e.add(k) = *x.add(2 * k);
        *o.add(k) = *x.add(2 * k + 1);
        k += 1;
    }
}

/// Halfband x2 decimator: `count` (multiple of 8) outputs from n0 on.
/// `e` points at e[n0], `o` at o[n0]; lane j computes
/// 0.5 o[n-P] + sum_j g[j] (e[n-P+j+1] + e[n-P-j]) for n = n0 + lane.
///
/// # Safety
/// AVX-512 F + FMA; the history behind `e`/`o` must cover 2P-1 samples and
/// the outputs' newest inputs must exist.
#[target_feature(enable = "avx512f,fma")]
pub unsafe fn halfband_dec2(g: &[f64], e: *const f64, o: *const f64, count: usize, out: *mut f64) {
    debug_assert_eq!(count % 8, 0);
    let mut k = 0usize;
    while k + 32 <= count {
        hb_octets::<4>(g, e.add(k), o.add(k), out.add(k));
        k += 32;
    }
    while k + 8 <= count {
        hb_octets::<1>(g, e.add(k), o.add(k), out.add(k));
        k += 8;
    }
}

#[inline(always)]
unsafe fn hb_octets<const NB: usize>(g: &[f64], e: *const f64, o: *const f64, out: *mut f64) {
    let p = g.len();
    let half = _mm512_set1_pd(0.5);
    let mut acc = [_mm512_setzero_pd(); NB];
    for (q, a) in acc.iter_mut().enumerate() {
        *a = _mm512_mul_pd(half, _mm512_loadu_pd(o.add(8 * q).sub(p)));
    }
    for (j, &gj) in g.iter().enumerate() {
        let c = _mm512_set1_pd(gj);
        for (q, a) in acc.iter_mut().enumerate() {
            let base = e.add(8 * q);
            let s = _mm512_add_pd(
                _mm512_loadu_pd(base.add(j + 1).sub(p)),
                _mm512_loadu_pd(base.sub(p + j)),
            );
            *a = _mm512_fmadd_pd(c, s, *a);
        }
    }
    for (q, a) in acc.iter().enumerate() {
        _mm512_storeu_pd(out.add(8 * q), *a);
    }
}

/// General FIR x2 decimator: `count` (multiple of 8) outputs from n0 on.
/// `e` points at e[n0], `o` at o[n0-1]; taps in scalar order,
/// h[2t] x e[n-t] then h[2t+1] x o[n-1-t].
///
/// # Safety
/// AVX-512 F + FMA; the history behind `e`/`o` must cover the filter and the
/// outputs' newest inputs must exist.
#[target_feature(enable = "avx512f,fma")]
pub unsafe fn fir_dec2(h: &[f64], e: *const f64, o: *const f64, count: usize, out: *mut f64) {
    debug_assert_eq!(count % 8, 0);
    let mut k = 0usize;
    while k + 32 <= count {
        fir_octets::<4>(h, e.add(k), o.add(k), out.add(k));
        k += 32;
    }
    while k + 8 <= count {
        fir_octets::<1>(h, e.add(k), o.add(k), out.add(k));
        k += 8;
    }
}

#[inline(always)]
unsafe fn fir_octets<const NB: usize>(h: &[f64], e: *const f64, o: *const f64, out: *mut f64) {
    let mut acc = [_mm512_setzero_pd(); NB];
    let pairs = h.len() / 2;
    for t in 0..pairs {
        let ce = _mm512_set1_pd(*h.get_unchecked(2 * t));
        let co = _mm512_set1_pd(*h.get_unchecked(2 * t + 1));
        for (q, a) in acc.iter_mut().enumerate() {
            *a = _mm512_fmadd_pd(ce, _mm512_loadu_pd(e.add(8 * q).sub(t)), *a);
            *a = _mm512_fmadd_pd(co, _mm512_loadu_pd(o.add(8 * q).sub(t)), *a);
        }
    }
    if h.len() % 2 == 1 {
        let t = pairs;
        let ce = _mm512_set1_pd(*h.get_unchecked(2 * t));
        for (q, a) in acc.iter_mut().enumerate() {
            *a = _mm512_fmadd_pd(ce, _mm512_loadu_pd(e.add(8 * q).sub(t)), *a);
        }
    }
    for (q, a) in acc.iter().enumerate() {
        _mm512_storeu_pd(out.add(8 * q), *a);
    }
}
