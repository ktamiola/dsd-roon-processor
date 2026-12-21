#!/usr/bin/env bash
# Build the amd64 .deb on the Roon server and copy it back to dist/.
# The server runs Ubuntu 26.04, so this package installs on 26.04 only;
# the GitHub Actions release builds in a 22.04 container for wider coverage.
#
# Usage: packaging/build-on-server.sh [host]   (default host: roon)
set -euo pipefail

HOST="${1:-roon}"
SRC_DIR="$(cd "$(dirname "$0")/.." && pwd)"
REMOTE_DIR="dsd-roon-processor"

# The server tree has no .git: stamp the build here (deploy.sh does the same).
BUILD=$(git -C "$SRC_DIR" rev-parse --short=7 HEAD 2>/dev/null || true)
if [ -n "$BUILD" ] && [ -n "$(git -C "$SRC_DIR" status --porcelain)" ]; then
  BUILD="$BUILD-dirty"
fi

echo "=== rsync sources to $HOST:$REMOTE_DIR"
rsync -a --delete \
  --exclude target --exclude 'target-*' --exclude .venv --exclude .git \
  --exclude node_modules --exclude __pycache__ --exclude bench \
  --exclude dist --exclude 'packaging/.cache' \
  "$SRC_DIR/" "$HOST:$REMOTE_DIR/"

echo "=== build on $HOST (nice -n 19, build ${BUILD:-unknown})"
ssh "$HOST" "source ~/.cargo/env && cd $REMOTE_DIR && \
  DSD_ENGINE_BUILD='$BUILD' nice -n 19 packaging/build-deb.sh --arch amd64"

echo "=== copy the package back"
mkdir -p "$SRC_DIR/dist"
scp "$HOST:$REMOTE_DIR/dist/dsd-engine_*.deb" "$HOST:$REMOTE_DIR/dist/dsd-engine_*.deb.sha256" "$SRC_DIR/dist/"
ls -l "$SRC_DIR/dist/"
echo "=== done"
