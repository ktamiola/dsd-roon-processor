#!/usr/bin/env python3
"""Compare two bench_matrix output directories (baseline vs after).

Usage: bench_compare.py <baseline-dir> <after-dir> [-o REPORT.md]

Reads <name>.json bench reports, snr-*.json analyze reports and optional
<name>.perf perf-stat files, and writes a markdown report with per-stage
speedups, checksum identity and SNR deltas.
"""
import argparse
import json
import os
import re
import sys


def load_dir(d):
    bench, snr = {}, {}
    for fn in sorted(os.listdir(d)):
        if not fn.endswith(".json"):
            continue
        name = fn[:-5]
        try:
            with open(os.path.join(d, fn)) as f:
                data = json.load(f)
        except (OSError, json.JSONDecodeError) as e:
            print(f"warning: skipping {d}/{fn}: {e}", file=sys.stderr)
            continue
        if name.startswith("snr-"):
            snr[name] = data
        else:
            bench[name] = data
    return bench, snr


def parse_perf(path):
    """Parse `perf stat -o` output into {event: count}."""
    out = {}
    if not os.path.exists(path):
        return out
    with open(path) as f:
        for line in f:
            m = re.match(r"\s*([\d,.]+)\s+(cycles|instructions|branches|branch-misses)\b", line)
            if m:
                out[m.group(2)] = int(m.group(1).replace(",", "").split(".")[0])
    return out


def rt(j, stage):
    v = j.get(f"{stage}_rt")
    return v["median"] if isinstance(v, dict) else None


def sec(j, stage):
    v = j.get(f"{stage}_s")
    return v["median"] if isinstance(v, dict) else None


def fmt_rt(v):
    return f"{v:.1f}x" if v is not None else "-"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("baseline")
    ap.add_argument("after")
    ap.add_argument("-o", "--output", default=None)
    args = ap.parse_args()

    base_b, base_s = load_dir(args.baseline)
    aft_b, aft_s = load_dir(args.after)

    lines = []
    lines.append("# Bench report: baseline vs optimized\n")
    lines.append(f"- baseline: `{args.baseline}`")
    lines.append(f"- after: `{args.after}`\n")

    lines.append("## Per-config realtime factors (median; higher is better)\n")
    lines.append("| config | stage | before | after | speedup | output |")
    lines.append("|---|---|---|---|---|---|")
    for name in sorted(set(base_b) | set(aft_b)):
        b, a = base_b.get(name), aft_b.get(name)
        if b is None or a is None:
            lines.append(f"| {name} | - | {'-' if b is None else 'ok'} | {'-' if a is None else 'ok'} | missing | - |")
            continue
        same = b.get("checksum_fnv1a64") == a.get("checksum_fnv1a64")
        out_cell = "byte-identical" if same else "CHANGED"
        first = True
        for stage in ("front", "stage2", "sdm", "back"):
            tb, ta = sec(b, stage), sec(a, stage)
            if tb is None and ta is None:
                continue
            sp = f"{tb / ta:.2f}x" if (tb and ta) else "-"
            lines.append(
                f"| {name if first else ''} | {stage} | {fmt_rt(rt(b, stage))} | {fmt_rt(rt(a, stage))} | {sp} | {out_cell if first else ''} |"
            )
            first = False
        ps_b, ps_a = b.get("processing_speed"), a.get("processing_speed")
        if ps_b and ps_a:
            lines.append(
                f"| {''} | engine speed | {ps_b:.1f}x | {ps_a:.1f}x | {ps_a / ps_b:.2f}x | |"
            )
    lines.append("")

    perf_rows = []
    for name in sorted(set(base_b) | set(aft_b)):
        pb = parse_perf(os.path.join(args.baseline, name + ".perf"))
        pa = parse_perf(os.path.join(args.after, name + ".perf"))
        if pb.get("cycles") and pa.get("cycles"):
            ipc_b = pb.get("instructions", 0) / pb["cycles"]
            ipc_a = pa.get("instructions", 0) / pa["cycles"]
            bm_b = 100.0 * pb.get("branch-misses", 0) / max(pb.get("branches", 1), 1)
            bm_a = 100.0 * pa.get("branch-misses", 0) / max(pa.get("branches", 1), 1)
            perf_rows.append(
                f"| {name} | {pb['cycles']/1e9:.2f}G / {pa['cycles']/1e9:.2f}G ({pb['cycles']/pa['cycles']:.2f}x) "
                f"| {ipc_b:.2f} / {ipc_a:.2f} | {bm_b:.2f}% / {bm_a:.2f}% |"
            )
    if perf_rows:
        lines.append("## perf stat (before / after)\n")
        lines.append("| config | cycles | IPC | branch misses |")
        lines.append("|---|---|---|---|")
        lines.extend(perf_rows)
        lines.append("")

    snr_names = sorted(set(base_s) | set(aft_s))
    if snr_names:
        lines.append("## In-band SNR (20 Hz - 20 kHz)\n")
        lines.append("| run | before | after | delta | overloads/resets after |")
        lines.append("|---|---|---|---|---|")
        worst = 0.0
        for name in snr_names:
            b, a = base_s.get(name), aft_s.get(name)
            if b is None or a is None:
                cb = "-" if b is None else format(b.get("snr_db", float("nan")), ".1f")
                ca = "-" if a is None else format(a.get("snr_db", float("nan")), ".1f")
                lines.append(f"| {name} | {cb} | {ca} | missing | - |")
                continue
            sb, sa = b.get("snr_db"), a.get("snr_db")
            d = sa - sb
            worst = max(worst, abs(d))
            sdm = a.get("sdm") or {}
            lines.append(
                f"| {name} | {sb:.1f} dB | {sa:.1f} dB | {d:+.2f} dB | {sdm.get('overloads', '-')}/{sdm.get('resets', '-')} |"
            )
        lines.append("")
        lines.append(f"Worst SNR delta: {worst:.2f} dB (gate: 0.30 dB)\n")

    report = "\n".join(lines)
    if args.output:
        with open(args.output, "w") as f:
            f.write(report)
        print(f"wrote {args.output}")
    else:
        print(report)


if __name__ == "__main__":
    main()
