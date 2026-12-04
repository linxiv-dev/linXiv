# linxiv-admin: everything the web admin page does, from the shell. Sourced by
# /usr/local/bin/linxiv-admin (which provides die/say/ask_* and the API
# helpers from common.sh). Each cmd_* is a subcommand and a menu entry.

# The settings the admin page exposes (headless_admin.html SETTING_FIELDS),
# with how each is stored. `env` and `secret` keys go through PATCH /api/env;
# `password` and `secret` are write-only: GET never shows their value.
LINXIV_SETTINGS=(
    p2p_relay_url:text
    p2p_relay_auth_token:password
    p2p_relay_only:bool
    full_text_worker_enabled:bool
    pdf_import_verify_identity_enabled:bool
    pdf_save_limit_mb:number
    rss_cache_retention_days:number
    home_feed_url:text
    CROSSREF_MAILTO:env
    OPENALEX_MAILTO:env
    ARXIV_MAILTO:env
    GEMINI_API_KEY:secret
    OPENAI_API_KEY:secret
)
MEMBER_ROLES='none read read-write'
IMPORT_MAX_BYTES=$((150 * 1024 * 1024)) # the node's 200 MB body cap, after base64

setting_kind() {
    local s
    for s in "${LINXIV_SETTINGS[@]}"; do
        [ "${s%%:*}" = "$1" ] && { echo "${s#*:}"; return 0; }
    done
    return 1
}

# Endpoint ids are hex, which is also why they can go into a URL path as-is.
valid_endpoint() { [[ $1 =~ ^[0-9A-Fa-f]{16,128}$ ]]; }
valid_role() { [[ " $MEMBER_ROLES " == *" $1 "* ]]; }

# --- Remote Query Mode member list -----------------------------------------------

cmd_members() {
    local out
    out=$(linxiv_api /api/admin/relay/members) || die "could not read the member list (is the node running?)"
    if [ "$(jq '.members | length' <<<"$out")" = 0 ]; then
        echo "No members: every peer is denied."
        return
    fi
    jq -r '.members[] | [.id, .role, (.name // "-"), ((.actors // []) | join(" ") | if . == "" then "-" else . end)] | @tsv' <<<"$out" \
        | awk -F'\t' 'BEGIN {printf "%-66s %-10s %-16s %s\n", "ENDPOINT ID", "ROLE", "NAME", "ACTORS"}
                      {printf "%-66s %-10s %-16s %s\n", $1, $2, $3, $4}'
}

post_member() {
    local out
    linxiv_api_json /api/admin/relay/members POST >/dev/null || die "the node refused that member change"
}

# member add ID ROLE [NAME] | role ID ROLE | name ID NAME | actors ID [ACTOR...] | remove ID
cmd_member() {
    local action=${1:-} id=${2:-}
    [ -n "$action" ] && [ -n "$id" ] || die "usage: $PROG member add|role|name|actors|remove ENDPOINT_ID ..."
    valid_endpoint "$id" || die "'$id' is not an endpoint id (hex, from the peer's Node Address or the relay log)"
    shift 2
    case $action in
        add)
            local role=${1:-read} name=${2:-}
            valid_role "$role" || die "role must be one of: $MEMBER_ROLES"
            jq -nc --arg id "$id" --arg r "$role" --arg n "$name" \
                '{endpoint_id: $id, role: $r} + (if $n == "" then {} else {name: $n} end)' | post_member
            say "member $id added as $role" ;;
        role)
            valid_role "${1:-}" || die "role must be one of: $MEMBER_ROLES"
            jq -nc --arg id "$id" --arg r "$1" '{endpoint_id: $id, role: $r}' | post_member
            say "member $id is now $1" ;;
        name)
            jq -nc --arg id "$id" --arg n "${1:-}" '{endpoint_id: $id, name: $n}' | post_member
            say "member $id renamed" ;;
        actors)
            local a
            for a in "$@"; do valid_endpoint "$a" || die "'$a' is not an actor id"; done
            jq -nc --arg id "$id" '{endpoint_id: $id, actors: $ARGS.positional}' --args "$@" | post_member
            say "member $id actors set to: ${*:-none}" ;;
        remove)
            linxiv_api "/api/admin/relay/members/$id" -X DELETE >/dev/null || die "could not remove $id"
            say "member $id removed" ;;
        *) die "usage: $PROG member add|role|name|actors|remove ENDPOINT_ID ..." ;;
    esac
}

