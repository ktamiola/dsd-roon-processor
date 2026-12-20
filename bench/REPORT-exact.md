# Bench report: baseline vs optimized

- baseline: `bench/baseline`
- after: `bench/after-exact`

## Per-config realtime factors (median; higher is better)

| config | stage | before | after | speedup | output |
|---|---|---|---|---|---|
| dsd128-352k8-sinc-crfb7 | front | 20.5x | 417.7x | 20.38x | byte-identical |
|  | stage2 | 31.1x | 73.4x | 2.36x |  |
|  | sdm | 17.2x | 17.2x | 1.00x |  |
|  | back | 12.0x | 15.7x | 1.31x |  |
|  | engine speed | 12.0x | 15.7x | 1.31x | |
| dsd128-44k-apomp-crfb9 | front | 13.6x | 330.4x | 24.34x | byte-identical |
|  | stage2 | 31.3x | 73.8x | 2.35x |  |
|  | sdm | 15.9x | 16.2x | 1.02x |  |
|  | back | 11.4x | 14.8x | 1.30x |  |
|  | engine speed | 11.4x | 14.8x | 1.30x | |
| dsd128-44k-sinc-crfb7 | front | 5.0x | 139.0x | 27.80x | byte-identical |
|  | stage2 | 31.1x | 74.9x | 2.41x |  |
|  | sdm | 17.2x | 17.2x | 1.00x |  |
|  | back | 12.0x | 15.7x | 1.30x |  |
|  | engine speed | 5.0x | 15.7x | 3.13x | |
| dsd128-44k-sinc-crfb7-silence | front | 5.0x | 141.2x | 28.26x | byte-identical |
|  | stage2 | 31.3x | 75.6x | 2.42x |  |
|  | sdm | 17.2x | 17.2x | 1.00x |  |
|  | back | 12.0x | 15.8x | 1.31x |  |
|  | engine speed | 5.0x | 15.8x | 3.16x | |
| dsd128-44k-sinc-trellis7-m16 | front | 5.0x | 133.8x | 26.83x | byte-identical |
|  | stage2 | 31.0x | 76.9x | 2.48x |  |
|  | sdm | 0.2x | 0.2x | 0.99x |  |
|  | back | 0.2x | 0.2x | 1.00x |  |
|  | engine speed | 0.2x | 0.2x | 1.00x | |
| dsd128-44k-sinc-trellis7-m4 | front | 5.0x | 133.2x | 26.69x | byte-identical |
|  | stage2 | 31.1x | 71.9x | 2.31x |  |
|  | sdm | 1.4x | 1.4x | 1.00x |  |
|  | back | 1.3x | 1.4x | 1.06x |  |
|  | engine speed | 1.3x | 1.4x | 1.06x | |
| dsd128-48k-sinc-crfb7 | front | 5.0x | 51.2x | 10.34x | byte-identical |
|  | stage2 | 31.2x | 75.1x | 2.40x |  |
|  | sdm | 17.2x | 17.2x | 1.00x |  |
|  | back | 12.0x | 15.7x | 1.31x |  |
|  | engine speed | 5.0x | 15.7x | 3.16x | |
| dsd64-44k-sinc-crfb7 | front | 5.0x | 139.0x | 27.83x | byte-identical |
|  | stage2 | 59.2x | 154.5x | 2.61x |  |
|  | sdm | 34.4x | 34.4x | 1.00x |  |
|  | back | 23.6x | 31.0x | 1.32x |  |
|  | engine speed | 5.0x | 31.0x | 6.22x | |
| pcm-44k-apomp | front | 13.6x | 333.1x | 24.49x | byte-identical |
|  | back | 288.3x | 374.4x | 1.30x |  |
|  | engine speed | 13.6x | 333.1x | 24.49x | |
| pcm-44k-apomp-rcfir | front | 13.4x | 264.5x | 19.68x | byte-identical |
|  | back | 288.2x | 377.9x | 1.31x |  |
|  | engine speed | 13.4x | 264.5x | 19.68x | |
| pcm-96k-apomp | front | 12.5x | 306.6x | 24.62x | byte-identical |
|  | back | 264.3x | 346.5x | 1.31x |  |
|  | engine speed | 12.5x | 306.6x | 24.62x | |

