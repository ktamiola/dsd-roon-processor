#!/usr/bin/env python3
"""Generate the README plots (docs/images/*.svg) from the engine's own data.

Inputs (see docs/operations.md, "Regenerating the README figures"):
  1. filter taps:   cargo run --release -p dsp-core --example figure_data > figure_data.json
  2. DSD spectrum:  cargo run --release -p dsd-tool -- analyze --rate 44100 --mode dsd128 \
                        --modulator crfb7 --modulator-dir modulators --seconds 4 --csv dsd128.csv
  3. bench results: the committed bench/baseline and bench/after-auto JSONs

Usage:
  python3 scripts/readme_figures.py --data figure_data.json --spectrum dsd128.csv \
      [--bench bench] [--out docs/images]
"""

import argparse
import csv
import json
import os

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt
import numpy as np

# One dark "rack" look shared with the hand-drawn SVGs.
BG = "#0e1116"
PANEL = "#11151c"
GRID = "#2a3038"
TEXT = "#c7d0db"
DIM = "#8b949e"
GOLD = "#e3b341"
CYAN = "#58a6ff"
GREEN = "#3fb950"
RED = "#f85149"
PURPLE = "#bc8cff"

FILTER_COLORS = {
    "apodizing-mp": GOLD,
    "apodizing-lp": CYAN,
    "sinc-long-lp": GREEN,
    "minphase": PURPLE,
    "short": RED,
}
FILTER_LABELS = {
    "apodizing-mp": "apodizing-mp (default)",
    "apodizing-lp": "apodizing-lp",
    "sinc-long-lp": "sinc-long-lp",
    "minphase": "minphase",
    "short": "short",
}

plt.rcParams.update({
    "figure.facecolor": BG,
    "axes.facecolor": PANEL,
    "axes.edgecolor": GRID,
    "axes.labelcolor": TEXT,
    "axes.titlecolor": TEXT,
    "xtick.color": DIM,
    "ytick.color": DIM,
    "text.color": TEXT,
    "grid.color": GRID,
    "grid.alpha": 0.6,
    "font.size": 11,
    "svg.fonttype": "path",  # text as curves: renders identically everywhere
})


def save(fig, out, name):
    fig.savefig(os.path.join(out, name + ".svg"))
    if os.environ.get("READMEFIG_PNG"):
        fig.savefig(os.path.join(out, name + ".png"), dpi=150)


def style_axes(ax):
    for s in ax.spines.values():
        s.set_color(GRID)
    ax.grid(True, which="both", alpha=0.35, linewidth=0.6)
    ax.tick_params(length=0)


