#!/usr/bin/env bash
# Runs inside a privileged debian:trixie container (see build-image.sh):
# unpacks the stock Armbian image, grows its root filesystem, and installs the
# linXiv node and its admin tooling into it.
#
#   remaster.sh <armbian.img.xz> <linxiv-node-*.tar.gz> <out.img> <version>
#
# Touches only the image file. Partitions are reached through loop devices with
# an offset, because a container has no udev to create /dev/loopNp1.
set -euo pipefail

src=$1 bundle=$2 img=$3 ver=$4
pkg=/pkg
R=/mnt/root
GROW_MB=${GROW_MB:-768} # headroom for the node, avahi, and a couple of updates
NODE_HOSTNAME=${NODE_HOSTNAME:-linxiv}
# A handheld profile (handheld/<name>/, see handheld/README.md), or empty for
# the plain node image. build-image.sh has already checked the name.
HANDHELD=${HANDHELD:-}

log() { echo "[remaster] $*"; }
die() { echo "[remaster] $*" >&2; exit 1; }

apt-get -qq update >/dev/null
DEBIAN_FRONTEND=noninteractive apt-get -qq install -y --no-install-recommends \
    fdisk e2fsprogs xz-utils ${HANDHELD:+device-tree-compiler cpp} >/dev/null

log "unpacking $(basename "$src")"
xz -dc -T0 "$src" >"$img"

# Armbian ships one ext4 root partition, sized to its contents (~90% full).
# The card gets resized on first boot anyway; this is room to install into.
truncate -s "+${GROW_MB}M" "$img"
echo ', +' | sfdisk --quiet --no-reread --no-tell-kernel -N 1 "$img"
read -r start size < <(sfdisk -d "$img" \
    | sed -n 's/.*start= *\([0-9]*\), *size= *\([0-9]*\).*/\1 \2/p')
# A container's /dev is a snapshot from when it started, so a loop device the
# kernel allocated afterwards (all earlier ones busy) has no node here yet.
# When the device node is missing, losetup prints "/dev/loopN (lost)".
loop=$(losetup -f | awk '{print $1}')
[ -e "$loop" ] || mknod "$loop" b 7 "${loop#/dev/loop}"
losetup -o $((start * 512)) --sizelimit $((size * 512)) "$loop" "$img"

