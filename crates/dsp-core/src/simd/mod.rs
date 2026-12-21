//! Runtime kernel selection for the hand-optimized DSP kernels, and the
//! `cpu_dispatch!` macro that compiles the portable fallbacks once per CPU
//! tier (AMD / Intel x86 tiers, ARM).
//!
//! Every optimized kernel has the original scalar code as its reference; the
//! choice is made once per constructed DSP object, never per sample.
//!
//! Modes (env `DSD_KERNELS`, or `set_mode()` before constructing chains):
//! - `scalar`: the original code everywhere.
//! - `exact`:  byte-identical SIMD kernels only (same IEEE ops per output,
//!   same order); the output stream is identical to `scalar`.
//! - `auto` (default): the fastest kernels that passed validation, including
//!   the SNR-gated ones (error-feedback look-ahead, trellis v2 selection).
//!
//! Orthogonally, `cpu.rs` detects the CPU (vendor, microarchitecture, tier;
//! env `DSD_CPU_TIER` caps the tier). The hand kernels require tier v4
//! (the AVX-512 subset below); on v3 (AVX2+FMA: Intel desktop parts,
//! AMD Zen 1-3) and on ARM the per-tier compiled bodies keep `f64::mul_add`
//! a single FMA instruction instead of a libm call.

use std::sync::atomic::{AtomicU8, Ordering};

pub mod cpu;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub mod narrow;

#[cfg(target_arch = "x86_64")]
pub mod dsd512;
#[cfg(target_arch = "x86_64")]
pub mod fir512;
#[cfg(target_arch = "x86_64")]
pub mod hb512;
#[cfg(target_arch = "x86_64")]
pub mod sdm_asm;
#[cfg(target_arch = "x86_64")]
pub mod trellis512;

/// One tier arm of `cpu_dispatch!` (internal; see that macro).
macro_rules! cpu_dispatch_arm {
    (x86_v4, $cond:expr, $arm:expr) => {
        #[cfg(target_arch = "x86_64")]
        {
            if $crate::simd::cpu::tier() >= $crate::simd::cpu::Tier::X86V4 && $cond {
                return $arm;
            }
        }
    };
    (x86_v3, $cond:expr, $arm:expr) => {
        #[cfg(target_arch = "x86_64")]
        {
            if $crate::simd::cpu::tier() >= $crate::simd::cpu::Tier::X86V3 && $cond {
                return $arm;
            }
        }
    };
    (neon, $cond:expr, $arm:expr) => {
        #[cfg(target_arch = "aarch64")]
        {
            if $cond {
                return $arm;
            }
        }
    };
}
pub(crate) use cpu_dispatch_arm;

/// Compile a function body once per CPU tier and pick the best at runtime.
///
/// ```ignore
/// cpu_dispatch! {
///     /// One block through the error-feedback modulator.
///     fn ef_block(m: &mut ErrorFeedbackSdm, x: &[f64], out: &mut Vec<u8>) {
///         x86_v4 if m.use_asm => unsafe { kernel(m, x, out) }, // hand kernel
///         // x86_v3 => ..., neon => ...  (slots for later hand kernels)
///         _ => { /* portable body, compiled per tier */ }
///     }
/// }
/// ```
///
/// Tier arms (`x86_v4`, `x86_v3`, `neon`) run first, in order, each gated on
/// the effective tier (`cpu::tier()`, capped by `DSD_CPU_TIER`) plus an
/// optional guard. The `_` body is then compiled per tier: on x86_64 as
/// `#[target_feature]` clones (v4 = the kernels' AVX-512 subset, v3 =
/// AVX2+FMA, base = the build baseline), so `f64::mul_add` lowers to one FMA
/// instruction; on aarch64 as a single clone, NEON and FMA being baseline.
/// `mul_add` is a fused multiply-add in every clone (and in libm), so every
/// tier produces byte-identical output — proven in tests/cpu_dispatch.rs.
macro_rules! cpu_dispatch {
    (
        $(#[$meta:meta])*
        $vis:vis fn $name:ident $(< $(const $gp:ident : $gt:ty),+ >)? ( $($arg:ident : $argty:ty),* $(,)? ) $(-> $ret:ty)? {
            $( $tier:ident $(if $guard:expr)? => $arm:expr, )*
            _ => $body:block $(,)?
        }
    ) => {
        $(#[$meta])*
        #[allow(clippy::too_many_arguments)]
        $vis fn $name $(< $(const $gp : $gt),+ >)? ( $($arg : $argty),* ) $(-> $ret)? {
            $(
                $crate::simd::cpu_dispatch_arm!($tier, ($($guard &&)? true), $arm);
            )*

            #[allow(clippy::too_many_arguments)]
            #[inline]
            fn __dsd_base $(< $(const $gp : $gt),+ >)? ( $($arg : $argty),* ) $(-> $ret)?
                $body

            #[cfg(target_arch = "x86_64")]
            #[allow(clippy::too_many_arguments)]
            #[target_feature(enable = "avx2,fma")]
            unsafe fn __dsd_v3 $(< $(const $gp : $gt),+ >)? ( $($arg : $argty),* ) $(-> $ret)?
                $body

            #[cfg(target_arch = "x86_64")]
            #[allow(clippy::too_many_arguments)]
            #[target_feature(enable = "avx512f,avx512dq,avx512vl,avx512bw,fma")]
            unsafe fn __dsd_v4 $(< $(const $gp : $gt),+ >)? ( $($arg : $argty),* ) $(-> $ret)?
                $body

            match () {
                #[cfg(target_arch = "x86_64")]
                () if $crate::simd::cpu::tier() == $crate::simd::cpu::Tier::X86V4 => unsafe {
                    __dsd_v4 $(::< $($gp),+ >)? ( $($arg),* )
                },
                #[cfg(target_arch = "x86_64")]
                () if $crate::simd::cpu::tier() == $crate::simd::cpu::Tier::X86V3 => unsafe {
                    __dsd_v3 $(::< $($gp),+ >)? ( $($arg),* )
                },
                () => __dsd_base $(::< $($gp),+ >)? ( $($arg),* ),
            }
        }
    };
}
pub(crate) use cpu_dispatch;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelMode {
    Auto,
    Scalar,
    Exact,
}

impl KernelMode {
    pub fn id(self) -> &'static str {
        match self {
            KernelMode::Auto => "auto",
            KernelMode::Scalar => "scalar",
            KernelMode::Exact => "exact",
        }
    }

    pub fn from_id(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(KernelMode::Auto),
            "scalar" => Some(KernelMode::Scalar),
            "exact" => Some(KernelMode::Exact),
            _ => None,
        }
    }
}

