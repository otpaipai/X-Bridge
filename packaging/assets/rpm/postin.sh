# %post: $1 is the number of installed instances (1 = new install, 2+ = upgrade).
getent group xbridge-admins >/dev/null 2>&1 || groupadd -r xbridge-admins >/dev/null 2>&1 || :
getent group xbridge-node >/dev/null 2>&1 || groupadd -r xbridge-node
getent passwd xbridge-node >/dev/null 2>&1 || useradd -r -g xbridge-node -d /nonexistent -s /sbin/nologin xbridge-node
install -d -m 0700 -o xbridge-node -g xbridge-node /var/lib/xbridge-node
install -d -m 0751 -o root -g xbridge-node /var/lib/xbridge-auth

# Shared auth directory for already-active xbridge-session@<uid> units.
for d in /run/xbridge-*; do
    u=${d#/run/xbridge-}
    case "$u" in
        ''|*[!0-9]*) continue ;;
    esac
    if [ "$u" -ge 1000 ] 2>/dev/null; then
        install -d -m 2750 -o "$u" -g xbridge-node "/var/lib/xbridge-auth/$u" || :
    fi
done

# SELinux: give /opt/xbridge and /etc/xbridge their default labels when available.
if command -v restorecon >/dev/null 2>&1; then
    restorecon -R /opt/xbridge /etc/xbridge >/dev/null 2>&1 || :
fi

if [ -d /run/systemd/system ]; then
    systemctl daemon-reload >/dev/null 2>&1 || :
    if [ "$1" -eq 1 ]; then
        systemctl enable --now xbridge-activate.socket xbridge-pam.service >/dev/null 2>&1 || :
    else
        for unit in xbridge-activate.socket xbridge-pam.service xbridge-node.service; do
            if systemctl is-active --quiet "$unit" 2>/dev/null || systemctl is-enabled --quiet "$unit" 2>/dev/null; then
                systemctl restart "$unit" >/dev/null 2>&1 || :
            fi
        done
        active_units=$(systemctl list-units --plain --no-legend --state=active 'xbridge-session@*.service' 2>/dev/null | awk '{printf "%s%s", (NR>1 ? " " : ""), $1}')
        if [ -n "$active_units" ]; then
            echo "xbridge: preserved running user session daemon(s) ($active_units); existing desktops stay alive and will pick up the new binary on next session daemon restart." >&2
        fi
    fi
    for svc in sshd.service ssh.service; do
        if systemctl is-active --quiet "$svc" 2>/dev/null; then
            if [ -x /usr/sbin/sshd ] && /usr/sbin/sshd -t >/dev/null 2>&1; then
                systemctl reload "$svc" >/dev/null 2>&1 || :
            fi
        fi
    done
fi

if [ "$1" -eq 1 ]; then
    cat <<'MSG'
----------------------------------------------------------------------
X-Bridge installed to /opt/xbridge (/usr/bin/xb-server).

Quickstart (choose ONE mode):
  1) Personal single-user mode (127.0.0.1:14501 with auto-TLS; edit
     /etc/xbridge/user.env or ~/.config/xbridge/user.env):
       systemctl --user enable --now xbridge

  2) Multi-user / HPC node gateway mode (0.0.0.0:14500, on-demand
     per-user sessions):
       sudo usermod -aG xbridge-admins <admin_user>
       sudo systemctl enable --now xbridge-node

  If firewalld is enabled, open TCP port 14500:
       sudo firewall-cmd --permanent --add-port=14500/tcp && sudo firewall-cmd --reload
----------------------------------------------------------------------
MSG
fi
exit 0
