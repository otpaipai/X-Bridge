# %preun: $1 is 0 only on final removal; upgrades never stop running user desktops.
if [ "$1" -eq 0 ] && [ -d /run/systemd/system ]; then
    systemctl stop 'xbridge-session@*.service' xbridge-activate.socket xbridge-activate.service xbridge-node.service xbridge-pam.service xbridge.service >/dev/null 2>&1 || :
    systemctl disable xbridge-activate.socket xbridge-node.service xbridge-pam.service >/dev/null 2>&1 || :
    for d in /run/user/*; do
        u=${d#/run/user/}
        case "$u" in
            ''|*[!0-9]*) continue ;;
        esac
        if [ -S "$d/systemd/private" ]; then
            # EL8 systemd 239 lacks --user -M UID@. Contact only the
            # existing user manager, with that user's credentials.
            systemctl --user -M "${u}@" stop xbridge.service >/dev/null 2>&1 ||
                /usr/bin/setpriv --reuid="$u" --regid="$(stat -c %g "$d")" --clear-groups \
                    /usr/bin/env -i XDG_RUNTIME_DIR="$d" DBUS_SESSION_BUS_ADDRESS="unix:path=$d/bus" \
                    /usr/bin/systemctl --user stop xbridge.service >/dev/null 2>&1 ||
                echo "xbridge: could not stop personal service for UID $u; check its status." >&2
        fi
    done
fi
exit 0
