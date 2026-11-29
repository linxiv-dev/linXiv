# `help` at the shell lists the linXiv admin commands first, then bash's own
# built-ins as usual. Sourced from /etc/bash.bashrc, so it's in every
# interactive bash, login or not. `help linxiv` shows every admin command;
# `help <builtin>` is bash's help, unchanged.
[ -n "${BASH_VERSION:-}" ] || return 0

help() {
    case ${1:-} in
        "")
            cat <<'EOF'
linXiv node administration
  linxiv-admin             the admin menu: node, members, settings, database,
                           users, updates, network, reboot
  linxiv-admin status      is the node up, and where is the admin page
  linxiv-admin token       the API token the web admin page asks for
  linxiv-admin backup      snapshot the library's database
  linxiv-admin users       who can log in to this device
  help linxiv              every linxiv-admin command

The web admin page: http://<this device's name>.local:8000/admin

Shell built-ins (bash's own help):
EOF
            builtin help
            ;;
        linxiv | linxiv-admin) /usr/local/bin/linxiv-admin help ;;
        *) builtin help "$@" ;;
    esac
}
