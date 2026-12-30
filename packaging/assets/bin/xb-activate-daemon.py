#!/usr/bin/env python3
"""Minimal systemd socket-activated helper for on-demand xbridge-session@<UID>.

Verifies SO_PEERCRED so ONLY:
  - xbridge-node (after authenticating a user via PAM/TLS), OR
  - the user themselves (peer_uid == target_uid, e.g. over SSH xb-gateway)
can start xbridge-session@<target_uid>.service for regular UIDs (>= 1000,
excluding nobody/65534 and INVALID_UID/4294967295; supports enterprise
LDAP/SSSD/AD UIDs >= 65534).
Handles concurrent client sockets via ThreadPoolExecutor(max_workers=8) and
exits automatically after 30 seconds of inactivity (zero idle RAM).
"""
from concurrent.futures import ThreadPoolExecutor
import grp
import os
from pathlib import Path
import pwd
import select
import socket
import stat
import struct
import subprocess as sp
import sys
from typing import Optional, Tuple

AUTH_ROOT = Path('/var/lib/xbridge-auth')
STATE_ROOT = Path('/var/lib')
FORBIDDEN_UIDS = frozenset((65534, 4294967295))
FORBIDDEN_ACCOUNTS = frozenset(('root', 'nobody', 'xbridge-node'))


def validate_target_uid(text: str) -> Tuple[Optional[int], bytes]:
    if not text or not all('0' <= ch <= '9' for ch in text):
        return None, b'ERR invalid uid\n'
    target_uid = int(text)
    if target_uid < 1000 or target_uid in FORBIDDEN_UIDS:
        return None, b'ERR system uid forbidden\n'
    return target_uid, b''


def ensure_user_auth_dir(target_uid: int, node_gid: int) -> Path:
    AUTH_ROOT.mkdir(mode=0o751, parents=True, exist_ok=True)
    os.chown(AUTH_ROOT, 0, node_gid)
    os.chmod(AUTH_ROOT, 0o751)

    user_auth = AUTH_ROOT / str(target_uid)
    user_auth.mkdir(mode=0o2750, exist_ok=True)
    os.chown(user_auth, target_uid, node_gid)
    os.chmod(user_auth, 0o2750)
    return user_auth


def ensure_user_state_dir(target_uid: int, user_gid: int, root: Path = STATE_ROOT) -> Path:
    state_dir = root / f'xbridge-{target_uid}'
    try:
        st = os.lstat(str(state_dir))
    except FileNotFoundError:
        state_dir.mkdir(mode=0o700)
        os.chown(str(state_dir), target_uid, user_gid)
        os.chmod(str(state_dir), 0o700)
        return state_dir
    if not stat.S_ISDIR(st.st_mode):
        raise RuntimeError(f'unsafe non-directory {state_dir}')
    if st.st_uid != target_uid:
        raise RuntimeError(f'unexpected owner on {state_dir}')
    os.chmod(str(state_dir), 0o700)
    return state_dir


def handle_conn(conn: socket.socket, node_uid: int, node_gid: int) -> None:
    conn.settimeout(3.0)
    creds = conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize('iII'))
    _pid, peer_uid, _peer_gid = struct.unpack('iII', creds)
    raw = b''
    while b'\n' not in raw and len(raw) < 32:
        chunk = conn.recv(32 - len(raw))
        if not chunk:
            break
        raw += chunk
    text = raw.decode('utf-8', errors='replace').strip()
    target_uid, err = validate_target_uid(text)
    if target_uid is None:
        conn.sendall(err)
        return
    if peer_uid != node_uid and peer_uid != target_uid:
        conn.sendall(b'ERR unauthorized caller\n')
        return
    try:
        pw = pwd.getpwuid(target_uid)
    except KeyError:
        conn.sendall(b'ERR unknown uid\n')
        return
    if pw.pw_name in FORBIDDEN_ACCOUNTS:
        conn.sendall(b'ERR forbidden account\n')
        return

    ensure_user_auth_dir(target_uid, node_gid)
    ensure_user_state_dir(target_uid, pw.pw_gid)

    res = sp.run(
        ['/usr/bin/systemctl', 'start', f'xbridge-session@{target_uid}.service'],
        stdin=sp.DEVNULL,
        stdout=sp.PIPE,
        stderr=sp.PIPE,
        universal_newlines=True,
        timeout=10,
    )
    if res.returncode != 0:
        msg = (res.stderr or res.stdout or 'systemctl failed').splitlines()[0][:120]
        conn.sendall(f'ERR {msg}\n'.encode('utf-8', errors='replace'))
        return
    conn.sendall(b'OK\n')


def _serve_client(conn: socket.socket, node_uid: int, node_gid: int) -> None:
    try:
        handle_conn(conn, node_uid, node_gid)
    except Exception as exc:
        try:
            conn.sendall(f'ERR {exc}\n'.encode('utf-8', errors='replace'))
        except Exception:
            pass
    finally:
        conn.close()


def main() -> int:
    if int(os.environ.get('LISTEN_FDS', '0')) < 1:
        sys.stderr.write('xb-activate-daemon requires systemd socket activation\n')
        return 1
    node_pw = pwd.getpwnam('xbridge-node')
    node_gr = grp.getgrnam('xbridge-node')
    srv = socket.fromfd(3, socket.AF_UNIX, socket.SOCK_STREAM)
    srv.setblocking(False)
    with ThreadPoolExecutor(max_workers=8) as pool:
        while True:
            readable, _, _ = select.select([srv], [], [], 30.0)
            if not readable:
                return 0
            conn, _ = srv.accept()
            pool.submit(_serve_client, conn, node_pw.pw_uid, node_gr.gr_gid)


if __name__ == '__main__':
    raise SystemExit(main())
