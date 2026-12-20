//! AVX-512 trellis v2 kernel (Zen 4), bit-exact against
//! `TrellisCore::step_scalar`.
//!
//! Selection sorts the candidate keys (cost bits with the low 6 mantissa bits
//! replaced by the candidate index — unique, so any correct sort yields the
//! same order as the scalar `sort_unstable`) with branch-free bitonic
//! networks of `vpminuq`/`vpmaxuq` plus lane permutes. Parent states, errors,
//! costs and histories are gathered with register permutes (`vpermpd` /
//! `vpermt2pd`), never memory gathers. With up to 16 paths the whole state
//! (per-section DF2T states, costs, histories) lives in vector registers for
//! the duration of a `process` call.
//!
//! Dead lanes (m = 4 padding to the 8-lane vector) keep cost = +inf; their
//! keys carry candidate indices >= 2m, so they sort after every live
//! candidate (killed paths included, whose indices stay < 2m) and are never
//! selected — matching the scalar reference, which only considers 2m
//! candidates.

use crate::sdm::{SdmMetrics, TrellisCore, MAX_SECTIONS};
use core::arch::x86_64::*;

// ---- bitonic building blocks --------------------------------------------

/// Compare-exchange: lanes in `himask` receive max(v, partner), others min.
#[inline(always)]
unsafe fn cx(v: __m512i, pidx: __m512i, himask: __mmask8) -> __m512i {
    let p = _mm512_permutexvar_epi64(pidx, v);
    let mn = _mm512_min_epu64(v, p);
    let mx = _mm512_max_epu64(v, p);
    _mm512_mask_blend_epi64(himask, mn, mx)
}

struct SortNets {
    swap1: __m512i,
    swap2: __m512i,
    swap4: __m512i,
    rev8: __m512i,
}

impl SortNets {
    #[inline(always)]
    unsafe fn new() -> Self {
        Self {
            swap1: _mm512_set_epi64(6, 7, 4, 5, 2, 3, 0, 1),
            swap2: _mm512_set_epi64(5, 4, 7, 6, 1, 0, 3, 2),
            swap4: _mm512_set_epi64(3, 2, 1, 0, 7, 6, 5, 4),
            rev8: _mm512_set_epi64(0, 1, 2, 3, 4, 5, 6, 7),
        }
    }

    /// Full ascending bitonic sort of 8 u64 lanes.
    #[inline(always)]
    unsafe fn sort8(&self, v: __m512i) -> __m512i {
        let v = cx(v, self.swap1, 0x66);
        let v = cx(v, self.swap2, 0x3C);
        let v = cx(v, self.swap1, 0x5A);
        let v = cx(v, self.swap4, 0xF0);
        let v = cx(v, self.swap2, 0xCC);
        cx(v, self.swap1, 0xAA)
    }

    /// Ascending merge of one bitonic 8-lane sequence.
    #[inline(always)]
    unsafe fn bmerge8(&self, v: __m512i) -> __m512i {
        let v = cx(v, self.swap4, 0xF0);
        let v = cx(v, self.swap2, 0xCC);
        cx(v, self.swap1, 0xAA)
    }

    /// Sorted(a) + sorted(b) -> fully sorted 16 lanes (lo, hi).
    #[inline(always)]
    unsafe fn merge_2x8(&self, a: __m512i, b: __m512i) -> (__m512i, __m512i) {
        let rb = _mm512_permutexvar_epi64(self.rev8, b);
        let lo = _mm512_min_epu64(a, rb);
        let hi = _mm512_max_epu64(a, rb);
        (self.bmerge8(lo), self.bmerge8(hi))
    }
}

// ---- shared per-step helpers ---------------------------------------------

const KEY_MASK: i64 = !0x3Fi64;

#[inline(always)]
unsafe fn keys_of(c: __m512d, idxv: __m512i) -> __m512i {
    _mm512_or_si512(
        _mm512_and_si512(_mm512_castpd_si512(c), _mm512_set1_epi64(KEY_MASK)),
        idxv,
    )
}

