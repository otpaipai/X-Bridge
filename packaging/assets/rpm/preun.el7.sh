# %preun (RHEL 7.9 / systemd 219): $1 is 0 only on final removal; upgrades never stop running user desktops.
if [ "$1" -eq 0 ] && [ -d /run/systemd/system ]; then
    systemctl stop 'xbridge-session@*.service' xbridge-activate.socket xbridge-activate.service xbridge-node.service xbridge-pam.service >/dev/null 2>&1 || :
    systemctl disable xbridge-activate.socket xbridge-node.service xbridge-pam.service >/dev/null 2>&1 || :
fi
exit 0
