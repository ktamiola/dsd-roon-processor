# Operations

Installing, building, deploying and poking at the engine. The DSP itself is
described in [how-it-works.md](how-it-works.md); the step-by-step install
and configuration guide (requirements, setup, configuration reference,
troubleshooting) is [installation.md](installation.md).

## Components

- `crates/dsp-core` — all DSP (filter design, polyphase resampling, halfband
  cascade, partitioned FFT convolution, sigma-delta modulators, DoP, dither,
  REW import with per-channel PEQ, DSD-to-PCM decoding in `dsd2pcm.rs` and
  `dsd_input.rs`). Builds and tests on macOS and Linux:
  `cargo test --release`.
- `crates/engine` — the `dsd-engine` daemon (Linux/ALSA) with an event log,
  per-stage worst-window metering and a multi-key settings protocol.
- `crates/dsd-tool` — offline render/analyze/bench/filters CLI
  (`filters --all-rates` is the profile validator the extension uses), plus
  `decode` (DSF → PCM WAV with the engine's decoder), `pack` (DSF → raw
  ALSA DSD or DoP stream for `aplay`) and `bench-dsd`.
- `scripts/dsd_e2e.py` — silent end-to-end test of DSD input on the spare
  loopback cable.
- `scripts/ntf_design.py` — designs the modulator NTFs and writes
  `modulators/*.toml`.
