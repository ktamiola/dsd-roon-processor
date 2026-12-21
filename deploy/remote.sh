#!/usr/bin/env bash
# Sync sources to the Roon server and build/test there with znver4.
# Never installs or restarts the engine (that is deploy.sh's job).
#
# Usage:
#   deploy/remote.sh [host]                 # rsync + build + dsp-core tests
#   deploy/remote.sh [host] -- <command...> # rsync, then run command in repo dir
set -euo pipefail

HOST="roon"
if [ $# -ge 1 ] && [ "$1" != "--" ]; then
  HOST="$1"
  shift
fi
SRC_DIR="$(cd "$(dirname "$0")/.." && pwd)"
REMOTE_DIR="dsd-roon-processor"

echo "=== rsync sources to $HOST:$REMOTE_DIR"
rsync -a --delete \
  --exclude target --exclude 'target-*' --exclude .venv --exclude .git --exclude node_modules \
  --exclude dist --exclude 'packaging/.cache' \
  --exclude bench --exclude __pycache__ \
  "$SRC_DIR/" "$HOST:$REMOTE_DIR/"

if [ "${1:-}" = "--" ]; then
  shift
  echo "=== run on $HOST: $*"
  ssh "$HOST" "source ~/.cargo/env && cd $REMOTE_DIR && $*"
else
  echo "=== build + test on $HOST (znver4)"
  ssh "$HOST" "source ~/.cargo/env && cd $REMOTE_DIR && \
    RUSTFLAGS='-C target-cpu=znver4' cargo build --release -p engine -p dsd-tool && \
    RUSTFLAGS='-C target-cpu=znver4' cargo test --release -p dsp-core 2>&1 | tail -5"
fi
