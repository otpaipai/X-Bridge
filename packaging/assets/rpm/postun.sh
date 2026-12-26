# %postun: $1 is 0 on final removal and >= 1 on upgrade. The xbridge-node account and
# group are kept on removal so file ownership of user data stays resolvable.
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload >/dev/null 2>&1 || :
    for svc in sshd.service ssh.service; do
        if systemctl is-active --quiet "$svc" 2>/dev/null; then
            systemctl reload "$svc" >/dev/null 2>&1 || :
        fi
    done
fi
exit 0
