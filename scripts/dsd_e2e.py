#!/usr/bin/env python3
"""Silent end-to-end test of the engine's DSD input on the spare loopback cable.

Runs a second dsd-engine instance that captures from hw:Loopback,0,0 (cable 1,
fed by aplay on hw:Loopback,1,0) and writes its DAC stream to a paced file
instead of the MA3, plays rendered test material in every input format the
loopback can carry, and checks what came out: level, in-band SNR, channel
order, clicks, and the engine's own event log. Nothing reaches the speakers;
the production engine (cable 0) is untouched.

  scripts/dsd_e2e.py [--repo DIR] [--work /tmp/dsdtest] [--keep]

Material: 997 Hz left / 1499 Hz right at -20 dBFS, rendered to DSD64 and
DSD128 by the engine's own chain (crfb7). Expected output: the same tones at
-23 dBFS (PCM mode's -3 dB headroom), 352.8 kHz.
"""

import argparse
import json
import os
import shutil
import socket
import subprocess
import sys
import time
import wave

import numpy as np

TONES = (997.0, 1499.0)
SOURCE_DBFS = -20.0
EXPECT_DBFS = SOURCE_DBFS - 3.0
DAC_RATE = 352_800


def sh(cmd, **kw):
    return subprocess.run(cmd, check=True, capture_output=True, text=True, **kw).stdout


def control(sock_path, req):
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(5)
    s.connect(sock_path)
    s.sendall((json.dumps(req) + "\n").encode())
    line = s.makefile().readline()
    s.close()
    return json.loads(line)


def write_tone_wav(path, seconds=4.0, rate=44_100):
    t = np.arange(int(seconds * rate)) / rate
    amp = 10 ** (SOURCE_DBFS / 20)
    l = amp * np.sin(2 * np.pi * TONES[0] * t)
    r = amp * np.sin(2 * np.pi * TONES[1] * t)
    pcm = (np.stack([l, r], axis=1) * 2**31).round().clip(-(2**31), 2**31 - 1).astype("<i4")
    with wave.open(path, "wb") as w:
        w.setnchannels(2)
        w.setsampwidth(4)
        w.setframerate(rate)
        w.writeframes(pcm.tobytes())
    return pcm


