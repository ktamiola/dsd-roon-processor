#!/usr/bin/env python3
"""Soak driver for the DSD engine: plays mixed-rate material into the ALSA
loopback (the same path Roon uses) for hours and logs engine metrics.

Usage:
  soak.py run [hours]      # generate material, play random segments, monitor
  soak.py summary          # print the verdict from the metrics log

Segments play continuously (the 30 s material loops) for a random 20-120 s,
except one 15-minute segment at the start of every hour.

Writes /tmp/soak/metrics.csv (one row per 30 s) and /tmp/soak/soak.log.
Stop early with: touch /tmp/soak/stop
"""
import json
import os
import random
import signal
import socket
import struct
import subprocess
import sys
import threading
import time

SOAK = "/tmp/soak"
RATES = [44100, 48000, 88200, 96000, 176400, 192000, 352800]
SOCKET_PATH = "/run/dsd-engine/control.sock"
# Long enough for a clock-sync fault (loopback drifting against the DAC) to
# overflow the engine's ~2 s of ring buffering and show up as drops.
LONG_SEGMENT_S = 15 * 60
LONG_EVERY_S = 3600


def engine_status():
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(3)
    s.connect(SOCKET_PATH)
    s.sendall(b'{"cmd":"status"}\n')
    line = s.makefile().readline()
    s.close()
    return json.loads(line)["status"]


def gen_material():
    import numpy as np

    os.makedirs(SOAK, exist_ok=True)
    for rate in RATES:
        path = f"{SOAK}/noise_{rate}.raw"
        if os.path.exists(path):
            continue
        n = rate * 30
        rng = np.random.default_rng(rate)
        # Pink-ish program material at ~-14 dBFS peak: filtered noise + tones.
        white = rng.standard_normal(n + 1024)
        kernel = np.exp(-np.arange(64) / 12.0)
        pink = np.convolve(white, kernel / kernel.sum(), "same")[:n]
        pink /= np.max(np.abs(pink))
        t = np.arange(n) / rate
        sig = 0.17 * pink + 0.03 * np.sin(2 * np.pi * 997.0 * t)
        sig = np.clip(sig, -0.999, 0.999)
        s32 = (sig * 2147483647).astype("<i4")
        stereo = np.empty(2 * n, dtype="<i4")
        stereo[0::2] = s32
        stereo[1::2] = s32
        stereo.tofile(path)
        print(f"generated {path}")


def start_player(rate):
    """aplay on the loopback, fed by a thread that loops the material until
    aplay is terminated."""
    player = subprocess.Popen(
        [
            "aplay", "-q", "-t", "raw", "-D", "hw:Loopback,0,0",
            "-f", "S32_LE", "-c", "2", "-r", str(rate),
        ],
        stdin=subprocess.PIPE,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )

    def feed():
        try:
            while player.poll() is None:
                with open(f"{SOAK}/noise_{rate}.raw", "rb") as f:
                    while chunk := f.read(1 << 16):
                        player.stdin.write(chunk)
        except OSError:
            pass
        finally:
            try:
                player.stdin.close()
            except OSError:
                pass

    threading.Thread(target=feed, daemon=True).start()
    return player


def cpu_sample():
    with open("/proc/stat") as f:
        rows = {}
        for line in f:
            if line.startswith("cpu") and line[3].isdigit():
                p = line.split()
                idx = int(p[0][3:])
                vals = list(map(int, p[1:]))
                idle = vals[3] + vals[4]
                rows[idx] = (sum(vals), idle)
        return rows