#[inline(always)]
unsafe fn neg_pd(v: __m512d) -> __m512d {
    _mm512_castsi512_pd(_mm512_xor_si512(
        _mm512_castpd_si512(v),
        _mm512_set1_epi64(i64::MIN),
    ))
}

#[inline(always)]
unsafe fn lane0_pd(v: __m512d) -> f64 {
    _mm512_cvtsd_f64(v)
}

#[inline(always)]
unsafe fn lane0_epi64(v: __m512i) -> u64 {
    _mm_cvtsi128_si64(_mm512_castsi512_si128(v)) as u64
}

#[inline(always)]
fn limit_input(x: f64, max_input: f64, metrics: &mut SdmMetrics) -> f64 {
    if x.abs() > max_input {
        metrics.limited += 1;
        x.clamp(-max_input, max_input)
    } else {
        x
    }
}

/// Entry point: dispatch on the path count. Caller checked AVX-512.
///
/// # Safety
/// Requires AVX-512 F/DQ/VL/BW and FMA (checked by the caller via
/// `simd::have_avx512`).
#[allow(clippy::too_many_arguments)]
pub unsafe fn run(
    core: &mut TrellisCore,
    input: &[f64],
    max_input: f64,
    metrics: &mut SdmMetrics,
    acc: &mut u8,
    nbits: &mut u8,
    bytes: &mut Vec<u8>,
) {
    match core.m {
        4 => run_m48::<4>(core, input, max_input, metrics, acc, nbits, bytes),
        8 => run_m48::<8>(core, input, max_input, metrics, acc, nbits, bytes),
        16 => run_m16(core, input, max_input, metrics, acc, nbits, bytes),
        _ => {
            // No specialized kernel: scalar reference.
            for &x in input {
                let u = limit_input(x, max_input, metrics);
                let bit = core.step_scalar(u);
                *acc = (*acc << 1) | bit as u8;
                *nbits += 1;
                if *nbits == 8 {
                    bytes.push(*acc);
                    *acc = 0;
                    *nbits = 0;
                }
            }
        }
    }
}

// ---- m = 4 / 8: one 8-lane state register --------------------------------