def end_with_silence(path, frame_bytes, frame_rate, fill, ms=150):
    """Roon writes silence before it closes the device; so do we."""
    with open(path, "ab") as f:
        f.write(bytes([fill]) * (frame_rate * ms // 1000 * frame_bytes))


def with_gap(raw_path, out_path, frame_bytes, frame_rate, fill, gap_ms=100):
    """Insert gap_ms of `fill` bytes (a Roon seek) in the middle."""
    data = open(raw_path, "rb").read()
    frames = len(data) // frame_bytes
    mid = frames // 2 * frame_bytes
    gap = bytes([fill]) * (frame_rate * gap_ms // 1000 * frame_bytes)
    open(out_path, "wb").write(data[:mid] + gap + data[mid:])


def tone_fit(x, fs):
    """Joint least-squares fit of both test tones and DC. Returns the two
    amplitudes and the fitted signal."""
    n = np.arange(len(x))
    cols = []
    for f in TONES:
        cols += [np.cos(2 * np.pi * f * n / fs), np.sin(2 * np.pi * f * n / fs)]
    m = np.stack(cols + [np.ones(len(x))], axis=1)
    coef, *_ = np.linalg.lstsq(m, x, rcond=None)
    return np.hypot(coef[0], coef[1]), np.hypot(coef[2], coef[3]), m @ coef


def analyze(seg, fs, label):
    """Level, in-band SNR, clicks of one test case's output."""
    x = seg.astype(np.float64) / 2**31
    active = np.flatnonzero(np.abs(x).max(axis=1) > 0.01)
    if len(active) == 0:
        return {"case": label, "ok": False, "why": "no audio"}
    a, b = active[0], active[-1]
    out = {"case": label, "seconds": round((b - a) / fs, 2)}
    # A deliberate gap (seek): measure the audio before it; clicks are
    # checked over everything.
    quiet = np.abs(x[a:b]).max(axis=1) < 1e-4
    if quiet.any():
        edges = np.flatnonzero(np.diff(np.concatenate([[0], quiet.astype(int), [0]])))
        runs = edges.reshape(-1, 2)
        longest = runs[np.argmax(runs[:, 1] - runs[:, 0])]
        out["gap_ms"] = round((longest[1] - longest[0]) / fs * 1000, 1)
        if out["gap_ms"] > 20:
            b = a + longest[0]
    # Steady part: skip fades and the declicker's edges.
    lo, hi = a + int(0.4 * fs), b - int(0.4 * fs)
    worst_snr = 1e9
    for ch, f in enumerate(TONES):
        y = x[lo:hi, ch]
        amps = tone_fit(y, fs)
        amp, other, fit = amps[ch], amps[1 - ch], amps[2]
        resid = y - fit
        win = np.hanning(len(resid))
        spec = np.abs(np.fft.rfft(resid * win)) ** 2
        freqs = np.fft.rfftfreq(len(resid), 1 / fs)
        band = (freqs >= 20) & (freqs <= 20_000)
        noise = spec[band].sum() / (win**2).sum() * 2 / len(resid)
        sig = amp**2 / 2
        level = 20 * np.log10(amp)  # sine peak, dBFS
        snr = 10 * np.log10(sig / max(noise, 1e-30))
        worst_snr = min(worst_snr, snr)
        out[f"{'LR'[ch]}_dbfs"] = round(level, 3)
        out[f"{'LR'[ch]}_snr_db"] = round(snr, 1)
        # The other channel's tone must be absent here (channel order).
        out[f"{'LR'[ch]}_crosstalk_db"] = round(20 * np.log10(max(other, 1e-12) / amp), 1)
    # Clicks: no sample step beyond the tones' natural slope (plus fades).
    steps = np.abs(np.diff(x, axis=0)).max(axis=1)
    at = int(np.argmax(steps))
    natural = max(10 ** (EXPECT_DBFS / 20) * 2 * np.pi * f / fs for f in TONES)
    out["max_step_ratio"] = round(steps[at] / natural, 2)
    out["max_step_at_ms"] = [round(float(at - a) / fs * 1000, 1), round(float(at - active[-1]) / fs * 1000, 1)]
    out["peak_dbfs"] = round(20 * np.log10(np.abs(x).max()), 2)
    out["ok"] = (
        abs(out["L_dbfs"] - EXPECT_DBFS) < 0.1
        and abs(out["R_dbfs"] - EXPECT_DBFS) < 0.1
        and worst_snr > 100
        and out["L_crosstalk_db"] < -100
        and out["R_crosstalk_db"] < -100
        and out["max_step_ratio"] < 1.2
        and out["peak_dbfs"] < EXPECT_DBFS + 0.5
    )
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--repo", default=os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    ap.add_argument("--work", default="/tmp/dsdtest")
    ap.add_argument("--keep", action="store_true", help="keep the work directory")
    ap.add_argument("--only", default="", help="comma-separated case names")
    args = ap.parse_args()
    repo, work = args.repo, args.work
    tool = f"{repo}/target/release/dsd-tool"
    engine = f"{repo}/target/release/dsd-engine"
    shutil.rmtree(work, ignore_errors=True)
    os.makedirs(f"{work}/state")
    os.makedirs(f"{work}/filters")

    # ---- material
    pcm = write_tone_wav(f"{work}/tone.wav")
    (pcm.astype("<i4")).tofile(f"{work}/pcm44.raw")
    for mode in ("dsd64", "dsd128"):
        sh([tool, "render", "--input", f"{work}/tone.wav", "--output", f"{work}/{mode}.dsf", "--mode", mode,
            "--filter", "apodizing-mp", "--modulator", "crfb7", "--modulator-dir", f"{repo}/modulators"])

    def pack(name, src, fmt, rev=False, rep=1):
        cmd = [tool, "pack", "--input", f"{work}/{src}.dsf", "--output", f"{work}/{name}.raw", "--format", fmt,
               "--repeat-bits", str(rep)]
        if rev:
            cmd.append("--reverse-words")
        sh(cmd)

    # (name, aplay format, frame rate, frame bytes, expected source label, expected packing check)
    cases = [
        ("pcm44", "S32_LE", 44_100, 8, "44.1 kHz", None),
        ("dsd64_u32le", "DSD_U32_LE", 88_200, 8, "DSD64", "ALSA order"),
        ("dsd64_u32le_reversed", "DSD_U32_LE", 88_200, 8, "DSD64", "reversed byte order"),
        ("dsd64_u32be", "DSD_U32_BE", 88_200, 8, "DSD64", "ALSA order"),
        ("dsd64_u8", "DSD_U8", 352_800, 2, "DSD64", "ALSA order"),
        ("dsd128_u16le", "DSD_U16_LE", 352_800, 4, "DSD128", "ALSA order"),
        ("dsd128_u32le", "DSD_U32_LE", 176_400, 8, "DSD128", "ALSA order"),
        ("dsd256_u32le", "DSD_U32_LE", 352_800, 8, "DSD256", "ALSA order"),
        ("dsd512_u32le", "DSD_U32_LE", 705_600, 8, "DSD512", "ALSA order"),
        ("dop64_s32le", "S32_LE", 176_400, 8, "DSD64 (DoP)", None),
        ("dsd64_gap_idle", "DSD_U32_LE", 88_200, 8, "DSD64", "ALSA order"),
        ("dsd64_gap_zeros", "DSD_U32_LE", 88_200, 8, "DSD64", "ALSA order"),
    ]
    pack("dsd64_u32le", "dsd64", "dsd_u32_le")
    pack("dsd64_u32le_reversed", "dsd64", "dsd_u32_le", rev=True)
    pack("dsd64_u32be", "dsd64", "dsd_u32_be")
    pack("dsd64_u8", "dsd64", "dsd_u8")
    pack("dsd128_u16le", "dsd128", "dsd_u16_le")
    pack("dsd128_u32le", "dsd128", "dsd_u32_le")
    pack("dsd256_u32le", "dsd128", "dsd_u32_le", rep=2)
    pack("dsd512_u32le", "dsd128", "dsd_u32_le", rep=4)
    pack("dop64_s32le", "dsd64", "dop_s32_le")
    with_gap(f"{work}/dsd64_u32le.raw", f"{work}/dsd64_gap_idle.raw", 8, 88_200, 0x69)
    with_gap(f"{work}/dsd64_u32le.raw", f"{work}/dsd64_gap_zeros.raw", 8, 88_200, 0x00)
    for name, _, rate, fb, _, _ in cases:
        # PCM and DoP end on digital zeros, native DSD on DSD silence.
        end_with_silence(f"{work}/{name}.raw", fb, rate, 0x69 if name.startswith("dsd") else 0x00)
    if args.only:
        keep = set(args.only.split(","))
        cases = [c for c in cases if c[0] in keep]

    # ---- engine instance
    cfg = f"""
[devices]
capture = "hw:Loopback,0,0"
playback = "file:{work}/out.raw"
loopback_ctl = "hw:Loopback"
loopback_cable = 0

[output]
mode = "pcm"
keep_dac_open = false

[upsampling]
filter = "apodizing-mp"

[modulator]
dir = "{repo}/modulators"

[room_correction]
dir = "{work}/filters"

[threads]
io_core = 4
worker_cores = [4, 5]
sdm_cores = [5, 4]
rt = false

[control]
socket = "{work}/control.sock"
"""
    open(f"{work}/engine.toml", "w").write(cfg)
    env = dict(os.environ, STATE_DIRECTORY=f"{work}/state", RUST_LOG="info")
    log = open(f"{work}/engine.log", "w")
    eng = subprocess.Popen([engine, "--config", f"{work}/engine.toml"], env=env, stdout=log, stderr=log)
    sock = f"{work}/control.sock"
    for _ in range(50):
        if os.path.exists(sock):
            break
        time.sleep(0.1)
    time.sleep(0.5)
    seq = control(sock, {"cmd": "status"})["status"]["event_seq"]

    results = []
    try:
        for name, fmt, rate, fb, label, check in cases:
            out_path = f"{work}/out.raw"
            start = os.path.getsize(out_path) if os.path.exists(out_path) else 0
            subprocess.run(["aplay", "-q", "-D", "hw:Loopback,1,0", "-t", "raw", "-f", fmt, "-r", str(rate),
                            "-c", "2", f"{work}/{name}.raw"], check=True)
            time.sleep(1.5)
            st = control(sock, {"cmd": "status"})["status"]
            ev = control(sock, {"cmd": "events", "since": seq})
            seq = ev["seq"]
            end = os.path.getsize(out_path)
            seg = np.fromfile(out_path, dtype="<i4", count=(end - start) // 4, offset=start).reshape(-1, 2)
            res = analyze(seg, DAC_RATE, name)
            msgs = [e["msg"] for e in ev["events"]]
            started = [m for m in msgs if m.startswith("session started")]
            res["source"] = started[-1].split(": ", 1)[1].split(" -> ")[0] if started else None
            checks = [m for m in msgs if m.startswith("DSD stream check")]
            res["check"] = checks[-1] if checks else None
            res["events"] = msgs
            res["stream_gaps"] = st["stream_gaps"]
            res["health"] = {k: st[k] for k in ("cap_overruns", "ring_underruns", "drops", "out_xruns", "pcm_clips")}
            res["ok"] = (res["ok"] and res["source"] == label
                         and (check is None or (res["check"] is not None and check in res["check"])))
            if "gap" in name:
                res["ok"] = res["ok"] and res.get("gap_ms", 0) > 50
            res = {k: (v.item() if isinstance(v, np.generic) else v) for k, v in res.items()}
            results.append(res)
            flag = "PASS" if res["ok"] else "FAIL"
            print(f"{flag} {name:22} {res.get('source')!s:14} L {res.get('L_dbfs')} dBFS SNR {res.get('L_snr_db')} | "
                  f"R {res.get('R_dbfs')} SNR {res.get('R_snr_db')} | xtalk {res.get('L_crosstalk_db')} | "
                  f"step x{res.get('max_step_ratio')} at {res.get('max_step_at_ms')} ms | "
                  f"peak {res.get('peak_dbfs')} gap {res.get('gap_ms')} ms | "
                  f"{(res['check'] or '').replace('DSD stream check: ', '')}", flush=True)
    finally:
        eng.terminate()
        eng.wait(timeout=10)
        log.close()
    json.dump(results, open(f"{work}/results.json", "w"), indent=2)
    ok = all(r["ok"] for r in results)
    print(f"{sum(r['ok'] for r in results)}/{len(results)} passed; details in {work}/results.json")
    if not args.keep and ok:
        for f in os.listdir(work):
            if f.endswith(".raw") or f.endswith(".dsf"):
                os.remove(f"{work}/{f}")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
