# DSD Roon Processor written in Rust

A multi-core upsampling and room-correction engine written in Rust that replaces Roon's
built-in DSP on the Roon server itself — built at home, for the system below,
and packaged so it runs with **any USB DAC**.

[![License: MIT](https://img.shields.io/badge/license-MIT-2ea44f)](LICENSE)
[![Status](https://img.shields.io/badge/status-pre--release_beta-e3b341)](https://github.com/ktamiola/dsd-roon-processor/releases)
[![Ubuntu](https://img.shields.io/badge/Ubuntu-22.04_·_24.04_·_26.04-58a6ff)](#install-it-on-your-own-roon-server)
[![Arch](https://img.shields.io/badge/packages-amd64_·_arm64-8b949e)](#install-it-on-your-own-roon-server)

![The system at home](docs/images/system.svg)

## In one minute

Roon plays every album **bit-perfect** into a virtual sound card inside the
server. The engine picks the stream up there, applies **your room
correction** (measured with [REW](https://www.roomeqwizard.com/)), upsamples
with a filter you choose, and hands the DAC a clean 352.8 / 384 kHz signal
over USB. Everything is controlled from a settings page inside the Roon app —
including a guided, drag-and-drop import for correction filters.

It is written in Rust, does all of its math in 64-bit floats, and runs about
**300× faster than real time** on our six-core server. DSD albums (DSD64 to
DSD512) play through the same chain. Every claim in this README is a
measurement, not an impression.

**Who it's for:** Roon users who run their core on Linux, want room
correction and upsampling without an extra box, and like to see numbers.

**What you need:** a Roon server on Ubuntu (22.04 / 24.04 / 26.04, amd64 or
arm64), a USB DAC that accepts 32-bit PCM, and about ten minutes.

## The system it was built for

| Link in the chain | What it does here |
|---|---|
| Fanless server — AMD Ryzen 5 7600X3D, Ubuntu | Runs Roon Server on core 0 and the engine on cores 1–5 |
| **Meitner MA3** | DAC. Takes the engine's 352.8/384 kHz PCM over USB and remodulates everything to DSD1024 with its own filters |
| **Mark Levinson No 5805** | Integrated amplifier — volume stays here, driven from Roon through a small extension |
| **Bowers & Wilkins 805 D4** | Standmount speakers; the diamond tweeters are merciless with early-digital masters, which shaped the default filter choice |
| iPhone + Roon app | The only remote control: playback, engine settings, correction import |
| MacBook + measurement mic | REW sweeps from the listening chair |

The library is mostly classical and jazz, a good part of it early-digital —
that combination (revealing tweeters, vintage ADCs) is exactly where
apodizing filters earn their keep, and why `apodizing-mp` is the default.

## Why we built it

Three reasons, in honest order:

1. **Roon's DSP didn't scale.** On a six-core machine, Roon's engine left
   most of the CPU idle and reported single-digit processing speeds at
   serious settings. Ours is measured at **295.9× real time** at the default
   settings — headroom that becomes stability, not heat.
2. **Room correction without ceremony.** Measure in REW, drop the exported
   files on a network share, press Save in Roon. Validated before it can go
   live, applied mid-track with a fade, with a level-matched A/B bypass.
3. **Filter choice with receipts.** Five upsampling filters, designed and
   measured in this repo, switchable mid-track from the Roon app — and an
   honest note below about how small those differences really are.

## What happens to the music

![Signal path](docs/images/signal-path.svg)

In plain words:

1. **Roon delivers the bits.** Its own DSP stays off; the zone plays
   bit-perfect into an ALSA loopback (a virtual cable inside the server).
2. **The engine captures the stream** on core 1. Seek and track-skip clicks
   are faded out; DSD albums are decoded to PCM right here.
3. **Each channel gets its own cores.** Room correction (parametric EQ
   and/or FIR convolution) and the first upsampling stage run on cores 2
   and 3, one channel each.
4. **Upsampling to 352.8 or 384 kHz** with one of five filters — then
   noise-shaped dither down to a clean 24 bits.
5. **The DAC gets a steady USB stream**, clock-trimmed so the buffer never
   drifts, and sample-rate changes never click.
6. **Optional:** the engine's own DSD64/DSD128 sigma-delta modulators
   (cores 4 and 5) can feed the DAC over DoP instead — useful for A/B
   against the DAC's internal conversion.

Here is step 4 up close — the gold dots are what a CD-quality album
actually stores; the blue curve is what the engine hands the DAC:

![Upsampling](docs/images/upsampling.svg)

## The five filters, explained like it matters

![Filters](docs/images/filters.svg)

| filter | in one sentence |
|---|---|
| **apodizing-mp** (default) | The Craven/Meridian recipe: quietly discards the recording ADC's own ringing and adds no pre-response of its own — our pick for classical and jazz on revealing tweeters |
| apodizing-lp | The same band shaping with phase-exact imaging, at the cost of a tiny pre-ring at ~20.7 kHz |
| sinc-long-lp | The measurement purist's filter: steepest, widest bandwidth, most pre-ringing |
| minphase | Steep but minimum phase — maximal attack rendition on modern recordings |
| short | Relaxed, NOS-ish, with an audible-adjacent treble droop (−1.9 dB at 20 kHz) |

Changes apply mid-track with a short fade, so you can A/B from the couch.

**The honesty note:** controlled blind tests (Meridian's AES 2014 paper,
Archimago's 45-listener test) put these differences at the edge of
audibility on well-made modern recordings. Filter choice matters most on
older and early-digital masters — and room correction matters far more than
either. We built the choice in anyway, because measuring is cheap and
arguing on forums is not.

## Room correction, without the ceremony

![Room correction workflow](docs/images/room-correction.svg)

Measure with REW from the listening chair, export the correction (parametric
EQ text, WAV impulse responses, or a Roon-style convolution ZIP), drop the
files on the `dsd-inbox` network share, then open the engine's settings page
in Roon: the drop is listed with per-file details, validated with the
engine's own loader at every sample rate, and imported on Save. Headroom is
computed automatically from the profile's peak boost.

The share is guest-writable but restricted to private LAN addresses, every
file is parsed defensively (size, rate and inflation limits), and nothing a
guest drops can change what plays — imports happen only when **you** press
Save in Roon.

## Measured, not guessed

![Performance](docs/images/performance.svg)

| what | measured |
|---|---|
| Full-chain signal-to-noise, 20 Hz–20 kHz (DSD128 out) | 176.7 dB (crfb7) to 183.5 dB (trellis7-m16) |
| Engine processing speed, default settings | **295.9× real time** (was 13.6× before the AVX-512 work) |
| Bit-perfect passthrough | verified byte-identical |
| Overloads / limiter hits at −6 dBFS | 0 |
| DSD decode (DSD64…DSD512 albums) | 175.6 dB in-band SNR at 0.3–1.9 % of one core |
| Pause/stop to silence | ~110 ms |

And this is what the engine's own DSD128 output looks like on an analyzer —
the noise inside the music band sits more than 176 dB below the signal:

![DSD noise shaping](docs/images/dsd-noise.svg)

The full before/after tables, perf counters and the SNR acceptance matrix
live in [bench/REPORT.md](bench/REPORT.md); the raw JSON for every run is
committed next to it.

## Install it on your own Roon server

Pre-release `.deb` packages for Ubuntu 22.04/24.04/26.04 (amd64 and arm64)
are on the [releases page](https://github.com/ktamiola/dsd-roon-processor/releases).
One portable binary carries every CPU tier and picks at runtime:
hand-written AVX-512 kernels on AMD Zen 4/5 and AVX-512 Intel parts, AVX2
kernels on other modern x86-64, NEON kernels on arm64 — byte-identical
output on every tier, they differ only in speed.

```sh
sudo apt install ./dsd-engine_*_$(dpkg --print-architecture).deb
sudo dsd-engine-setup            # pick the DAC, write the config, start
sudo dsd-engine-setup --share    # optional: the SMB drop folder for REW exports
```

The setup probes your DAC with the engine's own ALSA code: it requires
32-bit PCM, picks 352.8/384 kHz output (or 176.4/192 kHz for rate-limited
DACs) and reports which DSD-over-DoP modes the DAC accepts.

Then, one time, in the Roon app (two minutes):

1. **Settings → Audio**: under the server, enable **Loopback PCM** and name
   the zone after your DAC.
2. **Disable the DAC's direct zone** — the engine owns the DAC now.
3. In the zone's Device Setup: DSP off, defaults everywhere, DSD Playback
   Strategy: **Native** (the engine decodes DSD itself, up to DSD512).
4. **Settings → Extensions**: pair **DSD Engine**. Its settings page holds
   the output mode, filters, modulators, room correction with the guided
   import, live performance/stability reporting, and shows the exact engine
   build it is talking to.

Rollback is one command: `sudo systemctl stop dsd-engine` frees the DAC
within a second; re-enable the direct zone in Roon and you are back where
you started.

The extensive guide — requirements, what the setup does step by step, every
configuration option, the import workflow, upgrades and troubleshooting —
is [docs/installation.md](docs/installation.md).

## What you see in Roon afterwards

The extension's status line is a one-line health report, always visible
under Settings → Extensions:

```
44.1 kHz -> PCM 352.8 kHz | apodizing-mp | RC living-room | 296x | stable 3 d
```

— source rate, output format, active filter, active correction profile,
live processing speed (the pipelined stage closest to its limit, the analog
of Roon's own "processing speed" number), and how long the engine has run
without a single dropout. The settings page adds per-stage speeds, a
one-hour sparkline, per-core load and temperature, buffer fill, clock trim,
dropout counters and the engine's event log — seven days of history that
survives restarts.

## For the technically curious

- [docs/installation.md](docs/installation.md) — the extensive install and
  configuration guide: requirements, the DAC setup, every configuration
  key, room-correction import, upgrades, rollback and troubleshooting.
- [docs/how-it-works.md](docs/how-it-works.md) — the DSP chain in detail:
  filter and modulator design, the DSD decoder and its safety checks,
  click-free seeks, the loopback-timer and clock-trim war stories, and the
  full measurement story.
- [docs/operations.md](docs/operations.md) — package internals, building
  the `.deb`, the hand-deploy used on the home server, every control-socket
  command, benchmarks, the 8-hour soak test, and how the README figures are
  regenerated from code.
- [bench/REPORT.md](bench/REPORT.md) — the optimization report with raw
  data, including the per-CPU-tier matrix.

Repository layout, briefly: `crates/dsp-core` (all DSP, tests run on macOS
and Linux), `crates/engine` (the Linux/ALSA daemon), `crates/dsd-tool`
(offline render/analyze/bench CLI), `roon-extension/` (the Roon settings and
import extension, Node.js), `packaging/` (the Ubuntu package), `deploy/`
(the home server's hand deploy), `scripts/` (benchmarks, figures, modulator
design).

```sh
cargo test --release -p dsp-core     # DSP tests, run anywhere
node --test roon-extension/test/     # extension tests
packaging/build-deb.sh --arch amd64  # build the package (on Ubuntu)
```

## Status and caveats

- **Pre-release.** It has run for weeks, gaplessly, on exactly one system —
  the one in the picture — plus CI installs on three Ubuntu releases and
  QEMU-tested arm64 builds. Treat it accordingly.
- The DAC must accept 32-bit PCM over USB (S32_LE); 352.8/384 kHz output is
  used when available, 176.4/192 kHz otherwise.
- arm64 passes the full test suite (natively on Apple Silicon, under QEMU
  in CI), but realtime speed on real ARM boards has not been measured yet.
- Roon keeps doing what it does best — library, streaming, multi-room. The
  engine replaces only the DSP between Roon's output and the DAC.

## License and trademarks

[MIT](LICENSE). This is an independent hobby project with no affiliation
with, or endorsement from, Roon Labs, EMM Labs / Meitner Audio, Harman
International (Mark Levinson) or Bowers & Wilkins; their names appear only
to describe the system the engine was built and measured on. The Roon
extension talks to Roon through Roon Labs' public
[node-roon-api](https://github.com/RoonLabs/node-roon-api).
