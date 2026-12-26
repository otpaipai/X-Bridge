#!/usr/bin/env python3
"""Build a self-contained Debian/Ubuntu (.deb) package for Ubuntu 26.04 amd64.

Reuses the verified Linux preview archive produced by packaging/build.sh so that
installed binaries and BUILD.txt (source sha256) match the paired Windows client.
"""
from pathlib import Path
import hashlib
import math
import os
import shutil
import subprocess as sp
import tarfile
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / 'dist'
DEFAULT_VERSION = '0.7.0'
DEFAULT_DEB_VERSION = f'{DEFAULT_VERSION}~preview-1'


def _resolve_version() -> str:
    raw = tomllib.loads((ROOT / 'Cargo.toml').read_text())['workspace']['package']['version']
    parts = tuple(int(p) for p in raw.split('.')[:3] if p.isdigit())
    return DEFAULT_VERSION if parts < (0, 7, 0) else raw


VERSION = _resolve_version()
DEB_VERSION = f'{VERSION}~preview-1' if VERSION != DEFAULT_VERSION else DEFAULT_DEB_VERSION
DEB_NAME = f'xbridge_{DEB_VERSION}_amd64.deb'
LINUX_TAR = OUT / f'X-Bridge-{VERSION}-preview-ubuntu-26.04-x64.tar.gz'


PAM_CONF = """#%PAM-1.0
# X-Bridge native TLS password authentication (local Unix, NIS, LDAP, SSSD)
@include common-auth
account required pam_nologin.so
@include common-account
"""

PAM_SESSION_CONF = """#%PAM-1.0
# PAM session stack for X-Bridge per-user desktop services (limits, umask, systemd-logind)
account required pam_nologin.so
@include common-account
@include common-session
"""

SSHD_CONF = """# X-Bridge binary transport subsystem for SSH connection & 1-click TLS pairing
Subsystem xbridge /opt/xbridge/xb-gateway
"""

UFW_CONF = """[X-Bridge]
title=X-Bridge Remote Desktop
description=Lossless X11 remote desktop TLS 1.3 transport for EDA and HPC
ports=14500/tcp
"""

USER_ENV = """# Default settings for per-user X-Bridge service (systemctl --user start xbridge)
# Override per-user in ~/.config/xbridge/user.env
# Note: TCP port 14500 is owned by the system-wide xbridge-node.service gateway.
XBRIDGE_LISTEN=127.0.0.1:14501
XBRIDGE_PROFILE=eda
XBRIDGE_DESKTOP=auto
XBRIDGE_PASSWORD_AUTH=auto
XBRIDGE_EXTRA_ARGS=
"""

NODE_ENV = """# Settings for multi-user / HPC cluster node gateway (xbridge-node.service)
# --node-name automatically falls back to the system hostname when omitted.
# INGRESS_UID automatically resolves the 'xbridge-node' system account UID when empty.
XBRIDGE_NODE_LISTEN=0.0.0.0:14500
XBRIDGE_PASSWORD_AUTH=auto
XBRIDGE_ADMIN_GROUP=xbridge-admins
INGRESS_UID=
XBRIDGE_NODE_EXTRA_ARGS=
XBRIDGE_SESSION_EXTRA_ARGS=
"""

XSTARTUP_EXAMPLE = """#!/bin/sh
# Optional administrator-wide X-Bridge desktop startup profile template.
# Copy or rename to /etc/xbridge/xstartup and `chmod 755 /etc/xbridge/xstartup`
# to enforce a cluster-wide desktop or EDA environment across all users
# (individual users can still override via ~/.config/xbridge/xstartup).
#
# Example 1: Load site EDA modules and start standard XFCE
# [ -r /etc/profile.d/modules.sh ] && . /etc/profile.d/modules.sh
# exec startxfce4
#
# Example 2: Ultra-lightweight EDA window manager + terminal only
# xfwm4 --compositor=off &
# exec xfce4-terminal
"""

LIGHT_EDA_PROFILE_EXAMPLE = """# Optional administrator-published X-Bridge desktop profile (ETX-style catalog item).
# Copy or rename to /etc/xbridge/profiles.d/light-eda.conf (owned by root:root, mode 0644)
# so users can choose it per session in the Launcher UI or via `--desktop-profile light-eda`.
id=light-eda
label=轻量 EDA 环境 (xfwm4 + 终端)
exec=xfwm4 --compositor=off & if command -v xfce4-terminal >/dev/null 2>&1; then exec xfce4-terminal; else exec xterm; fi
"""

