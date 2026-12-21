#!/usr/bin/env bash
# Build the dsd-engine .deb for Ubuntu.
#
#   packaging/build-deb.sh [--arch amd64|arm64] [--install-build-deps] [--skip-tests]
#
# Runs on Ubuntu (a 22.04 container gives a package that installs on 22.04,
# 24.04 and 26.04). amd64 is compiled for the portable x86-64-v2 baseline:
# the engine picks AVX-512 kernels / FMA code paths at runtime (cpu_dispatch).
# arm64 is cross-compiled for generic armv8-a (NEON is baseline).
#
# The package bundles its own Node.js runtime (packaging/node.env pins the
# version and checksums) and the extension's node_modules (npm ci from the
# committed package-lock.json).
#
# Env: DSD_ENGINE_BUILD stamps the engine version with a git sha when the
# tree has no .git (build-on-server.sh passes it).
set -euo pipefail
# Failures inside $(...) must abort the build too (bash drops set -e in
# command substitution otherwise — the Node checksum gate relies on this).
shopt -s inherit_errexit

cd "$(dirname "$0")/.."
ROOT="$(pwd)"
HOST_DEB_ARCH="$(dpkg --print-architecture 2>/dev/null || echo amd64)"
ARCH="$HOST_DEB_ARCH"
INSTALL_DEPS=0
SKIP_TESTS=0

while [ $# -gt 0 ]; do
    case "$1" in
        --arch) ARCH="${2:?}"; shift ;;
        --arch=*) ARCH="${1#--arch=}" ;;
        --install-build-deps) INSTALL_DEPS=1 ;;
        --skip-tests) SKIP_TESTS=1 ;;
        *) echo "unknown argument $1" >&2; exit 2 ;;
    esac
    shift
done

case "$ARCH" in
    amd64)
        TRIPLE=x86_64-unknown-linux-gnu
        RUSTFLAGS_ARCH="-C target-cpu=x86-64-v2"
        CROSS_PREFIX=""
        NODE_ARCH=x64
        ;;
    arm64)
        TRIPLE=aarch64-unknown-linux-gnu
        RUSTFLAGS_ARCH=""   # generic armv8-a baseline
        CROSS_PREFIX="aarch64-linux-gnu-"
        NODE_ARCH=arm64
        ;;
    *) echo "unsupported --arch $ARCH (amd64 or arm64)" >&2; exit 2 ;;
esac
CROSS=0
[ "$ARCH" != "$HOST_DEB_ARCH" ] && CROSS=1

# ------------------------------------------------------------- build deps
if [ "$INSTALL_DEPS" = 1 ]; then
    echo "=== apt build dependencies"
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -q
    apt-get install -y -q --no-install-recommends \
        build-essential pkg-config libasound2-dev curl ca-certificates git \
        xz-utils dpkg-dev
    if [ "$ARCH" = arm64 ] && [ "$CROSS" = 1 ]; then
        dpkg --add-architecture arm64
        # Ubuntu serves arm64 from ports.ubuntu.com; pin the existing lists
        # to amd64 and add ports for arm64.
        . /etc/os-release
        if ! grep -rqs "ports.ubuntu.com" /etc/apt/sources.list /etc/apt/sources.list.d/ 2>/dev/null; then
            if [ -f /etc/apt/sources.list.d/ubuntu.sources ]; then
                sed -i 's/^Types: deb$/Types: deb\nArchitectures: amd64/' /etc/apt/sources.list.d/ubuntu.sources
            fi
            [ -f /etc/apt/sources.list ] && sed -i 's/^deb /deb [arch=amd64] /' /etc/apt/sources.list
            cat > /etc/apt/sources.list.d/arm64-ports.list <<EOF
deb [arch=arm64] http://ports.ubuntu.com/ubuntu-ports ${UBUNTU_CODENAME} main universe
deb [arch=arm64] http://ports.ubuntu.com/ubuntu-ports ${UBUNTU_CODENAME}-updates main universe
deb [arch=arm64] http://ports.ubuntu.com/ubuntu-ports ${UBUNTU_CODENAME}-security main universe
EOF
        fi
        apt-get update -q
        # The runtime libs (:arm64) let dpkg-shlibdeps compute the foreign
        # package's Depends (the bundled node needs libatomic/libstdc++).
        apt-get install -y -q --no-install-recommends \
            gcc-aarch64-linux-gnu libc6-dev-arm64-cross libasound2-dev:arm64 \
            libstdc++6:arm64 libatomic1:arm64 libgcc-s1:arm64
    fi