def magnitude_db(taps, freqs_hz, fs):
    """|H(f)| in dB via a zero-padded FFT sampled at the requested bins."""
    n = 1 << 20
    h = np.fft.rfft(taps, n)
    bins = np.clip((np.asarray(freqs_hz) / fs * n).astype(int), 0, n // 2)
    mag = np.abs(h[bins])
    return 20 * np.log10(np.maximum(mag, 1e-12))


# ----------------------------------------------------------- upsampling.svg
def fig_upsampling(data, out):
    l = data["l"]
    fs_in = data["fs_in"]
    fs_out = fs_in * l
    lp = next(f for f in data["filters"] if f["id"] == "apodizing-lp")
    taps = np.array(lp["taps"])

    # A music-like snippet: three partials with a decaying envelope, well
    # inside the audio band, sampled at 44.1 kHz.
    n_in = 56
    t = np.arange(n_in) / fs_in
    x = (
        0.72 * np.sin(2 * np.pi * 2_600 * t + 0.4)
        + 0.35 * np.sin(2 * np.pi * 6_700 * t + 1.9)
        + 0.18 * np.sin(2 * np.pi * 14_500 * t + 0.9)
    ) * np.exp(-t * 900) * (1 - np.exp(-t * 2_600))

    up = np.zeros(n_in * l)
    up[::l] = x
    y = np.convolve(up, taps)  # DC gain of the prototype is l: levels match
    delay = (len(taps) - 1) // 2  # linear phase: exact group delay
    y = y[delay : delay + n_in * l]

    t_in_ms = np.arange(n_in) / fs_in * 1e3
    t_out_ms = np.arange(n_in * l) / fs_out * 1e3

    fig, ax = plt.subplots(figsize=(10.4, 4.2))
    ax.plot(t_out_ms, y, color=CYAN, linewidth=1.8, zorder=2,
            label=f"what the DAC receives — {int(fs_out/1000*10)/10:g} kHz, filled in by the engine")
    ml, sl, bl = ax.stem(t_in_ms, x, basefmt=" ")
    plt.setp(ml, color=GOLD, markersize=4.5, zorder=3)
    plt.setp(sl, color=GOLD, linewidth=1.0, alpha=0.65)
    ax.plot([], [], color=GOLD, marker="o", linestyle="none", markersize=5,
            label="what the album holds — 44.1 kHz samples")
    ax.set_xlim(0.08, 1.08)
    ax.set_xlabel("time (milliseconds)")
    ax.set_yticks([])
    ax.set_title("Upsampling: 7 of every 8 samples the DAC plays are computed by the engine", pad=12)
    style_axes(ax)
    ax.legend(loc="upper right", frameon=False, fontsize=10)
    fig.tight_layout()
    save(fig, out, "upsampling")
    plt.close(fig)


# -------------------------------------------------------------- filters.svg
def fig_filters(data, out):
    fs_out = data["fs_in"] * data["l"]
    fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(11.6, 4.6), width_ratios=[1, 1])

    # Left: impulse responses, peak-aligned, stacked.
    for row, f in enumerate(data["filters"]):
        taps = np.array(f["taps"])
        peak = int(np.argmax(np.abs(taps)))
        w = int(1.1e-3 * fs_out)  # +/- 1.1 ms around the peak
        lo, hi = max(0, peak - w), min(len(taps), peak + w)
        seg = taps[lo:hi] / np.max(np.abs(taps))
        tt = (np.arange(lo, hi) - peak) / fs_out * 1e3
        off = -row * 1.15
        ax1.plot(tt, seg + off, color=FILTER_COLORS[f["id"]], linewidth=1.1)
        ax1.text(-1.12, off + 0.34, FILTER_LABELS[f["id"]],
                 color=FILTER_COLORS[f["id"]], fontsize=9.5, ha="left")
    ax1.axvline(0, color=DIM, linewidth=0.6, alpha=0.5)
    ax1.set_xlim(-1.15, 1.15)
    ax1.set_yticks([])
    ax1.set_xlabel("time around the main impulse (ms)")
    ax1.set_title("Impulse response — ringing before the\ntransient only in the linear-phase filters", fontsize=11)
    ax1.annotate("pre-ringing", xy=(-0.42, -1.15 * 0 + 0.12), xytext=(-1.0, 0.62),
                 color=DIM, fontsize=9, arrowprops=dict(arrowstyle="->", color=DIM, lw=0.8))
    style_axes(ax1)

    # Right: top end of the frequency response.
    freqs = np.linspace(15_000, 24_000, 1200)
    for f in data["filters"]:
        taps = np.array(f["taps"])
        db = magnitude_db(taps, freqs, fs_out) - 20 * np.log10(data["l"])
        ax2.plot(freqs / 1e3, db, color=FILTER_COLORS[f["id"]], linewidth=1.4,
                 label=FILTER_LABELS[f["id"]])
    ax2.axvspan(20, 24, color="#ffffff", alpha=0.035)
    ax2.text(20.15, -176, "above hearing", color=DIM, fontsize=9, rotation=90, va="bottom")
    ax2.set_xlim(15, 24)
    ax2.set_ylim(-185, 6)
    ax2.set_xlabel("frequency (kHz)")
    ax2.set_ylabel("level (dB)")
    ax2.set_title("The top octave — where the five filters differ", fontsize=11)
    ax2.legend(loc="lower left", frameon=False, fontsize=9)
    style_axes(ax2)

    fig.suptitle("The engine's five upsampling filters (real production designs, 44.1 kHz source)",
                 y=1.0, fontsize=12.5)
    fig.tight_layout(rect=(0, 0, 1, 0.97))
    save(fig, out, "filters")
    plt.close(fig)