PRE_SESSION_SITE_ENV_EXAMPLE = """# Optional mandatory cluster-wide pre-session environment hook.
# Copy or rename to /etc/xbridge/pre-session.d/00-site-env.sh (owned by root:root, mode 0644)
# to pre-load Environment Modules, EDA tool paths, and license servers before every user desktop.
#
# if [ -r /etc/profile.d/modules.sh ]; then
#     . /etc/profile.d/modules.sh
#     module load eda/base 2>/dev/null || true
# fi
# export CDS_LIC_FILE="5280@lic01.internal"
# export SNPSLMD_LICENSE_FILE="27020@lic01.internal"
#
# Optional: protect desktop daemons from incompatible user LD_LIBRARY_PATH
# (original value is preserved in XB_USER_LD_LIBRARY_PATH for terminal shells)
# export XBRIDGE_CLEAN_DE_LIBS=1
"""

XB_GATEWAY = """#!/usr/bin/env bash
set -euo pipefail
uid=$(id -u)

find_live_sock() {
    local sock tmp_base="/tmp/xbridge-run-${uid}"
    for sock in \\
        "/run/xbridge-${uid}/service.sock" \\
        "/run/user/${uid}/xbridge/service.sock" \\
        "${XDG_RUNTIME_DIR:-/nonexistent}/xbridge/service.sock" \\
        "${tmp_base}/xbridge/service.sock" \\
        "${HOME:-/nonexistent}/.local/share/xbridge/run/xbridge/service.sock"; do
        if [[ "$sock" == "${tmp_base}/"* ]]; then
            [[ -d "$tmp_base" && ! -L "$tmp_base" && -O "$tmp_base" ]] || continue
        fi
        if [[ -S "$sock" ]] && /opt/xbridge/xb-server list --socket "$sock" >/dev/null 2>&1; then
            printf '%s\\n' "$sock"
            return 0
        fi
    done
    return 1
}

if sock=$(find_live_sock); then
    exec /opt/xbridge/xb-server gateway --socket "$sock"
fi

# On-demand activation via systemd xbridge-activate.socket when multi-user mode is present
if [[ -S /run/xbridge-activate/activate.sock ]] && command -v python3 >/dev/null 2>&1; then
    python3 - "$uid" <<'PY' >/dev/null 2>&1 || true
import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(5.0)
s.connect("/run/xbridge-activate/activate.sock")
s.sendall((sys.argv[1] + "\\n").encode())
s.recv(64)
s.close()
PY
    for _ in $(seq 1 40); do
        if sock=$(find_live_sock); then
            exec /opt/xbridge/xb-server gateway --socket "$sock"
        fi
        sleep 0.05
    done
fi

# Fallback: auto-spawn per-user background daemon on node-local runtime storage
if [[ -n "${XDG_RUNTIME_DIR:-}" && -d "${XDG_RUNTIME_DIR}" && ! -L "${XDG_RUNTIME_DIR}" && -O "${XDG_RUNTIME_DIR}" ]]; then
    RUN_BASE="${XDG_RUNTIME_DIR}"
else
    RUN_BASE="/tmp/xbridge-run-${uid}"
    if [[ -L "$RUN_BASE" || ( -e "$RUN_BASE" && ! -O "$RUN_BASE" ) ]]; then
        echo "xbridge: unsafe runtime directory $RUN_BASE" >&2
        exit 1
    fi
    install -d -m 0700 "$RUN_BASE"
    chmod 0700 "$RUN_BASE"
fi
if [[ ! -O "$RUN_BASE" || -L "$RUN_BASE" ]]; then
    echo "xbridge: unsafe runtime directory $RUN_BASE" >&2
    exit 1
fi
SOCK="${RUN_BASE}/xbridge/service.sock"
XBRIDGE_NO_LISTEN=1 setsid /opt/xbridge/xb-user-serve </dev/null >/dev/null 2>&1 &
for _ in $(seq 1 50); do
    if [[ -S "$SOCK" ]] && /opt/xbridge/xb-server list --socket "$SOCK" >/dev/null 2>&1; then
        exec /opt/xbridge/xb-server gateway --socket "$SOCK"
    fi
    sleep 0.05
done
exec /opt/xbridge/xb-server gateway --socket "$SOCK"
"""

