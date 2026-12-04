# linxiv-admin: the board itself: who can log in, its name and clock, and the
# first-login setup that replaces Armbian's. Sourced by linxiv-admin.
#
# Passwords are read by ask_secret (whiptail --passwordbox, or `read -s`) and
# handed to chpasswd on stdin by set_password.

SETUP_MARKER=/etc/linxiv-setup-pending
# Written just before the setup changes anything, removed when it's done. If
# it's still there at the next login, the last run stopped partway (power cut,
# a failed step): the setup undoes what it made and starts over, instead of
# mistaking its own half-made account for one an Armbian preset made.
SETUP_APPLYING=/etc/linxiv-setup-applying
SETUP_LOCK=/run/linxiv-setup.lock
SETUP_DONE_USER=/run/linxiv-setup-user
# The account for setting a headless board up over SSH (password `linxiv`,
# made by remaster.sh). sshd forces the setup as its only command
# (sshd_config.d/20-linxiv-setup.conf) and sudo allows it nothing else
# (sudoers.d/linxiv-setup). It's removed once the board has an account.
SETUP_ACCOUNT=setup
SETUP_SSHD_CONF=/etc/ssh/sshd_config.d/20-linxiv-setup.conf
SETUP_SUDOERS=/etc/sudoers.d/linxiv-setup
USERNAME_RE='^[a-z_][a-z0-9_-]{0,31}$'
HOSTNAME_RE='^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$'
# Armbian's groups for a normal user (EXTRA_GROUPS in /etc/adduser.conf).
user_groups() { sed -n 's/^[[:space:]]*EXTRA_GROUPS[[:space:]]*=[[:space:]]*//p' /etc/adduser.conf 2>/dev/null | tail -n1 | tr -d "\"'"; }
ADMIN_GROUPS='sudo systemd-journal'
# Groups that are root in all but name (raw disk, container runtime, all
# logs). Armbian gives some of them to the account its own setup makes, so
# demoting an admin takes these away too, and `users` shows them.
ROOTISH_GROUPS='sudo disk docker adm systemd-journal'

# People's accounts: uid 1000 to 59999, the Debian range for them.
human_users() { getent passwd | awk -F: '$3 >= 1000 && $3 < 60000 {print $1}'; }
is_human_user() { human_users | grep -qxF -- "$1"; }
in_group() { id -nG "$1" 2>/dev/null | tr ' ' '\n' | grep -qxF -- "$2"; }
is_admin() { in_group "$1" sudo; }
# Admins who can actually log in (a usable password), which is what the
# last-admin guard has to protect.
usable_admin_count() {
    local n=0 u
    for u in $(human_users); do
        is_admin "$u" && [ "$(passwd -S "$u" 2>/dev/null | awk '{print $2}')" = P ] && n=$((n + 1))
    done
    echo "$n"
}
# The person running this, as opposed to root (linxiv-admin re-runs via sudo).
operator() { echo "${SUDO_USER:-$(id -un)}"; }

set_password() { printf '%s:%s\n' "$1" "$2" | chpasswd; }