fi

for tool in cargo curl xz dpkg-deb; do
    command -v "$tool" >/dev/null || { echo "$tool missing (try --install-build-deps)" >&2; exit 1; }
done
if [ "$CROSS" = 1 ] && ! rustup target list --installed 2>/dev/null | grep -q "^$TRIPLE$"; then
    rustup target add "$TRIPLE"
fi

# ------------------------------------------------------------ identifiers
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
DEB_VERSION="${VERSION//-/\~}"   # 0.5.0-beta.1 -> 0.5.0~beta.1
BUILD="${DSD_ENGINE_BUILD:-}"
if [ -z "$BUILD" ] && git -C "$ROOT" rev-parse --short=7 HEAD >/dev/null 2>&1; then
    BUILD="$(git -C "$ROOT" rev-parse --short=7 HEAD)"
    [ -n "$(git -C "$ROOT" status --porcelain 2>/dev/null)" ] && BUILD="$BUILD-dirty"
fi
echo "=== dsd-engine $VERSION (deb $DEB_VERSION, build ${BUILD:-unknown}, $ARCH$([ "$CROSS" = 1 ] && echo ", cross"))"

# -------------------------------------------------------------- Rust build
TARGET_DIR="$ROOT/target-deb"
export CARGO_TARGET_DIR="$TARGET_DIR"
export DSD_ENGINE_BUILD="$BUILD"
if [ "$CROSS" = 1 ]; then
    export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="${CROSS_PREFIX}gcc"
    export PKG_CONFIG_ALLOW_CROSS=1
    export PKG_CONFIG_PATH="/usr/lib/aarch64-linux-gnu/pkgconfig:/usr/share/pkgconfig"
fi
echo "=== cargo build --locked --release ($TRIPLE)"
RUSTFLAGS="$RUSTFLAGS_ARCH" cargo build --locked --release --target "$TRIPLE" -p engine -p dsd-tool

# amd64 also carries a znver4-native build: the benchmark gate measured the
# portable build within 93-100% of native on Zen 4, and the launcher
# (packaging/dsd-launch) closes that gap on AMD Zen 4/5 machines.
if [ "$ARCH" = amd64 ]; then
    echo "=== cargo build --locked --release (znver4 variant)"
    RUSTFLAGS="-C target-cpu=znver4" CARGO_TARGET_DIR="$TARGET_DIR-znver4" \
        cargo build --locked --release --target "$TRIPLE" -p engine -p dsd-tool
fi

if [ "$SKIP_TESTS" = 0 ]; then
    if [ "$CROSS" = 0 ]; then
        echo "=== cargo test --locked --release (dsp-core, engine)"
        RUSTFLAGS="$RUSTFLAGS_ARCH" cargo test --locked --release --target "$TRIPLE" -p dsp-core -p engine 2>&1 | tail -4
    else
        echo "=== cargo tests skipped (cross build; CI runs them under QEMU)"
    fi
fi

BIN_DIR="$TARGET_DIR/$TRIPLE/release"

# ------------------------------------------------------------ Node runtime
# shellcheck source=packaging/node.env
. packaging/node.env
CACHE="$ROOT/packaging/.cache"
mkdir -p "$CACHE"
fetch_node() { # fetch_node <node-arch> <sha256> -> unpacked dir path (stdout)
    local narch="$1" sha="$2"
    local tar="$CACHE/node-v$NODE_VERSION-linux-$narch.tar.xz"
    local dir="$CACHE/node-v$NODE_VERSION-linux-$narch"
    if [ ! -f "$tar" ] || ! echo "$sha  $tar" | sha256sum -c --quiet - 2>/dev/null; then
        echo "downloading node v$NODE_VERSION ($narch)..." >&2
        curl -fsSL -o "$tar" "https://nodejs.org/dist/v$NODE_VERSION/node-v$NODE_VERSION-linux-$narch.tar.xz"
    fi
    # The checksum gates every extraction; a mismatch aborts the build
    # (inherit_errexit carries the failure out of the $(...) call site).
    if ! echo "$sha  $tar" | sha256sum -c --quiet -; then
        echo "ERROR: node tarball checksum mismatch: $tar" >&2
        rm -f "$tar"
        return 1
    fi
    if [ ! -x "$dir/bin/node" ]; then
        rm -rf "$dir"
        tar -C "$CACHE" -xJf "$tar"
    fi
    echo "$dir"
}
case "$NODE_ARCH" in
    x64) NODE_PKG_DIR="$(fetch_node x64 "$NODE_SHA256_X64")" ;;
    arm64) NODE_PKG_DIR="$(fetch_node arm64 "$NODE_SHA256_ARM64")" ;;