XB_USER_SERVE = """#!/usr/bin/env bash
set -euo pipefail
uid=$(id -u)
if [[ -r /etc/default/locale ]]; then
    # shellcheck disable=SC1091
    source /etc/default/locale || true
    export LANG="${LANG:-C.UTF-8}"
fi
if [[ -r /etc/xbridge/user.env ]]; then
    # shellcheck disable=SC1091
    source /etc/xbridge/user.env
fi
if [[ -n "${HOME:-}" && -r "${HOME}/.config/xbridge/user.env" ]]; then
    # shellcheck disable=SC1091
    source "${HOME}/.config/xbridge/user.env"
fi

if [[ -n "${XDG_RUNTIME_DIR:-}" && -d "${XDG_RUNTIME_DIR}" && ! -L "${XDG_RUNTIME_DIR}" && -O "${XDG_RUNTIME_DIR}" ]]; then
    RUN_BASE="${XDG_RUNTIME_DIR}"
else
    RUN_BASE="/tmp/xbridge-run-${uid}"
    if [[ -L "$RUN_BASE" || ( -e "$RUN_BASE" && ! -O "$RUN_BASE" ) ]]; then
        echo "xbridge: unsafe runtime directory $RUN_BASE" >&2
        exit 1
    fi
    install -d -m 0700 "$RUN_BASE"
    chmod 0700 "$RUN_BASE"
fi
if [[ ! -d "$RUN_BASE" || ! -O "$RUN_BASE" || -L "$RUN_BASE" ]]; then
    echo "xbridge: unsafe runtime directory $RUN_BASE" >&2
    exit 1
fi

RUN_DIR="${RUN_BASE}/xbridge"
if [[ -L "$RUN_DIR" || ( -e "$RUN_DIR" && ! -O "$RUN_DIR" ) ]]; then
    echo "xbridge: unsafe runtime directory $RUN_DIR" >&2
    exit 1
fi
install -d -m 0700 "$RUN_DIR"
if [[ ! -d "$RUN_DIR" || ! -O "$RUN_DIR" || -L "$RUN_DIR" ]]; then
    echo "xbridge: unsafe runtime directory $RUN_DIR" >&2
    exit 1
fi

PROFILES_DIR="${XBRIDGE_PROFILES_DIR:-/var/tmp/xbridge-${uid}}"
if [[ -L "$PROFILES_DIR" || ( -e "$PROFILES_DIR" && ! -O "$PROFILES_DIR" ) ]]; then
    echo "xbridge: unsafe profiles directory $PROFILES_DIR" >&2
    exit 1
fi
install -d -m 0700 "$PROFILES_DIR"
if [[ ! -d "$PROFILES_DIR" || ! -O "$PROFILES_DIR" || -L "$PROFILES_DIR" ]]; then
    echo "xbridge: unsafe profiles directory $PROFILES_DIR" >&2
    exit 1
fi
chmod 0700 "$PROFILES_DIR"

if [[ -n "${HOME:-}" && -d "${HOME}" && -w "${HOME}" ]]; then
    install -d -m 0700 "${HOME}/.config/xbridge" || true
fi

PINYIN_ARGS=()
if [[ -x /usr/bin/fcitx5 && -r /usr/share/fcitx5/inputmethod/pinyin.conf ]]; then
    PINYIN_ARGS=(--pinyin)
fi

LISTEN_ARGS=()
if [[ "${XBRIDGE_NO_LISTEN:-0}" != "1" && -n "${XBRIDGE_LISTEN-127.0.0.1:14501}" ]]; then
    LISTEN_ARGS=(
        --listen "${XBRIDGE_LISTEN-127.0.0.1:14501}"
        --auto-tls
        --password-auth "${XBRIDGE_PASSWORD_AUTH:-auto}"
        --pam-service xbridge
    )
fi

EXTRA=()
if [[ -n "${XBRIDGE_EXTRA_ARGS:-}" ]]; then
    read -r -a EXTRA <<<"$XBRIDGE_EXTRA_ARGS"
fi

exec /opt/xbridge/xb-server serve \\
    --socket "$RUN_DIR/service.sock" \\
    --profiles "$PROFILES_DIR" \\
    --xvfb /opt/xbridge/Xvfb \\
    --real-home \\
    --profile "${XBRIDGE_PROFILE:-eda}" \\
    --desktop "${XBRIDGE_DESKTOP:-auto}" \\
    "${LISTEN_ARGS[@]}" \\
    "${PINYIN_ARGS[@]}" \\
    "${EXTRA[@]}"
"""