## perf stat (before / after)

| config | cycles | IPC | branch misses |
|---|---|---|---|
| dsd128-352k8-sinc-crfb7 | 23.13G / 14.17G (1.63x) | 2.16 / 1.18 | 0.01% / 0.08% |
| dsd128-44k-apomp-crfb9 | 26.76G / 14.98G (1.79x) | 2.05 / 1.29 | 0.01% / 0.08% |
| dsd128-44k-sinc-crfb7 | 39.72G / 14.61G (2.72x) | 1.50 / 1.19 | 0.01% / 0.08% |
| dsd128-44k-sinc-crfb7-silence | 39.66G / 14.59G (2.72x) | 1.50 / 1.19 | 0.01% / 0.07% |
| dsd128-44k-sinc-trellis7-m16 | 592.13G / 579.69G (1.02x) | 2.75 / 2.77 | 1.92% / 1.86% |
| dsd128-44k-sinc-trellis7-m4 | 106.92G / 87.31G (1.22x) | 2.54 / 2.87 | 0.86% / 0.89% |
| dsd128-48k-sinc-crfb7 | 40.08G / 16.14G (2.48x) | 1.50 / 1.15 | 0.01% / 0.07% |
| dsd64-44k-sinc-crfb7 | 31.07G / 7.72G (4.03x) | 1.17 / 1.21 | 0.01% / 0.08% |
| pcm-44k-apomp | 8.57G / 0.73G (11.69x) | 0.84 / 1.58 | 0.03% / 0.17% |
| pcm-44k-apomp-rcfir | 8.87G / 1.04G (8.54x) | 0.91 / 1.96 | 0.06% / 0.23% |
| pcm-96k-apomp | 9.30G / 0.77G (12.09x) | 0.84 / 1.54 | 0.02% / 0.15% |

## In-band SNR (20 Hz - 20 kHz)

| run | before | after | delta | overloads/resets after |
|---|---|---|---|---|
| snr-crfb5-dsd128-lvl-6 | 144.6 | - | missing | - |
| snr-crfb5-dsd128-lvl-60 | 92.7 | - | missing | - |
| snr-crfb5-dsd64-lvl-6 | 111.5 | - | missing | - |
| snr-crfb5-dsd64-lvl-60 | 59.6 | - | missing | - |
| snr-crfb7-dsd128-lvl-6 | 176.7 | - | missing | - |
| snr-crfb7-dsd128-lvl-60 | 124.5 | - | missing | - |
| snr-crfb7-dsd64-lvl-6 | 131.6 | - | missing | - |
| snr-crfb7-dsd64-lvl-60 | 79.6 | - | missing | - |
| snr-crfb9-dsd128-lvl-6 | 183.9 | - | missing | - |
| snr-crfb9-dsd128-lvl-60 | 129.8 | - | missing | - |
| snr-crfb9-dsd64-lvl-6 | 127.0 | - | missing | - |
| snr-crfb9-dsd64-lvl-60 | 73.9 | - | missing | - |
| snr-trellis7-m16-dsd128-lvl-6 | 183.5 | - | missing | - |
| snr-trellis7-m16-dsd128-lvl-60 | 130.5 | - | missing | - |
| snr-trellis7-m16-dsd64-lvl-6 | 138.5 | - | missing | - |
| snr-trellis7-m16-dsd64-lvl-60 | 85.5 | - | missing | - |
| snr-trellis7-m4-dsd128-lvl-6 | 180.0 | - | missing | - |
| snr-trellis7-m4-dsd128-lvl-60 | 127.5 | - | missing | - |
| snr-trellis7-m4-dsd64-lvl-6 | 135.0 | - | missing | - |
| snr-trellis7-m4-dsd64-lvl-60 | 82.6 | - | missing | - |

Worst SNR delta: 0.00 dB (gate: 0.30 dB)
