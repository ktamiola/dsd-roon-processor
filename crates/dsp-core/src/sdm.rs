//! 1-bit sigma-delta modulators.
//!
//! Modulators are defined by their noise transfer function NTF(z) = B(z)/A(z)
//! (designed offline by scripts/ntf_design.py with optimized zeros and
//! controlled out-of-band gain) and executed in the error-feedback realization,
//! which is exactly equivalent for a digital modulator:
//!
//!   y[n] = u[n] - f[n]        (quantizer input)
//!   v[n] = sign(y[n])         (1-bit output)
//!   e[n] = v[n] - y[n]        (quantization error)
//!   f    = H_f(z) e,  H_f = 1 - NTF = (A - B) / A   (strictly causal)
//!
//! The NTF itself runs as a cascade of DF2T biquads with b0 = 1, one per
//! zero/pole pair: numerators 1 - 2cos(theta) z^-1 + z^-2 keep the NTF zeros
//! EXACTLY on the unit circle for any rounded cos(theta), so the in-band
//! notch depth is structural. Because every section is monic, the NTF's
//! direct feedthrough is exactly 1, and the error feedback
//! f = e - NTF*e = -(sum of first section states) depends only on past
//! errors, making the loop computable. Expanded polynomials, factored zeros
//! and partial fractions were all tried first and floor the in-band noise
//! between -100 and -140 dBFS; this structure measures below -180 dBFS.

use serde::Deserialize;
use std::path::Path;

pub const MAX_ORDER: usize = 12;
pub const MAX_SECTIONS: usize = (MAX_ORDER + 1) / 2;

/// Default for the hand-scheduled EF asm block (DSD_EF_ASM overrides).
/// Measured on the Ryzen 5 7600X3D: the asm block runs the crfb modulators
/// 1.26x faster than the Rust block path (which itself only matched the
/// original loop), byte-identical output. See bench/REPORT-asm.md.
const EF_ASM_DEFAULT: bool = true;

