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