XB_SESSION_SERVE = """#!/usr/bin/env bash
set -euo pipefail
uid=$(id -u)
if [[ -r /etc/default/locale ]]; then
    # shellcheck disable=SC1091
    source /etc/default/locale || true
    export LANG="${LANG:-C.UTF-8}"
fi

parse_user_env() {
    local file="$1" count=0 line key val sq="'" dq='"' cr=$'\\r'
    local re="^[[:space:]]*(export[[:space:]]+)?(XBRIDGE_PROFILE|XBRIDGE_DESKTOP)=([A-Za-z0-9._-]+|${dq}[A-Za-z0-9._-]+${dq}|${sq}[A-Za-z0-9._-]+${sq})[[:space:]]*(#.*)?$"
    [[ -f "$file" && ! -L "$file" && -r "$file" ]] || return 0
    while IFS= read -r line || [[ -n "$line" ]]; do
        count=$((count + 1))
        (( count <= 256 )) || break
        line="${line:0:512}"
        line="${line%"$cr"}"
        if [[ "$line" =~ $re ]]; then
            key="${BASH_REMATCH[2]}"
            val="${BASH_REMATCH[3]}"
            val="${val#"$dq"}"
            val="${val%"$dq"}"
            val="${val#"$sq"}"
            val="${val%"$sq"}"
            printf -v "$key" '%s' "$val"
        fi
    done < "$file" || true
}

if [[ -n "${HOME:-}" ]]; then
    parse_user_env "${HOME}/.config/xbridge/user.env"
fi
if [[ -r /etc/xbridge/node.env ]]; then
    # shellcheck disable=SC1091
    source /etc/xbridge/node.env
fi

if [[ -n "${HOME:-}" && -d "${HOME}" && -w "${HOME}" ]]; then
    install -d -m 0700 "${HOME}/.config/xbridge" || true
fi

PINYIN_ARGS=()
if [[ -x /usr/bin/fcitx5 && -r /usr/share/fcitx5/inputmethod/pinyin.conf ]]; then
    PINYIN_ARGS=(--pinyin)
fi

INGRESS_UID_VAL="${INGRESS_UID:-}"
if [[ -z "$INGRESS_UID_VAL" ]] && id -u xbridge-node >/dev/null 2>&1; then
    INGRESS_UID_VAL="$(id -u xbridge-node)"
fi
INGRESS_ARGS=()
if [[ -n "$INGRESS_UID_VAL" ]]; then
    INGRESS_ARGS=(--ingress-uid "$INGRESS_UID_VAL")
fi

SHARED_AUTH_ARGS=()
if [[ -d "/var/lib/xbridge-auth/${uid}" ]]; then
    SHARED_AUTH_ARGS=(--extra-authorized-dir "/var/lib/xbridge-auth/${uid}")
fi

TLS_PORT="${XBRIDGE_NODE_LISTEN:-0.0.0.0:14500}"
TLS_PORT="${TLS_PORT##*:}"
PUB_TLS_ARGS=()
if [[ "$TLS_PORT" =~ ^[0-9]+$ ]]; then
    PUB_TLS_ARGS=(
        --public-tls-cert /run/xbridge-node/server.pem
        --public-tls-port "$TLS_PORT"
    )
fi

EXTRA=()
if [[ -n "${XBRIDGE_SESSION_EXTRA_ARGS:-}" ]]; then
    read -r -a EXTRA <<<"$XBRIDGE_SESSION_EXTRA_ARGS"
fi

exec /opt/xbridge/xb-server serve \\
    --socket "/run/xbridge-${uid}/service.sock" \\
    --profiles "/var/lib/xbridge-${uid}" \\
    --xvfb /opt/xbridge/Xvfb \\
    --real-home \\
    --profile "${XBRIDGE_PROFILE:-eda}" \\
    --desktop "${XBRIDGE_DESKTOP:-auto}" \\
    "${INGRESS_ARGS[@]}" \\
    "${SHARED_AUTH_ARGS[@]}" \\
    "${PUB_TLS_ARGS[@]}" \\
    "${PINYIN_ARGS[@]}" \\
    "${EXTRA[@]}"
"""

XB_NODE_SERVE = """#!/usr/bin/env bash
set -euo pipefail
if [[ -r /etc/xbridge/node.env ]]; then
    # shellcheck disable=SC1091
    source /etc/xbridge/node.env
fi

STATE_DIR="/var/lib/xbridge-node"
install -d -m 0700 "$STATE_DIR" "$STATE_DIR/tls"

ACTIVATE_ARGS=()
if [[ -S /run/xbridge-activate/activate.sock ]]; then
    ACTIVATE_ARGS=(--activate-socket /run/xbridge-activate/activate.sock)
fi

EXTRA=()
if [[ -n "${XBRIDGE_NODE_EXTRA_ARGS:-}" ]]; then
    read -r -a EXTRA <<<"$XBRIDGE_NODE_EXTRA_ARGS"
fi

exec /opt/xbridge/xb-server node \\
    --listen "${XBRIDGE_NODE_LISTEN:-0.0.0.0:14500}" \\
    --auto-tls \\
    --tls-dir "$STATE_DIR/tls" \\
    --public-cert-out /run/xbridge-node/server.pem \\
    --shared-authorized-root /var/lib/xbridge-auth \\
    --password-auth "${XBRIDGE_PASSWORD_AUTH:-auto}" \\
    --pam-service xbridge \\
    --admin-group "${XBRIDGE_ADMIN_GROUP:-xbridge-admins}" \\
    "${ACTIVATE_ARGS[@]}" \\
    "${EXTRA[@]}"
"""