# Asks twice; prints the password. Refuses an empty one: an account with no
# password is either locked or open, and neither is what someone setting one
# means.
new_password() {
    local who=$1 a b
    while :; do
        a=$(ask_secret "Password for $who") || return 1
        [ -n "$a" ] || { tell "The password can't be empty."; continue; }
        b=$(ask_secret "Type the password for $who again") || return 1
        [ "$a" = "$b" ] && break
        tell "The passwords didn't match. Try again."
    done
    [ ${#a} -ge 8 ] || tell "That password is under 8 characters. It is set, but consider a longer one."
    printf '%s' "$a"
}

valid_new_username() {
    [[ $1 =~ $USERNAME_RE ]] || { echo "'$1' isn't a valid user name (lowercase letters, digits, - and _)"; return 1; }
    getent passwd "$1" >/dev/null && { echo "$1 already exists"; return 1; }
    # useradd --user-group makes a group of the same name.
    getent group "$1" >/dev/null && { echo "$1 is the name of a system group; pick another"; return 1; }
    return 0
}

# What someone typed, turned into a name the system accepts: lowercase,
# spaces (and for host names, underscores) become -, anything else is dropped.
# "QPAL Lab" -> "qpal-lab" (host), "Jane Doe" -> "jane-doe" (user).
# Accented letters become their plain ones (é -> e) instead of vanishing.
to_ascii() { printf '%s' "$1" | iconv -f UTF-8 -t ASCII//TRANSLIT 2>/dev/null || printf '%s' "$1"; }
normalize_hostname() {
    local n
    n=$(to_ascii "$1" | tr '[:upper:]' '[:lower:]' | tr ' _' '--' | tr -cd 'a-z0-9-' | tr -s '-')
    n=${n#-}; n=${n%-}
    printf '%s' "${n:0:63}"
}
normalize_username() {
    local n
    n=$(to_ascii "$1" | tr '[:upper:]' '[:lower:]' | tr ' ' '-' | tr -cd 'a-z0-9_-' | tr -s '-')
    n=${n#-}
    # must start with a letter or _
    [[ $n =~ ^[0-9-] ]] && n="u$n"
    printf '%s' "${n:0:32}"
}

# In the menu and the setup: offers the normalized form of a typed name when
# it differs. Prints the accepted name; returns 1 to ask again.
#   accept_name host|user TYPED
accept_name() {
    local kind=$1 typed=$2 fixed rule
    if [ "$kind" = host ]; then
        fixed=$(normalize_hostname "$typed")
        rule="Device names on a network use only lowercase letters, digits and dashes, so spaces and underscores become dashes."
    else
        fixed=$(normalize_username "$typed")
        rule="User names use only lowercase letters, digits, dashes and underscores, so spaces become dashes."
    fi
    [ -n "$fixed" ] || { box --msgbox "'$typed' has no letters or digits to make a name from." 8 64; return 1; }
    if [ "$fixed" != "$typed" ]; then
        box --yes-button "Use it" --no-button "Change it" --yesno "$rule

You typed:   $typed
It will be:  $fixed" 12 70 || return 1
    fi
    printf '%s' "$fixed"
}

# --- users -------------------------------------------------------------------------

cmd_users() {
    local u g extra
    printf '%-20s %-6s %-9s %s\n' USER ROLE PASSWORD 'ROOT-LEVEL GROUPS'
    for u in $(human_users); do
        extra=""
        for g in $ROOTISH_GROUPS; do in_group "$u" "$g" && extra+="$g "; done
        printf '%-20s %-6s %-9s %s\n' "$u" "$(is_admin "$u" && echo admin || echo user)" \
            "$(case $(passwd -S "$u" 2>/dev/null | awk '{print $2}') in P) echo set ;; L) echo locked ;; *) echo none ;; esac)" \
            "${extra:--}"
    done
}

# Returns non-zero, with the account removed again, if any part fails: an
# "admin" without sudo, or with no password, is worse than no account.
add_user() {
    local name=$1 admin=$2 pw=$3 g
    # A home left behind by a removed account would hand its SSH keys and
    # files to whoever gets the name next.
    if [ -e "/home/$name" ]; then
        mv "/home/$name" "/home/$name.removed-$(date +%F-%H%M%S)" || return 1
        tell "An old /home/$name from a removed account was moved aside to /home/$name.removed-*."
    fi
    useradd --create-home --shell /bin/bash --user-group "$name" || return 1
    if ! set_password "$name" "$pw"; then userdel --remove "$name"; return 1; fi
    for g in $(user_groups); do usermod -aG "$g" "$name" 2>/dev/null; done
    if [ "$admin" = 1 ]; then
        for g in $ADMIN_GROUPS; do usermod -aG "$g" "$name" || { userdel --remove "$name"; return 1; }; done
        is_admin "$name" || { userdel --remove "$name"; return 1; }
    fi
}

# user add NAME [--admin] | passwd NAME | admin NAME on|off | remove NAME [--delete-home]
cmd_user() {
    local action=${1:-} name=${2:-} pw why g
    [ -n "$action" ] && [ -n "$name" ] || die "usage: $PROG user add|passwd|admin|remove NAME ..."
    case $action in
        add)
            why=$(valid_new_username "$name") || die "$why"
            pw=$(new_password "$name") || return 1
            add_user "$name" "$([ "${3:-}" = --admin ] && echo 1 || echo 0)" "$pw" || die "could not create $name"
            say "created $name$([ "${3:-}" = --admin ] && echo ' (admin: can use sudo and linxiv-admin)')" ;;
        passwd)
            is_human_user "$name" || [ "$name" = root ] || die "no such user: $name"
            pw=$(new_password "$name") || return 1
            set_password "$name" "$pw" || die "could not set the password"
            say "password changed for $name" ;;
        admin)
            is_human_user "$name" || die "no such user: $name"
            case ${3:-} in
                on)
                    for g in $ADMIN_GROUPS; do usermod -aG "$g" "$name" || die "could not add $name to $g"; done
                    say "$name is now an admin" ;;
                off)
                    if is_admin "$name" && [ "$(usable_admin_count)" -le 1 ]; then
                        die "$name is the last admin who can log in; make someone else an admin first"
                    fi
                    for g in $ROOTISH_GROUPS; do in_group "$name" "$g" && gpasswd -d "$name" "$g" >/dev/null; done
                    say "$name is no longer an admin (removed from: $ROOTISH_GROUPS)" ;;
                *) die "usage: $PROG user admin $name on|off" ;;
            esac ;;
        remove)
            is_human_user "$name" || die "no such user: $name"
            [ "$name" != "$(operator)" ] || die "you can't remove the account you're logged in as"
            if is_admin "$name" && [ "$(usable_admin_count)" -le 1 ]; then
                die "$name is the last admin who can log in; make someone else an admin first"
            fi
            pkill -KILL -u "$name" 2>/dev/null
            sleep 1
            if [ "${3:-}" = --delete-home ]; then
                userdel --remove "$name" || die "could not remove $name"
                say "removed $name and /home/$name"
            else
                userdel "$name" || die "could not remove $name"
                say "removed $name (kept /home/$name; it is moved aside if the name is reused)"
            fi ;;
        *) die "usage: $PROG user add|passwd|admin|remove NAME ..." ;;
    esac
}