- `scripts/readme_figures.py` — regenerates the README figures
  ([below](#regenerating-the-readme-figures)).
- `roon-extension/` — Roon settings/status extension, room-correction
  importer (SMB inbox) and performance/stability history.
  `node --test test/` runs its suite.
- `deploy/` — config, systemd units, `deploy.sh`, `setup-share.sh` (SMB
  inbox), `soak.py` — the author's hand deploy.
- `packaging/` — the Ubuntu package: `build-deb.sh`, maintainer scripts,
  `dsd-engine-setup`, generic systemd units.

## The Ubuntu package

`dsd-engine_<version>_amd64.deb` and `..._arm64.deb` are published as
GitHub pre-releases, built on Ubuntu 22.04 so they install on 22.04, 24.04
and 26.04:

```sh
sudo apt install ./dsd-engine_*_$(dpkg --print-architecture).deb
sudo dsd-engine-setup            # pick the DAC, write the config, start
sudo dsd-engine-setup --share    # optional: SMB drop folder for REW exports
```

The setup probes the chosen DAC with the engine's own ALSA code: it requires
S32_LE, picks 352.8/384 kHz output (or 176.4/192 kHz for 192 k-limited DACs,
`pcm_rate = "x4"`), and reports which DSD-over-DoP modes the DAC can take.
Then do the [one-time Roon setup](#one-time-roon-setup); the zone name to
enable is `Loopback PCM`.

**CPU support is picked at runtime** (`dsd-tool cpu` shows the decision for
a machine). One portable binary carries every tier; `cpu_dispatch!` in
`crates/dsp-core/src/simd/mod.rs` compiles the hot paths once per tier and
the detected CPU selects:

| tier | CPUs | what runs |
|---|---|---|
| v4 | AMD Zen 4/5, AVX-512 Intel (Ice Lake+, Sapphire Rapids) | the hand-written AVX-512 kernels and asm block (full speed) |
| v3 | AMD Zen 1–3, Intel 12th-gen+ and most x86 desktops | AVX2+FMA: hand-written 4-lane resampler/halfband kernels + FMA compiled paths (PCM mode ~105x realtime on a Zen 4 core) |
| v2 | older x86-64 | baseline compiled code |
| neon | arm64 (Pi 5, Ampere, Apple under Linux) | NEON 2-lane resampler/halfband kernels + NEON/FMA baseline code |

`DSD_CPU_TIER=v4|v3|v2|neon` caps the tier for A/B runs the way
`DSD_KERNELS` picks kernel modes. Every tier is byte-identical (enforced by
`cargo test -p dsp-core --test cpu_dispatch` and `--test narrow_bitexact`);
the tiers differ only in speed. arm64 passes the full test suite (natively
on Apple Silicon and under QEMU in CI) but realtime speed has not been
measured on real ARM boards yet; [bench/REPORT.md](../bench/REPORT.md) has
the per-tier matrix.

Package layout: binaries and the bundled Node.js live in `/opt/dsd-engine/`,
modulator tables in `/opt/dsd-engine/share/modulators/`, units in
`/usr/lib/systemd/system/`, and the extension (with its Roon pairing token)
runs out of `/var/lib/dsd-engine/extension/`. `snd-aloop` is configured with
`index=-2` (any free slot). Config lives in `/etc/dsd-engine/engine.toml`
(root-owned; the service account owns only `filters/`, its state directory
and the inbox) with a `[threads]` table generated from the machine's
topology (SMT siblings skipped, Intel E-cores and ARM little cores avoided,
CPU 0 left to the OS and Roon).

### Building the package

- `packaging/build-deb.sh --arch amd64|arm64 [--install-build-deps]` builds
  `dist/dsd-engine_<version>_<arch>.deb` (arm64 cross-compiles; the amd64
  binary targets the portable x86-64-v2 baseline and also carries a
  znver4-native build selected by the launcher on Zen 4/5). The bundled
  Node.js tarball is pinned by SHA-256 in `packaging/node.env` and verified
  before every extraction.
- `packaging/build-on-server.sh [host]` builds amd64 on a remote server and
  copies the package back to `dist/`.
- `.github/workflows/release.yml` builds both architectures in an Ubuntu
  22.04 container, install-tests them on 22.04/24.04/26.04 (arm64 under
  QEMU), runs the arm64 code tests, and publishes a GitHub pre-release on
  `v*` tags.

## One-time Roon setup

1. Settings → Audio → under the server, find **Loopback PCM**
   (`hw:CARD=Loopback,DEV=0`) → **Enable**, and name it after your DAC.
2. Disable the DAC's direct zone (the engine owns the DAC now; the zone
   would only show "device in use").
3. In the new zone's Device Setup: leave DSP off, max sample rate / bit
   depth at defaults (the loopback accepts up to 768 kHz, so everything
   passes bit-perfect). DSD Playback Strategy: **Native** (DoP works too);
   the engine decodes DSD itself, up to DSD512.
4. Settings → Extensions: pair **DSD Engine**. The entry shows the
   extension's version with the running engine's exact build, e.g.
   `1.4.0 · engine 0.5.0+<commit>` (`-dirty` means uncommitted changes),
   also the second line of its settings page. The settings page is organized
   into sections: **Output** (mode; PCM rate 352.8/384 or 176.4/192 kHz,
   headroom, dither word length and noise shaping; DSD modulation level;
   keep-DAC-open), the annotated **Upsampling filter** and **Modulator**
   pickers (with SNR and the speeds measured on the machine), **Room
   correction** (profile, level-matched A/B bypass, automatic or manual
   headroom with a clip warning, per-channel FIR/EQ details), **Add or
   update a correction profile** (the guided SMB import), live
   **Performance** and **Stability** sections, **Manage profiles**
   (rename/delete to trash) and **Advanced** (runtime DSP-kernel selection
   unless `DSD_KERNELS` pins it). Rows appear and disappear with the
   selections, and the open page refreshes itself every few seconds without
   touching unsaved edits.
5. Optional cosmetics: a zone can carry the DAC's product identity (icon)
   via `product_override` in its RAATServer device file; remove that key
   from `/var/roon/RAATServer/Settings/device_*.json` to revert.

Rollback at any time: `sudo systemctl stop dsd-engine` frees the DAC within
a second; re-enable the direct zone in Roon. Re-cutover: disable that zone,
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
4. In Finder press **Cmd+K** and open `smb://<your-server>/dsd-inbox`
   (guest, private LAN addresses only). Drop the exports there — as a
   folder, loose files, or a Roon-style convolution ZIP (convolver `.cfg` +
   WAV/.dbl/.pcm; stereo-matrix and crossover cfgs are rejected with a
   reason).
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

A DAC's front panel usually shows input/rate only over USB, and the
extension deliberately runs no web server: **Roon Displays** (Settings →
Displays in Roon) is the way to see now-playing with artwork on any
Chromecast or web browser. The extension's Roon status line carries the
signal path and health summary. The engine still exposes a live
waveform-envelope stream on its local control socket
(`{"cmd":"levels"}`, one point per ~10 ms ALSA period, 25 ms batches) as a
diagnostic.

## Day-to-day operations

- Status: `systemctl status dsd-engine`, logs in `journalctl -u dsd-engine`.
- Control socket (what the extension uses):
  `echo '{"cmd":"status"}' | sudo socat - UNIX:/run/dsd-engine/control.sock`
  Commands: `status`, `list`, `events` (since a sequence number),
  `{"cmd":"set","key":"mode","value":"dsd64"}` or
  `{"cmd":"set","values":{...}}` (several keys, one pipeline rebuild),
  `reset_counters`, `reload`, `subscribe`, `levels`. Settings persist in
  `/var/lib/dsd-engine/state.json`. Requests are one JSON object per line
  (64 KiB max); at most 16 concurrent clients.
- Kernel rollback without a rebuild: add `Environment=DSD_KERNELS=scalar`
  (original code) or `exact` (byte-identical SIMD only) to
  `dsd-engine.service`; `DSD_EF_ASM=0` disables just the asm modulator
  block; `DSD_CPU_TIER=v3|v2|neon` caps the CPU dispatch tier (A/B of the
  portable paths).
- CPU identification and the suggested `[threads]` layout for a machine:
  `dsd-tool cpu [--threads|--json]`. What a DAC accepts (S32_LE, rates,
  DoP): `dsd-engine --probe-dac hw:CARD=...,DEV=0` (used by
  `dsd-engine-setup`).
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
  --mode dsd128 --modulator trellis7-m16` (DSF plays in any DSD-capable
  player).
- Analysis: `dsd-tool analyze --rate 96000 --csv spectrum.csv` then
  `scripts/plot.py spectrum.csv`.

## Hand deploy (the author's server)

`deploy/deploy.sh [host] [--force]` rsyncs the sources to the server, builds
with `-C target-cpu=znver4` (stamping the engine's version with the local
commit), runs the Rust and Node tests there, installs engine, tool and
extension, and restarts; the engine restart waits for idle unless
`--force`. One-time SMB inbox setup: `sudo deploy/setup-share.sh` (backs up
any existing `smb.conf` first).

Server layout with the hand deploy:

- `/opt/dsd-engine/bin/{dsd-engine,dsd-tool,soak.py,ktimers-prio.sh}`
- `/etc/dsd-engine/engine.toml` — config (devices, cores, clock trim, ALSA);
  root-owned, group-readable
- `/etc/dsd-engine/modulators/*.toml` — NTF coefficient files
- `/etc/dsd-engine/filters/<profile>/` — room correction profiles
  (`.trash/` holds deleted/replaced ones; `.staging-*` is the importer)
- `/srv/dsd-engine/inbox/` — the SMB drop folder (`dsd-inbox` share;
  imported sources are archived into `Imported/`)
- `/var/lib/dsd-engine/state.json` — runtime settings (from the extension)
- `/var/lib/dsd-engine/extension/history.json` — performance/stability
  history and the mirrored event log
- `/etc/samba/smb.conf` — the two guest shares, restricted to private LAN
  ranges (IPv4 and local IPv6)
- `/etc/modprobe.d/dsd-engine.conf` — snd-aloop (pcm_notify)
- `/etc/udev/rules.d/89-dsd-engine.rules` — PulseAudio ignores both cards
- units: `dsd-engine.service`, `roon-extension-dsd-engine.service`

## Regenerating the README figures

The three illustrations (`docs/images/system.svg`, `signal-path.svg`,
`room-correction.svg`) are hand-written SVGs. The four plots are generated
from the engine's own code and committed measurements:

```sh
# 1. the real filter designs
cargo run --release -p dsp-core --example figure_data > /tmp/figure_data.json

# 2. the measured DSD128 spectrum (full chain, 4 s)
cargo run --release -p dsd-tool -- analyze --rate 44100 --mode dsd128 \
    --modulator crfb7 --modulator-dir modulators --seconds 4 --csv /tmp/dsd128.csv

# 3. the plots (matplotlib; bench/ holds the committed before/after JSONs)
python3 scripts/readme_figures.py --data /tmp/figure_data.json \
    --spectrum /tmp/dsd128.csv --bench bench --out docs/images
```

`READMEFIG_PNG=1` additionally writes PNG previews next to the SVGs.