XB_ACTIVATE_DAEMON = """#!/usr/bin/env python3
\"\"\"Minimal systemd socket-activated helper for on-demand xbridge-session@<UID>.

Verifies SO_PEERCRED so ONLY:
  - xbridge-node (after authenticating a user via PAM/TLS), OR
  - the user themselves (peer_uid == target_uid, e.g. over SSH xb-gateway)
can start xbridge-session@<target_uid>.service for regular UIDs (1000..65533).
Exits automatically after 30 seconds of inactivity (zero idle RAM).
\"\"\"
import grp
import os
from pathlib import Path
import pwd
import select
import socket
import struct
import subprocess as sp
import sys

AUTH_ROOT = Path('/var/lib/xbridge-auth')


def handle_conn(conn: socket.socket, node_uid: int, node_gid: int) -> None:
    conn.settimeout(3.0)
    creds = conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize('3i'))
    _pid, peer_uid, _peer_gid = struct.unpack('3i', creds)
    raw = b''
    while b'\\n' not in raw and len(raw) < 32:
        chunk = conn.recv(32 - len(raw))
        if not chunk:
            break
        raw += chunk
    text = raw.decode('utf-8', errors='replace').strip()
    if not text.isdigit():
        conn.sendall(b'ERR invalid uid\\n')
        return
    target_uid = int(text)
    if target_uid < 1000 or target_uid >= 65534:
        conn.sendall(b'ERR system uid forbidden\\n')
        return
    if peer_uid != node_uid and peer_uid != target_uid:
        conn.sendall(b'ERR unauthorized caller\\n')
        return
    try:
        pw = pwd.getpwuid(target_uid)
    except KeyError:
        conn.sendall(b'ERR unknown uid\\n')
        return
    if pw.pw_name in ('root', 'nobody', 'xbridge-node'):
        conn.sendall(b'ERR forbidden account\\n')
        return

    AUTH_ROOT.mkdir(mode=0o751, parents=True, exist_ok=True)
    os.chown(AUTH_ROOT, 0, node_gid)
    os.chmod(AUTH_ROOT, 0o751)

    user_auth = AUTH_ROOT / str(target_uid)
    user_auth.mkdir(mode=0o750, exist_ok=True)
    os.chown(user_auth, target_uid, node_gid)
    os.chmod(user_auth, 0o750)

    res = sp.run(
        ['/usr/bin/systemctl', 'start', f'xbridge-session@{target_uid}.service'],
        stdin=sp.DEVNULL,
        capture_output=True,
        text=True,
        timeout=10,
    )
    if res.returncode != 0:
        msg = (res.stderr or res.stdout or 'systemctl failed').splitlines()[0][:120]
        conn.sendall(f'ERR {msg}\\n'.encode('utf-8', errors='replace'))
        return
    conn.sendall(b'OK\\n')


def main() -> int:
    if int(os.environ.get('LISTEN_FDS', '0')) < 1:
        sys.stderr.write('xb-activate-daemon requires systemd socket activation\\n')
        return 1
    node_pw = pwd.getpwnam('xbridge-node')
    node_gr = grp.getgrnam('xbridge-node')
    srv = socket.fromfd(3, socket.AF_UNIX, socket.SOCK_STREAM)
    srv.setblocking(False)
    while True:
        readable, _, _ = select.select([srv], [], [], 30.0)
        if not readable:
            return 0
        conn, _ = srv.accept()
        try:
            handle_conn(conn, node_pw.pw_uid, node_gr.gr_gid)
        except Exception as exc:
            try:
                conn.sendall(f'ERR {exc}\\n'.encode('utf-8', errors='replace'))
            except Exception:
                pass
        finally:
            conn.close()


if __name__ == '__main__':
    raise SystemExit(main())
"""

USER_UNIT = """[Unit]
Description=X-Bridge Personal Remote Desktop Service
After=default.target

[Service]
Type=simple
ExecStart=/opt/xbridge/xb-user-serve
KillMode=mixed
TimeoutStopSec=30s
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
"""

ACTIVATE_SOCKET_UNIT = """[Unit]
Description=X-Bridge On-Demand User Session Activator Socket

[Socket]
ListenStream=/run/xbridge-activate/activate.sock
DirectoryMode=0755
SocketMode=0666
Accept=no

[Install]
WantedBy=sockets.target
"""

ACTIVATE_SERVICE_UNIT = """[Unit]
Description=X-Bridge On-Demand User Session Activator
Requires=xbridge-activate.socket

[Service]
Type=simple
ExecStart=/opt/xbridge/xb-activate-daemon
NoNewPrivileges=yes
PrivateTmp=yes
"""

