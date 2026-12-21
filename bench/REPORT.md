# Zen 4 optimization report (Ryzen 5 7600X3D, znver4)

Before/after measurements for the AVX-512 kernel work. All runs on the Roon
server, engine idle, pinned to core 4, median of 5 timed runs (3 for trellis)
after one warm-up, engine-sized blocks (10 ms front chunks, <= 4096-sample
back chunks), 4 s of audio. No run overlapped playback (the matrix re-checks
the engine state after every run; zero discards). Raw data: `baseline/`,
`after-auto/`, `after-exact/`, `after-exact-asm/`; per-pair tables in
`REPORT-auto.md`, `REPORT-exact.md`, `REPORT-asm.md`.

Kernel modes (`DSD_KERNELS`):

- **exact**: byte-identical SIMD kernels only. Checksums match the baseline
  on all 11 configs (verified in REPORT-exact.md, `byte-identical` column).
- **auto** (default): adds the two SNR-gated modulator changes (error-feedback
  look-ahead, trellis v2 keyed selection). DSD bitstreams differ; the SNR
  matrix below is the acceptance evidence.
- **scalar**: the original code, for rollback (`Environment=DSD_KERNELS=scalar`).

## Engine processing speed (slowest pipelined stage, per channel core)

| config | before | after (auto) | speedup |
|---|---|---|---|
| PCM 352.8k, apodizing-mp, 44.1k in (default setting) | 13.6x | 295.9x | 21.8x |
| PCM 384k, apodizing-mp, 96k in | 12.5x | 289.7x | 23.2x |
| DSD128, sinc-long-lp, crfb7, 44.1k in | 5.0x | 26.3x | 5.3x |
| DSD128, apodizing-mp, crfb9, 44.1k in | 11.4x | 23.8x | 2.1x |
| DSD128, sinc-long-lp, crfb7, 48k in | 5.0x | 25.0x | 5.0x |
| DSD128, crfb7, 352.8k (DXD) in | 12.0x | 25.0x | 2.1x |
| DSD64, sinc-long-lp, crfb7, 44.1k in | 5.0x | 51.5x | 10.3x |
| DSD128, trellis7-m4 | 1.3x | 4.9x | 3.7x |
| DSD128, trellis7-m16 | 0.2x | 2.5x | 11.6x |
| PCM 352.8k with demo-fir room correction | 13.4x | 267.1x | 19.9x |

## Per-stage realtime factors, DSD128 crfb7 at 44.1 kHz

| stage | baseline | exact | exact+asm | auto | notes |
|---|---|---|---|---|---|
| stage-1 resampler | 5.0x | 139.0x | 141.8x | 138.4x | grouped AVX-512 kernel, byte-identical |
| halfband cascade | 31.1x | 74.9x | 76.1x | 76.3x | octet kernel + vpermt2pd interleave |
| modulator | 17.2x | 17.2x | 21.7x | 30.8x | exact = original bits (asm block); auto = look-ahead |
| back chain (pipelined) | 12.0x | 15.7x | 19.4x | 26.3x | includes 256-sample tiling |
| whole chain, one core | 3.5x | 14.1x | 17.1x | 22.1x | serial front+back budget |

Other stage-1 designs at 44.1k: apodizing-mp 13.6x -> 329x; 48k rational
(147/20) 5.0x -> 49.5x; DXD conditioner 20.5x -> 416x. perf stat confirms the
mechanism: DSD128/crfb7 drops from 39.7G to 9.4G cycles (auto); the trellis
m16 from 592G to 52G with branch misses from 1.92% to 0.03% (branch-free
bitonic selection).

## SNR acceptance gate (auto mode)

20 runs (crfb5/7/9, trellis7-m4/m16 x DSD64/128 x -6/-60 dBFS), 4 s each,
identical analyzer settings: worst |delta| = 0.07 dB (gate 0.30 dB), zero
overloads, zero resets, zero limiter hits. Silence idle-tone check and the
bit-identical-prefix equivalence test run in `cargo test --release`
(`modulator_gates.rs`); the look-ahead tracks the sequential reference
bit-for-bit for 0.5-5 M samples before a single borderline quantizer flip
decorrelates the (statistically identical) sequences.

## Decisions taken from the measurements

