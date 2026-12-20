# Bench report: baseline vs optimized

- baseline: `bench/baseline`
- after: `bench/after-auto`

## Per-config realtime factors (median; higher is better)

| config | stage | before | after | speedup | output |
|---|---|---|---|---|---|
| dsd128-352k8-sinc-crfb7 | front | 20.5x | 415.8x | 20.28x | CHANGED |
|  | stage2 | 31.1x | 75.3x | 2.42x |  |
|  | sdm | 17.2x | 29.2x | 1.70x |  |
|  | back | 12.0x | 25.0x | 2.09x |  |
|  | engine speed | 12.0x | 25.0x | 2.09x | |
| dsd128-44k-apomp-crfb9 | front | 13.6x | 329.4x | 24.27x | CHANGED |
|  | stage2 | 31.3x | 76.4x | 2.44x |  |
|  | sdm | 15.9x | 27.4x | 1.73x |  |
|  | back | 11.4x | 23.8x | 2.09x |  |
|  | engine speed | 11.4x | 23.8x | 2.09x | |
| dsd128-44k-sinc-crfb7 | front | 5.0x | 138.4x | 27.69x | CHANGED |
|  | stage2 | 31.1x | 76.3x | 2.46x |  |
|  | sdm | 17.2x | 30.8x | 1.80x |  |
|  | back | 12.0x | 26.3x | 2.19x |  |
|  | engine speed | 5.0x | 26.3x | 5.26x | |
| dsd128-44k-sinc-crfb7-silence | front | 5.0x | 139.4x | 27.91x | CHANGED |
|  | stage2 | 31.3x | 75.4x | 2.41x |  |
|  | sdm | 17.2x | 30.8x | 1.79x |  |
|  | back | 12.0x | 26.1x | 2.17x |  |
|  | engine speed | 5.0x | 26.1x | 5.22x | |
| dsd128-44k-sinc-trellis7-m16 | front | 5.0x | 135.3x | 27.14x | byte-identical |
|  | stage2 | 31.0x | 75.0x | 2.42x |  |
|  | sdm | 0.2x | 2.5x | 11.67x |  |
|  | back | 0.2x | 2.5x | 11.63x |  |
|  | engine speed | 0.2x | 2.5x | 11.63x | |
| dsd128-44k-sinc-trellis7-m4 | front | 5.0x | 135.1x | 27.06x | CHANGED |
|  | stage2 | 31.1x | 74.6x | 2.40x |  |
|  | sdm | 1.4x | 5.0x | 3.57x |  |
|  | back | 1.3x | 4.9x | 3.65x |  |
|  | engine speed | 1.3x | 4.9x | 3.65x | |
| dsd128-48k-sinc-crfb7 | front | 5.0x | 49.5x | 9.98x | CHANGED |
|  | stage2 | 31.2x | 75.9x | 2.43x |  |
|  | sdm | 17.2x | 29.1x | 1.69x |  |
|  | back | 12.0x | 25.0x | 2.09x |  |
|  | engine speed | 5.0x | 25.0x | 5.05x | |
| dsd64-44k-sinc-crfb7 | front | 5.0x | 137.1x | 27.46x | CHANGED |
|  | stage2 | 59.2x | 145.7x | 2.46x |  |
|  | sdm | 34.4x | 61.2x | 1.78x |  |
|  | back | 23.6x | 51.5x | 2.19x |  |
|  | engine speed | 5.0x | 51.5x | 10.32x | |
| pcm-44k-apomp | front | 13.6x | 295.9x | 21.76x | byte-identical |
|  | back | 288.3x | 335.6x | 1.16x |  |
|  | engine speed | 13.6x | 295.9x | 21.76x | |
| pcm-44k-apomp-rcfir | front | 13.4x | 267.1x | 19.88x | byte-identical |
|  | back | 288.2x | 377.9x | 1.31x |  |
|  | engine speed | 13.4x | 267.1x | 19.88x | |
| pcm-96k-apomp | front | 12.5x | 289.7x | 23.26x | byte-identical |
|  | back | 264.3x | 336.8x | 1.27x |  |
|  | engine speed | 12.5x | 289.7x | 23.26x | |

## perf stat (before / after)