NODE_UNIT = """[Unit]
Description=X-Bridge Multi-User & HPC Cluster TLS Gateway
After=network-online.target xbridge-activate.socket
Wants=network-online.target xbridge-activate.socket

[Service]
Type=simple
User=xbridge-node
Group=xbridge-node
SupplementaryGroups=shadow
UMask=0077
StateDirectory=xbridge-node
StateDirectoryMode=0700
RuntimeDirectory=xbridge-node
RuntimeDirectoryMode=0755
EnvironmentFile=-/etc/xbridge/node.env
ExecStart=/opt/xbridge/xb-node-serve
NoNewPrivileges=yes
PrivateTmp=yes
PrivateDevices=yes
ProtectSystem=strict
ReadWritePaths=/var/lib/xbridge-node /run/xbridge-node -/run/xbridge-activate -/run/faillock
StandardOutput=journal
StandardError=journal
SyslogIdentifier=xbridge-node
SyslogFacility=authpriv
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
CapabilityBoundingSet=
Restart=on-failure
RestartSec=3

[Install]
WantedBy=multi-user.target
"""

SESSION_TEMPLATE_UNIT = """[Unit]
Description=X-Bridge Per-User Session Service for UID %i
After=local-fs.target remote-fs.target systemd-user-sessions.service nss-user-lookup.target

[Service]
Type=simple
User=%i
PAMName=xbridge-session
LimitNOFILE=524288
RuntimeDirectory=xbridge-%i
RuntimeDirectoryMode=0700
StateDirectory=xbridge-%i
StateDirectoryMode=0700
EnvironmentFile=-/etc/xbridge/node.env
ExecStart=/opt/xbridge/xb-session-serve
KillMode=mixed
TimeoutStopSec=30s
Restart=on-failure
RestartSec=3

[Install]
WantedBy=multi-user.target
"""

POSTINST = """#!/bin/sh
set -e

if [ "$1" = "configure" ]; then
    if ! getent group xbridge-admins >/dev/null 2>&1; then
        groupadd --system xbridge-admins >/dev/null 2>&1 || true
    fi
    if ! getent passwd xbridge-node >/dev/null 2>&1; then
        useradd --system --user-group --home-dir /var/lib/xbridge-node \\
            --no-create-home --shell /usr/sbin/nologin xbridge-node
    fi
    install -d -m 0700 -o xbridge-node -g xbridge-node /var/lib/xbridge-node
    install -d -m 0751 -o root -g xbridge-node /var/lib/xbridge-auth

    # Ensure shared auth directory exists for any already-active xbridge-session@<uid>
    for d in /run/xbridge-*; do
        u=${d#/run/xbridge-}
        case "$u" in
            ''|*[!0-9]*) continue ;;
        esac
        if [ "$u" -ge 1000 ] 2>/dev/null; then
            install -d -m 0750 -o "$u" -g xbridge-node "/var/lib/xbridge-auth/$u" || true
        fi
    done

    if [ -d /run/systemd/system ]; then
        systemctl daemon-reload >/dev/null 2>&1 || true
        if [ -z "${2:-}" ]; then
            systemctl enable --now xbridge-activate.socket >/dev/null 2>&1 || true
        elif systemctl is-active --quiet xbridge-activate.socket 2>/dev/null || systemctl is-enabled --quiet xbridge-activate.socket 2>/dev/null; then
            systemctl restart xbridge-activate.socket >/dev/null 2>&1 || true
        fi
        if systemctl is-active --quiet xbridge-node.service 2>/dev/null || systemctl is-enabled --quiet xbridge-node.service 2>/dev/null; then
            systemctl restart xbridge-node.service >/dev/null 2>&1 || true
        fi
        if [ -n "${2:-}" ]; then
            active_units=$(systemctl list-units --plain --no-legend --state=active 'xbridge-session@*.service' 2>/dev/null | awk '{printf "%s%s", (NR>1 ? " " : ""), $1}')
            if [ -n "$active_units" ]; then
                echo "xbridge: preserved running user session daemon(s) ($active_units); existing desktops stay alive and will pick up the new binary on next session daemon restart." >&2
            fi
        fi
        if systemctl is-active --quiet ssh.service 2>/dev/null; then
            if [ -x /usr/sbin/sshd ] && /usr/sbin/sshd -t >/dev/null 2>&1; then
                systemctl reload ssh.service >/dev/null 2>&1 || true
            fi
        elif systemctl is-active --quiet sshd.service 2>/dev/null; then
            if [ -x /usr/sbin/sshd ] && /usr/sbin/sshd -t >/dev/null 2>&1; then
                systemctl reload sshd.service >/dev/null 2>&1 || true
            fi
        fi
    fi

    cat <<'EOF'
----------------------------------------------------------------------
X-Bridge installed to /opt/xbridge (/usr/bin/xb-server).

Quickstart (choose ONE mode):
  1) Personal single-user mode (listens on 127.0.0.1:14501 with auto-TLS;
     edit /etc/xbridge/user.env or ~/.config/xbridge/user.env to change):
       systemctl --user enable --now xbridge

  2) Multi-user / HPC node gateway mode (listens on 0.0.0.0:14500 with
     on-demand per-user sessions):
       sudo usermod -aG xbridge-admins <admin_user>
       sudo systemctl enable --now xbridge-node

  Note: If UFW firewall is enabled, open TCP port 14500:
       sudo ufw allow 14500/tcp
----------------------------------------------------------------------
EOF
fi
exit 0
"""