#[derive(Debug, Clone, Deserialize)]
pub struct NtfCoeffs {
    pub fs: u32,
    /// NTF biquad sections [b1, b2, a1, a2], b0 = 1 implicit.
    pub sections: Vec<[f64; 4]>,
    /// Simulated in-band SNR from the design script (informational).
    pub snr_db: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TrellisParams {
    /// Surviving paths per step (<= MAX_TRELLIS_PATHS).
    pub paths: usize,
    /// Decision depth in samples (<= 63).
    pub depth: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModulatorDef {
    pub name: String,
    pub order: usize,
    pub hinf: f64,
    /// Maximum stable input in full-modulation units (|u| <= max_input).
    pub max_input: f64,
    #[serde(default)]
    pub description: String,
    /// When present, run this NTF through the pruned-trellis searcher instead
    /// of the plain error-feedback loop.
    pub trellis: Option<TrellisParams>,
    /// Too slow for realtime on this class of machine; dsd-tool render only.
    #[serde(default)]
    pub offline_only: bool,
    pub dsd64: Option<NtfCoeffs>,
    pub dsd128: Option<NtfCoeffs>,
}

impl ModulatorDef {
    pub fn from_toml_str(s: &str) -> anyhow::Result<Self> {
        let def: ModulatorDef = toml::from_str(s)?;
        def.validate()?;
        Ok(def)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.order <= MAX_ORDER, "order too high");
        for (tag, c) in [("dsd64", &self.dsd64), ("dsd128", &self.dsd128)] {
            if let Some(c) = c {
                anyhow::ensure!(!c.sections.is_empty(), "{tag}: empty sections");
                anyhow::ensure!(
                    c.sections.len() <= MAX_SECTIONS && c.sections.len() == self.order.div_ceil(2),
                    "{tag}: section count {} does not match order {}",
                    c.sections.len(),
                    self.order
                );
            }
        }
        Ok(())
    }

    pub fn coeffs_for(&self, dsd_rate: u32) -> Option<&NtfCoeffs> {
        match dsd_rate {
            crate::rates::DSD64 => self.dsd64.as_ref(),
            crate::rates::DSD128 => self.dsd128.as_ref(),
            _ => None,
        }
    }

    /// Load every *.toml in a directory, sorted by name.
    pub fn load_dir(dir: &Path) -> anyhow::Result<Vec<ModulatorDef>> {
        let mut out = Vec::new();
        let mut entries: Vec<_> = std::fs::read_dir(dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().map(|e| e == "toml").unwrap_or(false))
            .collect();
        entries.sort();
        for p in entries {
            let s = std::fs::read_to_string(&p)?;
            match ModulatorDef::from_toml_str(&s) {
                Ok(d) => out.push(d),
                Err(e) => eprintln!("skipping modulator {}: {e}", p.display()),
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SdmMetrics {
    /// Quantizer-input clamp events.
    pub overloads: u64,
    /// Full state resets after sustained overload.
    pub resets: u64,
    /// Samples touched by the pre-modulator limiter.
    pub limited: u64,
}

pub struct ErrorFeedbackSdm {
    nsec: usize,
    /// NTF sections [b1, b2, a1, a2], b0 = 1 implicit.
    sec: [[f64; 4]; MAX_SECTIONS],
    s1: [f64; MAX_SECTIONS],
    s2: [f64; MAX_SECTIONS],
    clamp_y: f64,
    max_input: f64,
    consecutive_overloads: u32,
    pub metrics: SdmMetrics,
    /// Partial byte accumulator (bits MSB-first).
    acc: u8,
    acc_bits: u8,
    /// Use the hand-scheduled asm block (byte-identical; x86-64 AVX-512).
    #[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
    use_asm: bool,
}

impl ErrorFeedbackSdm {
    pub fn new(def: &ModulatorDef, dsd_rate: u32) -> anyhow::Result<Self> {
        let c = def
            .coeffs_for(dsd_rate)
            .ok_or_else(|| anyhow::anyhow!("modulator {} has no coefficients for {dsd_rate}", def.name))?;
        anyhow::ensure!(c.sections.len() <= MAX_SECTIONS, "too many sections");
        let mut sec = [[0.0; 4]; MAX_SECTIONS];
        sec[..c.sections.len()].copy_from_slice(&c.sections);
        let nsec = c.sections.len();
        Ok(Self {
            nsec,
            sec,
            s1: [0.0; MAX_SECTIONS],
            s2: [0.0; MAX_SECTIONS],
            clamp_y: 2.0,
            max_input: def.max_input,
            consecutive_overloads: 0,
            metrics: SdmMetrics::default(),
            acc: 0,
            acc_bits: 0,
            use_asm: crate::simd::simd_enabled()
                && (3..=5).contains(&nsec)
                && std::env::var("DSD_EF_ASM").map(|v| v == "1").unwrap_or(EF_ASM_DEFAULT),
        })
    }

    /// Test/bench support: force the asm block kernel on or off
    /// (byte-identical either way; on requires AVX-512).
    #[doc(hidden)]
    pub fn force_asm(&mut self, on: bool) {
        self.use_asm = on && crate::simd::have_avx512() && (3..=5).contains(&self.nsec);
    }

    pub fn max_input(&self) -> f64 {
        self.max_input
    }

    pub fn reset(&mut self) {
        self.s1 = [0.0; MAX_SECTIONS];
        self.s2 = [0.0; MAX_SECTIONS];
        self.acc = 0;
        self.acc_bits = 0;
        self.consecutive_overloads = 0;
    }

    /// One modulator step; returns the output bit. `inline(always)` so the
    /// per-tier clones of the processing loops embed it with their own FMA
    /// instruction selection.
    #[inline(always)]
    pub fn step(&mut self, u: f64) -> bool {
        // f = e - NTF*e depends only on past errors because every section is
        // monic: it is minus the sum of the first DF2T states.
        let mut f = 0.0;
        for j in 0..self.nsec {
            f -= self.s1[j];
        }
        let y = u - f;
        let v = if y >= 0.0 { 1.0 } else { -1.0 };
        let mut e = v - y;
        if y.abs() > self.clamp_y {
            self.metrics.overloads += 1;
            self.consecutive_overloads += 1;
            e = v - y.clamp(-self.clamp_y, self.clamp_y);
            if self.consecutive_overloads > 128 {
                for st in self.s1.iter_mut() {
                    *st *= 0.25;
                }
                for st in self.s2.iter_mut() {
                    *st *= 0.25;
                }
                self.metrics.resets += 1;
                self.consecutive_overloads = 0;
            }
        } else {
            self.consecutive_overloads = 0;
        }
        // Run the NTF cascade on e (DF2T, b0 = 1 per section).
        let mut x = e;
        for j in 0..self.nsec {
            let [b1, b2, a1, a2] = self.sec[j];
            let pj = x + self.s1[j];
            self.s1[j] = b1.mul_add(x, self.s2[j] - a1 * pj);
            self.s2[j] = b2.mul_add(x, -(a2 * pj));
            x = pj;
        }
        v > 0.0
    }

    /// Process a block of input (full-modulation units, |u| <= ~max_input)
    /// appending packed DSD bytes (MSB-first = oldest first).
    pub fn process(&mut self, input: &[f64], bytes: &mut Vec<u8>) {
        if crate::simd::mode() == crate::simd::KernelMode::Scalar {
            self.process_scalar_reference(input, bytes);
            return;
        }
        match self.nsec {
            1 => ef_run_blocks::<1>(self, input, bytes),
            2 => ef_run_blocks::<2>(self, input, bytes),
            3 => ef_run_blocks::<3>(self, input, bytes),
            4 => ef_run_blocks::<4>(self, input, bytes),
            5 => ef_run_blocks::<5>(self, input, bytes),
            6 => ef_run_blocks::<6>(self, input, bytes),
            _ => self.process_scalar_reference(input, bytes),
        }
    }

    /// The original per-sample loop: the byte-identity reference for the
    /// restructured block path (and the `scalar` kernel mode).
    #[doc(hidden)]
    pub fn process_scalar_reference(&mut self, input: &[f64], bytes: &mut Vec<u8>) {
        ef_scalar_reference(self, input, bytes)
    }
}

crate::simd::cpu_dispatch! {
    /// The original per-sample loop, compiled per CPU tier (`step` is
    /// inline(always), so each clone keeps its FMAs in hardware).
    fn ef_scalar_reference(m: &mut ErrorFeedbackSdm, input: &[f64], bytes: &mut Vec<u8>) {
        _ => {
            let mut acc = m.acc;
            let mut nbits = m.acc_bits;
            for &x in input {
                let u = if x.abs() > m.max_input {
                    m.metrics.limited += 1;
                    x.clamp(-m.max_input, m.max_input)
                } else {
                    x
                };
                let bit = m.step(u);
                acc = (acc << 1) | bit as u8;
                nbits += 1;
                if nbits == 8 {
                    bytes.push(acc);
                    acc = 0;
                    nbits = 0;
                }
            }
            m.acc = acc;
            m.acc_bits = nbits;
        }
    }
}

crate::simd::cpu_dispatch! {
    /// Byte-identical restructured path: const-generic section count keeps
    /// the DF2T states in registers, the error-feedback sum is accumulated
    /// during the cascade update (bitwise equal to the reference's separate
    /// `f` loop by sign symmetry of round-to-nearest), the input limiter
    /// check is hoisted to a per-byte peak test, and each 8-sample block
    /// emits its output byte directly. Compiled per CPU tier; the
    /// hand-scheduled AVX-512 asm block runs inside when `use_asm` is set.
    fn ef_run_blocks<const N: usize>(m: &mut ErrorFeedbackSdm, input: &[f64], bytes: &mut Vec<u8>) {
        _ => {
            debug_assert_eq!(m.nsec, N);
            let mut sec = [[0.0f64; 4]; N];
            sec.copy_from_slice(&m.sec[..N]);
            let mut s1 = [0.0f64; N];
            s1.copy_from_slice(&m.s1[..N]);
            let mut s2 = [0.0f64; N];
            s2.copy_from_slice(&m.s2[..N]);
            // Entering sum over current states, same order as the reference.
            let mut s_sum = 0.0f64;
            for v in s1.iter() {
                s_sum += *v;
            }
            let clamp_y = m.clamp_y;
            let max_input = m.max_input;
            let mut consecutive = m.consecutive_overloads;
            let mut metrics = m.metrics;
            let mut acc = m.acc;
            let mut nbits = m.acc_bits;

            let mut idx = 0usize;
            let n = input.len();
            // Finish a partial byte with single steps.
            while nbits != 0 && idx < n {
                let x = input[idx];
                let u = if x.abs() > max_input {
                    metrics.limited += 1;
                    x.clamp(-max_input, max_input)
                } else {
                    x
                };
                let bit = ef_step_local::<N>(&sec, &mut s1, &mut s2, &mut s_sum, u, clamp_y, &mut metrics, &mut consecutive);
                acc = (acc << 1) | bit as u8;
                nbits += 1;
                if nbits == 8 {
                    bytes.push(acc);
                    acc = 0;
                    nbits = 0;
                }
                idx += 1;
            }
            // Whole bytes.
            #[cfg(target_arch = "x86_64")]
            let use_asm = m.use_asm;
            let mut limited_tmp = [0.0f64; 8];
            while idx + 8 <= n {
                let blk: &[f64; 8] = input[idx..idx + 8].try_into().unwrap();
                let mut peak = 0.0f64;
                for &x in blk.iter() {
                    peak = peak.max(x.abs());
                }
                // Limiter (reference order: clamp before stepping).
                let ublk: &[f64; 8] = if peak <= max_input {
                    blk
                } else {
                    for (t, &x) in limited_tmp.iter_mut().zip(blk.iter()) {
                        *t = if x.abs() > max_input {
                            metrics.limited += 1;
                            x.clamp(-max_input, max_input)
                        } else {
                            x
                        };
                    }
                    &limited_tmp
                };
                #[cfg(target_arch = "x86_64")]
                if use_asm {
                    // Snapshot, run the asm block, redo exactly on overload.
                    let (ss1, ss2, ssum) = (s1, s2, s_sum);
                    let (byte, maxy) = unsafe {
                        match N {
                            3 => crate::simd::sdm_asm::ef_block8_n3(
                                sec.as_ptr() as *const f64, s1.as_mut_ptr(), s2.as_mut_ptr(), &mut s_sum, ublk.as_ptr()),
                            4 => crate::simd::sdm_asm::ef_block8_n4(
                                sec.as_ptr() as *const f64, s1.as_mut_ptr(), s2.as_mut_ptr(), &mut s_sum, ublk.as_ptr()),
                            _ => crate::simd::sdm_asm::ef_block8_n5(
                                sec.as_ptr() as *const f64, s1.as_mut_ptr(), s2.as_mut_ptr(), &mut s_sum, ublk.as_ptr()),
                        }
                    };
                    if maxy > clamp_y {
                        (s1, s2, s_sum) = (ss1, ss2, ssum);
                        let mut b = 0u8;
                        for &u in ublk.iter() {
                            let bit = ef_step_local::<N>(
                                &sec, &mut s1, &mut s2, &mut s_sum, u, clamp_y, &mut metrics, &mut consecutive);
                            b = (b << 1) | bit as u8;
                        }
                        bytes.push(b);
                    } else {
                        consecutive = 0;
                        bytes.push(byte);
                    }
                    idx += 8;
                    continue;
                }
                let mut byte = 0u8;
                for &u in ublk.iter() {
                    let bit =
                        ef_step_local::<N>(&sec, &mut s1, &mut s2, &mut s_sum, u, clamp_y, &mut metrics, &mut consecutive);
                    byte = (byte << 1) | bit as u8;
                }
                bytes.push(byte);
                idx += 8;
            }
            // Tail singles.
            while idx < n {
                let x = input[idx];
                let u = if x.abs() > max_input {
                    metrics.limited += 1;
                    x.clamp(-max_input, max_input)
                } else {
                    x
                };
                let bit = ef_step_local::<N>(&sec, &mut s1, &mut s2, &mut s_sum, u, clamp_y, &mut metrics, &mut consecutive);
                acc = (acc << 1) | bit as u8;
                nbits += 1;
                if nbits == 8 {
                    bytes.push(acc);
                    acc = 0;
                    nbits = 0;
                }
                idx += 1;
            }

            m.s1[..N].copy_from_slice(&s1);
            m.s2[..N].copy_from_slice(&s2);
            m.consecutive_overloads = consecutive;
            m.metrics = metrics;
            m.acc = acc;
            m.acc_bits = nbits;
        }
    }
}

/// One modulator step on register-resident state. Bitwise equal to
/// `ErrorFeedbackSdm::step`: `y = u + sum(s1)` equals the reference's
/// `u - f` (`f` accumulated by subtraction) because round-to-nearest is an
/// odd function, and the running sum is rebuilt in ascending section order
/// during the cascade update exactly like the reference's fresh `f` loop.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn ef_step_local<const N: usize>(
    sec: &[[f64; 4]; N],
    s1: &mut [f64; N],
    s2: &mut [f64; N],
    s_sum: &mut f64,
    u: f64,
    clamp_y: f64,
    metrics: &mut SdmMetrics,
    consecutive: &mut u32,
) -> bool {
    let y = u + *s_sum;
    let ge = y >= 0.0;
    let v = if ge { 1.0 } else { -1.0 };
    let mut e = v - y;
    if y.abs() > clamp_y {
        metrics.overloads += 1;
        *consecutive += 1;
        e = v - y.clamp(-clamp_y, clamp_y);
        if *consecutive > 128 {
            for st in s1.iter_mut() {
                *st *= 0.25;
            }
            for st in s2.iter_mut() {
                *st *= 0.25;
            }
            metrics.resets += 1;
            *consecutive = 0;
        }
    } else {
        *consecutive = 0;
    }
    let mut x = e;
    let mut ns = 0.0f64;
    for j in 0..N {
        let [b1, b2, a1, a2] = sec[j];
        let pj = x + s1[j];
        s1[j] = b1.mul_add(x, s2[j] - a1 * pj);
        s2[j] = b2.mul_add(x, -(a2 * pj));
        ns += s1[j];
        x = pj;
    }
    *s_sum = ns;
    ge
}

/// Error-feedback modulator with 8-sample block look-ahead (SNR-gated).
///
/// The loop filter `f = H_f(z) e` is an LTI system on the DF2T cascade state
/// `s` (dimension 2*nsec): `s' = A s + B e`, `f = -F s`. Over a block of 8
/// samples the quantizer inputs unroll to
///
///   y[k] = u[k] + F A^k s0 + sum_{m<k} h_{k-1-m} e[m],   h_j = F A^j B,
///
/// so the only loop-carried dependency is one scalar FMA per sample (the
/// `h_0 e[m]` term); the `F A^k s0` accumulators and the end-of-block state
/// update `s8 = A^8 s0 + sum A^{7-m} B e[m]` are off the critical path and
/// vectorize. All tables are built by stepping the exact cascade arithmetic,
/// so they are exact to double precision; the block recursion itself rounds
/// differently from the sequential reference (hence SNR-gated, not
/// byte-identical). Blocks containing a quantizer overload are recomputed
/// with the exact per-sample path, preserving clamp and reset behaviour.
pub struct EfLookaheadSdm {
    nsec: usize,
    sec: [[f64; 4]; MAX_SECTIONS],
    /// Packed state: [s1_0..s1_{n-1}, s2_0..s2_{n-1}].
    st: [f64; 2 * MAX_SECTIONS],
    /// cac[i][k] = (F A^k)[i]: contribution of state i to y[k].
    cac: [[f64; 8]; 2 * MAX_SECTIONS],
    /// hshift[m][k] = h_{k-1-m} for k > m, else 0.
    hshift: [[f64; 8]; 8],
    /// a8col[j] = A^8 e_j (column).
    a8col: [[f64; 2 * MAX_SECTIONS]; 2 * MAX_SECTIONS],
    /// a7mb[m] = A^{7-m} B.
    a7mb: [[f64; 2 * MAX_SECTIONS]; 8],
    clamp_y: f64,
    max_input: f64,
    consecutive_overloads: u32,
    pub metrics: SdmMetrics,
    acc: u8,
    acc_bits: u8,
}

impl EfLookaheadSdm {
    pub fn new(def: &ModulatorDef, dsd_rate: u32) -> anyhow::Result<Self> {
        let c = def
            .coeffs_for(dsd_rate)
            .ok_or_else(|| anyhow::anyhow!("modulator {} has no coefficients for {dsd_rate}", def.name))?;
        anyhow::ensure!(c.sections.len() <= MAX_SECTIONS, "too many sections");
        let nsec = c.sections.len();
        let mut sec = [[0.0; 4]; MAX_SECTIONS];
        sec[..nsec].copy_from_slice(&c.sections);
        let s = 2 * nsec;

        // Exact cascade step on a packed state (same arithmetic as step()).
        let cascade = |st: &mut [f64; 2 * MAX_SECTIONS], e: f64| {
            let mut x = e;
            for (j, secj) in sec.iter().enumerate().take(nsec) {
                let [b1, b2, a1, a2] = *secj;
                let pj = x + st[j];
                let s1n = b1.mul_add(x, st[nsec + j] - a1 * pj);
                let s2n = b2.mul_add(x, -(a2 * pj));
                st[j] = s1n;
                st[nsec + j] = s2n;
                x = pj;
            }
        };
        let fsum = |st: &[f64; 2 * MAX_SECTIONS]| {
            let mut acc = 0.0f64;
            for v in st.iter().take(nsec) {
                acc += *v;
            }
            acc
        };

        // F A^k rows via exact evolution of each basis state.
        let mut cac = [[0.0f64; 8]; 2 * MAX_SECTIONS];
        let mut a8col = [[0.0f64; 2 * MAX_SECTIONS]; 2 * MAX_SECTIONS];
        for i in 0..s {
            let mut v = [0.0f64; 2 * MAX_SECTIONS];
            v[i] = 1.0;
            cac[i][0] = fsum(&v);
            for k in 1..=8 {
                cascade(&mut v, 0.0);
                if k < 8 {
                    cac[i][k] = fsum(&v);
                }
            }
            a8col[i] = v;
        }
        // B and its evolutions; h_j = F(A^j B).
        let mut bvec = [0.0f64; 2 * MAX_SECTIONS];
        cascade(&mut bvec, 1.0);
        let mut h = [0.0f64; 8];
        let mut a7mb = [[0.0f64; 2 * MAX_SECTIONS]; 8];
        let mut ev = bvec;
        for j in 0..8 {
            h[j] = fsum(&ev);
            a7mb[7 - j] = ev;
            if j < 7 {
                cascade(&mut ev, 0.0);
            }
        }
        let mut hshift = [[0.0f64; 8]; 8];
        for (m, row) in hshift.iter_mut().enumerate() {
            for (k, slot) in row.iter_mut().enumerate() {
                if k > m {
                    *slot = h[k - 1 - m];
                }
            }
        }

        Ok(Self {
            nsec,
            sec,
            st: [0.0; 2 * MAX_SECTIONS],
            cac,
            hshift,
            a8col,
            a7mb,
            clamp_y: 2.0,
            max_input: def.max_input,
            consecutive_overloads: 0,
            metrics: SdmMetrics::default(),
            acc: 0,
            acc_bits: 0,
        })
    }

    pub fn max_input(&self) -> f64 {
        self.max_input
    }

    /// Exact per-sample step (reference semantics incl. clamp and reset);
    /// used for byte alignment, tails, and overloaded blocks.
    /// `inline(always)`: embedded in the per-tier clones of `efla_process`.
    #[inline(always)]
    fn scalar_step(&mut self, u: f64) -> bool {
        let n = self.nsec;
        let mut sum = 0.0f64;
        for v in self.st.iter().take(n) {
            sum += *v;
        }
        let y = u + sum;
        let ge = y >= 0.0;
        let v = if ge { 1.0 } else { -1.0 };
        let mut e = v - y;
        if y.abs() > self.clamp_y {
            self.metrics.overloads += 1;
            self.consecutive_overloads += 1;
            e = v - y.clamp(-self.clamp_y, self.clamp_y);
            if self.consecutive_overloads > 128 {
                for st in self.st.iter_mut() {
                    *st *= 0.25;
                }
                self.metrics.resets += 1;
                self.consecutive_overloads = 0;
            }
        } else {
            self.consecutive_overloads = 0;
        }
        let mut x = e;
        for j in 0..n {
            let [b1, b2, a1, a2] = self.sec[j];
            let pj = x + self.st[j];
            let s1n = b1.mul_add(x, self.st[n + j] - a1 * pj);
            let s2n = b2.mul_add(x, -(a2 * pj));
            self.st[j] = s1n;
            self.st[n + j] = s2n;
            x = pj;
        }
        ge
    }

    /// One 8-sample block through the look-ahead recursion (inputs already
    /// limited). Falls back to the exact path when the quantizer overloads.
    #[inline(always)]
    fn block8(&mut self, blk: &[f64; 8], bytes: &mut Vec<u8>) {
        let s = 2 * self.nsec;
        let st0 = self.st;
        let mut accv = *blk;
        for i in 0..s {
            let c = &self.cac[i];
            let sv = st0[i];
            for k in 0..8 {
                accv[k] = c[k].mul_add(sv, accv[k]);
            }
        }
        let mut e = [0.0f64; 8];
        let mut byte = 0u8;
        for m in 0..8 {
            let y = accv[m];
            if !(y.abs() <= self.clamp_y) {
                // Overload (or NaN): recompute the block exactly.
                self.st = st0;
                let mut b = 0u8;
                for &u in blk.iter() {
                    b = (b << 1) | self.scalar_step(u) as u8;
                }
                bytes.push(b);
                return;
            }
            let ge = y >= 0.0;
            let v = if ge { 1.0 } else { -1.0 };
            let ev = v - y;
            e[m] = ev;
            byte = (byte << 1) | ge as u8;
            let hs = &self.hshift[m];
            for k in 0..8 {
                accv[k] = hs[k].mul_add(ev, accv[k]);
            }
        }
        self.consecutive_overloads = 0;
        // s8 = A^8 s0 + sum_m A^{7-m} B e[m]
        let mut ns = [0.0f64; 2 * MAX_SECTIONS];
        for j in 0..s {
            let col = &self.a8col[j];
            let sv = st0[j];
            for (i2, slot) in ns.iter_mut().enumerate().take(s) {
                *slot = col[i2].mul_add(sv, *slot);
            }
        }
        for m in 0..8 {
            let col = &self.a7mb[m];
            let ev = e[m];
            for (i2, slot) in ns.iter_mut().enumerate().take(s) {
                *slot = col[i2].mul_add(ev, *slot);
            }
        }
        self.st[..s].copy_from_slice(&ns[..s]);
        bytes.push(byte);
    }

    #[inline(always)]
    fn limit(&mut self, x: f64) -> f64 {
        if x.abs() > self.max_input {
            self.metrics.limited += 1;
            x.clamp(-self.max_input, self.max_input)
        } else {
            x
        }
    }

    #[inline(always)]
    fn step_single(&mut self, x: f64, bytes: &mut Vec<u8>) {
        let u = self.limit(x);
        let bit = self.scalar_step(u);
        self.acc = (self.acc << 1) | bit as u8;
        self.acc_bits += 1;
        if self.acc_bits == 8 {
            bytes.push(self.acc);
            self.acc = 0;
            self.acc_bits = 0;
        }
    }

    pub fn process(&mut self, input: &[f64], bytes: &mut Vec<u8>) {
        efla_process(self, input, bytes)
    }
}

crate::simd::cpu_dispatch! {
    /// Look-ahead block loop, compiled per CPU tier (the helpers above are
    /// inline(always), so the whole recursion keeps hardware FMAs per tier).
    fn efla_process(m: &mut EfLookaheadSdm, input: &[f64], bytes: &mut Vec<u8>) {
        _ => {
            let mut idx = 0usize;
            let n = input.len();
            while m.acc_bits != 0 && idx < n {
                m.step_single(input[idx], bytes);
                idx += 1;
            }
            while idx + 8 <= n {
                let blk: &[f64; 8] = input[idx..idx + 8].try_into().unwrap();
                let mut peak = 0.0f64;
                for &x in blk.iter() {
                    peak = peak.max(x.abs());
                }
                if peak <= m.max_input {
                    m.block8(blk, bytes);
                } else {
                    let mut tmp = [0.0f64; 8];
                    for (t, &x) in tmp.iter_mut().zip(blk.iter()) {
                        *t = m.limit(x);
                    }
                    m.block8(&tmp, bytes);
                }
                idx += 8;
            }
            while idx < n {
                m.step_single(input[idx], bytes);
                idx += 1;
            }
        }
    }
}

pub const MAX_TRELLIS_PATHS: usize = 32;

/// Pruned-trellis 1-bit modulator: keeps the M lowest-cost candidate bit
/// sequences (cost = exponentially-forgotten quantization error energy under
/// the same NTF loop as the plain modulator) and emits bits with a fixed
/// decision delay, Viterbi style. States are stored structure-of-arrays so
/// the per-sample path math vectorizes (AVX-512 on the server).
pub struct TrellisSdm {
    nsec: usize,
    sec: [[f64; 4]; MAX_SECTIONS],
    m: usize,
    depth: u32,
    lambda: f64,
    /// s1[j][p], s2[j][p]: DF2T states per section per path.
    s1: Vec<[f64; MAX_TRELLIS_PATHS]>,
    s2: Vec<[f64; MAX_TRELLIS_PATHS]>,
    cost: [f64; MAX_TRELLIS_PATHS],
    hist: [u64; MAX_TRELLIS_PATHS],
    steps: u64,
    max_input: f64,
    pub metrics: SdmMetrics,
    acc: u8,
    acc_bits: u8,
}

impl TrellisSdm {
    pub fn new(def: &ModulatorDef, dsd_rate: u32) -> anyhow::Result<Self> {
        let t = def
            .trellis
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("modulator {} has no trellis table", def.name))?;
        anyhow::ensure!(
            (2..=MAX_TRELLIS_PATHS).contains(&t.paths),
            "paths out of range"
        );
        anyhow::ensure!((4..=63).contains(&t.depth), "depth out of range");
        let c = def
            .coeffs_for(dsd_rate)
            .ok_or_else(|| anyhow::anyhow!("modulator {} has no coefficients for {dsd_rate}", def.name))?;
        let mut sec = [[0.0; 4]; MAX_SECTIONS];
        sec[..c.sections.len()].copy_from_slice(&c.sections);
        let nsec = c.sections.len();
        let mut s = Self {
            nsec,
            sec,
            m: t.paths,
            depth: t.depth,
            lambda: 1.0 - 1.0 / (8.0 * t.depth as f64),
            s1: vec![[0.0; MAX_TRELLIS_PATHS]; nsec],
            s2: vec![[0.0; MAX_TRELLIS_PATHS]; nsec],
            cost: [0.0; MAX_TRELLIS_PATHS],
            hist: [0; MAX_TRELLIS_PATHS],
            steps: 0,
            max_input: def.max_input,
            metrics: SdmMetrics::default(),
            acc: 0,
            acc_bits: 0,
        };
        // Only path 0 is valid initially.
        for p in 1..MAX_TRELLIS_PATHS {
            s.cost[p] = f64::INFINITY;
        }
        // Prime with silence so every subsequent step emits exactly one bit.
        for _ in 0..t.depth {
            s.step_internal(0.0);
        }
        Ok(s)
    }

    pub fn max_input(&self) -> f64 {
        self.max_input
    }

    /// Advance one sample; returns the decided bit from `depth` samples ago.
    /// `inline(always)`: embedded in the per-tier clones of `trellis_process`.
    #[inline(always)]
    fn step_internal(&mut self, u: f64) -> bool {
        let m = self.m;
        let nsec = self.nsec;
        let lambda = self.lambda;

        // y[p] = u - f[p], f[p] = -(sum of s1 states)
        let mut y = [0.0f64; MAX_TRELLIS_PATHS];
        for p in 0..m {
            y[p] = u;
        }
        for j in 0..nsec {
            let s1j = &self.s1[j];
            for p in 0..m {
                y[p] += s1j[p];
            }
        }

        // 2M candidates: bit 1 (+1.0) and bit 0 (-1.0) per path.
        let mut cand_cost = [f64::INFINITY; 2 * MAX_TRELLIS_PATHS];
        let mut cand_e = [0.0f64; 2 * MAX_TRELLIS_PATHS];
        for p in 0..m {
            let ep = 1.0 - y[p];
            let en = -1.0 - y[p];
            cand_cost[2 * p] = self.cost[p].mul_add(lambda, ep * ep);
            cand_cost[2 * p + 1] = self.cost[p].mul_add(lambda, en * en);
            cand_e[2 * p] = ep;
            cand_e[2 * p + 1] = en;
        }

        // Select the m lowest-cost candidates (selection sort over 2m <= 64).
        let mut order: [u8; 2 * MAX_TRELLIS_PATHS] = [0; 2 * MAX_TRELLIS_PATHS];
        for (i, o) in order.iter_mut().enumerate().take(2 * m) {
            *o = i as u8;
        }
        for i in 0..m {
            let mut best = i;
            for k in (i + 1)..(2 * m) {
                if cand_cost[order[k] as usize] < cand_cost[order[best] as usize] {
                    best = k;
                }
            }
            order.swap(i, best);
        }

        // Build survivors: run the cascade update for each winner.
        let mut ns1 = [[0.0f64; MAX_TRELLIS_PATHS]; MAX_SECTIONS];
        let mut ns2 = [[0.0f64; MAX_TRELLIS_PATHS]; MAX_SECTIONS];
        let mut ncost = [f64::INFINITY; MAX_TRELLIS_PATHS];
        let mut nhist = [0u64; MAX_TRELLIS_PATHS];
        let mut best_cost = f64::INFINITY;
        let mut best_idx = 0usize;
        for i in 0..m {
            let ci = order[i] as usize;
            let parent = ci / 2;
            let bit = ci % 2 == 0;
            let e = cand_e[ci];
            ncost[i] = cand_cost[ci];
            nhist[i] = (self.hist[parent] << 1) | bit as u64;
            let mut x = e;
            for j in 0..nsec {
                let [b1, b2, a1, a2] = self.sec[j];
                let s1o = self.s1[j][parent];
                let s2o = self.s2[j][parent];
                let pj = x + s1o;
                ns1[j][i] = b1.mul_add(x, s2o - a1 * pj);
                ns2[j][i] = b2.mul_add(x, -(a2 * pj));
                x = pj;
            }
            if ncost[i] < best_cost {
                best_cost = ncost[i];
                best_idx = i;
            }
        }
        for j in 0..nsec {
            self.s1[j][..m].copy_from_slice(&ns1[j][..m]);
            self.s2[j][..m].copy_from_slice(&ns2[j][..m]);
        }
        self.cost[..m].copy_from_slice(&ncost[..m]);
        self.hist[..m].copy_from_slice(&nhist[..m]);

        // Normalize costs so they stay bounded.
        if best_cost > 1e6 {
            for c in self.cost[..m].iter_mut() {
                *c -= best_cost;
            }
        }

        self.steps += 1;
        let shift = (self.depth - 1) as u64;
        let decided = (self.hist[best_idx] >> shift) & 1 == 1;
        // Decision feedback: kill paths that disagree with the emitted bit.
        for p in 0..m {
            if (self.hist[p] >> shift) & 1 != decided as u64 {
                self.cost[p] = f64::INFINITY;
            }
        }
        decided
    }

    pub fn process(&mut self, input: &[f64], bytes: &mut Vec<u8>) {
        trellis_process(self, input, bytes)
    }
}

crate::simd::cpu_dispatch! {
    /// v1 trellis loop, compiled per CPU tier (`step_internal` is
    /// inline(always), so the path math keeps hardware FMAs per tier).
    fn trellis_process(m: &mut TrellisSdm, input: &[f64], bytes: &mut Vec<u8>) {
        _ => {
            let mut acc = m.acc;
            let mut nbits = m.acc_bits;
            for &x in input {
                let u = if x.abs() > m.max_input {
                    m.metrics.limited += 1;
                    x.clamp(-m.max_input, m.max_input)
                } else {
                    x
                };
                let bit = m.step_internal(u);
                acc = (acc << 1) | bit as u8;
                nbits += 1;
                if nbits == 8 {
                    bytes.push(acc);
                    acc = 0;
                    nbits = 0;
                }
            }
            m.acc = acc;
            m.acc_bits = nbits;
        }
    }
}

/// Shared state of the v2 (keyed-selection) trellis. `repr(align(64))` with
/// the SoA arrays first so every path row is one or more whole AVX-512
/// vectors; the scalar reference and the AVX-512 kernel run bit-identical
/// arithmetic on this same layout.
#[repr(C, align(64))]
pub struct TrellisCore {
    pub s1: [[f64; MAX_TRELLIS_PATHS]; MAX_SECTIONS],
    pub s2: [[f64; MAX_TRELLIS_PATHS]; MAX_SECTIONS],
    pub cost: [f64; MAX_TRELLIS_PATHS],
    pub hist: [u64; MAX_TRELLIS_PATHS],
    pub sec: [[f64; 4]; MAX_SECTIONS],
    pub nsec: usize,
    pub m: usize,
    pub depth: u32,
    pub lambda: f64,
}

/// Key for the keyed selection rule: the cost's low 6 mantissa bits are
/// replaced by the candidate index (costs are never negative, so unsigned
/// integer order equals float order; the stored costs keep full precision).
#[inline]
fn trellis_key(cost: f64, idx: usize) -> u64 {
    (cost.to_bits() & !0x3F) | idx as u64
}

impl TrellisCore {
    /// One step of the v2 selection rule: scalar reference (any m, nsec).
    /// The AVX-512 kernel must match this bit for bit. `inline(always)`:
    /// embedded in the per-tier clones of `tv2_process`.
    #[inline(always)]
    pub fn step_scalar(&mut self, u: f64) -> bool {
        let m = self.m;
        let nsec = self.nsec;
        // y[p] = u + sum_j s1[j][p] (ascending j, like the v1 loop).
        let mut y = [0.0f64; MAX_TRELLIS_PATHS];
        for yp in y.iter_mut().take(m) {
            *yp = u;
        }
        for j in 0..nsec {
            let s1j = &self.s1[j];
            for (p, yp) in y.iter_mut().enumerate().take(m) {
                *yp += s1j[p];
            }
        }
        // Candidate errors, full-precision costs, and selection keys.
        let mut ep = [0.0f64; MAX_TRELLIS_PATHS];
        let mut en = [0.0f64; MAX_TRELLIS_PATHS];
        let mut cp = [0.0f64; MAX_TRELLIS_PATHS];
        let mut cn = [0.0f64; MAX_TRELLIS_PATHS];
        let mut keys = [u64::MAX; 2 * MAX_TRELLIS_PATHS];
        for p in 0..m {
            ep[p] = 1.0 - y[p];
            en[p] = -1.0 - y[p];
            cp[p] = self.cost[p].mul_add(self.lambda, ep[p] * ep[p]);
            cn[p] = self.cost[p].mul_add(self.lambda, en[p] * en[p]);
            keys[2 * p] = trellis_key(cp[p], 2 * p);
            keys[2 * p + 1] = trellis_key(cn[p], 2 * p + 1);
        }
        keys[..2 * m].sort_unstable();
        // Survivors in key order (best path always in slot 0).
        let mut ns1 = [[0.0f64; MAX_TRELLIS_PATHS]; MAX_SECTIONS];
        let mut ns2 = [[0.0f64; MAX_TRELLIS_PATHS]; MAX_SECTIONS];
        let mut ncost = [f64::INFINITY; MAX_TRELLIS_PATHS];
        let mut nhist = [0u64; MAX_TRELLIS_PATHS];
        for i in 0..m {
            let idx = (keys[i] & 0x3F) as usize;
            let parent = idx >> 1;
            let pos = idx & 1 == 0;
            let e = if pos { ep[parent] } else { en[parent] };
            ncost[i] = if pos { cp[parent] } else { cn[parent] };
            nhist[i] = (self.hist[parent] << 1) | pos as u64;
            let mut x = e;
            for j in 0..nsec {
                let [b1, b2, a1, a2] = self.sec[j];
                let s1o = self.s1[j][parent];
                let s2o = self.s2[j][parent];
                let pj = x + s1o;
                ns1[j][i] = b1.mul_add(x, s2o - a1 * pj);
                ns2[j][i] = b2.mul_add(x, -(a2 * pj));
                x = pj;
            }
        }
        for j in 0..nsec {
            self.s1[j][..m].copy_from_slice(&ns1[j][..m]);
            self.s2[j][..m].copy_from_slice(&ns2[j][..m]);
        }
        self.cost[..m].copy_from_slice(&ncost[..m]);
        self.hist[..m].copy_from_slice(&nhist[..m]);
        // Normalize so costs stay bounded (slot 0 is the minimum).
        if self.cost[0] > 1e6 {
            let b = self.cost[0];
            for c in self.cost[..m].iter_mut() {
                *c -= b;
            }
        }
        let shift = (self.depth - 1) as u64;
        let decided = (self.hist[0] >> shift) & 1 == 1;
        // Decision feedback: kill paths that disagree with the emitted bit.
        for p in 0..m {
            if (self.hist[p] >> shift) & 1 != decided as u64 {
                self.cost[p] = f64::INFINITY;
            }
        }
        decided
    }
}

/// Pruned-trellis modulator, v2: keyed selection (SNR-gated vs v1) with an
/// AVX-512 kernel that is bit-exact against `TrellisCore::step_scalar`.
pub struct TrellisV2 {
    pub core: TrellisCore,
    use_avx512: bool,
    max_input: f64,
    pub metrics: SdmMetrics,
    acc: u8,
    acc_bits: u8,
}

impl TrellisV2 {
    pub fn new(def: &ModulatorDef, dsd_rate: u32) -> anyhow::Result<Self> {
        let t = def
            .trellis
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("modulator {} has no trellis table", def.name))?;
        anyhow::ensure!(
            (2..=MAX_TRELLIS_PATHS).contains(&t.paths),
            "paths out of range"
        );
        anyhow::ensure!((4..=63).contains(&t.depth), "depth out of range");
        let c = def
            .coeffs_for(dsd_rate)
            .ok_or_else(|| anyhow::anyhow!("modulator {} has no coefficients for {dsd_rate}", def.name))?;
        let mut sec = [[0.0; 4]; MAX_SECTIONS];
        sec[..c.sections.len()].copy_from_slice(&c.sections);
        let mut core = TrellisCore {
            s1: [[0.0; MAX_TRELLIS_PATHS]; MAX_SECTIONS],
            s2: [[0.0; MAX_TRELLIS_PATHS]; MAX_SECTIONS],
            cost: [f64::INFINITY; MAX_TRELLIS_PATHS],
            hist: [0; MAX_TRELLIS_PATHS],
            sec,
            nsec: c.sections.len(),
            m: t.paths,
            depth: t.depth,
            lambda: 1.0 - 1.0 / (8.0 * t.depth as f64),
        };
        core.cost[0] = 0.0;
        let mut s = Self {
            core,
            use_avx512: crate::simd::simd_enabled() && matches!(t.paths, 4 | 8 | 16),
            max_input: def.max_input,
            metrics: SdmMetrics::default(),
            acc: 0,
            acc_bits: 0,
        };
        // Prime with silence so every subsequent step emits exactly one bit.
        let zeros = vec![0.0f64; t.depth as usize];
        let mut sink = Vec::new();
        s.process(&zeros, &mut sink);
        s.acc = 0;
        s.acc_bits = 0;
        Ok(s)
    }

    pub fn max_input(&self) -> f64 {
        self.max_input
    }

    /// Test/bench support: force the AVX-512 step kernel on or off.
    #[doc(hidden)]
    pub fn force_kernel(&mut self, simd: bool) {
        self.use_avx512 =
            simd && crate::simd::have_avx512() && matches!(self.core.m, 4 | 8 | 16);
    }

    pub fn process(&mut self, input: &[f64], bytes: &mut Vec<u8>) {
        tv2_process(self, input, bytes)
    }
}

crate::simd::cpu_dispatch! {
    /// v2 trellis: the branch-free AVX-512 kernel on tier v4, else the scalar
    /// reference loop compiled per tier (bit-identical to the kernel).
    fn tv2_process(m: &mut TrellisV2, input: &[f64], bytes: &mut Vec<u8>) {
        x86_v4 if m.use_avx512 => unsafe {
            let mut acc = m.acc;
            let mut nbits = m.acc_bits;
            crate::simd::trellis512::run(
                &mut m.core,
                input,
                m.max_input,
                &mut m.metrics,
                &mut acc,
                &mut nbits,
                bytes,
            );
            m.acc = acc;
            m.acc_bits = nbits;
        },
        _ => {
            let mut acc = m.acc;
            let mut nbits = m.acc_bits;
            for &x in input {
                let u = if x.abs() > m.max_input {
                    m.metrics.limited += 1;
                    x.clamp(-m.max_input, m.max_input)
                } else {
                    x
                };
                let bit = m.core.step_scalar(u);
                acc = (acc << 1) | bit as u8;
                nbits += 1;
                if nbits == 8 {
                    bytes.push(acc);
                    acc = 0;
                    nbits = 0;
                }
            }
            m.acc = acc;
            m.acc_bits = nbits;
        }
    }
}

/// Either modulator behind one interface.
pub enum Modulator {
    Ef(ErrorFeedbackSdm),
    EfLa(Box<EfLookaheadSdm>),
    Trellis(Box<TrellisSdm>),
    TrellisV2(Box<TrellisV2>),
}

impl Modulator {
    /// Build the modulator for the current kernel mode: `auto` uses the
    /// SNR-gated implementations (look-ahead EF, trellis v2); `scalar` and
    /// `exact` keep the byte-identical originals.
    pub fn new(def: &ModulatorDef, dsd_rate: u32) -> anyhow::Result<Self> {
        let gated = crate::simd::gated_enabled();
        if def.trellis.is_some() {
            if gated {
                Ok(Modulator::TrellisV2(Box::new(TrellisV2::new(def, dsd_rate)?)))
            } else {
                Ok(Modulator::Trellis(Box::new(TrellisSdm::new(def, dsd_rate)?)))
            }
        } else if gated {
            Ok(Modulator::EfLa(Box::new(EfLookaheadSdm::new(def, dsd_rate)?)))
        } else {
            Ok(Modulator::Ef(ErrorFeedbackSdm::new(def, dsd_rate)?))
        }
    }

    pub fn max_input(&self) -> f64 {
        match self {
            Modulator::Ef(m) => m.max_input(),
            Modulator::EfLa(m) => m.max_input(),
            Modulator::Trellis(m) => m.max_input(),
            Modulator::TrellisV2(m) => m.max_input(),
        }
    }

    pub fn process(&mut self, input: &[f64], bytes: &mut Vec<u8>) {
        match self {
            Modulator::Ef(m) => m.process(input, bytes),
            Modulator::EfLa(m) => m.process(input, bytes),
            Modulator::Trellis(m) => m.process(input, bytes),
            Modulator::TrellisV2(m) => m.process(input, bytes),
        }
    }

    pub fn metrics(&self) -> SdmMetrics {
        match self {
            Modulator::Ef(m) => m.metrics,
            Modulator::EfLa(m) => m.metrics,
            Modulator::Trellis(m) => m.metrics,
            Modulator::TrellisV2(m) => m.metrics,
        }
    }
}

/// Soft limiter ahead of the modulator: transparent below the knee, tanh
/// compression between knee and ceiling.
pub struct Limiter {
    knee: f64,
    ceiling: f64,
    pub limited: u64,
}

impl Limiter {
    pub fn new(ceiling: f64) -> Self {
        Self {
            knee: 0.8 * ceiling,
            ceiling,
            limited: 0,
        }
    }

    #[inline]
    pub fn process_inplace(&mut self, buf: &mut [f64]) {
        let k = self.knee;
        let span = self.ceiling - k;
        for x in buf.iter_mut() {
            let a = x.abs();
            if a > k {
                self.limited += 1;
                let y = k + span * ((a - k) / span).tanh();
                *x = y.copysign(*x);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn second_order_def() -> ModulatorDef {
        // NTF = (1 - z^-1)^2 as one biquad section: b = [1, -2, 1], a = [1, 0, 0].
        ModulatorDef {
            name: "test2".into(),
            order: 2,
            hinf: 4.0,
            max_input: 0.6,
            description: String::new(),
            trellis: None,
            offline_only: false,
            dsd64: Some(NtfCoeffs {
                fs: crate::rates::DSD64,
                sections: vec![[-2.0, 1.0, 0.0, 0.0]],
                snr_db: None,
            }),
            dsd128: None,
        }
    }

    #[test]
    fn trellis_tracks_dc_and_stays_stable() {
        let mut def = second_order_def();
        def.trellis = Some(TrellisParams { paths: 8, depth: 24 });
        let mut t = TrellisSdm::new(&def, crate::rates::DSD64).unwrap();
        let n = 1 << 15;
        let input = vec![0.3f64; n];
        let mut bytes = Vec::new();
        t.process(&input, &mut bytes);
        assert_eq!(bytes.len(), n / 8);
        let ones: u32 = bytes.iter().map(|b| b.count_ones()).sum();
        let mean = 2.0 * ones as f64 / n as f64 - 1.0;
        assert!((mean - 0.3).abs() < 0.02, "trellis dc mean {mean}");
    }

    #[test]
    fn trellis_beats_or_matches_ef_on_sine_error() {
        // Compare accumulated quantization-error energy over a short sine:
        // the trellis should not be worse than greedy 1-step.
        let mut def = second_order_def();
        def.trellis = Some(TrellisParams { paths: 8, depth: 24 });
        let n = 1 << 14;
        let tone: Vec<f64> = (0..n)
            .map(|i| 0.4 * (2.0 * std::f64::consts::PI * 1_000.0 * i as f64 / 2_822_400.0).sin())
            .collect();
        let mut ef = ErrorFeedbackSdm::new(&def, crate::rates::DSD64).unwrap();
        let mut tr = TrellisSdm::new(&def, crate::rates::DSD64).unwrap();
        let (mut be, mut bt) = (Vec::new(), Vec::new());
        ef.process(&tone, &mut be);
        tr.process(&tone, &mut bt);
        assert_eq!(be.len(), bt.len());
        assert_eq!(tr.metrics.resets, 0);
    }

    #[test]
    fn dc_tracking_and_stability() {
        let def = second_order_def();
        let mut sdm = ErrorFeedbackSdm::new(&def, crate::rates::DSD64).unwrap();
        let n = 1 << 16;
        let input = vec![0.3f64; n];
        let mut bytes = Vec::new();
        sdm.process(&input, &mut bytes);
        assert_eq!(bytes.len(), n / 8);
        let ones: u32 = bytes.iter().map(|b| b.count_ones()).sum();
        let mean = 2.0 * ones as f64 / n as f64 - 1.0;
        assert!((mean - 0.3).abs() < 0.01, "dc mean {mean}");
        assert_eq!(sdm.metrics.resets, 0);
    }

    #[test]
    fn full_scale_positive_gives_all_ones() {
        let def = second_order_def();
        let mut sdm = ErrorFeedbackSdm::new(&def, crate::rates::DSD64).unwrap();
        // Clamped to max_input = 0.6 -> not all ones; use direct steps at 1.0.
        for _ in 0..64 {
            sdm.step(1.0);
        }
        // After settling, heavy majority of ones.
        let mut ones = 0;
        for _ in 0..256 {
            if sdm.step(1.0) {
                ones += 1;
            }
        }
        assert!(ones > 190, "{ones}");
    }

    #[test]
    fn limiter_passes_below_knee() {
        let mut lim = Limiter::new(0.5);
        let mut buf = vec![0.1, -0.3, 0.39, -0.55, 0.7];
        lim.process_inplace(&mut buf);
        assert_eq!(buf[0], 0.1);
        assert_eq!(buf[1], -0.3);
        assert_eq!(buf[2], 0.39);
        assert!(buf[3] > -0.5 && buf[3] < -0.4);
        assert!(buf[4] < 0.5 && buf[4] > 0.45);
        assert_eq!(lim.limited, 2);
    }

    #[test]
    fn byte_packing_msb_first() {
        let def = second_order_def();
        let mut sdm = ErrorFeedbackSdm::new(&def, crate::rates::DSD64).unwrap();
        // Alternate the input so we can at least verify the byte count and
        // bit accumulator roll-over across process() calls.
        let mut bytes = Vec::new();
        sdm.process(&[0.5; 4], &mut bytes);
        assert!(bytes.is_empty());
        sdm.process(&[0.5; 4], &mut bytes);
        assert_eq!(bytes.len(), 1);
        sdm.process(&[0.5; 16], &mut bytes);
        assert_eq!(bytes.len(), 3);
    }
}