| config | cycles | IPC | branch misses |
|---|---|---|---|
| dsd128-352k8-sinc-crfb7 | 23.13G / 9.30G (2.49x) | 2.16 / 1.84 | 0.01% / 0.04% |
| dsd128-44k-apomp-crfb9 | 26.76G / 9.78G (2.74x) | 2.05 / 2.03 | 0.01% / 0.03% |
| dsd128-44k-sinc-crfb7 | 39.72G / 9.37G (4.24x) | 1.50 / 1.89 | 0.01% / 0.04% |
| dsd128-44k-sinc-crfb7-silence | 39.66G / 9.40G (4.22x) | 1.50 / 1.89 | 0.01% / 0.04% |
| dsd128-44k-sinc-trellis7-m16 | 592.13G / 52.08G (11.37x) | 2.75 / 1.33 | 1.92% / 0.03% |
| dsd128-44k-sinc-trellis7-m4 | 106.92G / 27.25G (3.92x) | 2.54 / 1.12 | 0.86% / 0.03% |
| dsd128-48k-sinc-crfb7 | 40.08G / 11.31G (3.54x) | 1.50 / 1.67 | 0.01% / 0.04% |
| dsd64-44k-sinc-crfb7 | 31.07G / 5.17G (6.00x) | 1.17 / 1.83 | 0.01% / 0.05% |
| pcm-44k-apomp | 8.57G / 0.75G (11.39x) | 0.84 / 1.57 | 0.03% / 0.21% |
| pcm-44k-apomp-rcfir | 8.87G / 1.04G (8.53x) | 0.91 / 1.95 | 0.06% / 0.22% |
| pcm-96k-apomp | 9.30G / 0.79G (11.83x) | 0.84 / 1.52 | 0.02% / 0.18% |

## In-band SNR (20 Hz - 20 kHz)

| run | before | after | delta | overloads/resets after |
|---|---|---|---|---|
| snr-crfb5-dsd128-lvl-6 | 144.6 dB | 144.6 dB | +0.00 dB | 0/0 |
| snr-crfb5-dsd128-lvl-60 | 92.7 dB | 92.6 dB | -0.07 dB | 0/0 |
| snr-crfb5-dsd64-lvl-6 | 111.5 dB | 111.5 dB | +0.00 dB | 0/0 |
| snr-crfb5-dsd64-lvl-60 | 59.6 dB | 59.6 dB | -0.04 dB | 0/0 |
| snr-crfb7-dsd128-lvl-6 | 176.7 dB | 176.7 dB | +0.01 dB | 0/0 |
| snr-crfb7-dsd128-lvl-60 | 124.5 dB | 124.6 dB | +0.06 dB | 0/0 |
| snr-crfb7-dsd64-lvl-6 | 131.6 dB | 131.6 dB | +0.00 dB | 0/0 |
| snr-crfb7-dsd64-lvl-60 | 79.6 dB | 79.6 dB | -0.03 dB | 0/0 |
| snr-crfb9-dsd128-lvl-6 | 183.9 dB | 183.8 dB | -0.03 dB | 0/0 |
| snr-crfb9-dsd128-lvl-60 | 129.8 dB | 129.7 dB | -0.05 dB | 0/0 |
| snr-crfb9-dsd64-lvl-6 | 127.0 dB | 127.0 dB | +0.02 dB | 0/0 |
| snr-crfb9-dsd64-lvl-60 | 73.9 dB | 73.9 dB | -0.05 dB | 0/0 |
| snr-trellis7-m16-dsd128-lvl-6 | 183.5 dB | 183.5 dB | +0.00 dB | 0/0 |
| snr-trellis7-m16-dsd128-lvl-60 | 130.5 dB | 130.5 dB | +0.00 dB | 0/0 |
| snr-trellis7-m16-dsd64-lvl-6 | 138.5 dB | 138.5 dB | +0.00 dB | 0/0 |
| snr-trellis7-m16-dsd64-lvl-60 | 85.5 dB | 85.5 dB | +0.00 dB | 0/0 |
| snr-trellis7-m4-dsd128-lvl-6 | 180.0 dB | 179.9 dB | -0.05 dB | 0/0 |
| snr-trellis7-m4-dsd128-lvl-60 | 127.5 dB | 127.5 dB | -0.02 dB | 0/0 |
| snr-trellis7-m4-dsd64-lvl-6 | 135.0 dB | 135.0 dB | +0.00 dB | 0/0 |
| snr-trellis7-m4-dsd64-lvl-60 | 82.6 dB | 82.6 dB | +0.00 dB | 0/0 |

Worst SNR delta: 0.07 dB (gate: 0.30 dB)