# PIDs of processes whose root is the image (chrooted into it). Any of them
# keeps the bind-mounted /dev busy, so `umount -R` fails.
chroot_pids() {
    local l
    for l in /proc/[0-9]*/root; do
        if [ "$(readlink "$l" 2>/dev/null)" = "$R" ]; then l=${l#/proc/}; echo "${l%/root}"; fi
    done
}
# Waits a few seconds for those to exit on their own, then stops them.
stop_chroot_pids() {
    local i p pids
    for i in 1 2 3 4 5; do
        pids=$(chroot_pids)
        [ -n "$pids" ] || return 0
        sleep 1
    done
    for p in $pids; do log "stopping $p left running in the image: $(tr '\0' ' ' <"/proc/$p/cmdline" 2>/dev/null)"; done
    kill $pids 2>/dev/null || true
    sleep 1
    pids=$(chroot_pids)
    [ -z "$pids" ] || kill -9 $pids 2>/dev/null || true
}

cleanup() {
    rm -f "$R/usr/sbin/policy-rc.d" 2>/dev/null || true
    stop_chroot_pids 2>/dev/null || true
    umount -R "$R" 2>/dev/null || true
    losetup -d "$loop" 2>/dev/null || true
}
trap cleanup EXIT

e2fsck -pf "$loop" || [ $? -le 1 ] # 1 = errors corrected
resize2fs "$loop" >/dev/null
mkdir -p "$R"
mount "$loop" "$R"
for d in dev dev/pts proc sys; do mount --bind "/$d" "$R/$d"; done
# /etc/resolv.conf in the image links to systemd-resolved's stub under /run;
# a tmpfs /run with the container's resolver behind that path lets apt resolve
# without editing the image's own file.
mount -t tmpfs tmpfs "$R/run"
mkdir -p "$R/run/systemd/resolve"
cp /etc/resolv.conf "$R/run/systemd/resolve/stub-resolv.conf"
# Keep package postinsts from starting services inside the chroot.
printf '#!/bin/sh\nexit 101\n' >"$R/usr/sbin/policy-rc.d"
chmod 755 "$R/usr/sbin/policy-rc.d"

log "installing packages"
chroot "$R" apt-get -qq update
chroot "$R" env DEBIAN_FRONTEND=noninteractive apt-get -qq install -y --no-install-recommends \
    avahi-daemon whiptail curl jq ca-certificates ${HANDHELD:+keyd dkms}
chroot "$R" apt-get clean
rm -rf "$R"/var/lib/apt/lists/* # ~50 MB, refetched by the next `apt update`

log "installing linXiv $ver"
chroot "$R" getent passwd linxiv >/dev/null || chroot "$R" useradd --system \
    --home-dir /var/lib/linxiv --no-create-home --shell /usr/sbin/nologin linxiv
# Overlay files arrive owned by the host user; extract as root:root, and leave
# existing directories' owners and modes alone.
tar -C "$pkg/rootfs" -cf - . | tar -C "$R" -xf - --no-same-owner --no-overwrite-dir
install -D -m 644 "$pkg/README.md" "$R/usr/share/doc/linxiv/README.md"

# The whole listing is read (no `| head`): under pipefail an early close
# kills the script with SIGPIPE. Checked before anything is unpacked.
release=$(tar -tzf "$bundle" | cut -d/ -f1 | sort -u)
[ -n "$release" ] && [ "$(wc -l <<<"$release")" = 1 ] \
    && grep -qE '^linxiv-node-[A-Za-z0-9._+-]+$' <<<"$release" \
    || { echo "[remaster] bundle must hold one linxiv-node-<version>/ dir" >&2; exit 1; }
mkdir -p "$R/opt/linxiv/releases"
tar -xzf "$bundle" -C "$R/opt/linxiv/releases" --no-same-owner --no-same-permissions
chmod -R u=rwX,go=rX "$R/opt/linxiv/releases/$release"
chmod 0755 "$R/opt/linxiv/releases/$release"/bin/*
ln -sfn "/opt/linxiv/releases/$release" "$R/opt/linxiv/current"
echo "$ver" >"$R/etc/linxiv-release"

# A missing shared library would only show up as a crash loop on the board.
if chroot "$R" ldd /opt/linxiv/current/bin/linxiv-headless | grep 'not found'; then
    echo "[remaster] linxiv-headless has unresolved libraries in this image" >&2
    exit 1
fi

# First login: the linXiv setup on the console instead of Armbian's
# questions (zz-linxiv-admin.sh). Armbian's stock image ships an empty
# /root/.not_logged_in_yet, which would start its own interactive setup;
# without it, Armbian's setup runs only when someone drops a preset there,
# and the linXiv setup then stands down.
rm -f "$R/root/.not_logged_in_yet"
touch "$R/etc/linxiv-setup-pending"
# Headless: `ssh setup@linxiv.local`, password linxiv, runs the same setup
# (sshd_config.d/20-linxiv-setup.conf, sudoers.d/linxiv-setup). A system
# account (uid under 1000), so the setup doesn't mistake it for a person's.
chroot "$R" getent passwd setup >/dev/null || chroot "$R" useradd --system \
    --no-create-home --home-dir / --shell /bin/sh \
    --comment "linXiv first-boot setup over SSH" setup
echo 'setup:linxiv' | chroot "$R" chpasswd
chmod 0440 "$R/etc/sudoers.d/linxiv-setup"
chroot "$R" visudo -cq -f /etc/sudoers.d/linxiv-setup \
    || { echo "[remaster] sudoers.d/linxiv-setup doesn't parse" >&2; exit 1; }
# `help` at the shell lists linxiv-admin (bash-help.sh).
grep -q linxiv/bash-help.sh "$R/etc/bash.bashrc" \
    || printf '\n# linXiv: `help` lists the node admin commands\n[ -r /usr/local/lib/linxiv/bash-help.sh ] && . /usr/local/lib/linxiv/bash-help.sh\n' >>"$R/etc/bash.bashrc"

# --- handheld keyboard (HANDHELD=<profile>; handheld/README.md) --------------
# The key matrix is wired to the GPIO header: a device-tree overlay describes
# it, matrix_keypad scans it, keyd adds the layers. The vendor kernel lacks
# matrix_keypad, matrix-keymap and uinput (keyd's output), so DKMS builds them
# against the headers the image already carries, and again for each new kernel.
if [ -n "$HANDHELD" ]; then
    hh=$pkg/handheld
    prof=$hh/$HANDHELD
    overlay=$HANDHELD-keypad
    kmod=linxiv-handheld-keys/$(sed -n 's/^PACKAGE_VERSION="\(.*\)"/\1/p' "$hh/kmod/dkms.conf")
    kver=$(readlink "$R/boot/Image") && kver=${kver#vmlinuz-}
    headers=$(chroot "$R" readlink -f "/lib/modules/$kver/build")
    [ -f "$R$headers/Makefile" ] || die "no kernel headers for $kver in the image"
    log "handheld $HANDHELD: modules for $kver"

    rm -rf "$R/usr/src/${kmod/\//-}"
    cp -r "$hh/kmod" "$R/usr/src/${kmod/\//-}"
    chroot "$R" dkms add "$kmod" >/dev/null
    # --verbose also turns off dkms's progress dots, a `while sleep 3` loop it
    # kills when the build ends but whose last `sleep` outlives it and would
    # still hold the chroot's /dev when it is unmounted.
    chroot "$R" dkms install --verbose "$kmod" -k "$kver" >"$R/tmp/dkms-install.log" 2>&1 \
        || { tail -n 40 "$R/tmp/dkms-install.log" >&2; die "dkms could not build $kmod for $kver"; }
    rm -f "$R/tmp/dkms-install.log"
    for m in matrix-keymap matrix_keypad uinput; do
        chroot "$R" modinfo -k "$kver" -F vermagic "$m" | grep -q "^$kver " \
            || die "module $m was not installed for $kver"
    done
    # keyd opens /dev/uinput when it starts; load the module before it.
    echo uinput >"$R/etc/modules-load.d/linxiv-handheld.conf"

    # The overlay, compiled the way armbian-add-overlay does it (cpp for the
    # #include <dt-bindings/...> lines, then dtc -@), into /boot/overlay-user.
    log "handheld $HANDHELD: overlay $overlay, TWI0"
    work=$(mktemp -d)
    cpp -nostdinc -undef -D__DTS__ -x assembler-with-cpp -I "$prof" \
        -I "$R$headers/scripts/dtc/include-prefixes" -I "$R$headers/include" \
        -o "$work/$overlay.pp.dts" "$prof/$overlay.dts"
    dtc -@ -q -I dts -O dtb -o "$work/$overlay.dtbo" "$work/$overlay.pp.dts"
    install -D -m 644 "$work/$overlay.dtbo" "$R/boot/overlay-user/$overlay.dtbo"
    # Adds a word to a space-separated armbianEnv.txt list (overlays=,
    # user_overlays=), creating the line if needed.
    env=$R/boot/armbianEnv.txt
    env_add() {
        if ! grep -q "^$1=" "$env"; then
            [ -z "$(tail -c1 "$env")" ] || echo >>"$env"
            echo "$1=$2" >>"$env"
        elif ! grep -qE "^$1=(.*[[:space:]])?$2([[:space:]]|$)" "$env"; then
            sed -i -E "/^$1=/ { s/=[[:space:]]*$/=$2/; t; s/$/ $2/ }" "$env"
        fi
    }
    env_add overlays i2c0 # TWI0, header pins 3/5: both boards put I2C parts there
    env_add user_overlays "$overlay"
    # U-Boot drops every overlay if one fails to apply, keyboard included, so
    # check now that both apply to the board's device tree the same way.
    fdtfile=$(sed -n 's/^fdtfile=//p' "$env")
    prefix=$(sed -n 's/^overlay_prefix=//p' "$env" | awk '{print $1}')
    fdtoverlay -i "$R/boot/dtb/$fdtfile" -o "$work/merged.dtb" \
        "$R/boot/dtb/allwinner/overlay/$prefix-i2c0.dtbo" "$R/boot/overlay-user/$overlay.dtbo" \
        || die "the overlays don't apply to $fdtfile"
    dtc -q -I dtb -O dts -o "$work/merged.dts" "$work/merged.dtb"
    grep -q '"gpio-matrix-keypad"' "$work/merged.dts" \
        || die "the merged device tree has no gpio-matrix-keypad node"
    [ "$(fdtget "$work/merged.dtb" "$(fdtget "$work/merged.dtb" /__symbols__ twi0)" status)" = okay ] \
        || die "TWI0 is not enabled in the merged device tree"
    rm -rf "$work"

    # Debian names the keyd command keyd.rvaiya; the unit and /etc/keyd are
    # upstream's. Its 2.5.0 has no `keyd check`, so the config is only parsed
    # when the daemon starts on the board.
    log "handheld $HANDHELD: keyd layers"
    install -D -m 644 "$prof/keyd.conf" "$R/etc/keyd/$HANDHELD.conf"
    chroot "$R" systemctl enable keyd.service

    # The overlay and keyd.conf are GPL-3.0: their source goes with the image.
    # (The driver sources stay in /usr/src for DKMS.)
    d=$R/usr/share/doc/linxiv/handheld
    install -D -m 644 -t "$d" "$hh/README.md" "$hh/COPYING.GPL-3.0" "$prof/$overlay.dts" "$prof/keyd.conf"
fi

log "hostname $NODE_HOSTNAME, enabling units"
echo "$NODE_HOSTNAME" >"$R/etc/hostname"
sed -i "s/\borangepizero3w\b/$NODE_HOSTNAME/g" "$R/etc/hosts"
chroot "$R" systemctl enable linxiv-firstboot.service linxiv.service \
    linxiv-health.timer avahi-daemon.service

rm -f "$R/usr/sbin/policy-rc.d"
stop_chroot_pids
umount -R "$R"
e2fsck -pf "$loop" || [ $? -le 1 ]
losetup -d "$loop"
trap - EXIT
chown "${HOST_UID:-0}:${HOST_GID:-0}" "$img"
log "wrote $img"
