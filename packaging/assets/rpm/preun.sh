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
            systemctl --user -M "${u}@" stop xbridge.service >/dev/null 2>&1 || :
        fi
    done
fi
exit 0