/// 0 = unset, 1 = auto, 2 = scalar, 3 = exact.
static MODE: AtomicU8 = AtomicU8::new(0);

fn encode(m: KernelMode) -> u8 {
    match m {
        KernelMode::Auto => 1,
        KernelMode::Scalar => 2,
        KernelMode::Exact => 3,
    }
}

/// Override the kernel mode programmatically (takes precedence over the env).
pub fn set_mode(m: KernelMode) {
    MODE.store(encode(m), Ordering::Relaxed);
}

/// The active kernel mode: `set_mode()` if called, else `DSD_KERNELS`, else auto.
pub fn mode() -> KernelMode {
    match MODE.load(Ordering::Relaxed) {
        1 => KernelMode::Auto,
        2 => KernelMode::Scalar,
        3 => KernelMode::Exact,
        _ => {
            let m = std::env::var("DSD_KERNELS")
                .ok()
                .and_then(|v| KernelMode::from_id(v.trim()))
                .unwrap_or(KernelMode::Auto);
            MODE.store(encode(m), Ordering::Relaxed);
            m
        }
    }
}

/// True when the effective dispatch tier covers the AVX-512 subset the hand
/// kernels use (F/DQ/VL/BW + FMA). Reflects `DSD_CPU_TIER` caps, so forcing a
/// lower tier also disables the kernels.
pub fn have_avx512() -> bool {
    cpu::tier() >= cpu::Tier::X86V4
}

/// AVX-512 VBMI (byte permutes across the whole vector; Ice Lake, Zen 4) on
/// top of the v4 tier.
pub fn have_avx512_vbmi() -> bool {
    have_avx512() && cpu::profile().avx512_vbmi
}

/// SIMD kernels allowed at all (mode is exact/auto and the CPU qualifies).
pub fn simd_enabled() -> bool {
    mode() != KernelMode::Scalar && have_avx512()
}

/// Narrow (AVX2 4-lane / NEON 2-lane) kernels allowed: non-scalar mode on an
/// x86-64 machine at exactly tier v3 (tier v4 runs the AVX-512 kernels), or
/// on aarch64, where NEON is the baseline. Byte-identical like the AVX-512
/// kernels (lanes run whole outputs in the scalar op order).
pub fn narrow_enabled() -> bool {
    if mode() == KernelMode::Scalar {
        return false;
    }
    #[cfg(target_arch = "x86_64")]
    {
        cpu::tier() == cpu::Tier::X86V3
    }
    #[cfg(target_arch = "aarch64")]
    {
        true
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        false
    }
}

/// SNR-gated algorithm changes allowed (auto mode only; CPU-independent).
pub fn gated_enabled() -> bool {
    mode() == KernelMode::Auto
}

/// One-line description for logs and bench reports.
pub fn description() -> String {
    format!(
        "mode={} tier={} avx512={} simd={} gated={}",
        mode().id(),
        cpu::tier().id(),
        have_avx512(),
        simd_enabled(),
        gated_enabled()
    )
}

/// A 64-byte aligned row of 8 doubles: one AVX-512 vector per row.
#[repr(C, align(64))]
#[derive(Debug, Clone, Copy, Default)]
pub struct Lane8(pub [f64; 8]);

/// 64-byte aligned f64 table stored as rows of 8 (`[rows][8]` layout).
#[derive(Debug, Clone, Default)]
pub struct AlignedRows {
    rows: Vec<Lane8>,
}

impl AlignedRows {
    pub fn zeroed(nrows: usize) -> Self {
        Self {
            rows: vec![Lane8([0.0; 8]); nrows],
        }
    }

    #[inline]
    pub fn nrows(&self) -> usize {
        self.rows.len()
    }

    #[inline]
    pub fn row(&self, r: usize) -> &[f64; 8] {
        &self.rows[r].0
    }

    #[inline]
    pub fn row_mut(&mut self, r: usize) -> &mut [f64; 8] {
        &mut self.rows[r].0
    }

    /// Flat view, 64-byte aligned, length `nrows * 8`.
    #[inline]
    pub fn flat(&self) -> &[f64] {
        unsafe { std::slice::from_raw_parts(self.rows.as_ptr() as *const f64, self.rows.len() * 8) }
    }

    #[inline]
    pub fn as_ptr(&self) -> *const f64 {
        self.rows.as_ptr() as *const f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_rows_are_64b_aligned() {
        let t = AlignedRows::zeroed(7);
        assert_eq!(t.as_ptr() as usize % 64, 0);
        assert_eq!(t.flat().len(), 56);
    }

    #[test]
    fn mode_ids_roundtrip() {
        for m in [KernelMode::Auto, KernelMode::Scalar, KernelMode::Exact] {
            assert_eq!(KernelMode::from_id(m.id()), Some(m));
        }
        assert_eq!(KernelMode::from_id("bogus"), None);
    }
}
