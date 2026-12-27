# %postun: $1 is 0 on final removal and >= 1 on upgrade. The xbridge-node account and
# group are kept on removal so file ownership of user data stays resolvable.
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload >/dev/null 2>&1 || :
    for svc in sshd.service ssh.service; do
        if systemctl is-active --quiet "$svc" 2>/dev/null; then
            if [ -x /usr/sbin/sshd ] && /usr/sbin/sshd -t >/dev/null 2>&1; then
                systemctl reload "$svc" >/dev/null 2>&1 || :
            fi
        fi
    done
fi
if [ "$1" -eq 0 ]; then
    if [ -x /usr/sbin/sshd ] && /usr/sbin/sshd -T 2>/dev/null | grep -Eiq '^subsystem[[:space:]]+xbridge([[:space:]]|$)'; then
        echo "xbridge: sshd still advertises Subsystem xbridge (check manual edits in /etc/ssh/sshd_config or /etc/ssh/sshd_config.d/xbridge.conf.rpmsave). Remove it if unused, then run sudo sshd -t && sudo systemctl reload sshd." >&2
    fi
    cat >&2 <<'MSG'
xbridge: removed package binaries and stopped services.
  - Modified %config(noreplace) files are preserved as *.rpmsave for manual review.
  - Manual /etc/ssh/sshd_config edits are never deleted automatically.
  - User data (~/.config/xbridge, /var/lib/xbridge-<uid>, /var/tmp/xbridge-<uid>) is preserved.
  - User linger (if enabled) is preserved; disable manually if no longer needed: sudo loginctl disable-linger <user>
MSG
fi
exit 0
