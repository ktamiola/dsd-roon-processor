#!/usr/bin/env python3
"""Plot a spectrum CSV produced by `dsd-tool analyze --csv`.

Usage: python3 scripts/plot.py spectrum.csv [out.png]
"""
import csv
import sys

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt


def main():
    path = sys.argv[1]
    out = sys.argv[2] if len(sys.argv) > 2 else path.rsplit(".", 1)[0] + ".png"
    freqs, power = [], []
    with open(path) as fh:
        for row in csv.reader(fh):
            if row and not row[0].startswith("#"):
                freqs.append(float(row[0]))
                power.append(float(row[1]))
    fig, ax = plt.subplots(figsize=(11, 6))
    ax.semilogx(freqs[1:], power[1:], linewidth=0.6)
    ax.set_xlabel("Hz")
    ax.set_ylabel("dBFS")
    ax.set_xlim(10, max(freqs))
    ax.set_ylim(-200, 10)
    ax.grid(True, which="both", alpha=0.3)
    ax.axvspan(20, 20000, alpha=0.08, color="green", label="audio band")
    ax.legend()
    fig.tight_layout()
    fig.savefig(out, dpi=130)
    print(f"wrote {out}")


if __name__ == "__main__":
    main()
