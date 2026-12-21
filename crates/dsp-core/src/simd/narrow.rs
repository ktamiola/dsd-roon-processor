//! Narrow-vector kernels for the x86-64-v3 (AVX2+FMA, 4 lanes) and aarch64
//! NEON (2 lanes) dispatch tiers: the stage-1 grouped polyphase resampler and
//! the halfband interpolator, ported from the AVX-512 kernels (`fir512.rs`,
//! `hb512.rs`) at the native vector width.
//!
//! Byte-identical by the same construction as the AVX-512 kernels: lanes run
//! across *output* samples, each lane executing exactly the scalar
//! reference's FMA sequence (same taps, same order; zero-padded coefficient
//! terms contribute `fma(x, 0.0, acc)`, which leaves the accumulator
//! unchanged up to the sign of zero — never exposed downstream).
//!
//! Selected when the effective tier is v3 on x86-64 (tier v4 machines run
//! the AVX-512 kernels instead) and always on aarch64, where NEON is the
//! baseline. See `simd::narrow_enabled()`.

#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::*;

#[cfg(target_arch = "aarch64")]
use core::arch::aarch64::*;

/// Native lane count of this tier's vectors (f64).
#[cfg(target_arch = "x86_64")]
pub const W: usize = 4;
#[cfg(target_arch = "aarch64")]
pub const W: usize = 2;

