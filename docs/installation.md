# Installation and configuration

The long-form guide: requirements, the package install, the DAC setup, the
one-time Roon configuration, the SMB inbox, room-correction import, every
configuration surface (`engine.toml`, the extension's settings page,
environment variables), upgrades, rollback, building from source, and
troubleshooting.

The one-page version lives in the
[README](../README.md#install-it-on-your-own-roon-server). The DSP itself is
described in [how-it-works.md](how-it-works.md); benchmarks, the control
socket in full, and the author's hand deploy live in
[operations.md](operations.md).

## Contents

1. [What gets installed](#1-what-gets-installed)
2. [Requirements](#2-requirements)
3. [Install the package](#3-install-the-package)
4. [Pick the DAC: dsd-engine-setup](#4-pick-the-dac-dsd-engine-setup)
5. [One-time Roon configuration](#5-one-time-roon-configuration)
6. [The SMB inbox (optional)](#6-the-smb-inbox-optional)
7. [Room correction: measure, import, verify](#7-room-correction-measure-import-verify)
8. [The extension's settings page](#8-the-extensions-settings-page)
9. [Configuration reference](#9-configuration-reference)
10. [Environment variables](#10-environment-variables)
11. [Operating the services](#11-operating-the-services)
12. [Upgrading](#12-upgrading)
13. [Rollback and uninstall](#13-rollback-and-uninstall)
14. [Building from source](#14-building-from-source)
15. [Troubleshooting](#15-troubleshooting)

## 1. What gets installed

The package puts two services and two command-line tools on the server.
Roon plays bit-perfect into one end of an ALSA loopback
(`hw:Loopback,0,0`); the engine captures the other end (`hw:Loopback,1,0`),
does the DSP, and drives the DAC. The extension talks to Roon on one side
and to the engine's control socket on the other.

| piece | what it does | where it lives |
|---|---|---|
| `dsd-engine` | the DSP daemon: loopback capture → room correction → upsampling → DAC | `/opt/dsd-engine/bin/`, unit `dsd-engine.service` |
| Roon extension | settings page in Roon, room-correction import, performance/stability history | `/opt/dsd-engine/extension/`, unit `roon-extension-dsd-engine.service` |
| `dsd-tool` | offline render/analyze/bench/validate CLI | on `PATH` (`/usr/bin/dsd-tool`) |
| `dsd-engine-setup` | picks the DAC, writes the config, starts everything | on `PATH` (`/usr/sbin/dsd-engine-setup`) |
| bundled Node.js | runs the extension (no system Node required) | `/opt/dsd-engine/node/` |
| modulator tables | NTF coefficients for the DSD output modes | `/opt/dsd-engine/share/modulators/` |

The `dsd-engine` and `dsd-tool` entries on `PATH` are launchers: the amd64
package carries both a portable x86-64-v2 build and a znver4-native build,
and the launcher picks the native one on AMD Zen 4/5. Every CPU gets the
right SIMD kernels at runtime regardless (see
[CPU support](#cpu-what-the-engine-runs-on)).

Configuration and data:

| path | what it is |
|---|---|
| `/etc/dsd-engine/engine.toml` | the config file (root-owned, `0640 root:audio`; written once, never overwritten by upgrades) |
| `/etc/dsd-engine/filters/<profile>/` | installed room-correction profiles (`.trash/` holds deleted ones) |
| `/var/lib/dsd-engine/state.json` | runtime settings saved by the extension (survive restarts) |
| `/var/lib/dsd-engine/extension/` | the extension's Roon pairing token (`config.json`) and 7-day history (`history.json`) |
| `/srv/dsd-engine/inbox/` | the drop folder for REW exports (`Imported/` archives what was imported) |
| `/run/dsd-engine/control.sock` | the engine's control socket (what the extension uses) |
| `/usr/lib/systemd/system/` | the two service units |
| `/usr/lib/modules-load.d`, `/usr/lib/modprobe.d` | `snd-aloop` loaded at boot with `index=-2 id=Loopback pcm_substreams=1 pcm_notify=1` |
| `/usr/lib/udev/rules.d/89-dsd-engine.rules` | keeps PulseAudio/PipeWire off the loopback card |
| `/etc/udev/rules.d/90-dsd-engine-dac.rules` | written by `dsd-engine-setup`: keeps desktop audio off the chosen DAC |

Both services run as the `dsdengine` system user (member of `audio`),
created at install. The service account owns only what it writes —
`filters/`, its state directory and the inbox; the config stays root-owned.

## 2. Requirements

### The server

- **Ubuntu 22.04, 24.04 or 26.04**, amd64 or arm64, with systemd. Other
  distributions can build from source ([section 14](#14-building-from-source))
  but are untested.
- **Roon Server (or a Roon Bridge) on the same machine.** The engine
  captures from this machine's ALSA loopback, so Roon must be able to play
  into it here — the engine cannot capture from a core on another box.
- **The `snd-aloop` kernel module.** Stock Ubuntu kernels ship it; minimal
  cloud kernels need `linux-modules-extra-$(uname -r)`. The installer and
  the setup script both check and tell you.
- **python3** (a package Recommends, present on any standard Ubuntu) —
  `dsd-engine-setup` uses it.
- Root access for the install, and the Roon app on a phone/tablet for the
  one-time zone setup.

### The DAC

The setup script probes the DAC with the engine's own ALSA code and tells
you exactly what it found; the rules it applies:

- **S32_LE samples are a hard requirement.** A DAC that does not accept
  32-bit PCM over USB cannot be driven by the engine.
- **Output rate**: if the DAC accepts both 352.8 and 384 kHz, the engine
  runs at `x8` (352.8/384 kHz, the default). If it stops at 192 kHz but
  accepts both 176.4 and 192 kHz, the engine runs at `x4`. A DAC that can
  do neither pair is unsupported.
- **DSD over DoP is optional** and only needed for the engine's own
  `dsd64`/`dsd128` output modes: `dsd64` needs a 176.4 kHz carrier,
  `dsd128` a 352.8 kHz carrier (so `dsd128` is unavailable on
  rate-limited `x4` DACs). The default `pcm` mode needs no DoP at all.

To see what a DAC supports before (or after) committing, run the probe
yourself — with the engine stopped, since it holds the DAC while running:

```sh
sudo systemctl stop dsd-engine    # if it is running
sudo /opt/dsd-engine/bin/dsd-engine-launch --probe-dac "hw:CARD=<id>,DEV=0"
sudo systemctl start dsd-engine
```

(`aplay -l` lists the card ids; `alsa-utils` is a package Recommends.)

### CPU: what the engine runs on

One portable binary carries every tier and the detected CPU selects at
runtime — every tier produces byte-identical output, they differ only in
speed:

| tier | CPUs | what runs |
|---|---|---|
| v4 | AMD Zen 4/5, AVX-512 Intel (Ice Lake+, Sapphire Rapids) | hand-written AVX-512 kernels and asm block (full speed) |
| v3 | AMD Zen 1–3, Intel 12th-gen+ and most x86 desktops | AVX2+FMA kernels and compiled paths |
| v2 | older x86-64 | baseline compiled code |
| neon | arm64 (Pi 5, Ampere, Apple under Linux) | NEON kernels and compiled paths |

`dsd-tool cpu` prints the decision for a machine. The reference system is a
six-core Ryzen 5 7600X3D (CPU 0 for the OS and Roon, five cores for the
engine); the installer generates a thread layout for whatever topology it
finds ([section 9.5](#95-threads--thread-placement)). arm64 passes the full
test suite but realtime speed on real ARM boards has not been measured yet.

### For room correction (optional)

- [REW](https://www.roomeqwizard.com/) and a measurement microphone, on any
  computer on the LAN.
- Samba on the server for the drop folder — `dsd-engine-setup --share`
  installs and configures it ([section 6](#6-the-smb-inbox-optional)), or
  copy files into the inbox any other way.

## 3. Install the package

### 3.1 Download

Pre-release `.deb` packages for both architectures, with SHA-256 sums, are
on the [releases page](https://github.com/ktamiola/dsd-roon-processor/releases).
On the server:

```sh
arch=$(dpkg --print-architecture)   # amd64 or arm64
# download dsd-engine_<version>_${arch}.deb and its .sha256 from the
# latest release, then verify:
sha256sum -c dsd-engine_*_${arch}.deb.sha256
```

### 3.2 Install

```sh
sudo apt install ./dsd-engine_*_$(dpkg --print-architecture).deb
```

Use `apt` (not `dpkg -i`) so the few dependencies — ALSA's `libasound2`,
`adduser`, `kmod`, `udev` — resolve themselves.

### 3.3 What the install does (and deliberately does not)

The package's `postinst`:

- creates the `dsdengine` system user and adds it to `audio`;
- creates the directories from the table in
  [section 1](#1-what-gets-installed) with their ownership;
- writes `/etc/dsd-engine/engine.toml` **only if it does not exist**, with
  a `[threads]` table generated from this machine's CPU topology and a
  placeholder playback device;
- loads `snd-aloop` (and warns if the module is missing, or if it was
  already loaded without `pcm_notify=1` — see
  [troubleshooting](#15-troubleshooting));
- enables and starts **the extension only**. The extension appears in
  Roon's extension list right away and reports "engine unreachable" until
  setup runs — that is expected.

The engine itself is **never started by the package install**: it would
take over a DAC nobody has chosen yet. That is `dsd-engine-setup`'s job.

Verify the install:

```sh
systemctl status roon-extension-dsd-engine   # should be active
dsd-tool cpu                                 # CPU tier + kernel decision
cat /etc/dsd-engine/engine.toml              # config skeleton in place
```

## 4. Pick the DAC: dsd-engine-setup

```sh
sudo dsd-engine-setup                 # interactive
sudo dsd-engine-setup --dac Decoder   # pick a card by ALSA id (or hw:... device)
sudo dsd-engine-setup --share         # also set up the SMB room-correction inbox
sudo dsd-engine-setup --yes           # no prompts (needs --dac unless one DAC exists)
```

What it does, in order:

1. **Prints the CPU report** (`dsd-tool cpu`) so you see which kernel tier
   this machine gets.
2. **Loads `snd-aloop`** and aborts with the exact `apt install
   linux-modules-extra-...` command if the module is unavailable.
3. **Lists the playback-capable sound cards** (the loopback excluded) and
   asks which is the DAC — or takes `--dac <id>`, or picks the only one.
4. **Stops the engine if it is running** (it holds the DAC) and **probes
   the DAC** with the engine's own ALSA code: S32_LE support, the
   `x8`/`x4` rate decision, and which DoP modes the DAC accepts. The
   results are printed; a DAC that fails the S32_LE or rate test aborts
   here with a clear message.
5. **Writes the three device keys into `/etc/dsd-engine/engine.toml`**
   (`playback`, `dac_name`, `pcm_rate`), touching nothing else in the
   file.
6. **Writes `/etc/udev/rules.d/90-dsd-engine-dac.rules`** so PulseAudio
   and PipeWire leave the DAC alone — the engine owns it now.
7. **Optionally sets up the SMB inbox** (`--share`,
   [section 6](#6-the-smb-inbox-optional)), offering to install Samba if
   it is missing.
8. **Enables and (re)starts both services**, reports whether they are
   running, and prints the Roon steps from
   [section 5](#5-one-time-roon-configuration).

The script is **re-runnable**: run it again after swapping DACs, after a
kernel upgrade broke `snd-aloop`, or with `--share` to add the inbox later.
It never touches the rest of your config, your imported profiles, or the
extension's Roon pairing. (Moving the DAC to another USB port is fine
without re-running — the config addresses the card by its ALSA id, not by
port.)

Verify:

```sh
systemctl status dsd-engine
journalctl -u dsd-engine -f        # watch it open the loopback and the DAC
```

## 5. One-time Roon configuration

Two minutes in the Roon app, once:

1. **Enable the loopback zone.** Settings → Audio: under this server, find
   **Loopback PCM** (`hw:CARD=Loopback,DEV=0`) and press **Enable**. Name
   the zone after your DAC — this is the zone you will play to from now
   on. If more than one Loopback entry shows, enable the one whose device
   string ends in `DEV=0` and leave the others disabled (the engine
   captures the other end of that cable).
2. **Disable the DAC's own zone.** The engine holds the DAC now, so the
   direct zone would only ever say "device in use".
3. **Zone device setup** (on the new loopback zone): leave DSP off, leave
   max sample rate and bit depth at their defaults (the loopback accepts
   up to 768 kHz, so everything passes bit-perfect), and set **DSD
   Playback Strategy: Native** — the engine decodes DSD itself, up to
   DSD512 (DoP works too, but Native carries the higher rates).
4. **Pair the extension.** Settings → Extensions: enable **DSD Engine**.
   The entry shows the extension version together with the exact engine
   build it is talking to (e.g. `1.4.0 · engine 0.5.0+a925750`), and its
   settings page holds everything in
   [section 8](#8-the-extensions-settings-page).
5. **Optional cosmetics:** a zone can carry the DAC's product identity
   (icon) via a `product_override` key in its RAATServer device file;
   remove that key from `/var/roon/RAATServer/Settings/device_*.json` to
   revert. Purely visual.

Play something. The extension's status line (always visible under
Settings → Extensions) is a one-line health report:

```
44.1 kHz -> PCM 352.8 kHz | apodizing-mp | RC living-room | 296x | stable 3 d
```

— source rate, output format, active upsampling filter, active correction
profile, live processing speed (the pipelined stage closest to its limit),
and how long the engine has run without a single dropout.

**Rollback at any time:** `sudo systemctl stop dsd-engine` frees the DAC
within a second; re-enable the DAC's direct zone in Roon and you are back
where you started. Re-cutover: disable that zone again,
`sudo systemctl start dsd-engine`.

## 6. The SMB inbox (optional)

The guided room-correction import reads from `/srv/dsd-engine/inbox/`. The
SMB share is the comfortable way to fill it from the computer running REW:

```sh
sudo dsd-engine-setup --share
```

This installs Samba if needed (it asks first), drops a share definition
into `/etc/samba/dsd-engine.conf`, appends one `include` line to
`smb.conf`, validates with `testparm`, and enables `smbd`. Two shares
appear:

| share | path | access |
|---|---|---|
| `dsd-inbox` | `/srv/dsd-engine/inbox` | guest, **writable** — drop REW exports here |
| `dsd-profiles` | `/etc/dsd-engine/filters` | guest, read-only view of the installed profiles |

Security properties, since a guest-writable share deserves scrutiny:

- Both shares answer **private LAN addresses only** (RFC 1918 IPv4 ranges,
  loopback, IPv6 link-local and ULA); everything else — including any
  public IPv6 — is denied at the Samba level.
- Everything written lands as the unprivileged `dsdengine` user; symlinks
  and wide links are disabled.
- Nothing a guest drops can change what plays. Every file is parsed
  defensively (size, rate and inflation limits) and imports happen only
  when **you** press Save in Roon
  ([section 7](#7-room-correction-measure-import-verify)).
- One global caveat, which the setup prints when it applies: the guest
  mapping (`map to guest = Bad User`) is a server-wide Samba setting. On a
  machine that already runs authenticated Samba shares, read
  `/etc/samba/dsd-engine.conf` before agreeing.

Connect from macOS with Finder: **Cmd+K** →
`smb://<server>/dsd-inbox` (with `avahi-daemon` installed and running, the
server also shows up in the Finder sidebar as `<hostname>.local`; the setup
enables avahi if present but does not install it). From Windows:
`\\<server>\dsd-inbox`.

No Samba wanted? Any way of placing files into `/srv/dsd-engine/inbox/`
works the same — `scp`, `rsync`, a USB stick. The directory is
group-writable (`dsdengine:audio`, setgid).

## 7. Room correction: measure, import, verify

### 7.1 Measure and export in REW

1. Measure from the listening chair with REW and a calibrated mic, playing
   the sweep through the Roon zone (so the measurement includes the
   engine's chain).
2. Design the correction in REW's EQ window.
3. Export either or both of:
   - **Parametric EQ as text** ("Export filter settings as text") — one
     `.txt` for both channels, or separate files with L/R in the name;
   - **Impulse responses as WAV** ("Export filter impulse response as
     WAV", 32-bit float) at the rates you play — mono per channel (L/R in
     the name) or stereo files. Any missing rate is resampled at load from
     the nearest available one, so exporting 44.1/48/88.2/96 kHz is plenty.

A Roon-style **convolution ZIP** (convolver `.cfg` plus WAV/`.dbl`/`.pcm`
impulses) is accepted as-is, so an existing Roon DSP filter set imports
unchanged. Stereo-matrix and crossover configurations are rejected with a
stated reason — the engine corrects two channels, it does not do bass
management.

### 7.2 Drop and import

1. Drop the export — a folder, loose files, or the ZIP — into the
   `dsd-inbox` share ([section 6](#6-the-smb-inbox-optional)).
2. In Roon: Settings → Extensions → DSD Engine → **Add or update a
   correction profile**. The drop is listed with per-file details; any
   channel without an L/R marker in its filename gets a picker.
3. The staged profile is **validated with the engine's own loader at every
   input rate** — tap counts, peak gain, the computed automatic headroom —
   before it can be imported. A profile that fails validation cannot be
   saved.
4. Name it and choose **Import on Save**, optionally switching to it in
   the same action. The sources are archived to `dsd-inbox/Imported/`, and
   the profile lands in `/etc/dsd-engine/filters/<name>/`.

Imports and profile switches apply mid-track with a short fade.

### 7.3 Headroom, A/B, verification

- **Headroom** is computed automatically from the profile's peak boost, or
  set it to Manual in the extension — the page warns when a manual value
  could clip.
- **A/B without loudness bias:** the **Correction: Bypassed
  (level-matched A/B)** toggle keeps the profile's headroom applied while
  skipping the correction, so what you hear differs only in the
  correction itself.
- Re-measure with REW through the corrected chain to confirm.
- The `dsd-profiles` share shows installed profiles read-only, and the
  same validation the importer runs is available from a shell:

```sh
dsd-tool filters --profile /etc/dsd-engine/filters/<name> --all-rates
```

### 7.4 Managing profiles

**Manage profiles** in the extension renames or deletes (deleted and
replaced profiles go to `/etc/dsd-engine/filters/.trash/`, not to oblivion).

Advanced, by hand: a profile is just a directory under
`/etc/dsd-engine/filters/` owned by `dsdengine:audio`. If you place or
replace files there yourself, validate with the `dsd-tool filters` command
above, then either re-select the profile in the extension or ask the
running engine to rebuild its session:

```sh
echo '{"cmd":"reload"}' | sudo socat - UNIX:/run/dsd-engine/control.sock
```

## 8. The extension's settings page

Settings → Extensions → DSD Engine → settings. The page is organized into
sections; rows appear and disappear with the selections, and the open page
refreshes itself every few seconds without touching unsaved edits. Every
change applies mid-track with a short fade and persists in
`/var/lib/dsd-engine/state.json` across restarts.

| section | what it holds |
|---|---|
| **Output** | output mode; PCM rate (352.8/384 or 176.4/192 kHz), PCM headroom, dither word length and noise shaping; DSD modulation level; keep-DAC-open |
| **Upsampling filter** | the five filters, annotated with SNR and the speeds measured on this machine |
| **Modulator** | the five modulators, same annotations (only shown for DSD output modes) |
| **Room correction** | active profile, level-matched A/B bypass, automatic or manual headroom with a clip warning, per-channel FIR/EQ details |
| **Add or update a correction profile** | the guided SMB import ([section 7](#7-room-correction-measure-import-verify)) |
| **Performance** | live processing speed with the worst 0.5 s window and the bottleneck stage, per-stage L/R speeds, a one-hour sparkline, per-core load and temperature, buffer fill, clock trim, active kernel mode |
| **Stability** | the verdict ("stable — no dropouts for 3 d 4 h"), dropout counters (DAC xruns, ring underruns, capture overruns, drops, modulator resets), signal-quality counters (overloads, limiter hits, PCM clips), last-hour/24 h counts, the engine event log, and **Reset health counters** |
| **Manage profiles** | rename / delete to trash |
| **Advanced** | runtime DSP-kernel selection (auto / exact / scalar), unless the `DSD_KERNELS` environment variable pins it |

The extension samples the engine every 2 s and keeps 7 days of performance
and stability history (plus the mirrored event log) in
`/var/lib/dsd-engine/extension/history.json`, so the record survives engine
and extension restarts.

## 9. Configuration reference

### 9.1 How settings are layered

There are two files and one override, and knowing which wins saves an hour
of confusion:

```
/etc/dsd-engine/engine.toml      structural config + first-start defaults (root edits, restart to apply)
        │  seeds the runtime settings on first start only
        ▼
/var/lib/dsd-engine/state.json   runtime settings (the extension writes them; they win once the file exists)
        │  one exception
        ▼
DSD_KERNELS environment          pins the kernel mode regardless of the saved setting
```

- **Structural keys** — devices, directories, clock, ALSA buffers, thread
  placement, the control socket — live only in `engine.toml` and are read
  at startup. Edit as root, then `sudo systemctl restart dsd-engine`.
- **Runtime settings** — output mode, filter, modulator, correction
  profile, levels, dither — are seeded from `engine.toml` on the very
  first start, and from then on come from `state.json`, which the
  extension (or the control socket) writes. **Editing a runtime key in
  `engine.toml` has no effect once `state.json` exists.** To re-seed from
  the config: stop the engine, delete
  `/var/lib/dsd-engine/state.json`, start it again.
- The control-socket `reload` command rebuilds the audio session (for
  profile files replaced on disk); it does **not** re-read `engine.toml`.

### 9.2 [devices]

| key | default | meaning |
|---|---|---|
| `capture` | `"hw:Loopback,1,0"` | where the engine captures; Roon plays into the other end (`hw:Loopback,0,0`) |
| `playback` | *(set by setup)* | the DAC, e.g. `"hw:CARD=Decoder,DEV=0"` |
| `dac_name` | *(set by setup)* | display name in the extension; empty = the ALSA card name |
| `loopback_ctl` | `"hw:Loopback"` | card holding the loopback's rate-trim controls |
| `loopback_cable` | `1` | ctl device index of the cable (the capture side's view) |

The capture keys only change if you run a non-standard loopback layout;
`playback`, `dac_name` and the udev rule are `dsd-engine-setup`'s job.

### 9.3 Runtime-setting seeds

First-start defaults; afterwards owned by the extension
([section 9.1](#91-how-settings-are-layered)).

| key | default | values / meaning |
|---|---|---|
| `output.mode` | `"pcm"` | `pcm` (upsample, let the DAC's own modulator finish) · `dsd64` / `dsd128` (the engine's sigma-delta modulators over DoP) · `passthrough` (bit-exact capture-to-DAC diagnostic; skips the declicker) |
| `output.level_db` | `-6.0` | DSD modes: modulation level (PCM full scale → 10^(level/20)) |
| `output.pcm_headroom_db` | `-3.0` | PCM mode: headroom for intersample peaks reconstructed by the upsampler |
| `output.pcm_rate` | `"x8"` | `x8` = 352.8/384 kHz, `x4` = 176.4/192 kHz (192 k-limited DACs; setup picks this) |
| `output.keep_dac_open` | `true` | keep the DAC fed with silence when idle (no re-lock on play) |
| `upsampling.filter` | `"apodizing-mp"` | `apodizing-mp` · `apodizing-lp` · `sinc-long-lp` · `minphase` · `short` — designs and measurements in [how-it-works.md](how-it-works.md#upsampling-filters) |
| `modulator.name` | `"crfb7"` | `crfb5` · `crfb7` · `crfb9` · `trellis7-m4` · `trellis7-m16` (DSD modes only) |
| `room_correction.profile` | `"off"` | `off` or a directory name under the filters dir |
| `pcm.dither_bits` | `24` | dither word length: `24`, `20` or `16` |

A few runtime settings exist **only** in `state.json` / the extension, with
no `engine.toml` key: the room-correction A/B bypass, the headroom mode
(auto/manual) and manual headroom value, PCM noise shaping on/off, and the
kernel mode (auto/exact/scalar).

### 9.4 Directories

| key | default (package) | meaning |
|---|---|---|
| `modulator.dir` | `/opt/dsd-engine/share/modulators` | NTF coefficient tables (the hand deploy uses `/etc/dsd-engine/modulators`) |
| `room_correction.dir` | `/etc/dsd-engine/filters` | where imported profiles live |

### 9.5 [threads] — thread placement

Generated at install from the machine's topology: SMT siblings are
skipped, Intel E-cores and ARM little cores avoided, and CPU 0 is left to
the OS and Roon. Regenerate for the current machine any time:

```sh
dsd-tool cpu --threads
```

| key | default | meaning |
|---|---|---|
| `io_core` | `1` | capture + output + control threads |
| `worker_cores` | `[2, 3]` | room correction + first upsampling stage, one core per channel |
| `sdm_cores` | `[4, 5]` | halfband cascade + sigma-delta modulator, one core per channel |
| `rt` | `true` | SCHED_FIFO + `mlockall` (capture at priority 72, output 74, workers 25, modulators 30) |

The systemd unit grants the budget (`LimitRTPRIO=90`,
`LimitMEMLOCK=infinity`) and, on kernels booted with `threadirqs`, raises
the per-CPU `ktimers/N` threads to FIFO 85 at every start so the loopback's
kernel timers outrank Roon's own realtime threads — the war story is in
[how-it-works.md](how-it-works.md#loopback-timers-on-roons-core).

### 9.6 [clock]

The engine trims the loopback's rate through snd-aloop's "PCM Rate Shift"
(10 ppm resolution) so Roon's clock follows the DAC's crystal; details in
[how-it-works.md](how-it-works.md#clock-sync).

| key | default | meaning |
|---|---|---|
| `time_constant_s` | `300.0` | settling time of the critically damped trim loop |
| `max_ppm` | `300.0` | trim range (typical DAC vs system clock offset is tens of ppm) |
| `update_ms` | `2000` | queued audio is averaged over this window per trim update |

### 9.7 [alsa], [control]

| key | default | meaning |
|---|---|---|
| `alsa.out_period_frames` | `2048` | DAC period size, frames |
| `alsa.out_periods` | `4` | DAC buffer, periods |
| `alsa.in_period_ms` | `10` | capture period, ms |
| `control.socket` | `/run/dsd-engine/control.sock` | the control socket path (`RuntimeDirectory` creates `/run/dsd-engine`) |

## 10. Environment variables

Set on the engine service via a drop-in — do not edit the packaged unit:

```sh
sudo systemctl edit dsd-engine
```

```ini
[Service]
Environment=DSD_KERNELS=exact
```

then `sudo systemctl restart dsd-engine`.

| variable | values | what it does |
|---|---|---|
| `DSD_KERNELS` | `auto` (default) · `exact` · `scalar` | DSP kernel mode: `scalar` is the original unoptimized code, `exact` allows only byte-identical SIMD kernels, `auto` adds the two SNR-gated modulator kernels. Pins the mode: the extension's Advanced picker is disabled while this is set |
| `DSD_EF_ASM` | `1` (default) · `0` | `0` disables just the hand-scheduled asm error-feedback block of the modulator |
| `DSD_CPU_TIER` | `v4` · `v3` · `v2` · `neon` | caps the runtime CPU dispatch tier (A/B the portable paths; output stays byte-identical) |
| `DSD_ZNVER4` | `1` (default) · `0` | `0` makes the launcher use the portable build even on AMD Zen 4/5 (amd64 package) |
| `RUST_LOG` | `info` (unit default) | engine log level (`tracing` filter syntax) |

The extension's unit carries its own environment (`DSD_ENGINE_SOCKET`,
`DSD_INBOX`, `DSD_FILTERS`, `DSD_TOOL`, `EXT_STATE_DIR`); they only need
touching for a non-standard layout.

## 11. Operating the services

```sh
systemctl status dsd-engine roon-extension-dsd-engine
journalctl -u dsd-engine -f                  # engine log
journalctl -u roon-extension-dsd-engine -f   # extension log
```

Restarting the extension never touches audio. Restarting the engine
interrupts playback for about two seconds and frees/reopens the DAC.

**The control socket** is what the extension uses; it is a root-owned UNIX
socket speaking one JSON object per line (64 KiB max, at most 16 concurrent
clients):

```sh
echo '{"cmd":"status"}' | sudo socat - UNIX:/run/dsd-engine/control.sock
echo '{"cmd":"set","key":"filter","value":"minphase"}' | sudo socat - UNIX:/run/dsd-engine/control.sock
```

| command | what it does |
|---|---|
| `status` | full status JSON: state, source, rates, per-stage speeds, counters, trim |
| `list` | available filters, modulators, profiles, rates, dither widths, kernel modes |
| `set` | change one key (`"key"`/`"value"`) or several at once (`"values":{...}`, one pipeline rebuild) |
| `events` | event log entries after a sequence number (`"since":N`) |
| `reset_counters` | zero the health counters |
| `reload` | rebuild the session with unchanged settings (profile files replaced on disk) |
| `subscribe` | status pushed every 2 s |
| `levels` | live waveform-envelope stream (diagnostic; one point per capture period) |

Settings changed this way persist to `state.json` exactly as if the
extension had changed them.

**Soak test** — eight hours of randomized mixed-rate material with hourly
15-minute continuous segments (so clock drift has time to surface), and a
pass/fail verdict:

```sh
sudo -u dsdengine python3 /opt/dsd-engine/bin/soak.py run 8
python3 /opt/dsd-engine/bin/soak.py summary   # gates: zero xruns/underruns/drops/resets, cores < 75%
touch /tmp/soak/stop                          # stop early
```

Benchmarks, figure regeneration and the rest of the operational toolbox:
[operations.md](operations.md).

## 12. Upgrading

Install the new package over the old one — same command as the first time:

```sh
sudo apt install ./dsd-engine_*_$(dpkg --print-architecture).deb
```

What an upgrade preserves, by design:

| kept | where |
|---|---|
| your config | `/etc/dsd-engine/engine.toml` is never overwritten once it exists |
| runtime settings | `/var/lib/dsd-engine/state.json` |
| the Roon pairing | `/var/lib/dsd-engine/extension/config.json` (the extension runs out of the state dir, not `/opt`) |
| correction profiles | `/etc/dsd-engine/filters/` |
| the inbox and import archive | `/srv/dsd-engine/inbox/` |
| performance/stability history | `/var/lib/dsd-engine/extension/history.json` |

Services that were running are restarted — the engine first, then the
extension, so the extension re-reads the engine's exact build. An engine
restart interrupts playback for about two seconds, so upgrade between
albums. The extension entry in Roon shows the new versions immediately
(`<extension> · engine <version>+<commit>`).

There is no new `dsd-engine-setup` run needed after an upgrade unless the
release notes say so.

## 13. Rollback and uninstall

**Instant bypass** (keep the package, play direct): `sudo systemctl stop
dsd-engine` frees the DAC within a second; re-enable the DAC's direct zone
in Roon. Re-cutover: disable that zone, `sudo systemctl start dsd-engine`.
`sudo systemctl disable --now dsd-engine` makes the bypass survive reboots.

**Remove** (keep config and data):

```sh
sudo apt remove dsd-engine
```

stops and disables the services and removes the software;
`/etc/dsd-engine/`, `/var/lib/dsd-engine/` and the inbox stay.

**Purge** (remove config and runtime state too):

```sh
sudo apt purge dsd-engine
```

additionally deletes `engine.toml`, `/var/lib/dsd-engine/` (runtime
settings, pairing, history), the DAC udev rule, and the Samba share
definition including the `include` line the setup appended to `smb.conf`.

Even purge keeps what is yours: the room-correction profiles
(`/etc/dsd-engine/filters/`), the inbox with its import archive
(`/srv/dsd-engine/`), and the `dsdengine` user. Remove those by hand if you
really are done:

```sh
sudo rm -rf /etc/dsd-engine /srv/dsd-engine
sudo deluser dsdengine
```

Finally, re-enable the DAC's direct zone in Roon and remove the extension
entry (Settings → Extensions).

## 14. Building from source

### 14.1 The Ubuntu package

Build on Ubuntu; building in a 22.04 container gives a package that
installs on 22.04, 24.04 and 26.04. With Rust installed
([rustup](https://rustup.rs)):

```sh
packaging/build-deb.sh --arch amd64 --install-build-deps
packaging/build-deb.sh --arch arm64 --install-build-deps   # cross-compiles
```

- `--install-build-deps` apt-installs what the build needs
  (`build-essential pkg-config libasound2-dev curl ca-certificates git
  xz-utils dpkg-dev`, plus the aarch64 cross toolchain and arm64 `ports`
  apt sources for `--arch arm64`). Without it, the script checks and tells
  you what is missing.
- `--skip-tests` skips the test suites that otherwise run during the build
  (cross builds skip them automatically; CI runs those under QEMU).
- The amd64 build compiles the portable x86-64-v2 baseline **and** a
  znver4-native variant; the launcher picks at runtime. arm64 builds for
  generic armv8-a (NEON is baseline).
- The bundled Node.js is downloaded pinned by SHA-256
  (`packaging/node.env`) and verified before every extraction; the
  extension's `node_modules` come from `npm ci` against the committed
  lockfile.

The result lands in `dist/dsd-engine_<version>_<arch>.deb` with a
`.sha256` next to it. `packaging/build-on-server.sh [host]` runs the same
build on a remote Ubuntu box and copies the package back.

Releases are built exactly this way by CI
(`.github/workflows/release.yml`): both architectures in an Ubuntu 22.04
container, install-tested on 22.04/24.04/26.04 (arm64 under QEMU), arm64
code tests, and a GitHub pre-release on `v*` tags.

### 14.2 The developer loop

```sh
cargo test --release -p dsp-core     # all DSP tests; runs on macOS and Linux
cargo test --release -p engine       # engine tests; Linux (ALSA) only
node --test roon-extension/test/     # extension tests (Node >= 22; point DSD_TOOL at a built dsd-tool)
```

The author's hand deploy (`deploy/deploy.sh`) rsyncs the sources to the
server, builds there with `-C target-cpu=znver4`, runs the Rust and Node
tests on the server, installs, and restarts the engine only once it is
idle. It is specific to that setup — units in `/etc/systemd/system`,
modulators in `/etc/dsd-engine/modulators` — and documented in
[operations.md](operations.md#hand-deploy-the-authors-server). The
packaged and hand-deployed layouts coexist politely (the package warns
when hand-deployed units override its own), but one machine should pick
one path.

## 15. Troubleshooting

**The installer or setup says `snd-aloop` is unavailable.**
Minimal/cloud kernels split the module out. Install
`linux-modules-extra-$(uname -r)`, then `sudo modprobe snd-aloop` (or
reboot) and re-run `sudo dsd-engine-setup`.

**Install warned: "snd-aloop is already loaded without pcm_notify=1".**
The module was loaded before the package's options file existed. Reboot,
or `sudo modprobe -r snd-aloop && sudo modprobe snd-aloop` (with the
engine stopped and nothing else using the loopback). Without
`pcm_notify=1` the engine cannot see Roon open and close the loopback.

**No "Loopback PCM" under the server in Roon's Settings → Audio.**
Check the card exists: `cat /proc/asound/cards` should list `Loopback`.
If it does and Roon still does not show it, restart Roon Server so it
re-scans ALSA devices. If two Loopback playback entries show, enable the
`DEV=0` one only.

**`dsd-engine-setup` finds no playback cards.**
The DAC is not visible to ALSA: check power, the USB cable, and
`aplay -l`. Some DACs need their USB input selected on the front panel
before they enumerate.

**The probe says the DAC does not accept S32_LE, or neither rate pair.**
That is a hard requirement ([section 2](#the-dac)) — the engine cannot
drive this DAC. No configuration changes this.

**The probe fails with "device busy".**
Something else holds the DAC — usually a desktop audio server, sometimes a
leftover player. `sudo fuser -v /dev/snd/*` names the process. The udev
rule written at the end of setup keeps PulseAudio/PipeWire off the DAC from
then on; on a desktop machine the first run may need the DAC replugged (or
a logout) after setup so the rule takes effect.

**The extension shows "engine unreachable".**
Expected before setup has run. Otherwise the engine is down: `systemctl
status dsd-engine` and `journalctl -u dsd-engine -e` say why — the most
common causes are a config typo (the engine logs the exact key) and a DAC
that disappeared from USB.

**DSD Engine never appears under Settings → Extensions.**
`systemctl status roon-extension-dsd-engine` first; then
`journalctl -u roon-extension-dsd-engine -e`. The extension and Roon
Server normally run on the same machine, where discovery just works; a
firewall on the server that blocks local multicast can break it.

**The zone plays but there is no sound.**
Work down the chain: the extension's status line should show a session
(`44.1 kHz -> ...`); if it does, check the DAC's input selection and
volume. If the status line stays idle while Roon plays, the zone enabled
in Roon is probably not the loopback (`hw:CARD=Loopback,DEV=0`).

**The DAC's own zone shows "device in use".**
Expected while the engine runs — that is why the direct zone gets disabled
in [section 5](#5-one-time-roon-configuration). Stop the engine to hand
the DAC back temporarily.

**Dropouts, or clicks after album/track changes.**
Open the extension's **Stability** section: the counters distinguish DAC
xruns, ring underruns, capture overruns and drops, and the event log
timestamps them. A healthy system shows a "stable — no dropouts for ..."
verdict that keeps counting. For a suspected regression, run the
[soak test](#11-operating-the-services) and read
[how-it-works.md](how-it-works.md#loopback-timers-on-roons-core) for the
loopback-timer background.

**Performance looks low for the hardware.**
`dsd-tool cpu` shows the detected tier and what the machine should get;
make sure no `DSD_CPU_TIER` / `DSD_KERNELS` drop-in is left over from an
experiment (`systemctl cat dsd-engine` shows active drop-ins). The
per-stage speeds in the **Performance** section name the bottleneck stage.

**The share is not visible, or not writable.**
`systemctl status smbd`, then `testparm -s` to validate the config. The
shares answer private LAN ranges only — a client on a VPN or an unusual
subnet is denied by design ([section 6](#6-the-smb-inbox-optional)). For
Finder-sidebar discovery, install and enable `avahi-daemon`.

**The import rejects my files.**
Accepted: REW parametric EQ text exports, REW impulse-response WAV exports
(32-bit float), and Roon-style convolution ZIPs. Stereo-matrix and
crossover configurations are rejected with the reason shown. If a WAV is
refused, re-export it from REW as 32-bit float; rates you did not export
are fine (resampled from the nearest), broken or oversized files are not.

**I edited `engine.toml` and nothing changed.**
If it was a runtime key (mode, filter, modulator, profile, levels,
dither): those come from `state.json` once it exists —
[section 9.1](#91-how-settings-are-layered) has the layering and the
re-seed procedure. Structural keys need
`sudo systemctl restart dsd-engine` to apply.

**Suspected DSP-kernel issue (debugging aid).**
Pin `DSD_KERNELS=exact` (byte-identical SIMD only) or `scalar` (original
code) via a drop-in ([section 10](#10-environment-variables)) and compare.
Every CPU tier is byte-identical by test, so differences point elsewhere.

Still stuck? Open an issue with the output of `dsd-tool cpu`,
`systemctl status dsd-engine`, and the relevant
`journalctl -u dsd-engine` lines.
