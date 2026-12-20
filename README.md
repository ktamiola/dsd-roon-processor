# DSD Roon Processor

A multi-core upsampling and room-correction engine for the Meitner MA3,
replacing Roon's built-in DSP on the Roon server (<server-ip>).

Roon plays bit-perfect PCM into an ALSA loopback; the engine captures it,
applies room correction (REW parametric EQ and/or FIR convolution) in
realtime and upsamples. All DSP runs in 64-bit floats across cores 1-5
(Roon keeps core 0). Two output strategies:

- **pcm (default)**: upsample to 352.8/384 kHz PCM with noise-shaped dither
  and let the MA3's own MDAT2 do the PCM-to-DSD conversion with its own
  filters. Headroom `pcm_headroom_db` (default -3 dB) absorbs intersample
  peaks reconstructed by the upsampler.
- **dsd64 / dsd128**: the engine's own 1-bit sigma-delta modulators feed the
  MA3 DSD over DoP, bypassing the MA3's conversion. For A/B listening.

```
Roon ──bit-perfect──▶ snd-aloop ──▶ capture (core 1)
                                      │ per channel:
                                      ▼
                     gain → REW PEQ → FIR conv → stage-1 to 352.8k   (cores 2,3)
                                      ▼
                     halfband ×16 → limiter → ΔΣ modulator           (cores 4,5)
                                      ▼
                     DoP packing → MA3 at 352.8 kHz S32              (core 1)
```

## Measured results (Ryzen 5 7600X3D, znver4 build, AVX-512 kernels)

| item | result |
|---|---|
| Full-chain in-band SNR (20 Hz-20 kHz, 1 kHz @ -6 dBFS, DSD128) | 176.7 dB (crfb7), 180.0 dB (trellis7-m4), 183.5 dB (trellis7-m16) |
| Overloads / limiter hits at -6 dBFS | 0 |
| Chain throughput, one core, one channel (DSD128 crfb7) | 22.1x realtime (stage-1 138x, stage-2 76x, modulator 31x); was 3.46x scalar |
| Engine processing speed, PCM mode (default settings) | 295.9x realtime (was 13.6x) |
| SIMD kernel output vs scalar reference | byte-identical in `exact` mode on all 11 bench configs; `auto` adds two SNR-gated modulator changes, worst delta 0.07 dB (gate 0.30) |
| Bit-perfect passthrough | verified byte-identical over 4 s |
| Pause/stop to silence | ~110 ms |

Full before/after tables, perf counters and the SNR acceptance matrix:
`bench/REPORT.md`. Kernel selection is runtime (`DSD_KERNELS=auto|exact|scalar`,
default auto): grouped AVX-512 polyphase stage-1, octet halfband kernel,
hand-scheduled error-feedback asm block, 8-sample look-ahead modulator and a
branch-free AVX-512 trellis (bitonic keyed selection, states in registers).

## Components

- `crates/dsp-core` - all DSP (filter design, polyphase resampling, halfband
  cascade, partitioned FFT convolution, sigma-delta modulators, DoP, dither,
  REW import). Builds and tests on macOS and Linux. `cargo test --release`.
- `crates/engine` - the `dsd-engine` daemon (Linux/ALSA).
- `crates/dsd-tool` - offline render/analyze/bench/filters CLI.
- `scripts/ntf_design.py` - designs the modulator NTFs (optimized zeros,
  H-inf-controlled Butterworth poles) and writes `modulators/*.toml`.
- `roon-extension/` - Roon settings/status extension.
- `deploy/` - config, systemd units, `deploy.sh`, `soak.py`.

### Upsampling filters

Measured on the actual designs (44.1 kHz input, x8):

| filter | flat to | @20 kHz | pre-ringing | latency | character |
|---|---|---|---|---|---|
| apodizing-mp (default) | 19.9 kHz | 0 dB | ~none | ~0.2 ms | Craven/Meridian recipe: stopband lands just below the source Nyquist, nulling the recording ADC's own ringing; minimum phase adds no pre-response. Best bet for the classical/jazz catalog (much of it early-digital) on revealing tweeters like the 805 D4's diamond. |
| apodizing-lp | 19.9 kHz | 0 dB | 1.5 ms | 3.6 ms | Same band shaping, linear phase (phase-exact imaging), small pre-ring at ~20.7 kHz. |
| sinc-long-lp | 21.3 kHz | 0 dB | 2.6 ms | 8.0 ms | Measurement-purist steep filter, maximum bandwidth. |
| minphase | 21.3 kHz | 0 dB | ~none | 0.1 ms | Steep but no apodizing; maximal attack rendition on modern recordings. |
| short | 18.7 kHz | -1.9 dB | 0.7 ms | 1.2 ms | Relaxed, NOS-ish; audible-adjacent treble droop. |