fn gcd(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

// ------------------------------------------------------ grouped resampler

/// Width-W port of `fir512::GroupedResampler`: output n taps phase
/// q = (n*M) % L at input i0 = (n*M)/L; the (q, i0-offset) pattern repeats
/// every `p_out` outputs. Outputs are grouped `g` at a time (g | p_out) with
/// a zero-padded coefficient table of `rows` x W lanes; the hot loop
/// broadcasts one history sample and does one FMA per group, four groups in
/// flight.
pub struct GroupedNarrow {
    l: usize,
    m: usize,
    /// Taps per phase of the scalar reference.
    t: usize,
    /// Schedule period in outputs / inputs.
    p_out: usize,
    p_in: usize,
    /// Outputs per group (lanes used), g | p_out, g <= W.
    g: usize,
    /// Uniform padded rows per group (t + max lane offset).
    rows: usize,
    /// coeff[(group * rows + row) * W + lane]; unaligned loads, no padding.
    coeff: Vec<f64>,
    /// Input index of row 0 relative to the period's first input.
    base_off: Vec<i64>,
    /// Newest input index needed by the group's last lane (same origin).
    need_off: Vec<i64>,
}

impl GroupedNarrow {
    pub fn new(phases_rev: &[Vec<f64>], l: usize, m: usize) -> Self {
        let t = phases_rev[0].len();
        let g = if l >= W {
            (1..=W).rev().find(|d| l % d == 0).unwrap()
        } else {
            W
        };
        let p_out = if l >= W { l } else { l * W / gcd(l, W) };
        let p_in = p_out * m / l;
        debug_assert_eq!(p_out * m % l, 0);
        let ngroups = p_out / g;
        let i0_rel = |p: usize| (p * m) / l;
        let mut dmax = 0usize;
        for gi in 0..ngroups {
            let p0 = gi * g;
            for j in 0..g {
                dmax = dmax.max(i0_rel(p0 + j) - i0_rel(p0));
            }
        }
        let rows = t + dmax;
        let mut coeff = vec![0.0f64; ngroups * rows * W];
        let mut base_off = vec![0i64; ngroups];
        let mut need_off = vec![0i64; ngroups];
        for gi in 0..ngroups {
            let p0 = gi * g;
            base_off[gi] = i0_rel(p0) as i64 - (t as i64 - 1);
            need_off[gi] = i0_rel(p0 + g - 1) as i64;
            for j in 0..g {
                let p = p0 + j;
                let q = (p * m) % l;
                let d = i0_rel(p) - i0_rel(p0);
                for s in 0..t {
                    coeff[(gi * rows + d + s) * W + j] = phases_rev[q][s];
                }
            }
        }
        Self {
            l,
            m,
            t,
            p_out,
            p_in,
            g,
            rows,
            coeff,
            base_off,
            need_off,
        }
    }

    /// Scalar reference for one output (same body as `RationalResampler`'s
    /// scalar loop); used to realign to group boundaries and for tails.
    #[inline]
    fn scalar_one(
        &self,
        phases_rev: &[Vec<f64>],
        hist: &[f64],
        base: i64,
        written: i64,
        next_out: &mut i64,
        out: &mut Vec<f64>,
    ) -> bool {
        let j = *next_out * self.m as i64;
        let i0 = j.div_euclid(self.l as i64);
        if i0 >= written {
            return false;
        }
        let q = j.rem_euclid(self.l as i64) as usize;
        let start = (i0 - base) as usize + 1 - self.t;
        let seg = &hist[start..start + self.t];
        let ph = &phases_rev[q];
        let mut acc = 0.0f64;
        for (a, b) in seg.iter().zip(ph.iter()) {
            acc = a.mul_add(*b, acc);
        }
        out.push(acc);
        *next_out += 1;
        true
    }

    /// Produce every output whose newest required input has arrived.
    #[allow(clippy::too_many_arguments)]
    pub fn produce(
        &self,
        phases_rev: &[Vec<f64>],
        hist: &[f64],
        base: i64,
        written: i64,
        next_out: &mut i64,
        out: &mut Vec<f64>,
    ) {
        loop {
            let pos = next_out.rem_euclid(self.p_out as i64) as usize;
            if pos % self.g != 0 {
                // Realign to a group boundary with scalar outputs.
                if self.scalar_one(phases_rev, hist, base, written, next_out, out) {
                    continue;
                }
                return;
            }
            // Collect up to 4 consecutive fully-available groups.
            let mut bases = [0usize; 4];
            let mut gis = [0usize; 4];
            let mut nb = 0usize;
            let mut no = *next_out;
            while nb < 4 {
                let p = no.rem_euclid(self.p_out as i64) as usize;
                let period_in = no.div_euclid(self.p_out as i64) * self.p_in as i64;
                let gi = p / self.g;
                if period_in + self.need_off[gi] >= written {
                    break;
                }
                let b = period_in + self.base_off[gi] - base;
                debug_assert!(b >= 0);
                debug_assert!(b as usize + self.rows <= hist.len());
                bases[nb] = b as usize;
                gis[nb] = gi;
                nb += 1;
                no += self.g as i64;
            }
            if nb == 0 {
                // Head of the group may still be computable: scalar tail.
                while self.scalar_one(phases_rev, hist, base, written, next_out, out) {}
                return;
            }
            let shared = gis[..nb].iter().all(|&gi| gi == gis[0]);
            unsafe {
                match (nb, shared) {
                    (4, true) => self.run_groups::<4, true>(hist.as_ptr(), &bases, &gis, out),
                    (4, false) => self.run_groups::<4, false>(hist.as_ptr(), &bases, &gis, out),
                    (3, _) => self.run_groups::<3, false>(hist.as_ptr(), &bases, &gis, out),
                    (2, _) => self.run_groups::<2, false>(hist.as_ptr(), &bases, &gis, out),
                    _ => self.run_groups::<1, false>(hist.as_ptr(), &bases, &gis, out),
                }
            }
            *next_out = no;
        }
    }

    /// Hot loop, AVX2: NB groups in flight, one broadcast + one 256-bit FMA
    /// per group per row; `g` leading lanes stored with a mask.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,fma")]
    unsafe fn run_groups<const NB: usize, const SHARED: bool>(
        &self,
        hist: *const f64,
        bases: &[usize; 4],
        gis: &[usize; 4],
        out: &mut Vec<f64>,
    ) {
        let rows = self.rows;
        let cp0 = self.coeff.as_ptr();
        let mut acc = [_mm256_setzero_pd(); NB];
        if SHARED {
            let cb = cp0.add(gis[0] * rows * W);
            for s in 0..rows {
                let c = _mm256_loadu_pd(cb.add(s * W));
                for k in 0..NB {
                    let x = _mm256_set1_pd(*hist.add(bases[k] + s));
                    acc[k] = _mm256_fmadd_pd(x, c, acc[k]);
                }
            }
        } else {
            let mut cb = [cp0; NB];
            for k in 0..NB {
                cb[k] = cp0.add(gis[k] * rows * W);
            }
            for s in 0..rows {
                for k in 0..NB {
                    let c = _mm256_loadu_pd(cb[k].add(s * W));
                    let x = _mm256_set1_pd(*hist.add(bases[k] + s));
                    acc[k] = _mm256_fmadd_pd(x, c, acc[k]);
                }
            }
        }
        let lane = |j: usize| if j < self.g { -1i64 } else { 0 };
        let mask = _mm256_set_epi64x(lane(3), lane(2), lane(1), lane(0));
        for a in acc.iter().take(NB) {
            out.reserve(W);
            let p = out.as_mut_ptr().add(out.len());
            _mm256_maskstore_pd(p, mask, *a);
            out.set_len(out.len() + self.g);
        }
    }

    /// Hot loop, NEON: NB groups in flight, one broadcast + one 128-bit FMA
    /// per group per row; g is 1 or 2.
    #[cfg(target_arch = "aarch64")]
    unsafe fn run_groups<const NB: usize, const SHARED: bool>(
        &self,
        hist: *const f64,
        bases: &[usize; 4],
        gis: &[usize; 4],
        out: &mut Vec<f64>,
    ) {
        let rows = self.rows;
        let cp0 = self.coeff.as_ptr();
        let mut acc = [vdupq_n_f64(0.0); NB];
        if SHARED {
            let cb = cp0.add(gis[0] * rows * W);
            for s in 0..rows {
                let c = vld1q_f64(cb.add(s * W));
                for k in 0..NB {
                    let x = vdupq_n_f64(*hist.add(bases[k] + s));
                    acc[k] = vfmaq_f64(acc[k], x, c);
                }
            }
        } else {
            let mut cb = [cp0; NB];
            for k in 0..NB {
                cb[k] = cp0.add(gis[k] * rows * W);
            }
            for s in 0..rows {
                for k in 0..NB {
                    let c = vld1q_f64(cb[k].add(s * W));
                    let x = vdupq_n_f64(*hist.add(bases[k] + s));
                    acc[k] = vfmaq_f64(acc[k], x, c);
                }
            }
        }
        for a in acc.iter().take(NB) {
            out.reserve(W);
            let p = out.as_mut_ptr().add(out.len());
            if self.g == 2 {
                vst1q_f64(p, *a);
            } else {
                *p = vgetq_lane_f64(*a, 0);
            }
            out.set_len(out.len() + self.g);
        }
    }
}

// ---------------------------------------------------- halfband interpolator

/// Width-W port of `hb512::hb_octets`: processes the largest multiple of W
/// input positions starting at local history index `m0` and returns how many
/// it consumed (the caller finishes the tail with the scalar loop). For each
/// input m it pushes dense(m) then hist[m - center_delay], exactly like the
/// scalar reference.
///
/// Safety: caller guarantees `m0 + count <= hist.len()`, `m0 >= t0 - 1` and
/// `m0 >= center_delay` (the scalar loop's own preconditions).
pub unsafe fn hb_narrow(
    e0_rev: &[f64],
    hist: &[f64],
    m0: usize,
    count: usize,
    center_delay: usize,
    out: &mut Vec<f64>,
) -> usize {
    let vcount = count / W * W;
    if vcount == 0 {
        return 0;
    }
    #[cfg(target_arch = "x86_64")]
    {
        hb_quads_avx2(e0_rev, hist, m0, vcount, center_delay, out);
    }
    #[cfg(target_arch = "aarch64")]
    {
        hb_pairs_neon(e0_rev, hist, m0, vcount, center_delay, out);
    }
    vcount
}

/// AVX2: 4 consecutive input positions per vector, two quads in flight,
/// dense/odd interleave via unpack + 128-bit permutes.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn hb_quads_avx2(
    e0_rev: &[f64],
    hist: &[f64],
    m0: usize,
    count: usize,
    center_delay: usize,
    out: &mut Vec<f64>,
) {
    debug_assert_eq!(count % 4, 0);
    let t0 = e0_rev.len();
    let h = hist.as_ptr();
    let c0 = e0_rev.as_ptr();

    out.reserve(2 * count);
    let mut optr = out.as_mut_ptr().add(out.len());
    let mut done = 0usize;

    // interleave([e0..e3], [o0..o3]) -> [e0,o0,e1,o1], [e2,o2,e3,o3]
    #[inline(always)]
    unsafe fn store_interleaved(optr: *mut f64, acc: __m256d, o: __m256d) {
        let lo = _mm256_unpacklo_pd(acc, o); // [e0,o0, e2,o2]
        let hi = _mm256_unpackhi_pd(acc, o); // [e1,o1, e3,o3]
        _mm256_storeu_pd(optr, _mm256_permute2f128_pd(lo, hi, 0x20));
        _mm256_storeu_pd(optr.add(4), _mm256_permute2f128_pd(lo, hi, 0x31));
    }

    // Two quads in flight to cover FMA latency.
    while done + 8 <= count {
        let b0 = m0 + done + 1 - t0;
        let mut acc0 = _mm256_setzero_pd();
        let mut acc1 = _mm256_setzero_pd();
        for s in 0..t0 {
            let c = _mm256_set1_pd(*c0.add(s));
            let x0 = _mm256_loadu_pd(h.add(b0 + s));
            let x1 = _mm256_loadu_pd(h.add(b0 + 4 + s));
            acc0 = _mm256_fmadd_pd(x0, c, acc0);
            acc1 = _mm256_fmadd_pd(x1, c, acc1);
        }
        let o0 = _mm256_loadu_pd(h.add(m0 + done - center_delay));
        let o1 = _mm256_loadu_pd(h.add(m0 + done + 4 - center_delay));
        store_interleaved(optr, acc0, o0);
        store_interleaved(optr.add(8), acc1, o1);
        optr = optr.add(16);
        done += 8;
    }
    while done + 4 <= count {
        let b0 = m0 + done + 1 - t0;
        let mut acc = _mm256_setzero_pd();
        for s in 0..t0 {
            let c = _mm256_set1_pd(*c0.add(s));
            let x = _mm256_loadu_pd(h.add(b0 + s));
            acc = _mm256_fmadd_pd(x, c, acc);
        }
        let o = _mm256_loadu_pd(h.add(m0 + done - center_delay));
        store_interleaved(optr, acc, o);
        optr = optr.add(8);
        done += 4;
    }
    out.set_len(out.len() + 2 * count);
}