def run(hours):
    gen_material()
    stop_file = f"{SOAK}/stop"
    if os.path.exists(stop_file):
        os.remove(stop_file)
    deadline = time.time() + hours * 3600
    csv = open(f"{SOAK}/metrics.csv", "a", buffering=1)
    if csv.tell() == 0:
        csv.write(
            "time,elapsed_s,state,fs_in,xruns,cap_overruns,ring_underruns,drops,"
            "overloads,resets,limited,rate_shift,queued_ms,"
            "busy_wl,busy_wr,busy_sl,busy_sr,cpu1,cpu2,cpu3,cpu4,cpu5,sessions\n"
        )
    log = open(f"{SOAK}/soak.log", "a", buffering=1)
    start = time.time()
    next_long = start
    last_cpu = cpu_sample()
    last_monitor = 0.0
    player = None
    seg_end = 0.0

    def monitor():
        nonlocal last_cpu, last_monitor
        if time.time() - last_monitor < 30:
            return
        last_monitor = time.time()
        cur = cpu_sample()
        loads = {}
        for c in (1, 2, 3, 4, 5):
            tot = cur[c][0] - last_cpu[c][0]
            idl = cur[c][1] - last_cpu[c][1]
            loads[c] = 0.0 if tot == 0 else 100.0 * (tot - idl) / tot
        last_cpu = cur
        try:
            st = engine_status()
        except Exception as e:
            log.write(f"{time.strftime('%F %T')} STATUS ERROR {e}\n")
            return
        b = st["busy_pct"]
        csv.write(
            f"{time.strftime('%F %T')},{int(time.time()-start)},{st['state']},{st['fs_in']},"
            f"{st['out_xruns']},{st['cap_overruns']},{st['ring_underruns']},{st['drops']},"
            f"{st['sdm_overloads']},{st['sdm_resets']},{st['limited']},{st['rate_shift']},"
            f"{st['queued_ms']:.0f},{b['worker_l']},{b['worker_r']},{b['sdm_l']},{b['sdm_r']},"
            f"{loads[1]:.0f},{loads[2]:.0f},{loads[3]:.0f},{loads[4]:.0f},{loads[5]:.0f},"
            f"{st['sessions']}\n"
        )

    log.write(f"{time.strftime('%F %T')} soak start, {hours} h\n")
    while time.time() < deadline and not os.path.exists(stop_file):
        if player is None or player.poll() is not None or time.time() > seg_end:
            if player and player.poll() is None:
                player.terminate()
                try:
                    player.wait(2)
                except subprocess.TimeoutExpired:
                    player.kill()
                # Idle gap: exercises stop/start and silence fill.
                gap = random.choice([0.3, 1.0, 5.0])
                t0 = time.time()
                while time.time() - t0 < gap:
                    monitor()
                    time.sleep(0.2)
            rate = random.choice(RATES)
            if time.time() >= next_long:
                seg = LONG_SEGMENT_S
                next_long += LONG_EVERY_S
            else:
                seg = random.uniform(20, 120)
            seg_end = time.time() + seg
            player = start_player(rate)
            log.write(f"{time.strftime('%F %T')} segment rate={rate} dur={seg:.0f}s\n")
        monitor()
        time.sleep(1)
    if player and player.poll() is None:
        player.terminate()
    log.write(f"{time.strftime('%F %T')} soak end\n")
    print("soak finished")


def summary():
    rows = []
    with open(f"{SOAK}/metrics.csv") as f:
        header = f.readline().strip().split(",")
        for line in f:
            rows.append(dict(zip(header, line.strip().split(","))))
    if not rows:
        print("no data")
        return
    last = rows[-1]
    hours = int(last["elapsed_s"]) / 3600.0
    max_cpu = max(max(float(r[f"cpu{c}"]) for c in (1, 2, 3, 4, 5)) for r in rows)
    shifts = [int(r["rate_shift"]) for r in rows if r["state"] == "running"]
    import statistics

    print(f"soak duration: {hours:.2f} h, samples: {len(rows)}, sessions: {last['sessions']}")
    print(
        f"counters at end: xruns={last['xruns']} cap_overruns={last['cap_overruns']} "
        f"ring_underruns={last['ring_underruns']} drops={last['drops']} "
        f"overloads={last['overloads']} resets={last['resets']} limited={last['limited']}"
    )
    if shifts:
        print(
            f"rate shift while running: min={min(shifts)} max={max(shifts)} "
            f"median={statistics.median(shifts):.0f} (100000 = nominal)"
        )
    print(f"max core load seen: {max_cpu:.0f}%")
    ok = (
        last["xruns"] == "0"
        and last["ring_underruns"] == "0"
        and last["drops"] == "0"
        and last["resets"] == "0"
        and max_cpu < 75.0
    )
    print("VERDICT:", "PASS" if ok else "CHECK FAILURES ABOVE")


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    if len(sys.argv) >= 2 and sys.argv[1] == "run":
        run(float(sys.argv[2]) if len(sys.argv) > 2 else 8.0)
    elif len(sys.argv) >= 2 and sys.argv[1] == "summary":
        summary()
    else:
        print(__doc__)