# --- logs the admin page shows ------------------------------------------------------

# Who changed what in the library, by actor (remote-query writes journal
# under the member's endpoint id).
cmd_actors() {
    local out
    out=$(linxiv_api /api/admin/actors) || die "could not read the actor journal"
    [ "$(jq '.actors | length' <<<"$out")" = 0 ] && { echo "No changes journaled yet."; return; }
    jq -r '.actors[] | [.actor, (.changes | tostring),
        (if .last_time > 0 then (.last_time | todate) else "-" end)] | @tsv' <<<"$out" \
        | awk -F'\t' 'BEGIN {printf "%-66s %8s  %s\n", "ACTOR", "CHANGES", "LAST CHANGE (UTC)"}
                      {printf "%-66s %8s  %s\n", $1, $2, $3}'
}

# Relay access log: every peer that tried to reach this node, newest first.
cmd_access_log() {
    local n=${1:-50} out
    [[ $n =~ ^[1-9][0-9]*$ ]] || die "the count must be a whole number greater than 0"
    out=$(linxiv_api /api/admin/relay/log) || die "could not read the relay access log"
    [ "$(jq '.entries | length' <<<"$out")" = 0 ] && { echo "No access attempts yet."; return; }
    jq -r --argjson n "$n" '.entries | reverse | .[:$n][] |
        [(.seq | tostring), ((.at // "-") | sub("T"; " ") | .[:19]), (.endpoint_id // "-"),
         (.source // "relay"), (if .allowed then "allowed" else "DENIED" end)] | @tsv' <<<"$out" \
        | awk -F'\t' 'BEGIN {printf "%6s  %-19s  %-66s %-7s %s\n", "SEQ", "WHEN (UTC)", "ENDPOINT ID", "VIA", "RESULT"}
                      {printf "%6s  %-19s  %-66s %-7s %s\n", $1, $2, $3, $4, $5}'
}

# PDF transfer log for Remote Query Mode, newest first.
cmd_transfers() {
    local n=${1:-50} out
    [[ $n =~ ^[1-9][0-9]*$ ]] || die "the count must be a whole number greater than 0"
    out=$(linxiv_api /api/admin/transfers) || die "could not read the transfer log"
    [ "$(jq '.entries | length' <<<"$out")" = 0 ] && { echo "No PDF transfers yet."; return; }
    jq -r --argjson n "$n" '.entries | reverse | .[:$n][] |
        [(.seq | tostring), (.endpoint_id // "-"), .outcome, (.bytes | tostring)] | @tsv' <<<"$out" \
        | awk -F'\t' 'BEGIN {printf "%6s  %-66s %-12s %s\n", "SEQ", "ENDPOINT ID", "OUTCOME", "BYTES"}
                      {printf "%6s  %-66s %-12s %s\n", $1, $2, $3, $4}'
}

# --- settings ---------------------------------------------------------------------------

cmd_settings() {
    local out s key kind
    out=$(linxiv_api /api/settings) || die "could not read settings"
    for s in "${LINXIV_SETTINGS[@]}"; do
        key=${s%%:*} kind=${s#*:}
        case $kind in
            password) printf '%-36s %s\n' "$key" "$(jq -r --arg k "$key" 'if .[$k + "_SET"] then "(set)" else "(not set)" end' <<<"$out")" ;;
            secret) printf '%-36s %s\n' "$key" "$(jq -r --arg k "$key" 'if .[$k + "_SET"] then "(set)" else "(not set)" end' <<<"$out")" ;;
            *) printf '%-36s %s\n' "$key" "$(jq -r --arg k "$key" 'if has($k) and .[$k] != null then .[$k] | tostring else "(not set)" end' <<<"$out")" ;;
        esac
    done
}

# set KEY [VALUE]: write-only keys (password, secret) are asked for instead.
cmd_set() {
    local key=${1:-} kind body
    [ -n "$key" ] || die "usage: $PROG set KEY [VALUE]   ($PROG settings lists the keys)"
    kind=$(setting_kind "$key") || die "unknown setting '$key' ($PROG settings lists them)"
    local value
    if [ "$kind" = password ] || [ "$kind" = secret ]; then
        # Not as an argument: that would put it in `ps`, shell history and
        # sudo's log. Asked for on a terminal, else read from stdin.
        [ $# -le 1 ] || die "$key is a secret: run '$PROG set $key' and type it, or pipe it in"
        if [ -t 0 ]; then
            value=$(ask_secret "New value for $key (empty clears it)") || return 1
        else
            IFS= read -r value || value=""
        fi
    elif [ $# -ge 2 ]; then
        value=$2
    else
        die "usage: $PROG set $key VALUE"
    fi
    case $kind in
        bool)
            case $value in true | on | yes | 1) value=true ;; false | off | no | 0) value=false ;;
                *) die "$key is on or off" ;; esac
            body=$(jq -nc --arg k "$key" --argjson v "$value" '{updates: {($k): $v}}') ;;
        number)
            # The node drops anything but a positive whole number and silently
            # falls back to its default, so refuse it here instead.
            [[ $value =~ ^[1-9][0-9]*$ ]] || die "$key must be a whole number greater than 0"
            body=$(jq -nc --arg k "$key" --argjson v "$value" '{updates: {($k): $v}}') ;;
        env | secret)
            body=$(V=$value jq -nc --arg k "$key" '{key: $k, value: env.V}') ;;
        *)
            body=$(V=$value jq -nc --arg k "$key" '{updates: {($k): env.V}}') ;;
    esac
    if [ "$kind" = env ] || [ "$kind" = secret ]; then
        linxiv_api_json /api/env PATCH <<<"$body" >/dev/null || die "the node refused $key"
    else
        linxiv_api_json /api/settings PATCH <<<"$body" >/dev/null || die "the node refused $key"
    fi
    say "$key saved"
    # Relay settings take effect on a reconnect, not a restart.
    if [[ $key == p2p_relay_* ]]; then
        linxiv_api /api/share/relay/reconnect -X POST >/dev/null && say "relay reconnected" \
            || say "relay reconnect failed; check: $PROG status" >&2
    fi
}