/// NEON: 2 consecutive input positions per vector, four pairs in flight,
/// dense/odd interleave via zip.
#[cfg(target_arch = "aarch64")]
unsafe fn hb_pairs_neon(
    e0_rev: &[f64],
    hist: &[f64],
    m0: usize,
    count: usize,
    center_delay: usize,
    out: &mut Vec<f64>,
) {
    debug_assert_eq!(count % 2, 0);
    let t0 = e0_rev.len();
    let h = hist.as_ptr();
    let c0 = e0_rev.as_ptr();

    out.reserve(2 * count);
    let mut optr = out.as_mut_ptr().add(out.len());
    let mut done = 0usize;

    #[inline(always)]
    unsafe fn store_interleaved(optr: *mut f64, acc: float64x2_t, o: float64x2_t) {
        vst1q_f64(optr, vzip1q_f64(acc, o)); // [e0, o0]
        vst1q_f64(optr.add(2), vzip2q_f64(acc, o)); // [e1, o1]
    }

    // Four pairs in flight to cover FMA latency.
    while done + 8 <= count {
        let b0 = m0 + done + 1 - t0;
        let mut acc = [vdupq_n_f64(0.0); 4];
        for s in 0..t0 {
            let c = vdupq_n_f64(*c0.add(s));
            for (k, a) in acc.iter_mut().enumerate() {
                let x = vld1q_f64(h.add(b0 + 2 * k + s));
                *a = vfmaq_f64(*a, x, c);
            }
        }
        for (k, a) in acc.iter().enumerate() {
            let o = vld1q_f64(h.add(m0 + done + 2 * k - center_delay));
            store_interleaved(optr.add(4 * k), *a, o);
        }
        optr = optr.add(16);
        done += 8;
    }
    while done + 2 <= count {
        let b0 = m0 + done + 1 - t0;
        let mut acc = vdupq_n_f64(0.0);
        for s in 0..t0 {
            let c = vdupq_n_f64(*c0.add(s));
            let x = vld1q_f64(h.add(b0 + s));
            acc = vfmaq_f64(acc, x, c);
        }
        let o = vld1q_f64(h.add(m0 + done - center_delay));
        store_interleaved(optr, acc, o);
        optr = optr.add(4);
        done += 2;
    }
    out.set_len(out.len() + 2 * count);
}