#[allow(clippy::too_many_arguments)]
#[target_feature(enable = "avx512f,avx512dq,avx512vl,avx512bw,fma")]
unsafe fn run_m48<const M: usize>(
    core: &mut TrellisCore,
    input: &[f64],
    max_input: f64,
    metrics: &mut SdmMetrics,
    acc: &mut u8,
    nbits: &mut u8,
    bytes: &mut Vec<u8>,
) {
    let nsec = core.nsec;
    let nets = SortNets::new();
    let one = _mm512_set1_pd(1.0);
    let mone = _mm512_set1_pd(-1.0);
    let lam = _mm512_set1_pd(core.lambda);
    let infv = _mm512_set1_pd(f64::INFINITY);
    let lsb = _mm512_set1_epi64(1);
    // Candidate indices: lane p -> 2p (positive branch), 2p+1 (negative).
    let idx_even = _mm512_set_epi64(14, 12, 10, 8, 6, 4, 2, 0);
    let idx_odd = _mm512_set_epi64(15, 13, 11, 9, 7, 5, 3, 1);
    let shift_cnt = _mm_cvtsi32_si128((core.depth - 1) as i32);
    // Dead-lane padding mask for m = 4 (lanes >= m stay at +inf cost).
    let dead: __mmask8 = if M == 4 { 0xF0 } else { 0x00 };

    let mut b1v = [_mm512_setzero_pd(); MAX_SECTIONS];
    let mut b2v = [_mm512_setzero_pd(); MAX_SECTIONS];
    let mut a1v = [_mm512_setzero_pd(); MAX_SECTIONS];
    let mut a2v = [_mm512_setzero_pd(); MAX_SECTIONS];
    for j in 0..nsec {
        b1v[j] = _mm512_set1_pd(core.sec[j][0]);
        b2v[j] = _mm512_set1_pd(core.sec[j][1]);
        a1v[j] = _mm512_set1_pd(core.sec[j][2]);
        a2v[j] = _mm512_set1_pd(core.sec[j][3]);
    }

    let mut s1 = [_mm512_setzero_pd(); MAX_SECTIONS];
    let mut s2 = [_mm512_setzero_pd(); MAX_SECTIONS];
    for j in 0..nsec {
        s1[j] = _mm512_load_pd(core.s1[j].as_ptr());
        s2[j] = _mm512_load_pd(core.s2[j].as_ptr());
    }
    let mut cost = _mm512_load_pd(core.cost.as_ptr());
    let mut hist = _mm512_load_epi64(core.hist.as_ptr() as *const i64);

    let mut a = *acc;
    let mut nb = *nbits;
    for &xin in input {
        let u = limit_input(xin, max_input, metrics);
        // y = u + sum_j s1[j]
        let mut y = _mm512_set1_pd(u);
        for s in s1.iter().take(nsec) {
            y = _mm512_add_pd(y, *s);
        }
        let ep = _mm512_sub_pd(one, y);
        let en = _mm512_sub_pd(mone, y);
        let cp = _mm512_fmadd_pd(cost, lam, _mm512_mul_pd(ep, ep));
        let cn = _mm512_fmadd_pd(cost, lam, _mm512_mul_pd(en, en));
        let kp = keys_of(cp, idx_even);
        let kn = keys_of(cn, idx_odd);
        // Sorted 16 candidates; survivors are the first M of the low half.
        let (keys, _) = nets.merge_2x8(nets.sort8(kp), nets.sort8(kn));
        let idx = _mm512_and_si512(keys, _mm512_set1_epi64(0x3F));
        let parent = _mm512_srli_epi64::<1>(idx);
        let oddm = _mm512_test_epi64_mask(idx, lsb);
        // Gather survivor error, cost, history and states by parent index.
        let e = _mm512_mask_blend_pd(
            oddm,
            _mm512_permutexvar_pd(parent, ep),
            _mm512_permutexvar_pd(parent, en),
        );
        let ncost = _mm512_mask_blend_pd(
            oddm,
            _mm512_permutexvar_pd(parent, cp),
            _mm512_permutexvar_pd(parent, cn),
        );
        let hpar = _mm512_permutexvar_epi64(parent, hist);
        let posb = _mm512_xor_si512(_mm512_and_si512(idx, lsb), lsb);
        hist = _mm512_or_si512(_mm512_slli_epi64::<1>(hpar), posb);
        let mut x = e;
        for j in 0..nsec {
            let s1o = _mm512_permutexvar_pd(parent, s1[j]);
            let s2o = _mm512_permutexvar_pd(parent, s2[j]);
            let pj = _mm512_add_pd(x, s1o);
            let t = _mm512_sub_pd(s2o, _mm512_mul_pd(a1v[j], pj));
            s1[j] = _mm512_fmadd_pd(b1v[j], x, t);
            s2[j] = _mm512_fmadd_pd(b2v[j], x, neg_pd(_mm512_mul_pd(a2v[j], pj)));
            x = pj;
        }
        cost = _mm512_mask_mov_pd(ncost, dead, infv);
        // Normalize (slot 0 is the minimum).
        let c0 = lane0_pd(cost);
        if c0 > 1e6 {
            cost = _mm512_sub_pd(cost, _mm512_set1_pd(c0));
        }
        // Emit the decided bit; kill disagreeing paths.
        let h0 = lane0_epi64(hist);
        let decided = (h0 >> (core.depth - 1)) & 1 == 1;
        let bitl = _mm512_and_si512(_mm512_srl_epi64(hist, shift_cnt), lsb);
        let kill = _mm512_cmpneq_epu64_mask(bitl, _mm512_set1_epi64(decided as i64));
        cost = _mm512_mask_mov_pd(cost, kill, infv);

        a = (a << 1) | decided as u8;
        nb += 1;
        if nb == 8 {
            bytes.push(a);
            a = 0;
            nb = 0;
        }
    }
    *acc = a;
    *nbits = nb;

    for j in 0..nsec {
        _mm512_store_pd(core.s1[j].as_mut_ptr(), s1[j]);
        _mm512_store_pd(core.s2[j].as_mut_ptr(), s2[j]);
    }
    _mm512_store_pd(core.cost.as_mut_ptr(), cost);
    _mm512_store_epi64(core.hist.as_mut_ptr() as *mut i64, hist);
}

