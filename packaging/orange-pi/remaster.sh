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

log() { echo "[remaster] $*"; }
die() { echo "[remaster] $*" >&2; exit 1; }

apt-get -qq update >/dev/null
DEBIAN_FRONTEND=noninteractive apt-get -qq install -y --no-install-recommends \
    fdisk e2fsprogs xz-utils >/dev/null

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
    avahi-daemon whiptail curl jq ca-certificates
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