- EF asm block: default on (1.26x over the Rust block path, byte-identical;
  `DSD_EF_ASM=0` reverts).
- Look-ahead EF and trellis v2: default in auto mode (gates passed).
- trellis7-m16: `offline_only = false` (2.5x realtime per channel core).
- Fat LTO: rejected (back chain 2.6-6.5% slower than thin, nothing faster).
- 99.9x processing-speed cap raised to 999.9x; busy metering now ppm.

# DSD input (0.4.0)

DSD sources (native DSD_U8/U16/U32 or DoP) are decoded to 88.2 kHz PCM on
the capture core, then run through the unchanged PCM chain. Same machine and
method: engine idle before and after, pinned to core 4, median of 7 runs
after a warm-up, 10 ms capture blocks, 4 s of pseudo-random DSD (no idle
runs, so every output is computed). Raw data: `dsd-input/*.json`
(`dsd-tool bench-dsd --kernels scalar|auto --phase minimum|linear`).

## Decimator and capture-core load

Per channel, minimum-phase final filter (linear phase within 1-3%):

| source | decimator, scalar | decimator, AVX-512 | ns per PCM sample | capture core, both channels (scalar -> AVX-512) | engine processing speed |
|---|---|---|---|---|---|
| DSD64 | 101.5x | 666.4x (6.6x) | 17.0 | 2.04% -> 0.32% | 313x |
| DSD128 | 39.1x | 334.5x (8.6x) | 33.9 | 5.25% -> 0.64% | 157x |
| DSD256 | 29.8x | 215.1x (7.2x) | 52.7 | 6.97% -> 1.01% | 99x |
| DSD512 | 20.2x | 123.3x (6.1x) | 92.0 | 10.57% -> 1.87% | 54x |

Capture core = stereo unpack + DC-run guard and decimator for both channels.
Engine processing speed = the slowest pipelined stage (capture, front L/R,
back L/R); from DSD128 up the capture stage is the slowest, still 54x
realtime at DSD512. The VBMI unpacker runs at 65,000x realtime for DSD64
(30x the scalar loop). Checksums are identical between scalar and AVX-512 at
every rate and phase: the byte tables are Q60 integers (exact in any order)
and the FMA kernels keep the scalar per-lane operation order.

## What the profile changed

The first AVX-512 build decoded DSD512 at 49x per channel with a flat
~7.2 ns per input byte at every rate, so a per-byte cost dominated, not the
filters. perf and the disassembly, step by step:

| change | DSD512 decimator | why |
|---|---|---|
| first AVX-512 kernels | 49.1x | |
| idle tracker: power-of-two mask and per-output segments instead of `pos % d` per byte | 100.7x | a 64-bit `div` per input byte |
| even/odd split with `vpermt2pd` instead of `step_by` copies | 118.0x | 25% of decode time, ~4 cycles per sample |
| DC-run guard: linear buffer + SWAR test for 0x00/0xFF, eight bytes at a time | guard 231x -> 939x | per-byte ring buffer |
| split without zero-fill (reserve + write) | 123.3x | |

## Assembly considered, not used

The byte-table kernel is the hottest piece (about half the decimator).
LLVM already emits the schedule one would write by hand: per 16 outputs one
fully unrolled stream of 46 `vpaddq zmm, zmm, [rows + byte*256 + k*8]`
(the table loads folded into the adds), 31 byte loads with shifts, two
`vcvtqq2pd`, no spills or branches. It is bound by the load ports: the
64 KB row table does not fit Zen 4's 32 KB L1D and seven of eight 64-byte
row windows straddle two cache lines. Hand-written asm cannot remove either.
Not built, from estimates: 32-bit table entries would halve the table (an
estimated ~1.5x) but put the decoder's own rounding floor around -167 dBFS
instead of below -180; gathers (`vpgatherqq`, about one element per cycle on
Zen 4) and 16-entry nibble tables in registers (`vpermi2q`) both come out at
2-3x the instructions of the padded-row loads.

## Multi-core

Decoding stays on the capture core (core 1, shared with output and
control): 1.87% of it at DSD512 for both channels. Moving each channel's
decimator to its own core would add a ring hop and wake-ups per 10 ms
period, and the declicker needs both channels together. The cores that do
the real work for DSD sources, the per-channel front (2, 3) and back (4, 5)
chains, were already parallel and run at 88.2 kHz input.