esac
# npm needs a runnable node: use the host-arch runtime for the install step.
case "$HOST_DEB_ARCH" in
    arm64) HOST_NODE_DIR="$(fetch_node arm64 "$NODE_SHA256_ARM64")" ;;
    *) HOST_NODE_DIR="$(fetch_node x64 "$NODE_SHA256_X64")" ;;
esac
export PATH="$HOST_NODE_DIR/bin:$PATH"
echo "=== node $(node --version) / npm $(npm --version) (host runtime for npm ci)"

# ------------------------------------------------------- staging directory
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
OPT="$STAGE/opt/dsd-engine"
install -d "$OPT/bin" "$OPT/share/modulators" "$OPT/share/samba" "$OPT/extension" \
    "$STAGE/usr/lib/systemd/system" "$STAGE/usr/lib/modules-load.d" \
    "$STAGE/usr/lib/modprobe.d" "$STAGE/usr/lib/udev/rules.d" \
    "$STAGE/usr/bin" "$STAGE/usr/sbin" "$STAGE/usr/share/doc/dsd-engine" \
    "$STAGE/DEBIAN"

install -m755 "$BIN_DIR/dsd-engine" "$BIN_DIR/dsd-tool" "$OPT/bin/"
"${CROSS_PREFIX}strip" --strip-debug "$OPT/bin/dsd-engine" "$OPT/bin/dsd-tool"
if [ "$ARCH" = amd64 ]; then
    install -d "$OPT/bin/znver4"
    install -m755 "$TARGET_DIR-znver4/$TRIPLE/release/dsd-engine" \
        "$TARGET_DIR-znver4/$TRIPLE/release/dsd-tool" "$OPT/bin/znver4/"
    strip --strip-debug "$OPT/bin/znver4/dsd-engine" "$OPT/bin/znver4/dsd-tool"
