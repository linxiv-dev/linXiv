#!/usr/bin/env bash
# Restarts a node that is running but not answering, run every 30s by
# linxiv-health.timer.
#
# Restart=always only reacts to the process exiting. The failure an SBC
# actually hits is a node that is alive and wedged (IO stall on the SD card,
# thermal throttle, a stuck worker), which keeps the process up forever. This is
# the native-systemd equivalent of the Pi unit's HealthOnFailure=kill: three
# failed probes in a row, then a restart.
set -uo pipefail
. /usr/local/lib/linxiv/common.sh

RETRIES=3
START_PERIOD=90 # first boot runs migrations; don't count those as failures
STATE=/run/linxiv-health/fails

# linxiv-admin holds this lock while it stops the node or swaps its files
# (update, rollback, database restore); restarting it then would reopen a
# half-replaced database. Skip this round instead of waiting.
exec 9>"$LINXIV_LOCK"
flock -n 9 || exit 0

if ! systemctl -q is-active linxiv.service; then
    rm -f "$STATE" # stopped or restarting: not ours, and start counting afresh
    exit 0
fi

since_us=$(systemctl show -p ActiveEnterTimestampMonotonic --value linxiv.service)
now_us=$(($(cut -d' ' -f1 /proc/uptime | tr -d .) * 10000))
if [ $(((now_us - since_us) / 1000000)) -lt "$START_PERIOD" ]; then
    rm -f "$STATE" # a fresh start, by whatever route, resets the count
    exit 0
fi

# One row, not the library: a bare /api/papers lists every paper, which on a
# big library outlasts the timeout and would restart a healthy node. It still
# runs a real query, so a broken database fails the probe (/api/status
# swallows DB errors into null counts).
if linxiv_api '/api/papers?limit=1' >/dev/null; then
    rm -f "$STATE"
    exit 0
fi

fails=$(($(cat "$STATE" 2>/dev/null || echo 0) + 1))
mkdir -p "${STATE%/*}"
echo "$fails" >"$STATE"
echo "linxiv-health: probe failed ($fails/$RETRIES)"
if [ "$fails" -ge "$RETRIES" ]; then
    rm -f "$STATE"
    echo "linxiv-health: node unresponsive, restarting linxiv.service"
    systemctl restart linxiv.service
fi