# ------------------------------------------------------------ dsd-noise.svg
def fig_dsd_noise(spectrum_csv, out):
    freqs, power = [], []
    with open(spectrum_csv) as fh:
        for row in csv.reader(fh):
            if row and not row[0].startswith("#"):
                freqs.append(float(row[0]))
                power.append(float(row[1]))
    freqs = np.array(freqs)
    power = np.array(power)

    # Max-pool onto a log grid so the SVG stays small but keeps every peak.
    lo, hi = 10.0, freqs[-1]
    edges = np.geomspace(lo, hi, 2400)
    idx = np.searchsorted(freqs, edges)
    fx, px = [], []
    for a, b in zip(idx[:-1], idx[1:]):
        b = max(b, a + 1)
        if a >= len(freqs):
            break
        j = a + int(np.argmax(power[a:b]))
        fx.append(freqs[j])
        px.append(power[j])

    fig, ax = plt.subplots(figsize=(10.4, 4.6))
    ax.semilogx(fx, px, color=CYAN, linewidth=0.9)
    ax.axvspan(20, 20_000, color=GOLD, alpha=0.08)
    ax.text(200, -38, "the music band\n20 Hz – 20 kHz", color=GOLD, fontsize=10, ha="center")
    ax.annotate("test tone, 1 kHz at −6 dB", xy=(1_000, -7), xytext=(25, -12),
                color=TEXT, fontsize=9.5,
                arrowprops=dict(arrowstyle="->", color=DIM, lw=0.8))
    ax.text(300_000, -85, "shaped quantization noise —\npushed far above hearing,\nremoved by the DAC's analog stage",
            color=DIM, fontsize=9.5, ha="center")
    ax.text(4_500, -170, "signal-to-noise inside the music band:\n176.7 dB measured (the gentle shelf on the\nleft is the analyzer window, not noise)",
            color=CYAN, fontsize=9, ha="center")
    ax.set_xlim(10, hi)
    ax.set_ylim(-200, 6)
    ax.set_xlabel("frequency (Hz, log scale)")
    ax.set_ylabel("level (dBFS)")
    ax.set_title("What the engine's DSD128 output actually looks like (measured on the real chain)", pad=12)
    style_axes(ax)
    fig.tight_layout()
    save(fig, out, "dsd-noise")
    plt.close(fig)


# ---------------------------------------------------------- performance.svg
def fig_performance(bench_dir, out):
    configs = [
        ("pcm-44k-apomp", "PCM 352.8 kHz — the default setting"),
        ("pcm-44k-apomp-rcfir", "PCM + FIR room correction"),
        ("pcm-96k-apomp", "PCM 384 kHz from a 96 kHz source"),
        ("dsd64-44k-sinc-crfb7", "DSD64 output"),
        ("dsd128-44k-sinc-crfb7", "DSD128 output"),
        ("dsd128-44k-sinc-trellis7-m16", "DSD128, trellis7-m16 modulator"),
    ]

    def speed(sub, name):
        p = os.path.join(bench_dir, sub, name + ".json")
        with open(p) as fh:
            return json.load(fh)["processing_speed"]

    labels = [c[1] for c in configs]
    before = [speed("baseline", c[0]) for c in configs]
    after = [speed("after-auto", c[0]) for c in configs]

    y = np.arange(len(configs))[::-1]
    h = 0.34
    fig, ax = plt.subplots(figsize=(10.4, 4.6))
    ax.barh(y + h / 2 + 0.02, before, height=h, color="#3d444d", label="before (plain Rust)")
    ax.barh(y - h / 2 - 0.02, after, height=h, color=GOLD, label="after (AVX-512 kernels)")
    for yi, b, a in zip(y, before, after):
        ax.text(b * 1.12, yi + h / 2 + 0.02, f"{b:.1f}×", va="center", color=DIM, fontsize=9)
        ax.text(a * 1.12, yi - h / 2 - 0.02, f"{a:.1f}×", va="center", color=GOLD, fontsize=9)
    ax.axvline(1.0, color=RED, linewidth=1.0, alpha=0.8)
    ax.text(1.12, -0.52, "1× = real time", color=RED, fontsize=9, va="top")
    ax.set_xscale("log")
    ax.set_xlim(0.1, 2_000)
    ax.set_yticks(y)
    ax.set_yticklabels(labels, fontsize=10)
    ax.set_xlabel("processing speed, multiples of real time (log scale)")
    ax.set_title("Measured on the Roon server (Ryzen 5 7600X3D) — same audio, same settings", pad=12)
    ax.legend(loc="lower right", frameon=False, fontsize=9.5)
    style_axes(ax)
    fig.tight_layout()
    save(fig, out, "performance")
    plt.close(fig)


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--data", required=True, help="JSON from the figure_data example")
    ap.add_argument("--spectrum", required=True, help="CSV from dsd-tool analyze --csv")
    ap.add_argument("--bench", default="bench", help="bench results directory")
    ap.add_argument("--out", default="docs/images", help="output directory")
    args = ap.parse_args()

    os.makedirs(args.out, exist_ok=True)
    with open(args.data) as fh:
        data = json.load(fh)

    fig_upsampling(data, args.out)
    fig_filters(data, args.out)
    fig_dsd_noise(args.spectrum, args.out)
    fig_performance(args.bench, args.out)
    for name in ("upsampling", "filters", "dsd-noise", "performance"):
        p = os.path.join(args.out, name + ".svg")
        print(f"{p}  {os.path.getsize(p) // 1024} KiB")


if __name__ == "__main__":
    main()