fi
install -m755 packaging/dsd-launch "$OPT/bin/dsd-engine-launch"
install -m755 packaging/dsd-launch "$OPT/bin/dsd-tool-launch"
install -m755 packaging/dsd-engine-setup deploy/ktimers-prio.sh "$OPT/bin/"
install -m755 deploy/soak.py "$OPT/bin/"
install -m644 modulators/*.toml "$OPT/share/modulators/"
install -m644 packaging/engine.toml.in "$OPT/share/"
install -m644 packaging/samba/dsd-engine.conf "$OPT/share/samba/"
install -m644 packaging/systemd/dsd-engine.service \
    packaging/systemd/roon-extension-dsd-engine.service "$STAGE/usr/lib/systemd/system/"
install -m644 packaging/modules-load.d/dsd-engine.conf "$STAGE/usr/lib/modules-load.d/dsd-engine.conf"
install -m644 packaging/modprobe.d/dsd-engine.conf "$STAGE/usr/lib/modprobe.d/dsd-engine.conf"
install -m644 packaging/udev/89-dsd-engine.rules "$STAGE/usr/lib/udev/rules.d/"
ln -s /opt/dsd-engine/bin/dsd-tool-launch "$STAGE/usr/bin/dsd-tool"
ln -s /opt/dsd-engine/bin/dsd-engine-setup "$STAGE/usr/sbin/dsd-engine-setup"
install -m644 packaging/debian/copyright "$STAGE/usr/share/doc/dsd-engine/copyright"
install -m644 README.md "$STAGE/usr/share/doc/dsd-engine/README.md"

# Bundled Node runtime (target architecture).
cp -a "$NODE_PKG_DIR" "$OPT/node"
rm -rf "$OPT/node/include" "$OPT/node/share/doc" "$OPT/node/lib/node_modules/npm/docs"

# Extension app + production node_modules from the lockfile.
install -m644 roon-extension/app.js \
    roon-extension/package.json roon-extension/package-lock.json "$OPT/extension/"
install -d "$OPT/extension/lib/formats"
install -m644 roon-extension/lib/*.js "$OPT/extension/lib/"
install -m644 roon-extension/lib/formats/*.js "$OPT/extension/lib/formats/"
echo "=== npm ci (extension dependencies)"
(cd "$OPT/extension" && npm ci --omit=dev --ignore-scripts --no-audit --no-fund --loglevel=error)

if [ "$SKIP_TESTS" = 0 ] && [ "$CROSS" = 0 ]; then
    echo "=== extension tests (node --test)"
    (cd "$ROOT/roon-extension" \
        && rm -rf node_modules && cp -a "$OPT/extension/node_modules" node_modules \
        && DSD_TOOL="$BIN_DIR/dsd-tool" node --test test/ 2>&1 | tail -4)
fi

# ------------------------------------------------------------ DEBIAN files
for script in postinst prerm postrm; do
    install -m755 "packaging/debian/$script" "$STAGE/DEBIAN/$script"
done

# Dependencies: dpkg-shlibdeps over our binaries and the bundled node when
# possible, a conservative manual list otherwise.
DEPS=""
if command -v dpkg-shlibdeps >/dev/null 2>&1; then
    SHD="$(mktemp -d)"
    mkdir -p "$SHD/debian"
    : > "$SHD/debian/control"
    if (cd "$SHD" && dpkg-shlibdeps --warnings=0 -O \
            -e"$OPT/bin/dsd-engine" -e"$OPT/bin/dsd-tool" -e"$OPT/node/bin/node" \
            2>/dev/null > shlibdeps.out); then
        DEPS="$(sed -n 's/^shlibs:Depends=//p' "$SHD/shlibdeps.out")"
    fi
    rm -rf "$SHD"
fi
if [ -z "$DEPS" ]; then
    echo "(dpkg-shlibdeps unavailable or failed; using the manual dependency list)"
    DEPS="libasound2t64 (>= 1.0.16) | libasound2 (>= 1.0.16), libc6 (>= 2.34), libstdc++6, libgcc-s1, libatomic1"
fi

INSTALLED_KB="$(du -ks "$STAGE" | cut -f1)"
cat > "$STAGE/DEBIAN/control" <<EOF
Package: dsd-engine
Version: $DEB_VERSION
Architecture: $ARCH
Maintainer: Kamil Tamiola <kamil@tamiola.com>
Section: sound
Priority: optional
Homepage: https://github.com/ktamiola/dsd-roon-processor
Installed-Size: $INSTALLED_KB
Depends: $DEPS, adduser, kmod, udev, procps, util-linux
Recommends: python3, alsa-utils
Suggests: samba, avahi-daemon
Description: Multi-core upsampling and room-correction engine for Roon
 Captures bit-perfect audio from an ALSA loopback fed by Roon, applies REW
 room correction (parametric EQ and/or FIR convolution) and upsamples in
 64-bit floats across CPU cores, then drives a USB DAC: high-rate PCM
 (352.8/384 kHz or 176.4/192 kHz) or the engine's own DSD64/DSD128 over DoP.
 DSD sources (DSD64..DSD512, native or DoP) are decoded on the fly. Includes
 a Roon extension with structured settings, a guided SMB import for REW
 correction profiles and performance/stability history. CPU-specific code
 paths (AMD Zen 4/5 AVX-512 kernels, AVX2+FMA, ARM NEON) are selected at
 runtime.
 .
 After installing, run: sudo dsd-engine-setup
EOF

mkdir -p "$ROOT/dist"
OUT="$ROOT/dist/dsd-engine_${DEB_VERSION}_${ARCH}.deb"
echo "=== dpkg-deb -> $OUT"
dpkg-deb --build --root-owner-group -Zxz "$STAGE" "$OUT" >/dev/null
(cd "$ROOT/dist" && sha256sum "$(basename "$OUT")" > "$(basename "$OUT").sha256")
dpkg-deb --info "$OUT" | sed -n '1,22p'
echo "=== done: $OUT"
