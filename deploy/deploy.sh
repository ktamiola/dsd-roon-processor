#!/usr/bin/env bash
# Deploy the DSD Roon processor to the Roon server: engine + dsd-tool +
# modulators + Roon extension (settings/import).
#
# Usage: deploy/deploy.sh [host] [--force]
#   host     ssh host (default: roon)
#   --force  restart the engine even while a session is playing
#
# The engine restart interrupts playback for ~2 s, so by default we wait
# (up to 90 s) for the engine to go idle first. The extension restart never
# touches audio.
set -euo pipefail

HOST="roon"
FORCE=0
for a in "$@"; do
  case "$a" in
    --force) FORCE=1 ;;
    *) HOST="$a" ;;
  esac
done
SRC_DIR="$(cd "$(dirname "$0")/.." && pwd)"
REMOTE_DIR="dsd-roon-processor"

# The engine reports its version with the commit it was built from; the
# server gets no .git, so it is worked out here. Any uncommitted change,
# untracked files included, marks the build -dirty.
BUILD=$(git -C "$SRC_DIR" rev-parse --short=7 HEAD 2>/dev/null || true)
if [ -n "$BUILD" ] && [ -n "$(git -C "$SRC_DIR" status --porcelain)" ]; then
  BUILD="$BUILD-dirty"
fi

echo "=== rsync sources to $HOST:$REMOTE_DIR"
rsync -a --delete \
  --exclude target --exclude 'target-*' --exclude .venv --exclude .git --exclude node_modules \
  --exclude dist --exclude 'packaging/.cache' \
  --exclude __pycache__ \
  "$SRC_DIR/" "$HOST:$REMOTE_DIR/"

echo "=== build on the server (znver4, build ${BUILD:-unknown})"
ssh "$HOST" "source ~/.cargo/env && cd $REMOTE_DIR && export DSD_ENGINE_BUILD='$BUILD' && \
  RUSTFLAGS='-C target-cpu=znver4' cargo build --release -p engine -p dsd-tool && \
  RUSTFLAGS='-C target-cpu=znver4' cargo test --release -p dsp-core -p engine 2>&1 | tail -3"

echo "=== node tests on the server"
ssh "$HOST" "cd $REMOTE_DIR/roon-extension && \
  DSD_TOOL=../target/release/dsd-tool /opt/roon-extension-dsd-engine/node/bin/node --test test/ 2>&1 | tail -4"

echo "=== install"
ssh "$HOST" "cd $REMOTE_DIR && sudo -n env FORCE=$FORCE bash -s" <<'INSTALL'
set -euo pipefail
# /etc/dsd-engine and engine.toml stay root-owned (root writes here); the
# service account owns only filters/, which the importer writes.
install -d -o root -g audio -m 0755 /etc/dsd-engine
install -d /opt/dsd-engine/bin /etc/dsd-engine/modulators
install -d -o dsdengine -g audio -m 0755 /etc/dsd-engine/filters
install -m755 target/release/dsd-engine target/release/dsd-tool deploy/soak.py deploy/ktimers-prio.sh /opt/dsd-engine/bin/
install -m644 modulators/*.toml /etc/dsd-engine/modulators/
# Never overwrite an existing config.
if [ ! -f /etc/dsd-engine/engine.toml ]; then
  install -m644 deploy/engine.toml /etc/dsd-engine/engine.toml
fi
install -m644 deploy/dsd-engine.service /etc/systemd/system/dsd-engine.service
install -m644 deploy/roon-extension-dsd-engine.service /etc/systemd/system/roon-extension-dsd-engine.service
chown root:audio /etc/dsd-engine/engine.toml
chmod 0640 /etc/dsd-engine/engine.toml
chown -R dsdengine:audio /etc/dsd-engine/filters

# Extension app: keep config.json (pairing token) and node_modules.
install -d /opt/roon-extension-dsd-engine/app/lib/formats
install -m644 roon-extension/app.js roon-extension/package.json /opt/roon-extension-dsd-engine/app/
rm -f /opt/roon-extension-dsd-engine/app/dashboard.html /opt/roon-extension-dsd-engine/app/lib/dashboard.js
install -m644 roon-extension/lib/*.js /opt/roon-extension-dsd-engine/app/lib/
install -m644 roon-extension/lib/formats/*.js /opt/roon-extension-dsd-engine/app/lib/formats/
chown -R dsdengine:audio /opt/roon-extension-dsd-engine/app

# Extension state dir + inbox (also created by setup-share.sh).
install -d -o dsdengine -g audio /var/lib/dsd-engine/extension
install -d -o dsdengine -g audio -m 2775 /srv/dsd-engine /srv/dsd-engine/inbox /srv/dsd-engine/inbox/Imported

systemctl daemon-reload
systemctl enable dsd-engine.service roon-extension-dsd-engine.service >/dev/null 2>&1 || true

# Engine restart: wait for idle unless forced.
if [ "${FORCE:-0}" != "1" ] && systemctl is-active --quiet dsd-engine; then
  echo "waiting for the engine to go idle (max 90 s; --force to skip)..."
  for i in $(seq 1 90); do
    state=$(echo '{"cmd":"status"}' | timeout 2 python3 -c "
import socket,sys,json
s=socket.socket(socket.AF_UNIX)
try:
    s.connect('/run/dsd-engine/control.sock'); s.sendall(sys.stdin.buffer.read()+b'\n')
    print(json.loads(s.makefile().readline())['status']['state'])
except Exception: print('unknown')
" 2>/dev/null || echo unknown)
    [ "$state" != "running" ] && break
    sleep 1
  done
  [ "${state:-idle}" = "running" ] && echo "still playing after 90 s; restarting anyway"
fi
systemctl restart dsd-engine.service
systemctl restart roon-extension-dsd-engine.service
sleep 3
systemctl is-active dsd-engine roon-extension-dsd-engine
systemctl --no-pager -l status dsd-engine.service | head -6
INSTALL

echo "=== done"