# --- database import ----------------------------------------------------------------

# import FILE merge|replace [--yes]. merge inserts only the rows this node is
# missing; replace swaps the whole library (the node keeps a .pre-restore copy
# beside it). The file goes up base64 in the JSON body, streamed from disk, the
# same way the admin page uploads one.
cmd_import() {
    local file=${1:-} mode=${2:-} yes=${3:-} size out
    [ -n "$file" ] && { [ "$mode" = merge ] || [ "$mode" = replace ]; } \
        || die "usage: $PROG import FILE.db merge|replace"
    file=$(trusted_file "$file") || exit 1
    size=$(stat -c %s "$file")
    [ "$size" -le "$IMPORT_MAX_BYTES" ] || die "$file is over the 150 MB import limit"
    if [ "$mode" = replace ] && [ "$yes" != --yes ]; then
        confirm "Replace this node's ENTIRE library with $(basename "$file")? Every paper, project, note and annotation here is discarded. The node keeps a .pre-restore copy, but nothing in the app can undo this." \
            || { say "not replaced"; return 1; }
    fi
    local verb=merging
    [ "$mode" = replace ] && verb="replacing the library with"
    say "$verb $(basename "$file") ($(du -h "$file" | cut -f1))..."
    # -T - streams the body (chunked) instead of curl holding all ~200 MB of
    # base64 in memory first.
    out=$({ printf '{"mode":"%s","file_b64":"' "$mode"; base64 -w0 "$file"; printf '"}'; } \
        | LINXIV_API_TIMEOUT=900 linxiv_api /api/admin/db/import -X POST \
            -H 'Content-Type: application/json' -T -) \
        || die "import failed (not a linXiv database, or the node is not running)"
    if [ "$mode" = merge ]; then
        jq -r '.report // {} | to_entries | map(select(.value > 0) | "\(.value) \(.key | gsub("_"; " "))")
            | if length == 0 then "Merged nothing: this node already had every row."
              else "Merged " + join(", ") + "." end' <<<"$out"
    else
        say "replaced this node's library with $(basename "$file")"
    fi
}
