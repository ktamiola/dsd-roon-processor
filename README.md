# DSD Roon Processor

A multi-core upsampling and room-correction engine for the Meitner MA3,
replacing Roon's built-in DSP on the Roon server (<server-ip>).

Roon plays bit-perfect PCM into an ALSA loopback; the engine captures it,
applies room correction (REW parametric EQ and/or FIR convolution) in
realtime and upsamples. DSD albums (DSD64 to DSD512, sent natively or as
DoP) are decoded to 88.2 kHz PCM first and take the same path; see
[DSD sources](#dsd-sources). All DSP runs in 64-bit floats across cores 1-5
(Roon keeps core 0). Two output strategies:

- **pcm (default)**: upsample to 352.8/384 kHz PCM with noise-shaped dither
  and let the MA3's own MDAT2 do the PCM-to-DSD conversion with its own
  filters. Headroom `pcm_headroom_db` (default -3 dB) absorbs intersample
  peaks reconstructed by the upsampler.
- **dsd64 / dsd128**: the engine's own 1-bit sigma-delta modulators feed the
  MA3 DSD over DoP, bypassing the MA3's conversion. For A/B listening.

```
Roon ──bit-perfect──▶ snd-aloop ──▶ capture (core 1)
                                      │ DSD sources: DSD -> 88.2 kHz PCM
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
| DSD-to-PCM decode, in-band SNR (997 Hz @ -6 dBFS) | 175.6 dB from DSD128 (the encoder alone: 176.6), 174.3 dB at DSD512, level exact to 0.001 dB |
| DSD decode load, both channels, capture core | 0.32% (DSD64) to 1.87% (DSD512); was 2.0-10.6% scalar |
| Engine processing speed, DSD sources | 313x (DSD64), 157x (DSD128), 99x (DSD256), 54x (DSD512) |

Full before/after tables, perf counters and the SNR acceptance matrix:
`bench/REPORT.md`. Kernel selection is runtime (`DSD_KERNELS=auto|exact|scalar`,
default auto): grouped AVX-512 polyphase stage-1, octet halfband kernel,
hand-scheduled error-feedback asm block, 8-sample look-ahead modulator and a
branch-free AVX-512 trellis (bitonic keyed selection, states in registers).

## Components

- `crates/dsp-core` - all DSP (filter design, polyphase resampling, halfband
  cascade, partitioned FFT convolution, sigma-delta modulators, DoP, dither,
  REW import with per-channel PEQ, DSD-to-PCM decoding in `dsd2pcm.rs` and
  `dsd_input.rs`). Builds and tests on macOS and Linux.
  `cargo test --release`.
- `crates/engine` - the `dsd-engine` daemon (Linux/ALSA) with an event log,
  per-stage worst-window metering and a multi-key settings protocol.
- `crates/dsd-tool` - offline render/analyze/bench/filters CLI
  (`filters --all-rates` is the profile validator the extension uses), plus
  `decode` (DSF -> PCM WAV with the engine's decoder), `pack` (DSF -> raw
  ALSA DSD or DoP stream for `aplay`) and `bench-dsd`.
- `scripts/dsd_e2e.py` - silent end-to-end test of DSD input on the spare
  loopback cable (see [DSD sources](#dsd-sources)).
- `scripts/ntf_design.py` - designs the modulator NTFs (optimized zeros,
  H-inf-controlled Butterworth poles) and writes `modulators/*.toml`.
- `roon-extension/` - Roon settings/status extension, room-correction
  importer (SMB inbox), performance/stability history and the dashboard.
  `node --test test/` runs its suite.
- `deploy/` - config, systemd units, `deploy.sh`, `setup-share.sh` (SMB
  inbox), `soak.py`.
- `packaging/` - the Ubuntu package: `build-deb.sh`, maintainer scripts,
  `dsd-engine-setup`, generic systemd units (see
  [Install on Ubuntu](#install-on-ubuntu-pre-release)).

## Install on Ubuntu (pre-release)

Downloadable packages for any Roon server with a USB DAC — not just this
one. `dsd-engine_<version>_amd64.deb` and `..._arm64.deb` are published as
GitHub pre-releases, built on Ubuntu 22.04 so they install on 22.04, 24.04
and 26.04:

```
sudo apt install ./dsd-engine_*_$(dpkg --print-architecture).deb
sudo dsd-engine-setup            # pick the DAC, write the config, start
sudo dsd-engine-setup --share    # optional: SMB drop folder for REW exports
```

The setup probes the chosen DAC with the engine's own ALSA code: it requires
S32_LE, picks 352.8/384 kHz output (or 176.4/192 kHz for 192 k-limited DACs,
`pcm_rate = "x4"`), and reports which DSD-over-DoP modes the DAC can take.
Then do the [one-time Roon setup](#one-time-roon-setup-two-minutes-in-the-roon-app);
the zone name to enable is `Loopback PCM`.

**CPU support is picked at runtime** (`dsd-tool cpu` shows the decision for
a machine). One portable binary carries every tier; `cpu_dispatch!` in
`crates/dsp-core/src/simd/mod.rs` compiles the hot paths once per tier and
the detected CPU selects:

| tier | CPUs | what runs |
|---|---|---|
| v4 | AMD Zen 4/5, AVX-512 Intel (Ice Lake+, Sapphire Rapids) | the hand-written AVX-512 kernels and asm block (full speed, as measured above) |
| v3 | AMD Zen 1-3, Intel 12th-gen+ and most x86 desktops | AVX2+FMA compiled paths (no hand kernels yet) |
| v2 | older x86-64 | baseline compiled code |
| neon | arm64 (Pi 5, Ampere, Apple under Linux) | NEON/FMA baseline compiled code |

`DSD_CPU_TIER=v4|v3|v2|neon` caps the tier for A/B runs the way
`DSD_KERNELS` picks kernel modes. Every tier is byte-identical (enforced by
`cargo test -p dsp-core --test cpu_dispatch`); the tiers differ only in
speed. arm64 passes the full test suite (natively on Apple Silicon and under
QEMU in CI) but realtime speed has not been measured on real ARM boards yet,
and the v3/neon tiers still run compiled code — hand-written AVX2/NEON
kernels are the planned follow-up and slot into the same macro.

The package layout differs from the hand deploy: binaries and the bundled
Node.js live in `/opt/dsd-engine/`, modulator tables in
`/opt/dsd-engine/share/modulators/`, units in `/usr/lib/systemd/system/`,
and the extension (with its Roon pairing token) runs out of
`/var/lib/dsd-engine/extension/`. `snd-aloop` is configured with `index=-2`
(any free slot) instead of a fixed index. Config stays in
`/etc/dsd-engine/engine.toml` with a `[threads]` table generated from the
machine's topology (SMT siblings skipped, Intel E-cores and ARM little cores
avoided, CPU 0 left to the OS and Roon).

### Building the package

- `packaging/build-deb.sh --arch amd64|arm64 [--install-build-deps]` builds
  `dist/dsd-engine_<version>_<arch>.deb` (arm64 cross-compiles; the amd64
  binary targets the portable x86-64-v2 baseline).
- `packaging/build-on-server.sh [host]` builds amd64 on the Roon server
  (Ubuntu 26.04, so that package installs on 26.04 only) and copies it back
  to `dist/`.
- `.github/workflows/release.yml` builds both architectures in an Ubuntu
  22.04 container, install-tests them on 22.04/24.04/26.04 (arm64 under
  QEMU), runs the arm64 code tests, and publishes a GitHub pre-release on
  `v*` tags.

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

## DSD sources

With the zone's DSD Playback Strategy on Native, Roon writes `DSD_U32_LE`
into the loopback: 32 DSD samples per channel per frame, so DSD64 arrives as
88.2 kHz frames and DSD512 as 705.6 kHz. With DoP it writes DSD-over-PCM
frames at 176.4/352.8 kHz (accepted in `S32_LE`, `S24_LE` or `S24_3LE`).
Before 0.4.0 the engine refused both
("unsupported capture format 50"). It now decodes either to 88.2 kHz PCM
(96 kHz for the 48 kHz family), which then gets the same room correction and
upsampling as any PCM source.

Why decode rather than pass DSD to the MA3: the MA3's MDAT2 re-modulates
every input to DSD1024 anyway, its USB input takes DoP only up to DSD128
(a quarter of this library is DSD256/512), and DSD passed straight through
would skip room correction and carry DSD64's ultrasonic noise (about -30 dB
above 50 kHz) to the tweeters.

The decoder (`crates/dsp-core/src/dsd2pcm.rs`), per channel:

1. Byte table, /8: a 128-tap linear-phase low-pass at the DSD rate, applied
   a byte at a time through 16 tables of 256 partial sums, so an output
   costs 16 table reads and no multiplies. The tables hold Q60 integers,
   exact in any order.
2. Halfbands, /2 each, down to 176.4 kHz (one at DSD64, four at DSD512).
3. Final low-pass, /2 to 88.2 kHz: flat to 20 kHz, -6 dB at 30 kHz for DSD64
   (its modulator noise rises from about 25 kHz) and at 40 kHz above. Minimum
   phase when the selected upsampling filter is (apodizing-mp, minphase),
   linear otherwise. The conventional +6 dB DSD-to-PCM gain (0 dB SACD = 50%
   modulation = 0 dBFS) is in its taps; PCM mode's -3 dB headroom then
   applies as for any source. The loudest DSF in this library peaks at
   -0.7 dB re 0 dB SACD.

Every stage keeps aliases out of 0-44.1 kHz by at least 160 dB. Decoded
DSD128 measures 175.6 dB in-band SNR against 176.6 dB for the encoder alone.

Safety on the capture side (`crates/dsp-core/src/dsd_input.rs`):

- **Packing check.** ALSA's DSD_U16/U32 hold the oldest 8 samples in the
  word's most significant byte (MPD's DSD converter is the reference). A
  source packing it the other way would decode to loud noise, so until the
  first non-silent block the decoder runs every plausible byte and bit order
  side by side, outputs silence, and keeps the one whose 20.5-24 kHz band is
  quiet: correct packing leaves it at -121 dBFS (-56 for the engine's own
  aggressive DSD64 modulator), any misreading at -31 to -51 dBFS. The event
  log records the outcome, e.g. "DSD stream check: DSD_U32_LE in ALSA order
  (other packings 29 dB noisier)". Any other packing is logged as a signal
  event and still decoded correctly.
- **DC runs.** Runs of 0x00 or 0xFF bytes longer than 22.7 us are a DC level
  (a naive player's "silence"), not DSD; they become DSD silence, start
  included, instead of a full-scale thump.
- **Seeks and skips.** DSD silence (0x69, or any repeated byte with four
  ones) decodes to exact digital zero, so the declicker fades Roon's seek
  gaps as it does for PCM.
- **DoP.** A PCM session mutes frames carrying DoP markers (runs of four or
  more) and rebuilds as DoP once 32 confirm it; a DoP session that receives
  10 ms of non-zero frames without markers rebuilds as PCM.

Decoding runs on the capture thread: 0.32% of core 1 for DSD64 and 1.87% for
DSD512, both channels, with the AVX-512 kernels (AVX-512 byte-table adds,
VBMI unpacking, FMA halfbands; scalar fallback bit-identical). Splitting it
over more cores would cost more in hand-offs than it saves; the per-channel
front and back chains already run on cores 2-5. Details and the profile
that shaped the kernels: `bench/REPORT.md`.

The status JSON has a `source` object (`kind` pcm/native/dop, `label`,
`format`, `frame_rate`, `dsd_rate`, `pcm_rate`, and `check` once the packing
check concludes), and `stage_speed.capture` / `busy_pct.capture` for the
decode load. The extension's status line reads
`DSD256 -> PCM 352.8 kHz | apodizing-mp | RC off | 99x | stable 2 d`; the
dashboard's Source stage shows the DSD rate and how it arrived.

`scripts/dsd_e2e.py` (run on the server from a built checkout) tests all of
it without a sound: a second engine instance captures from the spare
loopback cable (`hw:Loopback,0,0`, fed by `aplay` on `hw:Loopback,1,0`)
and writes its DAC stream to a paced file (`playback = "file:<path>"`)
instead of the MA3, while the script plays rendered DSD in every format,
including a byte-reversed stream, DoP and seek gaps, and checks level, SNR,
channel order and clicks.

## One-time Roon setup (two minutes, in the Roon app)

1. Settings → Audio → under the server "roon", find **Loopback PCM**
   (`hw:CARD=Loopback,DEV=0`) → **Enable**, name it e.g. `Meitner` (reusing
   the old name lets the Mark Levinson volume extension re-attach unchanged).
2. Disable the old **MA-3** zone (the engine owns the DAC now; the zone would
   only show "device in use").
3. In the new zone's Device Setup: leave DSP off, volume control → the
   Mark Levinson extension, max sample rate / bit depth at defaults
   (the loopback accepts up to 768 kHz, so everything passes bit-perfect).
   DSD Playback Strategy: **Native** (DoP works too); the engine decodes
   DSD itself, up to DSD512.
4. Settings → Extensions: both "DSD Engine" and the Mark Levinson extension
   should be paired. The DSD Engine entry shows the extension's version
   with the running engine's exact build, e.g. `1.3.0 · engine 0.4.0+2e8482d`
   (the commit it was built from; `-dirty` means uncommitted changes), also
   the second line of its settings page. The settings page is organized into
   sections: **Output** (mode; PCM rate 352.8/384 or 176.4/192 kHz, headroom,
   dither word length and noise shaping; DSD modulation level; keep-DAC-open),
   the annotated **Upsampling filter** and **Modulator** pickers (with SNR
   and the speeds measured on this machine), **Room correction** (profile,
   level-matched A/B bypass, automatic or manual headroom with a clip
   warning, per-channel FIR/EQ details), **Add or update a correction
   profile** (the guided SMB import below), live **Performance** and
   **Stability** sections, **Manage profiles** (rename/delete to trash) and
   **Advanced** (runtime DSP-kernel selection unless `DSD_KERNELS` pins it).
   Rows appear and disappear with the selections (e.g. PCM-only rows), and
   the open page refreshes itself every few seconds without touching
   unsaved edits. The status line reads like
   `44.1 kHz -> PCM 352.8 kHz | apodizing-mp | RC living-room | 296x | stable 3 d`.
   The `296x` is the engine's processing-speed factor (the pipelined stage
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

1. Measure with REW + mic (sweep playback through the Roon zone). To check
   the corrected result level-matched later, use the **Correction:
   Bypassed (level-matched A/B)** toggle in the extension — it keeps the
   profile's headroom applied, so A/B comparisons aren't biased by loudness.
2. Design the correction in REW's EQ window.
3. Export either/both:
   - the parametric EQ as text ("Export filter settings as text") — one
     `.txt` for both channels, or separate files with L/R in the name;
   - impulse responses as WAV ("Export filter impulse response as WAV",
     32-bit float) at the rates you play — mono per channel (L/R in the
     name) or stereo files. Any missing rate is resampled at load from the
     nearest available one.
4. In Finder press **Cmd+K** and open `smb://<server-ip>/dsd-inbox`
   (guest, home LAN only). Drop the exports there — as a folder, loose
   files, or a Roon-style convolution ZIP (convolver `.cfg` + WAV/.dbl/.pcm;
   stereo-matrix and crossover cfgs are rejected with a reason).
5. Open Settings → Extensions → DSD Engine → **Add or update a correction
   profile**: the drop is listed with per-file details, channels without an
   L/R marker get a picker, and the staged profile is validated with the
   engine's own loader at every input rate (taps, peak gain, automatic
   headroom). Name it and choose **Import on Save** (optionally switching
   to it). Sources are archived to `dsd-inbox/Imported/`.
6. Headroom is applied automatically from the profile's peak boost, or set
   it to Manual (the page warns when boosts could clip). Re-measure to
   confirm. The `dsd-profiles` share shows the installed profiles
   read-only; `dsd-tool filters --profile <dir> --all-rates` is the same
   validation from a shell.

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

## Seeks and track skips

Roon keeps the loopback running through a seek or a skip: the old stream
stops dead mid-waveform, 50-100 ms of digital silence follow, and the new
stream starts at full level (39 scrubs captured: cuts at -26 dBFS median,
up to -10 dBFS, and no loopback stop, so the supervisor never sees them).
Passed through unchanged, both edges reach the MA3 as clicks. The capture
thread holds back 12 ms of audio; when both channels sit at exact zero for
2 ms it fades out the 10 ms leading into the silence and fades in the first
5 ms after it (raised cosine). Only digital silence holds both channels at
exact zero, so other audio is untouched; a track that starts out of digital
silence gets the same 5 ms fade-in. Passthrough mode skips this to stay
bit-exact. The status field `stream_gaps` counts the gaps faded.

A skip to a different sample rate is different: Roon closes and reopens the
loopback, and the engine rebuilds its session (as it does for a settings
change). The new session's stream waits until the old one has played out to
the end of its fade. When the DAC rate changes too (352.8 <-> 384 kHz in PCM
mode), the DAC plays out its buffer before it closes, so the MA3's USB stream
never stops mid-waveform, and after reopening it gets 100 ms of silence to
re-lock before the music starts.

## Loopback timers on Roon's core

Roon writes the loopback in 20 ms periods with a 40 ms buffer, and snd-aloop
wakes it with a kernel timer on the core that started the stream, Roon's
core 0. Under `threadirqs` that timer runs in `ktimers/0` at SCHED_FIFO 1,
below all of Roon's real-time threads (FIFO 50-80) on that core. While Roon
loads an album or the next track, the timer stops firing; the cable keeps
copying Roon's stale buffer until the underrun is noticed, then zeros while
RAAT recovers. That is heard as chops and cracks after an album switch, and
Roon's clock-sync log shows it as ~40 ms jumps of the loopback clock: on
2026-12-21 in 36 of the 43 sync windows holding a gapless track change,
against 11 of 345 other windows; the MA-3 played directly showed none in
8 h. With a RAAT-like player (aplay on core 0, FIFO 50,
2 x 882 frames), a FIFO 40 busy loop on core 0, below the player, caused
underruns in 9 of 12 bursts of 30-120 ms; with `ktimers/0` above it, none.
The engine unit raises `ktimers/0` and `ktimers/1` (our capture end) to
FIFO 85, above Roon, on every start (`deploy/ktimers-prio.sh`).

## Clock sync

Roon plays into the loopback on the system clock while the MA3 consumes at
its own crystal rate (about 18 ppm slower here), so the engine trims the
cable's rate through snd-aloop's "PCM Rate Shift", whose resolution is
10 ppm. Roon takes the loopback as its clock master and syncs to it every
30 s, so the trim moves the way a crystal drifts (`crates/engine/src/clock.rs`):
the queued audio is averaged over 2 s, a critically damped loop settles in
about 5 min, and the trim moves one 10 ppm step at a time, a few times an
hour, between the two steps around the offset. Each stream starts from the
offset learned for its MA3 clock family (44.1 / 48 kHz) and holds the buffer
it starts with, about 80 ms more after a DAC rate change, instead of
trimming it away; a dropout re-bases that level the same way.

The PI it replaces rang: on a silent 3-minute 44.1 kHz test it swept the
trim over -3060..+3150 ppm and rewrote it about 200 times a minute; after
album switches Roon measured its clock master 1468 and 5682 ppm off over the
first 30 s, and in steady play the 30 s readings wandered with a 94 ppm
standard deviation (0.4 ppm for the MA-3 played directly). On the same test
the trim now stays within 0..+10 ppm with one step; after a DAC rate change
to 384 kHz the buffer held at 185 ms with one step in 150 s.

## Performance and stability reporting

- The **Performance** section in the settings page shows the live
  processing speed with the worst 0.5 s window and the bottleneck stage,
  per-stage L/R speeds, a one-hour speed sparkline, per-core CPU load and
  CPU temperature, buffer fill, clock trim and the active kernel mode.
  While idle it shows the last session instead.
- The **Stability** section gives a verdict ("stable — no dropouts for
  3 d 4 h"), the dropout counters (DAC xruns, ring underruns, capture
  overruns, drops, modulator resets), signal-quality counters kept separate
  (modulator overloads, limiter hits, PCM clips), dropout counts for the
  last hour/24 h, and the last engine events with timestamps (sessions,
  setting changes, errors — coalesced, with the playing configuration in
  the message). **Reset health counters** starts a fresh record.
- The extension samples the engine every 2 s and keeps 7 days of history
  plus the event log in `/var/lib/dsd-engine/extension/history.json`, so
  the record survives engine and extension restarts. Speeds measured per
  configuration annotate the filter/modulator dropdowns.

## Operations

- Status: `systemctl status dsd-engine`, logs in `journalctl -u dsd-engine`.
- Control socket (what the extension uses):
  `echo '{"cmd":"status"}' | socat - UNIX:/run/dsd-engine/control.sock`
  Commands: `status`, `list`, `events` (since a sequence number),
  `{"cmd":"set","key":"mode","value":"dsd64"}` or
  `{"cmd":"set","values":{...}}` (several keys, one pipeline rebuild),
  `reset_counters`, `reload`, `subscribe`, `levels`. Settings persist in
  `/var/lib/dsd-engine/state.json`.
- LAN API on the dashboard port: `GET /api/layout.json` (the settings page
  as JSON, for diagnostics) and `POST /api/save {"values":{...}}` (same
  code path as Save in Roon).
- Deploy after changes: `deploy/deploy.sh [host] [--force]` (rsync → build
  on the server with `-C target-cpu=znver4`, stamping the engine's version
  with the local commit → Rust + node tests → install engine, tool and
  extension → restart; the engine restart waits for idle unless `--force`).
  One-time SMB inbox setup: `sudo deploy/setup-share.sh`.
- Kernel rollback without a rebuild: add `Environment=DSD_KERNELS=scalar`
  (original code) or `exact` (byte-identical SIMD only) to
  `dsd-engine.service`; `DSD_EF_ASM=0` disables just the asm modulator block;
  `DSD_CPU_TIER=v3|v2` caps the CPU dispatch tier (A/B of the portable paths).
- CPU identification and the suggested `[threads]` layout for a machine:
  `dsd-tool cpu [--threads|--json]`. What a DAC accepts (S32_LE, rates, DoP):
  `dsd-engine --probe-dac hw:CARD=...,DEV=0` (used by `dsd-engine-setup`).
- Benchmarks: `scripts/bench_matrix.sh <dsd-tool> <outdir> [--perf] [--snr]`
  (idle-gated, core-pinned), compared with `scripts/bench_compare.py`; DSD
  input: `dsd-tool bench-dsd --kernels auto|scalar`.
- DSD input end to end, silently: `python3 scripts/dsd_e2e.py` on the server
  in a built checkout (uses the spare loopback cable and a file sink).
- Decode a DSF with the engine's decoder: `dsd-tool decode --input a.dsf
  --output a.wav`; raw ALSA test streams: `dsd-tool pack --input a.dsf
  --output a.raw --format dsd_u32_le` (prints the `aplay` command).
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

- `/opt/dsd-engine/bin/{dsd-engine,dsd-tool,soak.py,ktimers-prio.sh}`
- `/etc/dsd-engine/engine.toml` - config (devices, cores, clock trim, ALSA)
- `/etc/dsd-engine/modulators/*.toml` - NTF coefficient files
- `/etc/dsd-engine/filters/<profile>/` - room correction profiles
  (`.trash/` holds deleted/replaced ones; `.staging-*` is the importer)
- `/srv/dsd-engine/inbox/` - the SMB drop folder (`dsd-inbox` share;
  imported sources are archived into `Imported/`)
- `/var/lib/dsd-engine/state.json` - runtime settings (from the extension)
- `/var/lib/dsd-engine/extension/history.json` - performance/stability
  history and the mirrored event log
- `/etc/samba/smb.conf` - the two guest shares, LAN-restricted
- `/etc/modprobe.d/dsd-engine.conf` - snd-aloop (index 2, pcm_notify)
- `/etc/udev/rules.d/89-dsd-engine.rules` - PulseAudio ignores both cards
- units: `dsd-engine.service`, `roon-extension-dsd-engine.service`