## Decode quality (cargo test --release, dsd_decode.rs)

997 Hz at -6 dBFS rendered by the engine's own chain (crfb7, -6 dB
modulation), decoded, in-band (20 Hz-20 kHz):

| stream | level | SNR |
|---|---|---|
| DSD64 | -5.979 dBFS | 131.6 dB (the DSD64 modulator's own noise) |
| DSD128 | -5.979 dBFS | 175.6 dB (the encoder alone measures 176.6) |
| DSD256 (DSD128, bits repeated x2) | -5.979 dBFS | 174.7 dB |
| DSD512 (DSD128 x4) | -5.979 dBFS | 174.3 dB |

The +0.021 dB is the 0.5012 (-6 dB) modulation level against the exact x2
decode gain. Both phases measure the same.

End to end through the real engine on the spare loopback cable
(`scripts/dsd_e2e.py`, `dsd-input/e2e-results.json`): 12/12 cases passed,
PCM 44.1k, DSD64 as U8/U32_LE/U32_BE, a byte-reversed U32_LE stream
(detected and decoded correctly), DSD128 U16_LE/U32_LE, DSD256, DSD512, DoP
inside a PCM session, and 100 ms seek gaps of DSD silence and of zero bytes:
-22.979 dBFS everywhere (-23 expected), SNR 119 dB (DSD64) and 152 dB (DSD128
up, the 24-bit output floor), crosstalk below -167 dB, no sample step above
1.01x the tones' natural slope.

# CPU dispatch tiers (0.5.0, Ubuntu package)

The Ubuntu package ships one portable binary per architecture; `cpu_dispatch!`
compiles the hot fallback bodies once per tier (`x86-64-v4` = the AVX-512
kernel subset, `x86-64-v3` = AVX2+FMA, base = the build's own baseline; NEON
is the aarch64 baseline) and the detected CPU picks at runtime. Without it, a
portable `x86-64-v2` build turns every `f64::mul_add` outside the hand
kernels into a libm call: the look-ahead modulator collapsed from 31x to
2.1x realtime (last column below). Same machine and method as above (Ryzen 5
7600X3D, idle engine, pinned to core 4, medians); raw data in
`cpu-dispatch/`; engine processing speed per config:

| config | znver4 native (0.4.0) | znver4 + dispatch | portable v2 + dispatch | tier v3 (forced) | tier v2/base (forced) | portable v2, no dispatch |
|---|---|---|---|---|---|---|
| dsd128-352k8-sinc-crfb7 | 26.3x | 24.9x | 24.7x | 15.2x | 1.4x | 2.0x |
| dsd128-44k-apomp-crfb9 | 23.8x | 22.9x | 22.8x | 13.6x | 1.2x | 1.6x |
| dsd128-44k-sinc-crfb7 | 26.3x | 26.0x | 24.9x | 5.0x | 1.4x | 2.6x |
| dsd128-44k-sinc-crfb7-silence | 26.3x | 25.6x | 24.3x | 5.0x | 1.6x | 2.0x |
| dsd128-44k-sinc-trellis7-m16 | 2.5x | 2.1x | 2.5x | 0.6x | 0.3x | 2.5x |
| dsd128-44k-sinc-trellis7-m4 | 4.9x | 4.9x | 4.9x | 1.4x | 0.7x | 4.9x |
| dsd128-48k-sinc-crfb7 | 25.1x | 26.1x | 24.9x | 5.0x | 1.4x | 2.1x |
| dsd64-44k-sinc-crfb7 | 51.7x | 51.4x | 47.8x | 5.0x | 1.6x | 4.1x |
| pcm-44k-apomp | 334.5x | 335.1x | 329.4x | 13.6x | 3.7x | 325.8x |
| pcm-44k-apomp-rcfir | 268.0x | 270.4x | 261.1x | 13.4x | 3.7x | 261.5x |
| pcm-96k-apomp | 307.3x | 306.8x | 299.6x | 12.5x | 3.4x | 300.2x |

Readings, and the decisions taken:

- **Byte identity holds everywhere.** `exact`-mode checksums are identical
  across the pre-macro znver4 build, the macro'd znver4 build and the
  portable v2 build on all 11 configs, and `tests/cpu_dispatch.rs` forces
  every tier and compares whole streams plus modulator state (`mul_add` is a
  fused multiply-add in hardware and in libm, so tiers can only differ in
  speed).
- **The dispatch recovers the portable build.** v2 + dispatch lands at
  93-100% of the pre-macro znver4 native build per config (`exact` mode:
  96-100%). The residual few percent on the look-ahead-modulator configs is
  znver4 instruction scheduling that a baseline-v2 build cannot ask LLVM
  for, plus run-to-run boost variance (the trellis7-m16 0.85x outlier is the
  same AVX-512 kernel in all four builds and reads 2.5x in three of them).
- **The amd64 package therefore ships both builds.** `dsd-engine-launch`
  execs the znver4-native build on AMD family 25+ CPUs with AVX-512 VBMI
  (Zen 4/5) and the portable build everywhere else; `DSD_ZNVER4=0` forces
  portable. Intel AVX-512 parts run the portable build's v4 tier: same
  kernels, generic scheduling.
- **Tier v3 (AVX2+FMA x86: Zen 1-3, Intel desktops) reproduces the
  pre-kernel engine almost exactly** (13.6x PCM, 5.0x DSD128 — the 0.2.0
  baseline column of the first table): the hand kernels need v4, everything
  else compiles to the same FMA code the old znver4 build ran. PCM mode has
  20x headroom in realtime terms; DSD128 output works with the crfb
  modulators; the trellis modulators need tier v4.
- **Tier v2/base (pre-AVX2 x86) is the floor**: PCM 3.4-3.7x realtime (fine
  for playback), DSD128 output marginal at 1.2-1.6x, trellis unusable. The
  packaged amd64 binary's compiled baseline is x86-64-v2, so this column is
  what such machines actually run.
- arm64 runs the NEON baseline tier; the full dsp-core suite passes on
  Apple Silicon and under QEMU in CI, but no realtime speed has been
  measured on real ARM boards yet.

## AVX2 / NEON kernels (0.5.0-beta.2)

The narrow kernels (`simd/narrow.rs`) port the AVX-512 grouped resampler and
halfband octet kernels to 4 lanes (AVX2+FMA, tier v3) and 2 lanes (NEON,
aarch64): same output-grouped construction, so they stay byte-identical to
the scalar reference (verified by `tests/narrow_bitexact.rs` on NEON
natively and on AVX2 under a forced v3 tier, plus the cross-tier identity
test). Tier v3 re-measured on the Zen 4 server (`v3k-auto/` vs
`v2m-tier3-auto/`), engine processing speed:

| config | v3 compiled only | v3 + AVX2 kernels | stage-1 front |
|---|---|---|---|
| pcm-44k-apomp (default) | 13.6x | 104.9x | 13.6x -> 104.9x |
| pcm-44k-apomp-rcfir | 13.4x | 96.8x | 13.4x -> 96.8x |
| pcm-96k-apomp | 12.5x | 145.9x | 12.5x -> 145.9x |
| dsd64-44k-sinc-crfb7 | 5.0x | 41.6x | 5.0x -> 44.2x |
| dsd128-44k-sinc-crfb7 | 5.0x | 21.3x | 5.0x -> 44.2x |
| dsd128-352k8-sinc-crfb7 | 15.2x | 21.3x | 20.9x -> 197.1x |
| dsd128-44k-sinc-trellis7-m4/m16 | 1.4x / 0.6x | unchanged | modulator-bound (needs v4) |

An AVX2 Intel desktop now runs the default PCM mode at ~100x realtime
instead of 13.6x; DSD128 output lands at 21x (bottleneck back on the
modulator, as on tier v4). Byte-identical on all configs.

NEON, measured on an Apple M2 Max (informational — not the target
hardware): PCM 44.1k 64.3x, PCM 96k 59.6x, DSD128 sinc front 26.8x /
stage2 115x / modulator 32x. The kernels are performance-neutral there
(scalar measures the same: the M2's very deep out-of-order window already
overlaps consecutive outputs' FMA chains); they are kept enabled because
the ARM targets that matter (Cortex-A76-class: Pi 5, small reorder window,
4-cycle FMA) cannot do that trick, and the kernels' four independent
chains are exactly what those cores need. No real ARM board has been
measured yet; `DSD_KERNELS=scalar` is the rollback on ARM.