# --- name and clock ------------------------------------------------------------------

cmd_hostname() {
    local name=${1:-} old
    [ -n "$name" ] || { linxiv_mdns_name; return; }
    [[ $name =~ $HOSTNAME_RE ]] || die "'$name' is not a valid hostname (lowercase letters, digits and -)"
    old=$(hostname)
    hostnamectl set-hostname "$name" || die "could not set the hostname"
    # Every mention, not just 127.0.1.1: Armbian also lists the name on ::1.
    # Both names match HOSTNAME_RE, so they're safe inside the sed expression.
    sed -i "s/\\b$old\\b/$name/g" /etc/hosts
    grep -q "^127\\.0\\.1\\.1" /etc/hosts || printf '127.0.1.1\t%s\n' "$name" >>/etc/hosts
    # avahi reads the hostname only at startup.
    systemctl try-restart avahi-daemon.service
    say "hostname $old -> $name; the admin page is now http://$name.local:$LINXIV_PORT/admin"
}

# Not `grep -q`: under pipefail it closes the pipe early, timedatectl dies of
# SIGPIPE and the pipeline fails for a zone that exists. -F: a zone, not a regex.
valid_timezone() { timedatectl list-timezones | grep -xF -- "$1" >/dev/null; }

cmd_timezone() {
    local tz=${1:-}
    [ -n "$tz" ] || { timedatectl show -p Timezone --value; return; }
    valid_timezone "$tz" || die "unknown timezone '$tz' (e.g. America/Chicago, Europe/Berlin, UTC)"
    timedatectl set-timezone "$tz" || die "could not set the timezone"
    say "timezone set to $tz"
}

# --- first login ----------------------------------------------------------------------

