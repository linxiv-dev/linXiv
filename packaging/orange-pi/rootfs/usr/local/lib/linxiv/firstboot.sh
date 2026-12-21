#!/usr/bin/env bash
# One-time node setup, run by linxiv-firstboot.service before the node starts.
#
# Generates this board's secrets. The image ships without them on purpose:
# every card flashed from it would otherwise share one API token and one p2p
# key-store passphrase.
#
# Optional preset: drop a `linxiv.env` in /boot on the card before first boot
# (same partition as the root filesystem on Armbian) to seed the relay or the
# listen address. Only the keys below are read, and the file is deleted after.
set -euo pipefail

ENV_FILE=/etc/linxiv/node.env
PRESET=/boot/linxiv.env
PRESET_KEYS='LINXIV_P2P_RELAY_URL|LINXIV_P2P_RELAY_TOKEN|LINXIV_HTTP_ADDR|LINXIV_PDF_RATE_BPS'

# openssl reads getrandom(), which blocks until the kernel pool is seeded, so
# an early-boot token is never predictable. A short value is a hard failure,
# not a written-but-empty file: the node fails closed on an empty token, and a
# non-empty node.env is never regenerated.
rand_hex() {
    local v
    v=$(openssl rand -hex "$1") && [ ${#v} -eq $(($1 * 2)) ] || {
        echo "linxiv-firstboot: could not generate $1 random bytes" >&2
        exit 1
    }
    echo "$v"
}

if [ ! -s "$ENV_FILE" ]; then
    install -d -m 0750 -o root -g linxiv /etc/linxiv
    token=$(rand_hex 32)
    pass=$(rand_hex 24)
    umask 027
    tmp=$(mktemp /etc/linxiv/.node.env.XXXXXX)
    {
        echo "# Generated on first boot by linxiv-firstboot. Back this file up:"
        echo "# losing LINXIV_P2P_PASSPHRASE makes the p2p key store unreadable,"
        echo "# which resets the node's identity and its Node Address."
        echo "LINXIV_API_TOKEN=$token"
        echo "LINXIV_P2P_PASSPHRASE=$pass"
    } >"$tmp"
    chown root:linxiv "$tmp"
    chmod 0640 "$tmp"
    mv "$tmp" "$ENV_FILE"
    echo "linxiv-firstboot: generated $ENV_FILE"
fi

if [ -f "$PRESET" ]; then
    grep -E "^($PRESET_KEYS)=" "$PRESET" >>"$ENV_FILE" || true
    rm -f "$PRESET"
    echo "linxiv-firstboot: applied and removed $PRESET"
fi

install -d -m 0750 -o linxiv -g linxiv /var/lib/linxiv /var/lib/linxiv/backups