// ---- m = 16: two 8-lane registers per array ------------------------------

#[allow(clippy::too_many_arguments)]
#[target_feature(enable = "avx512f,avx512dq,avx512vl,avx512bw,fma")]
unsafe fn run_m16(
    core: &mut TrellisCore,
    input: &[f64],
    max_input: f64,
    metrics: &mut SdmMetrics,
    acc: &mut u8,
    nbits: &mut u8,
    bytes: &mut Vec<u8>,
) {
    let nsec = core.nsec;
    let nets = SortNets::new();
    let one = _mm512_set1_pd(1.0);
    let mone = _mm512_set1_pd(-1.0);
    let lam = _mm512_set1_pd(core.lambda);
    let infv = _mm512_set1_pd(f64::INFINITY);
    let lsb = _mm512_set1_epi64(1);
    // Candidate indices 0..31: lo paths 0..7, hi paths 8..15.
    let idx_even_lo = _mm512_set_epi64(14, 12, 10, 8, 6, 4, 2, 0);
    let idx_odd_lo = _mm512_set_epi64(15, 13, 11, 9, 7, 5, 3, 1);
    let idx_even_hi = _mm512_set_epi64(30, 28, 26, 24, 22, 20, 18, 16);
    let idx_odd_hi = _mm512_set_epi64(31, 29, 27, 25, 23, 21, 19, 17);
    let shift_cnt = _mm_cvtsi32_si128((core.depth - 1) as i32);

    let mut b1v = [_mm512_setzero_pd(); MAX_SECTIONS];
    let mut b2v = [_mm512_setzero_pd(); MAX_SECTIONS];
    let mut a1v = [_mm512_setzero_pd(); MAX_SECTIONS];
    let mut a2v = [_mm512_setzero_pd(); MAX_SECTIONS];
    for j in 0..nsec {
        b1v[j] = _mm512_set1_pd(core.sec[j][0]);
        b2v[j] = _mm512_set1_pd(core.sec[j][1]);
        a1v[j] = _mm512_set1_pd(core.sec[j][2]);
        a2v[j] = _mm512_set1_pd(core.sec[j][3]);
    }

    let mut s1l = [_mm512_setzero_pd(); MAX_SECTIONS];
    let mut s1h = [_mm512_setzero_pd(); MAX_SECTIONS];
    let mut s2l = [_mm512_setzero_pd(); MAX_SECTIONS];
    let mut s2h = [_mm512_setzero_pd(); MAX_SECTIONS];
    for j in 0..nsec {
        s1l[j] = _mm512_load_pd(core.s1[j].as_ptr());
        s1h[j] = _mm512_load_pd(core.s1[j].as_ptr().add(8));
        s2l[j] = _mm512_load_pd(core.s2[j].as_ptr());
        s2h[j] = _mm512_load_pd(core.s2[j].as_ptr().add(8));
    }
    let mut cost_l = _mm512_load_pd(core.cost.as_ptr());
    let mut cost_h = _mm512_load_pd(core.cost.as_ptr().add(8));
    let mut hist_l = _mm512_load_epi64(core.hist.as_ptr() as *const i64);
    let mut hist_h = _mm512_load_epi64(core.hist.as_ptr().add(8) as *const i64);

    let mut a = *acc;
    let mut nb = *nbits;
    for &xin in input {
        let u = limit_input(xin, max_input, metrics);
        let mut y_l = _mm512_set1_pd(u);
        let mut y_h = y_l;
        for j in 0..nsec {
            y_l = _mm512_add_pd(y_l, s1l[j]);
            y_h = _mm512_add_pd(y_h, s1h[j]);
        }
        let ep_l = _mm512_sub_pd(one, y_l);
        let ep_h = _mm512_sub_pd(one, y_h);
        let en_l = _mm512_sub_pd(mone, y_l);
        let en_h = _mm512_sub_pd(mone, y_h);
        let cp_l = _mm512_fmadd_pd(cost_l, lam, _mm512_mul_pd(ep_l, ep_l));
        let cp_h = _mm512_fmadd_pd(cost_h, lam, _mm512_mul_pd(ep_h, ep_h));
        let cn_l = _mm512_fmadd_pd(cost_l, lam, _mm512_mul_pd(en_l, en_l));
        let cn_h = _mm512_fmadd_pd(cost_h, lam, _mm512_mul_pd(en_h, en_h));
        // Sort the 32 candidate keys; keep the sorted low 16.
        let (pa, pb) = nets.merge_2x8(
            nets.sort8(keys_of(cp_l, idx_even_lo)),
            nets.sort8(keys_of(cp_h, idx_even_hi)),
        );
        let (na, nbv) = nets.merge_2x8(
            nets.sort8(keys_of(cn_l, idx_odd_lo)),
            nets.sort8(keys_of(cn_h, idx_odd_hi)),
        );
        // merge 2x16 -> low 16 of the sorted 32
        let rb0 = _mm512_permutexvar_epi64(nets.rev8, nbv);
        let rb1 = _mm512_permutexvar_epi64(nets.rev8, na);
        let l0 = _mm512_min_epu64(pa, rb0);
        let l1 = _mm512_min_epu64(pb, rb1);
        let u0 = _mm512_min_epu64(l0, l1);
        let w0 = _mm512_max_epu64(l0, l1);
        let keys_lo = nets.bmerge8(u0);
        let keys_hi = nets.bmerge8(w0);

        let idx_l = _mm512_and_si512(keys_lo, _mm512_set1_epi64(0x3F));
        let idx_h = _mm512_and_si512(keys_hi, _mm512_set1_epi64(0x3F));
        let par_l = _mm512_srli_epi64::<1>(idx_l);
        let par_h = _mm512_srli_epi64::<1>(idx_h);
        let odd_l = _mm512_test_epi64_mask(idx_l, lsb);
        let odd_h = _mm512_test_epi64_mask(idx_h, lsb);

        let e_l = _mm512_mask_blend_pd(
            odd_l,
            _mm512_permutex2var_pd(ep_l, par_l, ep_h),
            _mm512_permutex2var_pd(en_l, par_l, en_h),
        );
        let e_h = _mm512_mask_blend_pd(
            odd_h,
            _mm512_permutex2var_pd(ep_l, par_h, ep_h),
            _mm512_permutex2var_pd(en_l, par_h, en_h),
        );
        let nc_l = _mm512_mask_blend_pd(
            odd_l,
            _mm512_permutex2var_pd(cp_l, par_l, cp_h),
            _mm512_permutex2var_pd(cn_l, par_l, cn_h),
        );
        let nc_h = _mm512_mask_blend_pd(
            odd_h,
            _mm512_permutex2var_pd(cp_l, par_h, cp_h),
            _mm512_permutex2var_pd(cn_l, par_h, cn_h),
        );
        let hp_l = _mm512_permutex2var_epi64(hist_l, par_l, hist_h);
        let hp_h = _mm512_permutex2var_epi64(hist_l, par_h, hist_h);
        let pos_l = _mm512_xor_si512(_mm512_and_si512(idx_l, lsb), lsb);
        let pos_h = _mm512_xor_si512(_mm512_and_si512(idx_h, lsb), lsb);
        hist_l = _mm512_or_si512(_mm512_slli_epi64::<1>(hp_l), pos_l);
        hist_h = _mm512_or_si512(_mm512_slli_epi64::<1>(hp_h), pos_h);

        let mut x_l = e_l;
        let mut x_h = e_h;
        for j in 0..nsec {
            let s1o_l = _mm512_permutex2var_pd(s1l[j], par_l, s1h[j]);
            let s1o_h = _mm512_permutex2var_pd(s1l[j], par_h, s1h[j]);
            let s2o_l = _mm512_permutex2var_pd(s2l[j], par_l, s2h[j]);
            let s2o_h = _mm512_permutex2var_pd(s2l[j], par_h, s2h[j]);
            let pj_l = _mm512_add_pd(x_l, s1o_l);
            let pj_h = _mm512_add_pd(x_h, s1o_h);
            let t_l = _mm512_sub_pd(s2o_l, _mm512_mul_pd(a1v[j], pj_l));
            let t_h = _mm512_sub_pd(s2o_h, _mm512_mul_pd(a1v[j], pj_h));
            s1l[j] = _mm512_fmadd_pd(b1v[j], x_l, t_l);
            s1h[j] = _mm512_fmadd_pd(b1v[j], x_h, t_h);
            s2l[j] = _mm512_fmadd_pd(b2v[j], x_l, neg_pd(_mm512_mul_pd(a2v[j], pj_l)));
            s2h[j] = _mm512_fmadd_pd(b2v[j], x_h, neg_pd(_mm512_mul_pd(a2v[j], pj_h)));
            x_l = pj_l;
            x_h = pj_h;
        }
        cost_l = nc_l;
        cost_h = nc_h;
        let c0 = lane0_pd(cost_l);
        if c0 > 1e6 {
            let c0v = _mm512_set1_pd(c0);
            cost_l = _mm512_sub_pd(cost_l, c0v);
            cost_h = _mm512_sub_pd(cost_h, c0v);
        }
        let h0 = lane0_epi64(hist_l);
        let decided = (h0 >> (core.depth - 1)) & 1 == 1;
        let dv = _mm512_set1_epi64(decided as i64);
        let bit_l = _mm512_and_si512(_mm512_srl_epi64(hist_l, shift_cnt), lsb);
        let bit_h = _mm512_and_si512(_mm512_srl_epi64(hist_h, shift_cnt), lsb);
        let kill_l = _mm512_cmpneq_epu64_mask(bit_l, dv);
        let kill_h = _mm512_cmpneq_epu64_mask(bit_h, dv);
        cost_l = _mm512_mask_mov_pd(cost_l, kill_l, infv);
        cost_h = _mm512_mask_mov_pd(cost_h, kill_h, infv);

        a = (a << 1) | decided as u8;
        nb += 1;
        if nb == 8 {
            bytes.push(a);
            a = 0;
            nb = 0;
        }
    }
    *acc = a;
    *nbits = nb;

    for j in 0..nsec {
        _mm512_store_pd(core.s1[j].as_mut_ptr(), s1l[j]);
        _mm512_store_pd(core.s1[j].as_mut_ptr().add(8), s1h[j]);
        _mm512_store_pd(core.s2[j].as_mut_ptr(), s2l[j]);
        _mm512_store_pd(core.s2[j].as_mut_ptr().add(8), s2h[j]);
    }
    _mm512_store_pd(core.cost.as_mut_ptr(), cost_l);
    _mm512_store_pd(core.cost.as_mut_ptr().add(8), cost_h);
    _mm512_store_epi64(core.hist.as_mut_ptr() as *mut i64, hist_l);
    _mm512_store_epi64(core.hist.as_mut_ptr().add(8) as *mut i64, hist_h);
}
