# How it works

The DSP chain in detail. The [README](../README.md) tells the story; this
file keeps the numbers and the design decisions. Operational detail
(installing, building, the control socket, benchmarks) lives in
[operations.md](operations.md).

## The pipeline

Roon plays bit-perfect into an ALSA loopback; the engine captures it,
applies room correction (REW parametric EQ and/or FIR convolution) in
realtime and upsamples. DSD albums (DSD64 to DSD512, sent natively or as
DoP) are decoded to 88.2 kHz PCM first and take the same path; see
[DSD sources](#dsd-sources). All DSP runs in 64-bit floats across cores 1–5
(Roon keeps core 0):

```
Roon ──bit-perfect──▶ snd-aloop ──▶ capture (core 1)
                                      │ DSD sources: DSD -> 88.2 kHz PCM
                                      │ per channel:
                                      ▼
                     gain → REW PEQ → FIR conv → stage-1 to 352.8k   (cores 2,3)
                                      ▼
                     halfband ×16 → limiter → ΔΣ modulator           (cores 4,5)
                                      ▼
                     DoP packing → DAC at 352.8 kHz S32              (core 1)
```

Two output strategies:

- **pcm (default)**: upsample to 352.8/384 kHz PCM with noise-shaped dither
  and let the DAC's own modulator do the PCM-to-DSD conversion with its own
  filters (on the MA3 that is the MDAT2, which remodulates everything to
  DSD1024 anyway). Headroom `pcm_headroom_db` (default −3 dB) absorbs
  intersample peaks reconstructed by the upsampler.
- **dsd64 / dsd128**: the engine's own 1-bit sigma-delta modulators feed the
  DAC DSD over DoP, bypassing its internal conversion. For A/B listening.

## Measured results (Ryzen 5 7600X3D, znver4 build, AVX-512 kernels)

| item | result |
|---|---|
| Full-chain in-band SNR (20 Hz–20 kHz, 1 kHz @ −6 dBFS, DSD128) | 176.7 dB (crfb7), 180.0 dB (trellis7-m4), 183.5 dB (trellis7-m16) |
| Overloads / limiter hits at −6 dBFS | 0 |
| Chain throughput, one core, one channel (DSD128 crfb7) | 22.1x realtime (stage-1 138x, stage-2 76x, modulator 31x); was 3.46x scalar |
| Engine processing speed, PCM mode (default settings) | 295.9x realtime (was 13.6x) |
| SIMD kernel output vs scalar reference | byte-identical in `exact` mode on all 11 bench configs; `auto` adds two SNR-gated modulator changes, worst delta 0.07 dB (gate 0.30) |
| Bit-perfect passthrough | verified byte-identical over 4 s |
| Pause/stop to silence | ~110 ms |
| DSD-to-PCM decode, in-band SNR (997 Hz @ −6 dBFS) | 175.6 dB from DSD128 (the encoder alone: 176.6), 174.3 dB at DSD512, level exact to 0.001 dB |
| DSD decode load, both channels, capture core | 0.32% (DSD64) to 1.87% (DSD512); was 2.0–10.6% scalar |
| Engine processing speed, DSD sources | 313x (DSD64), 157x (DSD128), 99x (DSD256), 54x (DSD512) |

Full before/after tables, perf counters and the SNR acceptance matrix:
[bench/REPORT.md](../bench/REPORT.md). Kernel selection is runtime
(`DSD_KERNELS=auto|exact|scalar`, default auto): grouped AVX-512 polyphase
stage-1, octet halfband kernel, hand-scheduled error-feedback asm block,
8-sample look-ahead modulator and a branch-free AVX-512 trellis (bitonic
keyed selection, states in registers). The v3 (AVX2) and arm64 (NEON) tiers
run hand-written 4-lane / 2-lane resampler and halfband kernels plus
compiled FMA paths; every tier is byte-identical (enforced by
`cargo test -p dsp-core --test cpu_dispatch` and `--test narrow_bitexact`).

## Upsampling filters

Measured on the actual designs (44.1 kHz input, x8):

| filter | flat to | @20 kHz | pre-ringing | latency | character |
|---|---|---|---|---|---|
| apodizing-mp (default) | 19.9 kHz | 0 dB | ~none | ~0.2 ms | Craven/Meridian recipe: stopband lands just below the source Nyquist, nulling the recording ADC's own ringing; minimum phase adds no pre-response. Best bet for the classical/jazz catalog (much of it early-digital) on revealing tweeters like the 805 D4's diamond. |
| apodizing-lp | 19.9 kHz | 0 dB | 1.5 ms | 3.6 ms | Same band shaping, linear phase (phase-exact imaging), small pre-ring at ~20.7 kHz. |
| sinc-long-lp | 21.3 kHz | 0 dB | 2.6 ms | 8.0 ms | Measurement-purist steep filter, maximum bandwidth. |
| minphase | 21.3 kHz | 0 dB | ~none | 0.1 ms | Steep but no apodizing; maximal attack rendition on modern recordings. |
| short | 18.7 kHz | −1.9 dB | 0.7 ms | 1.2 ms | Relaxed, NOS-ish; audible-adjacent treble droop. |

A/B from the extension (Settings → Extensions → DSD Engine): changes apply
mid-track with a short fade. Honesty note: controlled blind tests (Meridian
AES 2014; Archimago's 45-listener test) put these differences at the edge of
audibility on well-made modern recordings — room correction matters far
more. The filter choice matters most on older/early-digital masters.

## Modulators

NTFs run as a cascade of monic biquads whose numerators `1 − 2cos(θ)z⁻¹ + z⁻²`
keep the zeros exactly on the unit circle regardless of coefficient rounding;
the error feedback is `f = −Σ s1_j`, strictly causal because every section is
monic. (Expanded polynomials, factored zeros and partial fractions all floor
the in-band noise between −100 and −140 dBFS; this structure measures below
−180 dBFS. The analyzers decimate to 88.2 kHz with a −180 dB polyphase filter
before measuring — window skirts over the out-of-band noise mountain otherwise
floor any measurement near −100 dB.)

| name | order | H∞ | max input | DSD128 SNR | realtime? |
|---|---|---|---|---|---|
| crfb5 | 5 | 1.5 | 0.53 | 144.6 dB | yes |
| crfb7 (default) | 7 | 1.5 | 0.47 | 176.6 dB | yes (30.8x) |
| crfb9 | 9 | 1.35 | 0.60 | 178.5 dB | yes (27.4x) |
| trellis7-m4 | 7 | 1.5 | 0.47 | 180.0 dB | yes (4.9x) |
| trellis7-m16 | 7 | 1.5 | 0.47 | 183.5 dB | yes (2.5x, AVX-512 trellis) |

`scripts/ntf_design.py` designs the NTFs (optimized zeros,
H-inf-controlled Butterworth poles) and writes `modulators/*.toml`.

## DSD sources

With the zone's DSD Playback Strategy on Native, Roon writes `DSD_U32_LE`
into the loopback: 32 DSD samples per channel per frame, so DSD64 arrives as
88.2 kHz frames and DSD512 as 705.6 kHz. With DoP it writes DSD-over-PCM
frames at 176.4/352.8 kHz (accepted in `S32_LE`, `S24_LE` or `S24_3LE`).
The engine decodes either to 88.2 kHz PCM (96 kHz for the 48 kHz family),
which then gets the same room correction and upsampling as any PCM source.

Why decode rather than pass DSD through: a DAC like the MA3 remodulates
every input anyway, its USB input takes DoP only up to DSD128, and DSD
passed straight through would skip room correction and carry DSD64's
ultrasonic noise (about −30 dB above 50 kHz) to the tweeters.

The decoder (`crates/dsp-core/src/dsd2pcm.rs`), per channel:

1. Byte table, /8: a 128-tap linear-phase low-pass at the DSD rate, applied
   a byte at a time through 16 tables of 256 partial sums, so an output
   costs 16 table reads and no multiplies. The tables hold Q60 integers,
   exact in any order.
2. Halfbands, /2 each, down to 176.4 kHz (one at DSD64, four at DSD512).
3. Final low-pass, /2 to 88.2 kHz: flat to 20 kHz, −6 dB at 30 kHz for DSD64
   (its modulator noise rises from about 25 kHz) and at 40 kHz above. Minimum
   phase when the selected upsampling filter is (apodizing-mp, minphase),
   linear otherwise. The conventional +6 dB DSD-to-PCM gain (0 dB SACD = 50%
   modulation = 0 dBFS) is in its taps; PCM mode's −3 dB headroom then
   applies as for any source.

Every stage keeps aliases out of 0–44.1 kHz by at least 160 dB. Decoded
DSD128 measures 175.6 dB in-band SNR against 176.6 dB for the encoder alone.

Safety on the capture side (`crates/dsp-core/src/dsd_input.rs`):

- **Packing check.** ALSA's DSD_U16/U32 hold the oldest 8 samples in the
  word's most significant byte (MPD's DSD converter is the reference). A
  source packing it the other way would decode to loud noise, so until the
  first non-silent block the decoder runs every plausible byte and bit order
  side by side, outputs silence, and keeps the one whose 20.5–24 kHz band is
  quiet: correct packing leaves it at −121 dBFS (−56 for the engine's own
  aggressive DSD64 modulator), any misreading at −31 to −51 dBFS. The event
  log records the outcome, e.g. "DSD stream check: DSD_U32_LE in ALSA order
  (other packings 29 dB noisier)". Any other packing is logged as a signal
  event and still decoded correctly.
- **DC runs.** Runs of 0x00 or 0xFF bytes longer than 22.7 µs are a DC level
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
front and back chains already run on cores 2–5. Details and the profile
that shaped the kernels: [bench/REPORT.md](../bench/REPORT.md).

The status JSON has a `source` object (`kind` pcm/native/dop, `label`,
`format`, `frame_rate`, `dsd_rate`, `pcm_rate`, and `check` once the packing
check concludes), and `stage_speed.capture` / `busy_pct.capture` for the
decode load. The extension's status line reads
`DSD256 -> PCM 352.8 kHz | apodizing-mp | RC off | 99x | stable 2 d`.

`scripts/dsd_e2e.py` (run on the server from a built checkout) tests all of
it without a sound: a second engine instance captures from the spare
loopback cable (`hw:Loopback,0,0`, fed by `aplay` on `hw:Loopback,1,0`)
and writes its DAC stream to a paced file (`playback = "file:<path>"`)
instead of the DAC, while the script plays rendered DSD in every format,
including a byte-reversed stream, DoP and seek gaps, and checks level, SNR,
channel order and clicks.

## Seeks and track skips

Roon keeps the loopback running through a seek or a skip: the old stream
stops dead mid-waveform, 50–100 ms of digital silence follow, and the new
stream starts at full level (39 scrubs captured: cuts at −26 dBFS median,
up to −10 dBFS, and no loopback stop, so the supervisor never sees them).
Passed through unchanged, both edges reach the DAC as clicks. The capture
thread holds back 12 ms of audio; when both channels sit at exact zero for
2 ms it fades out the 10 ms leading into the silence and fades in the first
5 ms after it (raised cosine). Only digital silence holds both channels at
exact zero, so other audio is untouched; a track that starts out of digital
silence gets the same 5 ms fade-in. Passthrough mode skips this to stay
bit-exact. The status field `stream_gaps` counts the gaps faded.

A skip to a different sample rate is different: Roon closes and reopens the
loopback, and the engine rebuilds its session (as it does for a settings
change). The new session's stream waits until the old one has played out to
the end of its fade. When the DAC rate changes too (352.8 ↔ 384 kHz in PCM
mode), the DAC plays out its buffer before it closes, so the USB stream
never stops mid-waveform, and after reopening it gets 100 ms of silence to
re-lock before the music starts.

## Loopback timers on Roon's core

Roon writes the loopback in 20 ms periods with a 40 ms buffer, and snd-aloop
wakes it with a kernel timer on the core that started the stream, Roon's
core 0. Under `threadirqs` that timer runs in `ktimers/0` at SCHED_FIFO 1,
below all of Roon's real-time threads (FIFO 50–80) on that core. While Roon
loads an album or the next track, the timer stops firing; the cable keeps
copying Roon's stale buffer until the underrun is noticed, then zeros while
RAAT recovers. That is heard as chops and cracks after an album switch, and
Roon's clock-sync log shows it as ~40 ms jumps of the loopback clock: in one
day's log, 36 of the 43 sync windows holding a gapless track change showed
the jump, against 11 of 345 other windows; the DAC played directly showed
none in 8 h. With a RAAT-like player (aplay on core 0, FIFO 50,
2 × 882 frames), a FIFO 40 busy loop on core 0, below the player, caused
underruns in 9 of 12 bursts of 30–120 ms; with `ktimers/0` above it, none.
The engine unit raises `ktimers/0` and `ktimers/1` (our capture end) to
FIFO 85, above Roon, on every start (`deploy/ktimers-prio.sh`).

## Clock sync

Roon plays into the loopback on the system clock while the DAC consumes at
its own crystal rate (about 18 ppm slower here), so the engine trims the
cable's rate through snd-aloop's "PCM Rate Shift", whose resolution is
10 ppm. Roon takes the loopback as its clock master and syncs to it every
30 s, so the trim moves the way a crystal drifts (`crates/engine/src/clock.rs`):
the queued audio is averaged over 2 s, a critically damped loop settles in
about 5 min, and the trim moves one 10 ppm step at a time, a few times an
hour, between the two steps around the offset. Each stream starts from the
offset learned for its DAC clock family (44.1 / 48 kHz) and holds the buffer
it starts with, about 80 ms more after a DAC rate change, instead of
trimming it away; a dropout re-bases that level the same way.

The PI controller it replaces rang: on a silent 3-minute 44.1 kHz test it
swept the trim over −3060..+3150 ppm and rewrote it about 200 times a
minute; after album switches Roon measured its clock master 1468 and
5682 ppm off over the first 30 s, and in steady play the 30 s readings
wandered with a 94 ppm standard deviation (0.4 ppm for the DAC played
directly). On the same test the trim now stays within 0..+10 ppm with one
step; after a DAC rate change to 384 kHz the buffer held at 185 ms with one
step in 150 s.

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
