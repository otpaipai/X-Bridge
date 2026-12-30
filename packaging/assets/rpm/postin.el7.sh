# %post (RHEL 7.9 / systemd 219): $1 is the number of installed instances (1 = new install, 2+ = upgrade).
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
            echo "xbridge: preserved running user session daemon(s) ($active_units); existing desktops stay alive. After logging out of all desktops, each owner can run xb-restart-self from SSH." >&2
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

# SSSD preflight
# The administrator can authorize this transaction only. Never source a
# persistent X-Bridge config or infer consent from the presence of SSSD.
ad_domain=${XBRIDGE_SSSD_AD:-}
sssd_found=no
for cfg in /etc/sssd/sssd.conf /etc/sssd/conf.d/*.conf; do
    [ -f "$cfg" ] || continue
    sssd_found=yes
    echo "X-Bridge detected SSSD configuration."
    if [ -z "$ad_domain" ]; then
        /opt/xbridge/xb-sssd-ad || echo "Review the SSSD report and test with sudo /opt/xbridge/check-runtime.sh --auth USER CLIENT_IP." >&2
    else
        # Leave the RPM transaction intact if site policy requires manual review.
        if [ "$ad_domain" = auto ]; then
            /opt/xbridge/xb-sssd-ad --apply-and-restart
        else
            /opt/xbridge/xb-sssd-ad --apply-and-restart --domain="$ad_domain"
        fi || echo "WARNING: X-Bridge installed, but SSSD setup failed. Review the report above before testing AD login." >&2
    fi
    break
done
if [ -n "$ad_domain" ] && [ "$sssd_found" = no ]; then
    echo "WARNING: X-Bridge installed, but no SSSD configuration was found. No mapping added." >&2
fi
# End SSSD preflight

if [ "$1" -eq 1 ]; then
    cat <<'MSG'
----------------------------------------------------------------------
X-Bridge (RHEL / CentOS 7.9 edition) installed to /opt/xbridge (/usr/bin/xb-server).

Check desktop availability as a regular user before creating a desktop:
  /opt/xbridge/check-runtime.sh --desktop auto --real-home
  No X11 desktop? Install GNOME Classic, KDE, xterm, or enable EPEL for MATE/XFCE.

System gateway (recommended for remote / multi-user connections on EL7.9):
  sudo systemctl enable --now xbridge-node
  Native login defaults to PAM. Paired devices also require account approval.
  Check account policy without a password using
    sudo /opt/xbridge/check-runtime.sh --auth USER [CLIENT_IP]
  AD with SSSD: review both PAM service mappings with sudo /opt/xbridge/xb-sssd-ad
  SSSD checks are read-only unless XBRIDGE_SSSD_AD was set for this RPM transaction.
  Connect to HOST:14500.

Standalone / SSH mode (systemctl --user is not supported on RHEL 7 systemd 219):
  OpenSSH 7.4 ignores /etc/ssh/sshd_config.d/*.conf. To enable SSH transport,
  add once in the global section of /etc/ssh/sshd_config before Match:
    Subsystem xbridge /opt/xbridge/xb-gateway
  Then run sudo sshd -t && sudo systemctl reload sshd.

  xb-server list shows the current service without starting a second one.
  Disconnect to retain work. Logging out of the desktop or stopping its service closes applications.
----------------------------------------------------------------------
MSG
fi
if [ -d /run/systemd/system ]; then
    /opt/xbridge/check-runtime.sh --ssh || echo "X-Bridge TLS can be used independently of SSH." >&2
fi
exit 0
