//! Hand-scheduled asm for the byte-identical error-feedback 8-sample block.
//!
//! Same IEEE operations in the same order as `ef_step_local` (see sdm.rs):
//! states and the running section sum stay in xmm registers, section
//! coefficients come from L1 as EVEX memory operands, and the quantizer
//! decision is branch-free (`vcmpsd` to a mask register + `vblendmpd`).
//! The overload clamp is handled by tracking max |y| in-register: the caller
//! snapshots the states, and if the block saw |y| > clamp_y it restores them
//! and reruns the block through the exact scalar path (reference semantics,
//! including metrics and state resets). The only tolerated difference is the
//! sign of an exact-zero section sum (`vmovapd` copies -0.0 where the
//! reference computes `0.0 + s1_0 = +0.0`), which cannot reach the output:
//! `y = u + (+-0)` differs only when `u` is itself a signed zero, and the
//! quantizer treats both zeros identically (`y >= 0.0`).
//!
//! Register map: xmm0 x/y, xmm1 p/v, xmm28 scratch, xmm2..6 s1 states,
//! xmm7..11 s2 states, xmm26 section sum, xmm27 |.| mask, xmm29 1.0,
//! xmm30 -1.0, xmm31 running max |y|, k1 quantizer sign mask.

use core::arch::asm;

macro_rules! ef_block_fn {
    ($name:ident; $(($s1:literal, $s2:literal, $off:literal,
                     $b1:literal, $b2:literal, $a1:literal, $a2:literal,
                     $nsop:literal)),+ $(,)?) => {
        /// Run one 8-sample block; returns (byte, max |y|). The caller must
        /// snapshot states and rerun the exact path when max |y| > clamp_y.
        ///
        /// # Safety
        /// AVX-512 F/DQ/VL/BW + FMA required. `sec` points at rows of
        /// [b1, b2, a1, a2] per section; `s1`/`s2` at one state per section;
        /// `blk` at 8 input samples already within +-max_input.
        #[target_feature(enable = "avx512f,avx512dq,avx512vl,avx512bw,fma")]
        pub unsafe fn $name(
            sec: *const f64,
            s1: *mut f64,
            s2: *mut f64,
            s_sum: &mut f64,
            blk: *const f64,
        ) -> (u8, f64) {
            let mut byte: u32 = 0;
            let maxy: f64;
            let mut sum = *s_sum;
            asm!(
                concat!(
                    // Load states.
                    $(
                        "vmovsd ", $s1, ", qword ptr [{s1p} + ", $off, "]\n",
                        "vmovsd ", $s2, ", qword ptr [{s2p} + ", $off, "]\n",
                    )+
                    "vxorpd xmm31, xmm31, xmm31\n",
                    "mov {cnt:e}, 8\n",
                    "2:\n",
                    // y = u + s_sum; bit; |y| max; v; x = e = v - y.
                    "vmovsd xmm0, qword ptr [{blk}]\n",
                    "add {blk}, 8\n",
                    "vaddsd xmm0, xmm0, xmm26\n",
                    "vxorpd xmm1, xmm1, xmm1\n",
                    "vcmpsd k1, xmm0, xmm1, 29\n",
                    "kmovb {tmp:e}, k1\n",
                    "shl {byte:e}, 1\n",
                    "or {byte:e}, {tmp:e}\n",
                    "vandpd xmm1, xmm0, xmm27\n",
                    "vmaxsd xmm31, xmm31, xmm1\n",
                    "vblendmpd xmm1{{k1}}, xmm30, xmm29\n",
                    "vsubsd xmm0, xmm1, xmm0\n",
                    // DF2T sections, byte-identical op order.
                    $(
                        "vaddsd xmm1, xmm0, ", $s1, "\n",
                        "vmulsd xmm28, xmm1, qword ptr [{sec} + ", $a1, "]\n",
                        "vsubsd ", $s1, ", ", $s2, ", xmm28\n",
                        "vfmadd231sd ", $s1, ", xmm0, qword ptr [{sec} + ", $b1, "]\n",
                        "vmulsd ", $s2, ", xmm1, qword ptr [{sec} + ", $a2, "]\n",
                        "vfmsub231sd ", $s2, ", xmm0, qword ptr [{sec} + ", $b2, "]\n",
                        $nsop, $s1, "\n",
                        "vmovapd xmm0, xmm1\n",
                    )+
                    "sub {cnt:e}, 1\n",
                    "jnz 2b\n",
                    // Store states back.
                    $(
                        "vmovsd qword ptr [{s1p} + ", $off, "], ", $s1, "\n",
                        "vmovsd qword ptr [{s2p} + ", $off, "], ", $s2, "\n",
                    )+
                ),
                sec = in(reg) sec,
                s1p = in(reg) s1,
                s2p = in(reg) s2,
                blk = inout(reg) blk => _,
                byte = inout(reg) byte,
                tmp = out(reg) _,
                cnt = out(reg) _,
                inout("xmm26") sum,
                in("xmm27") f64::from_bits(0x7FFF_FFFF_FFFF_FFFF),
                in("xmm29") 1.0f64,
                in("xmm30") -1.0f64,
                out("xmm31") maxy,
                out("xmm0") _, out("xmm1") _, out("xmm2") _, out("xmm3") _,
                out("xmm4") _, out("xmm5") _, out("xmm6") _, out("xmm7") _,
                out("xmm8") _, out("xmm9") _, out("xmm10") _, out("xmm11") _,
                out("xmm28") _,
                out("k1") _,
                options(nostack)
            );
            *s_sum = sum;
            (byte as u8, maxy)
        }
    };
}

ef_block_fn!(ef_block8_n3;
    ("xmm2", "xmm7", "0",  "0",  "8",  "16", "24", "vmovapd xmm26, "),
    ("xmm3", "xmm8", "8",  "32", "40", "48", "56", "vaddsd xmm26, xmm26, "),
    ("xmm4", "xmm9", "16", "64", "72", "80", "88", "vaddsd xmm26, xmm26, "),
);

ef_block_fn!(ef_block8_n4;
    ("xmm2", "xmm7", "0",  "0",  "8",  "16", "24", "vmovapd xmm26, "),
    ("xmm3", "xmm8", "8",  "32", "40", "48", "56", "vaddsd xmm26, xmm26, "),
    ("xmm4", "xmm9", "16", "64", "72", "80", "88", "vaddsd xmm26, xmm26, "),
    ("xmm5", "xmm10", "24", "96", "104", "112", "120", "vaddsd xmm26, xmm26, "),
);

ef_block_fn!(ef_block8_n5;
    ("xmm2", "xmm7", "0",  "0",  "8",  "16", "24", "vmovapd xmm26, "),
    ("xmm3", "xmm8", "8",  "32", "40", "48", "56", "vaddsd xmm26, xmm26, "),
    ("xmm4", "xmm9", "16", "64", "72", "80", "88", "vaddsd xmm26, xmm26, "),
    ("xmm5", "xmm10", "24", "96", "104", "112", "120", "vaddsd xmm26, xmm26, "),
    ("xmm6", "xmm11", "32", "128", "136", "144", "152", "vaddsd xmm26, xmm26, "),
);
