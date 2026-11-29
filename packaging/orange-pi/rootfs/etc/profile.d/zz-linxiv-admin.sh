# linXiv on interactive logins (SSH and the console). POSIX sh: /etc/profile
# is also read by dash.
#
# First boot: the console's root autologin runs the linXiv setup (user name,
# passwords, timezone, name). When it finishes, the root session is replaced
# by a login as the new user. When it's cancelled, or finds an Armbian preset
# already made the account, the session is logged out: an unattended root
# session must not stay open on the screen or the serial port. The one
# exception is a setup that can't run at all (exit 2), which leaves the root
# shell so the board can be repaired.
#
# After that, logins by admins (root or the sudo group) open the admin menu.
# "Exit to the shell" leaves it; `touch ~/.hushlinxiv` stops it opening.
case $- in *i*) ;; *) return 0 ;; esac
if [ -t 0 ] && [ -t 1 ] \
    && [ -z "${LINXIV_ADMIN_SHOWN:-}" ] \
    && [ -z "${SSH_ORIGINAL_COMMAND:-}" ] \
    && [ ! -e /root/.not_logged_in_yet ] \
    && [ -x /usr/local/bin/linxiv-admin ]; then
    # Exported so nested shells (tmux, su -) don't reopen it.
    export LINXIV_ADMIN_SHOWN=1
    # /root/.not_logged_in_yet above means an Armbian preset is driving the
    # setup instead; it owns this login.
    if [ -e /etc/linxiv-setup-pending ] && [ "$(id -u)" = 0 ]; then
        # Ctrl-C between the setup's dialogs would otherwise abandon this
        # startup file and drop to a root prompt before the logout below.
        trap '' INT QUIT TSTP
        /usr/local/bin/linxiv-admin setup
        linxiv_setup_rc=$?
        trap - INT QUIT TSTP
        # Set up: replace this root shell with a login shell as the new user,
        # without asking again for the password they just typed twice. Their
        # shell runs this hook again, as them, which opens the admin menu.
        # Logging out ends the console session, and the console goes back to
        # its normal login prompt. su, not `login -f`: login hangs up the
        # terminal when it starts (vhangup), which would take down the root
        # login process this runs under, and the new session with it.
        if [ "$linxiv_setup_rc" = 0 ] && [ -s /run/linxiv-setup-user ]; then
            linxiv_new_user=$(cat /run/linxiv-setup-user)
            rm -f /run/linxiv-setup-user
            if id "$linxiv_new_user" >/dev/null 2>&1; then
                unset LINXIV_ADMIN_SHOWN
                exec su - "$linxiv_new_user"
            fi
        fi
        [ "$linxiv_setup_rc" = 2 ] || kill -HUP $$
    fi
    if [ ! -e "$HOME/.hushlinxiv" ] \
        && { [ "$(id -u)" = 0 ] || id -nG | tr ' ' '\n' | grep -qx sudo; }; then
        /usr/local/bin/linxiv-admin menu
    fi
fi