# Armbian's console autologin, which only exists for the first login. Also
# restarts the other consoles still sitting at an autologin root session (the
# screen and the serial port both get one), except this one, which the login
# hook ends itself.
disable_autologin() {
    local here unit
    rm -f /etc/systemd/system/getty@.service.d/override.conf \
        /etc/systemd/system/getty@tty1.service.d/override.conf \
        /etc/systemd/system/serial-getty@.service.d/override.conf \
        /etc/systemd/system/serial-getty@ttyGS0.service.d/override.conf
    systemctl daemon-reload
    here=$(tty 2>/dev/null)
    here=${here#/dev/}
    systemctl list-units 'getty@*.service' 'serial-getty@*.service' --state=running --no-legend --plain 2>/dev/null \
        | while read -r unit _; do
            [ "$unit" = "getty@$here.service" ] || [ "$unit" = "serial-getty@$here.service" ] && continue
            systemctl restart "$unit"
        done
}

# A console keyboard that isn't US-mapped would type a different password
# than the same keys over SSH later. Only on a screen console: on the serial
# port and SSH the keys come from the other computer's layout.
# Returns 1 for Back (Esc).
setup_keyboard() {
    local rc
    [[ $(tty 2>/dev/null) =~ ^/dev/tty[0-9]+$ ]] || return 0
    command -v setupcon >/dev/null || return 0
    box --yes-button "Yes, US" --no-button "No, change it" --yesno "Is this keyboard a US (English) layout?

The passwords you type next must be typed the same way later, so the layout has to be right first." 11 64
    rc=$?
    [ "$rc" = 255 ] && return 1
    [ "$rc" = 0 ] && return 0
    clear
    dpkg-reconfigure keyboard-configuration && setupcon --force
    return 0
}

# Ends the setup account once the board has a real one. Locked and expired
# at once, so it can't log in again; deleted when its last session (likely
# the one running this) has ended, since userdel refuses a user with
# processes. Safe to run when the account is already gone.
retire_setup_account() {
    local had_conf=
    [ -e "$SETUP_SSHD_CONF" ] && had_conf=1
    rm -f "$SETUP_SSHD_CONF" "$SETUP_SUDOERS"
    [ -n "$had_conf" ] && systemctl try-reload-or-restart ssh.service 2>/dev/null
    getent passwd "$SETUP_ACCOUNT" >/dev/null || return 0
    usermod --lock --expiredate 1 --shell /usr/sbin/nologin "$SETUP_ACCOUNT" 2>/dev/null
    systemd-run --quiet --no-block --collect --unit=linxiv-setup-retire /bin/sh -c \
        "while pgrep -u $SETUP_ACCOUNT >/dev/null; do sleep 5; done; userdel $SETUP_ACCOUNT" \
        2>/dev/null || true
}

# Undoes a setup that stopped partway (see SETUP_APPLYING).
undo_partial_setup() {
    local made
    made=$(cat "$SETUP_APPLYING" 2>/dev/null)
    if [ -n "$made" ] && is_human_user "$made"; then
        pkill -KILL -u "$made" 2>/dev/null
        userdel --remove "$made"
    fi
    rm -f "$SETUP_APPLYING"
}

# The first-login setup, run on the board's console (keyboard and screen, or
# the serial adapter), where the root autologin opens it instead of Armbian's
# questions, or over SSH as the setup account. The answers are typed there
# and applied locally.
#
# A headless board still has setups open on its screen and serial port, with
# nobody at them, so the lock is held only while answers are checked and
# applied, not while someone types: whichever setup finishes first wins, and
# the others find the board already set up.
#
# Exit status: 0 set up; 1 cancelled or failed; 2 can't run here (no
# whiptail); 3 nothing to do (already set up, or an Armbian preset made the
# account). The login hook logs root out after 0, 1 and 3; after 2 it leaves
# the shell so the board can still be repaired from its console.
cmd_setup() {
    local name pw rootpw tz host why fixed force=
    # --force: run it again on a board that's already set up (adds another
    # admin; existing accounts are left alone).
    [ "${1:-}" = --force ] && force=1
    [ -e "$SETUP_MARKER" ] || [ -n "$force" ] || { echo "This node is already set up."; return 3; }
    command -v whiptail >/dev/null || { echo "whiptail is missing; cannot run the setup" >&2; return 2; }
    exec 8>"$SETUP_LOCK"
    # Another setup applying its answers takes a few seconds.
    flock -w 60 8 || { echo "Another setup is busy. Try again in a minute." >&2; return 1; }
    [ -e "$SETUP_APPLYING" ] && undo_partial_setup
    # Finished elsewhere meanwhile, or an Armbian preset made the account (it
    # also removed the autologin): nothing for this setup to do.
    if [ -z "$force" ] && { [ ! -e "$SETUP_MARKER" ] || [ -n "$(human_users)" ]; }; then
        rm -f "$SETUP_MARKER"
        disable_autologin
        retire_setup_account
        echo "This node is already set up."
        return 3
    fi
    flock -u 8
    # Over SSH as the setup account (sudo runs this as root for it).
    local via_ssh= sent_how="is applied on this device and is not sent anywhere"
    if [ "${SUDO_USER:-}" = "$SETUP_ACCOUNT" ]; then
        via_ssh=1
        sent_how="travels only inside this encrypted SSH connection and is applied on this device"
    fi

    # The questions are steps: Esc or Back on one goes back to the one before,
    # so a stray key doesn't throw the answers away. Leaving the setup takes
    # an explicit "Leave" on the welcome screen. Nothing is applied until the
    # summary's "Set up".
    local step=welcome rc
    name="" tz=$(timedatectl show -p Timezone --value 2>/dev/null) host=$(hostname)
    while :; do
        case $step in
            welcome)
                if box --ok-button "Start" --msgbox "Welcome to your linXiv node.

This sets up who can log in. You'll choose:
  - your user name and password (an admin account)
  - the root password
  - the timezone and the device's name

What you type here $sent_how.
Esc goes back a step. Nothing is saved until the last screen.
Network and Wi-Fi are set separately, from the admin menu." 18 70; then
                    step=keyboard
                elif box --defaultno --yes-button "Leave" --no-button "Keep going" --yesno \
                    "Leave the setup? Nothing has been saved. It starts again at the next login." 9 64; then
                    return 1
                fi ;;
            keyboard) if setup_keyboard; then step=name; else step=welcome; fi ;;
            name)
                if ! name=$(box --cancel-button Back --inputbox "Your user name:" 9 64 "$name"); then
                    step=welcome
                elif ! fixed=$(accept_name user "$name"); then
                    : # "Change it": ask again, with what they typed
                elif name=$fixed; why=$(valid_new_username "$name"); then
                    step=password
                else
                    box --msgbox "$why." 8 60
                fi ;;
            password) if pw=$(new_password "$name"); then step=root; else step=name; fi ;;
            root)
                box --yes-button "Same" --no-button "Different" --yesno "Use the same password for root?

