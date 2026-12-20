# Bench report: baseline vs optimized

- baseline: `bench/after-exact`
- after: `bench/after-exact-asm`

## Per-config realtime factors (median; higher is better)

| config | stage | before | after | speedup | output |
|---|---|---|---|---|---|
| dsd128-352k8-sinc-crfb7 | front | 417.7x | 422.2x | 1.01x | byte-identical |
|  | stage2 | 73.4x | 77.0x | 1.05x |  |
|  | sdm | 17.2x | 21.7x | 1.26x |  |
|  | back | 15.7x | 19.4x | 1.24x |  |
|  | engine speed | 15.7x | 19.4x | 1.24x | |
| dsd128-44k-apomp-crfb9 | front | 330.4x | 335.1x | 1.01x | byte-identical |
|  | stage2 | 73.8x | 76.3x | 1.03x |  |
|  | sdm | 16.2x | 19.7x | 1.22x |  |
|  | back | 14.8x | 17.8x | 1.20x |  |
|  | engine speed | 14.8x | 17.8x | 1.20x | |
| dsd128-44k-sinc-crfb7 | front | 139.0x | 141.8x | 1.02x | byte-identical |
|  | stage2 | 74.9x | 76.1x | 1.02x |  |
|  | sdm | 17.2x | 21.7x | 1.26x |  |
|  | back | 15.7x | 19.4x | 1.24x |  |
|  | engine speed | 15.7x | 19.4x | 1.24x | |
| dsd128-44k-sinc-crfb7-silence | front | 141.2x | 142.0x | 1.01x | byte-identical |
|  | stage2 | 75.6x | 73.4x | 0.97x |  |
|  | sdm | 17.2x | 21.6x | 1.26x |  |
|  | back | 15.8x | 19.4x | 1.23x |  |
|  | engine speed | 15.8x | 19.4x | 1.23x | |
| dsd128-44k-sinc-trellis7-m16 | - | ok | - | missing | - |
| dsd128-44k-sinc-trellis7-m4 | - | ok | - | missing | - |
| dsd128-48k-sinc-crfb7 | front | 51.2x | 52.9x | 1.03x | byte-identical |
|  | stage2 | 75.1x | 77.1x | 1.03x |  |
|  | sdm | 17.2x | 21.6x | 1.26x |  |
|  | back | 15.7x | 19.3x | 1.23x |  |
|  | engine speed | 15.7x | 19.3x | 1.23x | |
| dsd64-44k-sinc-crfb7 | front | 139.0x | 141.4x | 1.02x | byte-identical |
|  | stage2 | 154.5x | 143.3x | 0.93x |  |
|  | sdm | 34.4x | 43.3x | 1.26x |  |
|  | back | 31.0x | 38.3x | 1.23x |  |
|  | engine speed | 31.0x | 38.3x | 1.23x | |
| pcm-44k-apomp | - | ok | - | missing | - |
| pcm-44k-apomp-rcfir | - | ok | - | missing | - |
| pcm-96k-apomp | - | ok | - | missing | - |