PRERM = """#!/bin/sh
set -e
if { [ "$1" = "remove" ] || [ "$1" = "deconfigure" ]; } && [ -d /run/systemd/system ]; then
    systemctl stop 'xbridge-session@*.service' xbridge-activate.socket xbridge-activate.service xbridge-node.service xbridge.service >/dev/null 2>&1 || true
    for d in /run/user/*; do
        u=${d#/run/user/}
        case "$u" in
            ''|*[!0-9]*) continue ;;
        esac
        if [ -S "$d/systemd/private" ]; then
            systemctl --user -M "${u}@" stop xbridge.service >/dev/null 2>&1 || true
        fi
    done
fi
exit 0
"""

POSTRM = """#!/bin/sh
set -e
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload >/dev/null 2>&1 || true
    if systemctl is-active --quiet ssh.service 2>/dev/null; then
        systemctl reload ssh.service >/dev/null 2>&1 || true
    fi
fi
exit 0
"""


def write_text(path: Path, content: str, mode: int = 0o644):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding='utf-8')
    path.chmod(mode)


def build_deb(
    rebuild_tar: bool = False,
    linux_tar: Path | None = None,
    out_dir: Path | None = None,
    deb_version: str | None = None,
) -> Path:
    tar_path = linux_tar or LINUX_TAR
    target_out = out_dir or OUT
    pkg_version = deb_version or DEB_VERSION
    pkg_name = f'xbridge_{pkg_version}_amd64.deb'
    if (rebuild_tar or not tar_path.is_file()) and linux_tar is None:
        sp.run(['bash', str(ROOT / 'packaging/build.sh')], cwd=ROOT, check=True)
    if not tar_path.is_file():
        raise FileNotFoundError(f'Missing Linux bundle {tar_path}')

    tar_stem = tar_path.name.removesuffix('.tar.gz')
    prefix = f'{tar_stem}/'
    with tempfile.TemporaryDirectory(prefix='xbridge-deb-') as tmp:
        stage = Path(tmp) / 'pkg'
        opt = stage / 'opt/xbridge'
        opt.mkdir(parents=True, mode=0o755)

        with tarfile.open(tar_path, 'r:gz') as tar:
            for member in tar.getmembers():
                if not member.name.startswith(prefix):
                    continue
                rel = member.name[len(prefix):]
                if not rel or rel.startswith('systemd/'):
                    continue
                dest = opt / rel
                dest.parent.mkdir(parents=True, exist_ok=True)
                data = tar.extractfile(member)
                if data is not None:
                    dest.write_bytes(data.read())
                    dest.chmod(member.mode & 0o777)

        # Helper scripts & systemd units
        write_text(opt / 'xb-gateway', XB_GATEWAY, 0o755)
        write_text(opt / 'xb-user-serve', XB_USER_SERVE, 0o755)
        write_text(opt / 'xb-session-serve', XB_SESSION_SERVE, 0o755)
        write_text(opt / 'xb-node-serve', XB_NODE_SERVE, 0o755)
        write_text(opt / 'xb-activate-daemon', XB_ACTIVATE_DAEMON, 0o755)

        usr_bin = stage / 'usr/bin'
        usr_bin.mkdir(parents=True, mode=0o755)
        for prog in ('xb-server', 'xb-client', 'xb-replay'):
            (usr_bin / prog).symlink_to(f'/opt/xbridge/{prog}')

        write_text(stage / 'etc/pam.d/xbridge', PAM_CONF, 0o644)
        write_text(stage / 'etc/pam.d/xbridge-session', PAM_SESSION_CONF, 0o644)
        write_text(stage / 'etc/ssh/sshd_config.d/xbridge.conf', SSHD_CONF, 0o644)
        write_text(stage / 'etc/ufw/applications.d/xbridge', UFW_CONF, 0o644)
        write_text(stage / 'etc/xbridge/user.env', USER_ENV, 0o644)
        write_text(stage / 'etc/xbridge/node.env', NODE_ENV, 0o644)
        write_text(stage / 'etc/xbridge/xstartup.example', XSTARTUP_EXAMPLE, 0o644)
        write_text(
            stage / 'etc/xbridge/profiles.d/light-eda.conf.example',
            LIGHT_EDA_PROFILE_EXAMPLE,
            0o644,
        )
        write_text(
            stage / 'etc/xbridge/pre-session.d/00-site-env.sh.example',
            PRE_SESSION_SITE_ENV_EXAMPLE,
            0o644,
        )

        write_text(stage / 'usr/lib/systemd/user/xbridge.service', USER_UNIT, 0o644)
        write_text(stage / 'usr/lib/systemd/system/xbridge-activate.socket', ACTIVATE_SOCKET_UNIT, 0o644)
        write_text(stage / 'usr/lib/systemd/system/xbridge-activate.service', ACTIVATE_SERVICE_UNIT, 0o644)
        write_text(stage / 'usr/lib/systemd/system/xbridge-node.service', NODE_UNIT, 0o644)
        write_text(stage / 'usr/lib/systemd/system/xbridge-session@.service', SESSION_TEMPLATE_UNIT, 0o644)

        doc_dir = stage / 'usr/share/doc/xbridge'
        doc_dir.mkdir(parents=True, mode=0o755)
        shutil.copyfile(opt / 'notices/cargo.txt', doc_dir / 'copyright')
        (doc_dir / 'copyright').chmod(0o644)

        # Compute Installed-Size in KiB and md5sums
        total_bytes = 0
        md5_lines = []
        for p in sorted(stage.rglob('*')):
            if p.is_symlink():
                continue
            if p.is_file():
                raw = p.read_bytes()
                total_bytes += len(raw)
                rel = p.relative_to(stage).as_posix()
                digest = hashlib.md5(raw).hexdigest()
                md5_lines.append(f'{digest}  {rel}\n')
        installed_kib = max(1, math.ceil(total_bytes / 1024))

        debian = stage / 'DEBIAN'
        debian.mkdir(mode=0o755)
        control = f"""Package: xbridge
Version: {pkg_version}
Section: x11
Priority: optional
Architecture: amd64
Installed-Size: {installed_kib}
Maintainer: X-Bridge Developers <noreply@xbridge.local>
Depends: libc6 (>= 2.38), libpam0g, libssl3t64, libxfont2, libgl1, libglx-mesa0, libgl1-mesa-dri, libpixman-1-0, libxau6, libxdmcp6, python3, dbus-user-session | dbus-x11, x11-common, x11-xserver-utils, xfce4-session, xfwm4, xfce4-settings, xfce4-panel, xfdesktop4, thunar, xterm, x11-xkb-utils, xkb-data, xfonts-base
Recommends: fcitx5, fcitx5-pinyin, fonts-noto-cjk, numactl, openssh-server, openssl
Description: Lossless X11 remote desktop server and client for EDA and HPC
 X-Bridge provides a persistent, lossless X11 remote desktop optimized for
 CAD/EDA and multi-node HPC environments. Includes the custom capture Xvfb,
 xb-server (with automatic TLS bootstrap, Linux PAM / NIS / LDAP login,
 on-demand per-user session activation, hot-reloaded device certificate
 pairing, and Mode 1 admin shadow co-viewing), and CLI verification tools.
"""
        write_text(debian / 'control', control, 0o644)
        write_text(
            debian / 'conffiles',
            '/etc/pam.d/xbridge\n'
            '/etc/pam.d/xbridge-session\n'
            '/etc/ssh/sshd_config.d/xbridge.conf\n'
            '/etc/ufw/applications.d/xbridge\n'
            '/etc/xbridge/user.env\n'
            '/etc/xbridge/node.env\n',
            0o644,
        )
        write_text(debian / 'md5sums', ''.join(md5_lines), 0o644)
        write_text(debian / 'postinst', POSTINST, 0o755)
        write_text(debian / 'prerm', PRERM, 0o755)
        write_text(debian / 'postrm', POSTRM, 0o755)

        # Normalize directory modes
        for d in stage.rglob('*'):
            if d.is_dir():
                d.chmod(0o755)

        target_out.mkdir(parents=True, exist_ok=True)
        out_deb = target_out / pkg_name
        sp.run(
            ['dpkg-deb', '--root-owner-group', '-Zxz', '--build', str(stage), str(out_deb)],
            check=True,
        )
        digest = hashlib.sha256(out_deb.read_bytes()).hexdigest()
        print(f'{out_deb} ({out_deb.stat().st_size} bytes) sha256={digest}')
        return out_deb


if __name__ == '__main__':
    os.umask(0o022)
    build_deb(rebuild_tar='--rebuild' in os.sys.argv)
