#!/bin/bash
# Opt-in destructive integration test ONLY inside a fresh, disposable VM.
# Boot with xb.test=lifecycle on the kernel command line and systemd as PID 1.
# Supply /test/new.deb or /test/new.rpm, optionally /test/old.{deb,rpm}
# for a live upgrade. Preinstall package dependencies, logind, xterm and
# OpenSSL. Discard the guest disk after each run. Do not bind a host home.
set -Eeuo pipefail
export PATH=/usr/sbin:/usr/bin:/bin:/sbin SYSTEMD_COLORS=0 SYSTEMD_PAGER=cat LANG=C
if ! grep -Eq '(^| )xb[.]test=lifecycle( |$)' /proc/cmdline ||
   [[ $EUID != 0 || $(cat /proc/1/comm) != systemd || -e /opt/xbridge ]] ||
   ! systemd-detect-virt --vm --quiet; then
    echo "This test needs an opted-in disposable systemd VM." >&2
    exit 2
fi
trap 'echo "XBT ERROR at line $LINENO"; journalctl -b --no-pager -n 20 -u "xbridge*" || :' ERR
echo "XBT $(head -n1 /etc/os-release) $(systemctl --version | head -n1) $(openssl version)"
ext=rpm
if [[ -f /test/new.deb ]]; then ext=deb; fi
test -f "/test/new.$ext"
install_pkg() {
    if [[ $ext == deb ]]; then dpkg -i "/test/$1.deb"; else rpm -Uvh "/test/$1.rpm"; fi
}
asuser() { runuser -u p2user -- /usr/bin/xb-server "$@"; }
userctl() {
    runuser -u p2desk -- env XDG_RUNTIME_DIR=/run/user/1092 \
        DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1092/bus systemctl --user "$@"
}
check_units() {
    for unit_name in "$@"; do
        systemctl is-active --quiet "$unit_name"
    done
}

systemctl start systemd-logind.service
useradd --create-home --uid 1091 p2user
useradd --create-home --uid 1092 p2desk
if [[ -f /test/old.$ext ]]; then install_pkg old; else install_pkg new; fi
check_units xbridge-pam.service xbridge-activate.socket
systemctl enable --now xbridge-node.service
echo 'XBT gateway up'
runuser -u p2user -- python3 -c 'import socket
s=socket.socket(socket.AF_UNIX)
s.settimeout(15)
s.connect("/run/xbridge-activate/activate.sock")
s.sendall(b"1091\n")
r=s.recv(256)
assert r.startswith(b"OK"),r'
unit=xbridge-session@1091.service
check_units "$unit"
spid=$(systemctl show --property=MainPID --value "$unit")
asuser create example --size 1280x800 --json
asuser list --json | grep example
xpid=$(pgrep -xu 1091 Xvfb)
echo "XBT active daemon=$spid Xvfb=$xpid"
loginctl enable-linger p2desk
systemctl start user@1092.service
userctl enable --now xbridge.service
personal=$(userctl show --property=MainPID --value xbridge.service)
echo "XBT personal active pid=$personal"
if [[ -f /test/old.$ext ]]; then
    install_pkg new
    check_units xbridge-pam.service xbridge-activate.socket xbridge-node.service "$unit"
    userctl is-active --quiet xbridge.service
    [[ $personal == "$(userctl show --property=MainPID --value xbridge.service)" ]]
    [[ $spid == "$(systemctl show --property=MainPID --value "$unit")" ]]
    [[ $xpid == "$(pgrep -xu 1091 Xvfb)" ]]
    asuser list --json | grep example
    echo 'XBT live upgrade ok'
fi

install -d -o p2user -m 700 /tmp/tls
asuser init-tls --output /tmp/tls/test --host localhost --host 127.0.0.1 --host ::1 --clients 2
keys=/tmp/tls/test
for device in client client-2; do
    openssl verify -purpose sslclient -CAfile "$keys/server/ca.pem" "$keys/$device/client.pem"
    [[ $(stat -c %a "$keys/$device/client.key") == 600 ]]
done
openssl verify -purpose sslserver -verify_hostname localhost -CAfile "$keys/server/ca.pem" "$keys/server/server.pem"
openssl verify -purpose sslserver -verify_ip ::1 -CAfile "$keys/server/ca.pem" "$keys/server/server.pem"
echo 'XBT TLS ok'

systemctl restart xbridge-node.service
asuser list --json | grep example
[[ $xpid == "$(pgrep -xu 1091 Xvfb)" ]]
echo 'XBT node restart ok'
asuser kill example
systemctl restart "$unit"
asuser create after --size 1280x800 --json
asuser kill after
echo 'XBT restarted service ok'

runuser -u p2user -- touch /home/p2user/keep-this
if [[ $ext == deb ]]; then dpkg -r xbridge; else rpm -e xbridge; fi
test ! -e /opt/xbridge/xb-server
test -f /home/p2user/keep-this
test -e /var/lib/systemd/linger/p2desk
if userctl is-active --quiet xbridge.service || [[ -e /proc/$personal ]] ||
   systemctl is-active --quiet xbridge-pam.service xbridge-activate.socket xbridge-node.service "$unit"; then
    echo 'XBT ERROR a service survived package removal'
    exit 1
fi
for name in xbridge-activate.socket xbridge-node.service xbridge-pam.service; do
    test ! -L "/etc/systemd/system/multi-user.target.wants/$name"
    test ! -L "/etc/systemd/system/sockets.target.wants/$name"
done
if [[ $ext == deb ]]; then dpkg --purge xbridge; fi
echo 'XBT PASS'
