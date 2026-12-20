#!/usr/bin/env bash
# Run the benchmark config matrix (and optionally the SNR matrix) on the Roon
# server. Only runs while the engine is idle; each run is pinned to core 4 and
# re-validated afterwards so results never overlap live playback.
#
# Usage: bench_matrix.sh <dsd-tool-binary> <out-dir> [--perf] [--snr] [--kernels auto|scalar|exact]
set -euo pipefail

TOOL="$(readlink -f "$1")"
OUT="$2"
shift 2
PERF=0
SNR=0
KERNELS="auto"
while [ $# -gt 0 ]; do
  case "$1" in
    --perf) PERF=1 ;;
    --snr) SNR=1 ;;
    --kernels) KERNELS="$2"; shift ;;
    *) echo "unknown arg $1" >&2; exit 2 ;;
  esac
  shift
done

mkdir -p "$OUT"
CORE=4
MODDIR="$(cd "$(dirname "$0")/.." && pwd)/modulators"
RC_DIR="/etc/dsd-engine/filters/demo-fir"

engine_state() {
  python3 - <<'EOF'
import json, socket
try:
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(2)
    s.connect("/run/dsd-engine/control.sock")
    s.sendall(b'{"cmd":"status"}\n')
    line = s.makefile().readline()
    print(json.loads(line)["status"].get("state", "unknown"))
except Exception:
    print("no-engine")
EOF
}

is_free() { st="$(engine_state)"; [ "$st" = "idle" ] || [ "$st" = "no-engine" ]; }

wait_idle() {
  # Patience in 5 s polls; override with BENCH_IDLE_TRIES (default ~20 min).
  local tries="${BENCH_IDLE_TRIES:-240}" i
  for i in $(seq 1 "$tries"); do
    is_free && return 0
    [ $((i % 24)) -eq 1 ] && echo "engine busy ($(engine_state)); waiting ($i/$tries)..."
    sleep 5
  done
  echo "engine never went idle" >&2
  return 1
}

run_one() {
  local name="$1"; shift
  local attempt
  for attempt in 1 2 3; do
    wait_idle
    local cmd=(taskset -c "$CORE" "$TOOL" "$@")
    echo "[$name] attempt $attempt: ${cmd[*]}"
    if [ "$PERF" = 1 ]; then
      sudo -n perf stat -e cycles,instructions,branches,branch-misses \
        -o "$OUT/$name.perf" -- "${cmd[@]}" > "$OUT/$name.out" 2> "$OUT/$name.err" || {
          echo "[$name] FAILED"; cat "$OUT/$name.err"; return 1; }
    else
      "${cmd[@]}" > "$OUT/$name.out" 2> "$OUT/$name.err" || {
        echo "[$name] FAILED"; cat "$OUT/$name.err"; return 1; }
    fi
    if is_free; then
      echo "[$name] ok"
      return 0
    fi
    echo "[$name] overlapped playback; discarding and retrying"
    rm -f "$OUT/$name.json"
  done
  echo "[$name] DISCARDED after 3 attempts" >&2
  rm -f "$OUT/$name.json"
  return 0
}

bench() {
  local name="$1"; shift
  if [ -n "${BENCH_ONLY:-}" ] && ! echo "$name" | grep -qE "$BENCH_ONLY"; then
    echo "[$name] skipped (BENCH_ONLY=$BENCH_ONLY)"
    return 0
  fi
  run_one "$name" bench --modulator-dir "$MODDIR" --kernels "$KERNELS" \
    --json-out "$OUT/$name.json" "$@"
}

echo "=== bench matrix -> $OUT (kernels=$KERNELS, perf=$PERF, snr=$SNR)"
bench pcm-44k-apomp            --rate 44100  --mode pcm    --filter apodizing-mp
bench pcm-96k-apomp            --rate 96000  --mode pcm    --filter apodizing-mp
bench dsd128-44k-sinc-crfb7    --rate 44100  --mode dsd128 --filter sinc-long-lp --modulator crfb7
bench dsd128-44k-apomp-crfb9   --rate 44100  --mode dsd128 --filter apodizing-mp --modulator crfb9
bench dsd128-48k-sinc-crfb7    --rate 48000  --mode dsd128 --filter sinc-long-lp --modulator crfb7
bench dsd128-352k8-sinc-crfb7  --rate 352800 --mode dsd128 --filter sinc-long-lp --modulator crfb7
bench dsd64-44k-sinc-crfb7     --rate 44100  --mode dsd64  --filter sinc-long-lp --modulator crfb7
bench dsd128-44k-sinc-trellis7-m4  --rate 44100 --mode dsd128 --filter sinc-long-lp --modulator trellis7-m4 --repeat 3
bench dsd128-44k-sinc-trellis7-m16 --rate 44100 --mode dsd128 --filter sinc-long-lp --modulator trellis7-m16 --repeat 3
if [ -d "$RC_DIR" ]; then
  bench pcm-44k-apomp-rcfir    --rate 44100  --mode pcm    --filter apodizing-mp --rc "$RC_DIR"
else
  echo "skipping rc config ($RC_DIR missing)"
fi
bench dsd128-44k-sinc-crfb7-silence --rate 44100 --mode dsd128 --filter sinc-long-lp --modulator crfb7 --signal silence

if [ "$SNR" = 1 ]; then
  echo "=== SNR matrix"
  for mod in crfb5 crfb7 crfb9 trellis7-m4 trellis7-m16; do
    for mode in dsd64 dsd128; do
      for lvl in -6 -60; do
        run_one "snr-$mod-$mode-lvl$lvl" analyze --rate 44100 --mode "$mode" \
          --modulator "$mod" --modulator-dir "$MODDIR" --level-db "$lvl" --seconds 4
        if [ -f "$OUT/snr-$mod-$mode-lvl$lvl.out" ]; then
          cp "$OUT/snr-$mod-$mode-lvl$lvl.out" "$OUT/snr-$mod-$mode-lvl$lvl.json"
        fi
      done
    done
  done
fi

echo "=== done: $OUT"