A/B from the extension (Settings -> Extensions -> DSD Engine): changes apply
mid-track with a short fade. Honesty note: controlled blind tests (Meridian
AES 2014; Archimago's 45-listener test) put these differences at the edge of
audibility on well-made modern recordings - room correction matters far more.
The filter choice matters most on older/early-digital masters.

### Modulators

NTFs run as a cascade of monic biquads whose numerators `1 - 2cos(θ)z⁻¹ + z⁻²`
keep the zeros exactly on the unit circle regardless of coefficient rounding;
the error feedback is `f = -Σ s1_j`, strictly causal because every section is
monic. (Expanded polynomials, factored zeros and partial fractions all floor
the in-band noise between -100 and -140 dBFS; this structure measures below
-180 dBFS. The analyzers decimate to 88.2 kHz with a -180 dB polyphase filter
before measuring - window skirts over the out-of-band noise mountain otherwise
floor any measurement near -100 dB.)

| name | order | H∞ | max input | DSD128 SNR | realtime? |
|---|---|---|---|---|---|
| crfb5 | 5 | 1.5 | 0.53 | 144.6 dB | yes |
| crfb7 (default) | 7 | 1.5 | 0.47 | 176.6 dB | yes (30.8x) |
| crfb9 | 9 | 1.35 | 0.60 | 178.5 dB | yes (27.4x) |
| trellis7-m4 | 7 | 1.5 | 0.47 | 180.0 dB | yes (4.9x) |
| trellis7-m16 | 7 | 1.5 | 0.47 | 183.5 dB | yes (2.5x, AVX-512 trellis) |

## One-time Roon setup (two minutes, in the Roon app)

1. Settings → Audio → under the server "roon", find **Loopback PCM**
   (`hw:CARD=Loopback,DEV=0`) → **Enable**, name it e.g. `Meitner` (reusing
   the old name lets the Mark Levinson volume extension re-attach unchanged).
2. Disable the old **MA-3** zone (the engine owns the DAC now; the zone would
   only show "device in use").
3. In the new zone's Device Setup: leave DSP off, volume control → the
   Mark Levinson extension, max sample rate / bit depth at defaults
   (the loopback accepts up to 768 kHz, so everything passes bit-perfect).
4. Settings → Extensions: both "DSD Engine" and the Mark Levinson extension
   should be paired. The DSD Engine extension adds the settings page
   (output mode, filter, modulator, room profile, levels) with a live
   Performance section (processing speed, per-stage speeds, health counters)
   and a status line like
   `44.1 kHz -> PCM 352.8 kHz | sinc-long-lp | RC off | 17.3x | 0 xruns`.
   The `17.3x` is the engine's processing-speed factor (the pipelined stage
   closest to its limit), the equivalent of Roon's own "Processing speed"
   in its signal-path popup — Roon does not let extensions add entries to
   that popup, so it lives here.
5. The zone carries the Meitner MA-3 product identity (icon) via
   `product_override` in its RAATServer device file; remove that key from
   `/var/roon/RAATServer/Settings/device_<id>*.json` to revert.

Rollback at any time: `sudo systemctl stop dsd-engine` frees the MA3 within a
second; re-enable the direct MA-3 zone in Roon. Re-cutover: disable that zone,
`sudo systemctl start dsd-engine`.

## Room correction with REW

1. In the DSD Engine extension settings set Room correction to **bypass**
   (processing identical, correction off) and measure with REW + mic
   (sweep playback through the Roon zone).
