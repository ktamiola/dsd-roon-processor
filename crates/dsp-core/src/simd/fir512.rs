//! AVX-512 grouped polyphase resampler kernel (Zen 4).
//!
//! Byte-identical by construction: it parallelizes across up to 8 *output*
//! samples (one per vector lane). Lane j runs exactly the scalar reference's
//! FMA sequence for output j — same taps, same order — plus `fma(x, 0.0, acc)`
//! padding terms for lanes whose input window is offset, which leave the
//! accumulator unchanged (up to the sign of zero, which the chain never
//! exposes downstream).
//!
//! Schedule: output n taps phase q = (n*M) % L at input i0 = (n*M)/L, so the
//! (q, i0-offset) pattern repeats every `p_out` outputs / `p_in` inputs.
//! Outputs are grouped `g` at a time (g | p_out), each group getting a
//! 64-byte-aligned coefficient table of `rows` x 8 lanes, zero-padded so all
//! groups share one row count. The hot loop broadcasts one history sample and
//! does one 512-bit FMA per group, keeping up to 4 groups (32 outputs) in
//! flight to cover Zen 4's 4-cycle FMA latency.

use crate::simd::AlignedRows;
use core::arch::x86_64::*;

fn gcd(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

pub struct GroupedResampler {
    l: usize,
    m: usize,
    /// Taps per phase of the scalar reference.
    t: usize,
    /// Schedule period in outputs / inputs.
    p_out: usize,
    p_in: usize,
    /// Outputs per group (lanes used), g | p_out.
    g: usize,
    /// Uniform padded rows per group (t + max lane offset).
    rows: usize,
    ngroups: usize,
    /// coeff[(group * rows + row) * 8 + lane], 64-byte aligned rows.
    coeff: AlignedRows,
    /// Input index of row 0 relative to the period's first input.
    base_off: Vec<i64>,
    /// Newest input index needed by the group's last lane (same origin).
    need_off: Vec<i64>,
    mask: u8,
}

impl GroupedResampler {
    pub fn new(phases_rev: &[Vec<f64>], l: usize, m: usize) -> Self {
        let t = phases_rev[0].len();
        let g = if l >= 8 {
            (1..=8usize).rev().find(|d| l % d == 0).unwrap()
        } else {
            8
        };
        let p_out = if l >= 8 { l } else { l * 8 / gcd(l, 8) };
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
        let mut coeff = AlignedRows::zeroed(ngroups * rows);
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
                    coeff.row_mut(gi * rows + d + s)[j] = phases_rev[q][s];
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
            ngroups,
            coeff,
            base_off,
            need_off,
            mask: ((1u16 << g) - 1) as u8,
        }
    }

    /// Scalar reference for one output (same body as `RationalResampler`'s
    /// scalar loop); used to realign to group boundaries and for partial
    /// group tails. Returns false when the newest required input is missing.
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

    /// Hot loop: NB groups in flight, one broadcast + one 512-bit FMA per
    /// group per row. SHARED hoists the coefficient load when all groups use
    /// the same table (integer-L upsampling).
    #[target_feature(enable = "avx512f,avx512dq,avx512vl,fma")]
    unsafe fn run_groups<const NB: usize, const SHARED: bool>(
        &self,
        hist: *const f64,
        bases: &[usize; 4],
        gis: &[usize; 4],
        out: &mut Vec<f64>,
    ) {
        let rows = self.rows;
        let cp0 = self.coeff.as_ptr();
        let mut acc = [_mm512_setzero_pd(); NB];
        if SHARED {
            let cb = cp0.add(gis[0] * rows * 8);
            for s in 0..rows {
                let c = _mm512_load_pd(cb.add(s * 8));
                for k in 0..NB {
                    let x = _mm512_set1_pd(*hist.add(bases[k] + s));
                    acc[k] = _mm512_fmadd_pd(x, c, acc[k]);
                }
            }
        } else {
            let mut cb = [cp0; NB];
            for k in 0..NB {
                cb[k] = cp0.add(gis[k] * rows * 8);
            }
            for s in 0..rows {
                for k in 0..NB {
                    let c = _mm512_load_pd(cb[k].add(s * 8));
                    let x = _mm512_set1_pd(*hist.add(bases[k] + s));
                    acc[k] = _mm512_fmadd_pd(x, c, acc[k]);
                }
            }
        }
        for a in acc.iter().take(NB) {
            out.reserve(8);
            let p = out.as_mut_ptr().add(out.len());
            _mm512_mask_storeu_pd(p, self.mask, *a);
            out.set_len(out.len() + self.g);
        }
    }
}
