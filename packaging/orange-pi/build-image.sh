#!/usr/bin/env bash
# Build a flashable Orange Pi Zero 3W image with the linXiv node built in.
#
#   packaging/orange-pi/build-image.sh
#
# Produces, in dist/orange-pi/:
#   linxiv-node-<version>-arm64.tar.gz       the node bundle (also the update
#                                            format: `linxiv-admin update`)
#   linxiv-orangepizero3w-<version>.img.xz   Armbian + the node, ready to flash
#   linxiv-orangepizero3w-<profile>-<version>.img.xz   the same, with a
#                                            handheld's keyboard (HANDHELD=)
#
# Steps: compile linxiv-headless + linxiv-cli with the repo Dockerfile's build
# stage, fetch and verify a pinned Armbian image, then remaster it in a
# privileged container (remaster.sh). Needs Docker and an arm64 host, or an
# x86 host with qemu-user-static registered in binfmt_misc for the chroot.
#
# Environment:
#   SKIP_BUILD=1       reuse the bundle already in dist/orange-pi/
#   ARMBIAN_URL, ARMBIAN_SHA256   override the pinned base image
#   LINXIV_OS_CACHE    where the base image is cached (~/.cache/linxiv-os)
#   HANDHELD=<profile> also set up a handheld's built-in keyboard: bunchiez40
#                      or handheld60 (a directory under handheld/; see
#                      handheld/README.md). Unset: the plain node image.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
out=$repo/dist/orange-pi
cache=${LINXIV_OS_CACHE:-$HOME/.cache/linxiv-os}

# Pinned so a rebuild starts from the same base image. Armbian's "latest" URL
# moves; the archive URL does not. (Packages apt adds on top, avahi and
# friends, come from the archive at build time and are not pinned.) Bump both together after checking the new image
# boots (docs/headless/orange-pi.md).
ARMBIAN_URL=${ARMBIAN_URL:-https://dl.armbian.com/orangepizero3w/archive/Armbian_26.11.3_Orangepizero3w_trixie_vendor_6.6.98_minimal.img.xz}
ARMBIAN_SHA256=${ARMBIAN_SHA256:-29a1cef22a0ccee24bfe1e466c7f1aef4b29e1910e99d32b35359ea27c230756}

log() { echo "[build-image] $*"; }
die() { echo "[build-image] $*" >&2; exit 1; }

command -v docker >/dev/null || die "docker is required"
HANDHELD=${HANDHELD:-}
if [ -n "$HANDHELD" ]; then
    case $HANDHELD in *[!a-z0-9-]*) die "HANDHELD must be a profile name such as bunchiez40" ;; esac
    [ -f "$here/handheld/$HANDHELD/$HANDHELD-keypad.dts" ] && [ -f "$here/handheld/$HANDHELD/keyd.conf" ] \
        || die "no handheld profile '$HANDHELD' (have: $(cd "$here/handheld" && ls -d */ | tr -d / | grep -vx kmod | xargs))"
fi
if [ "$(uname -m)" != aarch64 ] && [ ! -e /proc/sys/fs/binfmt_misc/qemu-aarch64 ]; then
    die "not an arm64 host and qemu-aarch64 binfmt is not registered (install qemu-user-static)"
fi

git -C "$repo" submodule status src-tauri/crates/p2p | grep -q '^-' \
    && die "src-tauri/crates/p2p is empty: git submodule update --init --recursive"

ver=$(grep -m1 '^version = ' "$repo/src-tauri/Cargo.toml" | cut -d'"' -f2)
ver=$ver-g$(git -C "$repo" rev-parse --short=8 HEAD)
# Everything that goes into the binaries; a dirty tree gets its own name so
# SKIP_BUILD=1 never reuses a bundle built from different sources.
git -C "$repo" diff --quiet HEAD -- src-tauri scripts Dockerfile || ver=$ver-dirty
name=linxiv-node-$ver
bundle=$out/$name-arm64.tar.gz
# The image also holds everything under packaging/orange-pi, so uncommitted
# (or new) files there make the image dirty even when the node isn't.
img_ver=$ver
case $ver in *-dirty) ;; *)
    [ -z "$(git -C "$repo" status --porcelain -- packaging/orange-pi)" ] || img_ver=$ver-dirty ;;
esac
image=$out/linxiv-orangepizero3w${HANDHELD:+-$HANDHELD}-$img_ver.img
mkdir -p "$out" "$cache"

# --- 1. the node bundle ------------------------------------------------------
if [ "${SKIP_BUILD:-}" = 1 ] && [ -f "$bundle" ]; then
    log "reusing $bundle"
else
    log "compiling $name (Dockerfile build stage, linux/arm64)"
    # The build stage's cargo cache mounts make rebuilds incremental.
    docker build --platform linux/arm64 --target build -t "linxiv-node-build:$ver" "$repo"
    stage=$(mktemp -d)
    trap 'rm -rf "$stage"' EXIT
    cid=$(docker create --platform linux/arm64 "linxiv-node-build:$ver")
    mkdir -p "$stage/$name/bin" "$stage/$name/lib"
    docker cp "$cid:/out/linxiv-headless" "$stage/$name/bin/"
    docker cp "$cid:/out/linxiv-cli" "$stage/$name/bin/"
    docker cp "$cid:/src/src-tauri/vendor/pdfium/lib/libpdfium.so" "$stage/$name/lib/"
    docker rm "$cid" >/dev/null
    echo "$ver" >"$stage/$name/VERSION"
    tar -C "$stage" --owner=0 --group=0 -czf "$bundle" "$name"
    log "bundle: $bundle"
fi

# --- 2. the base image -------------------------------------------------------
base=$cache/$(basename "$ARMBIAN_URL")
if ! echo "$ARMBIAN_SHA256  $base" | sha256sum -c --status 2>/dev/null; then
    log "downloading $(basename "$ARMBIAN_URL")"
    curl -fL --retry 3 -o "$base.part" "$ARMBIAN_URL"
    echo "$ARMBIAN_SHA256  $base.part" | sha256sum -c --status \
        || die "checksum mismatch for $ARMBIAN_URL (truncated download, or the pin is stale)"
    mv "$base.part" "$base"
fi

# --- 3. remaster -------------------------------------------------------------
# Privileged for loop devices and mounts. Runs the image's own arm64 apt and
# systemctl in a chroot, natively on an arm64 host.
log "remastering into $(basename "$image")"
rm -f "$image" "$image.xz"
docker run --rm --privileged --platform linux/arm64 \
    -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" -e HANDHELD="$HANDHELD" \
    -v "$here:/pkg:ro" -v "$cache:/cache:ro" -v "$out:/out" \
    debian:trixie /pkg/remaster.sh "/cache/$(basename "$base")" \
    "/out/$(basename "$bundle")" "/out/$(basename "$image")" "$img_ver"

log "compressing"
xz -T0 -f "$image"
(cd "$out" && sha256sum "$(basename "$image").xz" >"$(basename "$image").xz.sha256")
log "done: $image.xz"
log "flash and set it up: docs/headless/orange-pi-image.md"
