#!/usr/bin/env bash
# Deploy the DSD Roon processor to the Roon server.
# Usage: deploy/deploy.sh [host]   (default host: roon)
set -euo pipefail

HOST="${1:-roon}"
SRC_DIR="$(cd "$(dirname "$0")/.." && pwd)"
REMOTE_DIR="dsd-roon-processor"

echo "=== rsync sources to $HOST:$REMOTE_DIR"
rsync -a --delete \
  --exclude target --exclude .venv --exclude .git --exclude node_modules \
  "$SRC_DIR/" "$HOST:$REMOTE_DIR/"

echo "=== build on the server (znver4)"
ssh "$HOST" "source ~/.cargo/env && cd $REMOTE_DIR && \
  RUSTFLAGS='-C target-cpu=znver4' cargo build --release -p engine -p dsd-tool && \
  RUSTFLAGS='-C target-cpu=znver4' cargo test --release -p dsp-core 2>&1 | tail -3"

echo "=== install"
ssh "$HOST" "cd $REMOTE_DIR && sudo -n bash -s" <<'INSTALL'
set -euo pipefail
install -d /opt/dsd-engine/bin /etc/dsd-engine/modulators /etc/dsd-engine/filters
install -m755 target/release/dsd-engine target/release/dsd-tool deploy/soak.py /opt/dsd-engine/bin/
install -m644 modulators/*.toml /etc/dsd-engine/modulators/
# Never overwrite an existing config.
if [ ! -f /etc/dsd-engine/engine.toml ]; then
  install -m644 deploy/engine.toml /etc/dsd-engine/engine.toml
fi
install -m644 deploy/dsd-engine.service /etc/systemd/system/dsd-engine.service
chown -R dsdengine:audio /etc/dsd-engine
systemctl daemon-reload
systemctl enable dsd-engine.service >/dev/null 2>&1 || true
systemctl restart dsd-engine.service
sleep 2
systemctl --no-pager -l status dsd-engine.service | head -12
INSTALL

echo "=== done"