root's password is needed for the recovery console if the board ever fails to boot normally. root can't log in over SSH either way." 12 64
                rc=$?
                case $rc in
                    0) rootpw=$pw; step=timezone ;;
                    1) if rootpw=$(new_password root); then step=timezone; fi ;;
                    *) step=password ;;
                esac ;;
            timezone)
                if ! tz=$(box --cancel-button Back --inputbox "Timezone (e.g. America/Chicago, Europe/Berlin, UTC):" 9 64 "${tz:-UTC}"); then
                    step=root
                elif valid_timezone "$tz"; then
                    step=hostname
                else
                    box --msgbox "'$tz' isn't a timezone this system knows." 8 60
                fi ;;
            hostname)
                if ! host=$(box --cancel-button Back --inputbox "Device name. Others on your network reach it as <name>.local:" 9 64 "$host"); then
                    step=timezone
                elif fixed=$(accept_name host "$host") && [[ $fixed =~ $HOSTNAME_RE ]]; then
                    host=$fixed
                    step=summary
                fi ;;
            summary)
                if box --yes-button "Set up" --no-button "Back" --yesno "Set up this node with:

  user      $name (admin)
  root      $([ "$rootpw" = "$pw" ] && echo "same password as $name" || echo 'its own password')
  timezone  $tz
  name      $host.local" 14 60; then
                    break
                fi
                step=hostname ;;
        esac
    done

    # Someone may have finished the setup on another console meanwhile.
    flock -w 60 8 || die "another setup is busy; nothing was changed"
    if [ -z "$force" ] && ! { [ -e "$SETUP_MARKER" ] && [ -z "$(human_users)" ]; }; then
        # Not while holding the lock: nobody may be at this console to close it.
        flock -u 8
        box --msgbox "The setup was already completed on another console or over SSH. Nothing here was applied." 9 64
        return 3
    fi
    clear
    echo "$name" >"$SETUP_APPLYING"
    sync
    add_user "$name" 1 "$pw" || { rm -f "$SETUP_APPLYING"; die "could not create $name with admin rights"; }
    set_password root "$rootpw" || die "could not set the root password"
    unset pw rootpw
    timedatectl set-timezone "$tz" || die "could not set the timezone"
    [ "$host" = "$(hostname)" ] || cmd_hostname "$host" >/dev/null
    disable_autologin
    retire_setup_account
    rm -f "$SETUP_MARKER" /root/.not_logged_in_yet "$SETUP_APPLYING"
    sync
    flock -u 8

    if [ -n "$via_ssh" ]; then
        box --ok-button "Close" --msgbox "Done. This setup login has now been removed. Log in as $name instead:

    ssh $name@$host.local

The admin page is http://$host.local:$LINXIV_PORT/admin
Its API token: in the admin menu, Node, then 'Admin page and API token'." 14 70
        return 0
    fi

    # The login hook reads this and logs the new user in on this console
    # (su -), so the first session after the setup is theirs, not root's.
    (umask 077; printf '%s\n' "$name" >"$SETUP_DONE_USER")
    box --ok-button "Log in" --msgbox "Done. You're logged in as $name next. From now on, log in as $name: here, or over SSH as $name@$host.local once the board is on a network.

The admin page is http://$host.local:$LINXIV_PORT/admin
Its API token: in the admin menu, Node, then 'Admin page and API token'." 14 70
    return 0
}
