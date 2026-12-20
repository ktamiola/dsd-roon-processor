#!/usr/bin/env bash
# After-measurement orchestration (runs on the server): waits for the queued
# baseline matrix to finish, then measures the optimized binary in auto and
# exact kernel modes plus the EF asm A/B. Every run is still gated on the
# engine being idle.
set -euo pipefail
cd "$(dirname "$0")/.."
BENCH="$HOME/dsd-bench"

echo "waiting for the baseline matrix to finish..."
while pgrep -f "bench_matrix.sh.*baseline" > /dev/null; do
  sleep 10
done
[ -f "$BENCH/baseline/dsd128-44k-sinc-crfb7.json" ] || {
  echo "baseline results missing" >&2
  exit 1
}

cp target/release/dsd-tool "$BENCH/dsd-tool-after"

export BENCH_IDLE_TRIES=17280
echo "=== after (kernels=auto: SIMD + SNR-gated modulators)"
./scripts/bench_matrix.sh "$BENCH/dsd-tool-after" "$BENCH/after-auto" --perf --snr --kernels auto

echo "=== after (kernels=exact: byte-identical SIMD only)"
./scripts/bench_matrix.sh "$BENCH/dsd-tool-after" "$BENCH/after-exact" --perf --kernels exact

echo "=== after (kernels=exact + EF asm block)"
DSD_EF_ASM=1 BENCH_ONLY='crfb' \
  ./scripts/bench_matrix.sh "$BENCH/dsd-tool-after" "$BENCH/after-exact-asm" --kernels exact

echo "ALL AFTER MATRICES DONE"