2. Design the correction in REW's EQ window.
3. Export either/both:
   - the parametric EQ as text ("Export filter settings as text") → one
     `.txt`, applied to both channels;
   - impulse responses as WAV per channel ("Export filter impulse response as
     WAV", 32-bit float) at the rates you play (44.1/48/88.2/96/176.4/192 kHz).
4. Copy onto the server under `/etc/dsd-engine/filters/<profile>/`, WAVs named
   `<anything>_L_<rate>.wav` and `<anything>_R_<rate>.wav`. Any missing rate is
   resampled at load from the nearest available one.
5. Validate: `/opt/dsd-engine/bin/dsd-tool filters --profile /etc/dsd-engine/filters/<profile> --rate 44100`
   (shows parsed bands, FIR taps, peak gain and the automatic headroom).
6. Select the profile in the extension; headroom is applied automatically from
   the profile's peak boost. Re-measure to confirm.

## Now-playing display

The MA3's OLED shows artist/track metadata only when playing through its NET
(streamer) input; USB Audio carries no metadata, so with the engine in the
path the MA3 panel shows input/rate/volume only. Two ways to see the title:

- **Dashboard** (served by the extension): `http://<server-ip>:8088` on any
  phone, tablet or spare screen. Mark Levinson-styled black glass: album art
  with a blurred backdrop, dot-matrix clock, a **live LED waveform** and an
  illuminated **signal path rail** (Source -> Correction -> Upsampler ->
  Quantizer/Modulator -> Output -> Engine) with per-stage LED dots and a
  traveling light pulse. OLED-friendly; honors prefers-reduced-motion.
- **Live waveform stream**: the engine's capture thread writes one envelope
  point per ALSA period (~10 ms) into a lock-free ring; the control socket
  streams them (`{"cmd":"levels"}`, 25 ms batches) and the extension bridges
  to browsers via WebSocket at `/ws` (~35-50 ms glass-to-glass). JSON at
  `/data.json`, art at `/art/<image_key>`.
- **Roon Displays** (native): Settings -> Displays in Roon shows now-playing
  with artwork on any Chromecast or web browser.

## Operations

- Status: `systemctl status dsd-engine`, logs in `journalctl -u dsd-engine`.
- Control socket (what the extension uses):
  `echo '{"cmd":"status"}' | socat - UNIX:/run/dsd-engine/control.sock`
  Commands: `status`, `list`, `{"cmd":"set","key":"mode","value":"dsd64"}`,
  `subscribe`. Settings persist in `/var/lib/dsd-engine/state.json`.
- Deploy after changes: `deploy/deploy.sh` (rsync → build on the server with
  `-C target-cpu=znver4` → run tests → install → restart).
- Kernel rollback without a rebuild: add `Environment=DSD_KERNELS=scalar`
  (original code) or `exact` (byte-identical SIMD only) to
  `dsd-engine.service`; `DSD_EF_ASM=0` disables just the asm modulator block.
- Benchmarks: `scripts/bench_matrix.sh <dsd-tool> <outdir> [--perf] [--snr]`
  (idle-gated, core-pinned), compared with `scripts/bench_compare.py`.
- Soak test: `sudo -u dsdengine python3 /opt/dsd-engine/bin/soak.py run 8`
  plays randomized mixed-rate material for 8 h, with a 15-minute continuous
  segment every hour so clock drift has time to surface as drops;
  `python3 /opt/dsd-engine/bin/soak.py summary` prints the verdict
  (gates: zero xruns/underruns/drops/resets, cores < 75%). Stop early with
  `touch /tmp/soak/stop`.
- Offline rendering: `dsd-tool render --input in.wav --output out.dsf
  --mode dsd128 --modulator trellis7-m16` (DSF plays in any DSD-capable player).
- Analysis: `dsd-tool analyze --rate 96000 --csv spectrum.csv` then
  `scripts/plot.py spectrum.csv`.

## Server layout

- `/opt/dsd-engine/bin/{dsd-engine,dsd-tool,soak.py}`
- `/etc/dsd-engine/engine.toml` - config (devices, cores, clock PI, ALSA)
- `/etc/dsd-engine/modulators/*.toml` - NTF coefficient files
- `/etc/dsd-engine/filters/<profile>/` - room correction profiles
- `/var/lib/dsd-engine/state.json` - runtime settings (from the extension)
- `/etc/modprobe.d/dsd-engine.conf` - snd-aloop (index 2, pcm_notify)
- `/etc/udev/rules.d/89-dsd-engine.rules` - PulseAudio ignores both cards
- units: `dsd-engine.service`, `roon-extension-dsd-engine.service`
