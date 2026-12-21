# Shared helpers for linxiv-admin, the login banner and the health check.
# Sourced by bash, not executed. Everything here runs as root: the API token
# lives in /etc/linxiv/node.env (0640 root:linxiv) and is never baked into the
# image.

LINXIV_ENV_FILE=/etc/linxiv/node.env
LINXIV_DATA_DIR=/var/lib/linxiv
LINXIV_OPT=/opt/linxiv
LINXIV_PORT=8000
LINXIV_LOCAL=http://127.0.0.1:$LINXIV_PORT
# Held (flock) by anything that stops the node or swaps its files, so the
# health check never restarts it in the middle.
LINXIV_LOCK=/run/linxiv-admin.lock

# Prints the value of KEY from node.env without sourcing it (the file is
# user-editable; reading it as data keeps a stray `$(...)` from running).
linxiv_env_get() {
    [ -r "$LINXIV_ENV_FILE" ] || return 1
    sed -n "s/^$1=//p" "$LINXIV_ENV_FILE" | tail -n1 | sed -e "s/^['\"]//" -e "s/['\"]\$//"
}

# Removes KEY lines from node.env in place, keeping its owner and mode.
linxiv_env_unset() {
    [ -f "$LINXIV_ENV_FILE" ] || return 0
    sed -i "/^$1=/d" "$LINXIV_ENV_FILE"
}

linxiv_token() {
    local t
    t=$(linxiv_env_get LINXIV_API_TOKEN) && [ -n "$t" ] && echo "$t"
}

# curl against the local node with the bearer token. Extra args pass through.
# The header goes in through a curl config on a file descriptor, not argv:
# argv is world-readable in /proc and this runs every 30s. --max-time keeps
# the login banner from hanging on a wedged node.
linxiv_api() {
    local path=$1 token
    shift
    token=$(linxiv_token) || return 1
    curl -sf --max-time "${LINXIV_API_TIMEOUT:-5}" \
        -K <(printf 'header = "Authorization: Bearer %s"\n' "$token") \
        "$@" "$LINXIV_LOCAL$path"
}

# JSON request; the body is read from stdin (also kept off argv, since a
# relay token can be in it).
linxiv_api_json() {
    local path=$1 method=$2
    linxiv_api "$path" -X "$method" -H 'Content-Type: application/json' --data-binary @-
}

# The name avahi actually holds. Two boards from one image would both want
# `linxiv`, and avahi renames the second to `linxiv-2`; its process title says
# which one it got.
linxiv_mdns_name() {
    local p t
    for p in $(pgrep -x avahi-daemon 2>/dev/null); do
        t=$(tr '\0' ' ' <"/proc/$p/cmdline" 2>/dev/null)
        case $t in *"running ["*"]"*) t=${t#*running [}; echo "${t%%]*}"; return ;; esac
    done
    echo "$(hostname).local"
}

# LAN IPv4 addresses, one per line, skipping loopback and container bridges.
linxiv_lan_ips() {
    ip -4 -o addr show scope global 2>/dev/null \
        | awk '$2 !~ /^(docker|br-|veth|podman|virbr)/ {sub(/\/.*/, "", $4); print $4}'
}

linxiv_admin_urls() {
    echo "http://$(linxiv_mdns_name):$LINXIV_PORT/admin"
    linxiv_lan_ips | while read -r ip; do echo "http://$ip:$LINXIV_PORT/admin"; done
}

linxiv_current_release() { basename "$(readlink -f "$LINXIV_OPT/current")"; }

# A DB snapshot, taken through the running node's own connection: the library
# is single-writer, so a second process must not open papers.db. Prints the
# snapshot path on success.
linxiv_snapshot() {
    local label=$1 dest
    dest="$LINXIV_DATA_DIR/backups/$label-$(date +%F-%H%M%S).db"
    install -d -o linxiv -g linxiv -m 0750 "$LINXIV_DATA_DIR/backups"
    jq -nc --arg p "$dest" '{dest_path: $p}' \
        | LINXIV_API_TIMEOUT=600 linxiv_api_json /api/storage/backup POST >/dev/null || return 1
    [ -s "$dest" ] || return 1
    echo "$dest"
}

# Waits up to $1 seconds for /api/status to answer.
linxiv_wait_healthy() {
    local deadline=$((SECONDS + ${1:-300}))
    while [ "$SECONDS" -lt "$deadline" ]; do
        linxiv_api /api/status >/dev/null 2>&1 && return 0
        sleep 3
    done
    return 1
}
