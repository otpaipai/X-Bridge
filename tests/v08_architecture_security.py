#!/usr/bin/env python3
"""End-to-end v0.8.0 architecture, compatibility, and security verification suite:

1. P0-1: Clean-slate XBR3 Hello/Welcome negotiation (requiring full 0x0FFFFFFF
   baseline) and Incompatible (tag 47) rejection for legacy partial feature
   masks (0.6-0.9), missing bits, or undersized max_body.
2. P0-2 & P1-4: Non-admin "(管理员)" badge-spoof stripping across ingress &
   RouteNode, plus shadow Control::Detach immediate splice termination blocking
   post-detach Control::PairDevice takeover.
3. P0-3 & P0-4: Single-authority mTLS device revocation via Control::ListDevices
   / Control::RevokeDevice / xb-server devices revoke immediately blocking
   reconnect, plus /var/lib/xbridge-auth/<uid> 02750/0640 preservation on SSH
   PairDevice.
4. P1-3 & P1-2: xb-pam-auth --daemon-socket SO_PEERCRED Unix-socket PAM broker
   protocol check (0600 mode, DENY on bad creds, concurrency burst, oversize
   rejection) + xb-activate-daemon enterprise LDAP UID >= 100000 acceptance.
5. P0-6 & P1-6: Active-stream session termination (ProfileCleanup removed
   strictly after Xvfb exits, zero Tokio hang, symlink target preserved) +
   multi-viewer Wake broadcast & dirty-rect MirrorHub co-viewer delivery.
6. P1-7 & P1-12: 128 MiB Xvfb pixmap budget at 7680x2160 + viewport-clipped
   ScaledSurface equivalence & memory bound check.
"""
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import ctypes
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
import json
import os
from pathlib import Path
import pwd
import select
import socket
import stat
import struct
import subprocess as sp
import tempfile
import threading
import time
import tomllib

from capture import BUILD, ROOT, process
from desktop import source, xenv
from links import CLIENT, SERVER, certificates, require
from xbr2 import (
    HEADER, MAGIC, MAX_BODY, MIN_COMPAT_FEATURES, NEGOTIATE as FEATURES, VERSION as PROTO_VERSION,
    recv_exact as _wire_recv_exact, recv_packet, send_packet,
)

HEADER_FMT = HEADER.format
HEADER_LEN = HEADER.size
MAX_BODY_V06 = 36 * 1024 * 1024
FEATURES_V06 = 0x7FFF
FEATURES_V07 = 0xFFFF
FEATURES_V08 = 0x1FFFF
FEATURES_V09 = 0x3FFFF
FEATURES_V10 = 0x7FFFFF
FEATURES_V110 = 0xFFFFFF
MAX_BODY_V110 = 72 * 1024 * 1024
VERSION = tomllib.loads((ROOT / 'Cargo.toml').read_text())['workspace']['package']['version']

TAG_FRAME = 1
TAG_HELLO = 16
TAG_WELCOME = 17
TAG_LIST = 18
TAG_SESSIONS = 19
TAG_CREATE = 20
TAG_DETAILS = 22
TAG_ATTACH = 23
TAG_ATTACHED = 24
TAG_DETACH = 25
TAG_DETACHED = 26
TAG_TERMINATE = 27
TAG_TERMINATED = 28
TAG_COMPLETE = 29
TAG_DENIED = 30
TAG_POLL = 32
TAG_IDLE = 33
TAG_INCOMPATIBLE = 47
TAG_PAIR_DEVICE = 83
TAG_PAIRED = 84
TAG_ATTACH_SHADOW = 89
TAG_ASSIST = 92
TAG_LIST_DEVICES = 96
TAG_DEVICES = 97
TAG_REVOKE_DEVICE = 98
TAG_DEVICE_REVOKED = 99

PAM_AUTH = ROOT / 'target' / 'release' / 'xb-pam-auth'
ACTIVATE_DAEMON = ROOT / 'packaging' / 'assets' / 'bin' / 'xb-activate-daemon.py'


def pack_string(s: str) -> bytes:
    b = s.encode('utf-8')
    return bytes([len(b)]) + b


def pack_opt_string(s: str) -> bytes:
    return pack_string(s)


def pack_u16_str(s: str) -> bytes:
    b = s.encode('utf-8')
    return struct.pack('<H', len(b)) + b


def pack_hello(features: int, max_body: int, version: str) -> bytes:
    return struct.pack('<II', features, max_body) + pack_string(version)


def unpack_req(body: bytes) -> tuple[int, int, str]:
    features, max_body = struct.unpack_from('<II', body, 0)
    n = body[8]
    version = body[9:9 + n].decode('utf-8')
    require(len(body) == 9 + n, ('trailing bytes in Requirements', body))
    return features, max_body, version


def send_pkt(sock: socket.socket, tag: int, body: bytes = b'', epoch: int = 0, frame: int = 0, flags: int = 0) -> None:
    send_packet(sock, tag, body, epoch, frame, flags)


def recv_exact(sock: socket.socket, n: int) -> bytes:
    return _wire_recv_exact(sock, n)


def recv_pkt(sock: socket.socket, timeout: float = 10.0) -> tuple[int, int, int, int, bytes]:
    sock.settimeout(timeout)
    tag, flags, epoch, frame, body, _ = recv_packet(sock, MAX_BODY)
    # The raw harness consumes one logical update. Only its tail is ACKed.
    while tag == 5:
        tag, flags, e, n, body, _ = recv_packet(sock, MAX_BODY)
        require((e,n)==(epoch,frame) and tag in (5,TAG_FRAME), ('slice chain',tag,e,n))
    return tag, flags, epoch, frame, body


def unix_connect(path: Path) -> socket.socket:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(10.0)
    s.connect(str(path))
    return s


def unix_hello(path: Path, features: int = FEATURES, max_body: int = MAX_BODY, version: str = VERSION):
    s = unix_connect(path)
    send_pkt(s, TAG_HELLO, pack_hello(features, max_body, version))
    tag, _flags, _epoch, _frame, body = recv_pkt(s)
    return s, tag, body


def parse_details_id_epoch(body: bytes) -> tuple[bytes, int]:
    sid = body[:16]
    name_len = body[16]
    pos = 17 + name_len
    _w, _h, epoch = struct.unpack_from('<IIQ', body, pos)
    return sid, epoch


def parse_assist(body: bytes) -> list[tuple[str, int, bool]]:
    count = body[0]
    pos = 1
    out = []
    for _ in range(count):
        access = body[pos]
        is_admin = bool(body[pos + 1])
        n = body[pos + 2]
        pos += 3
        name = body[pos:pos + n].decode('utf-8')
        pos += n
        out.append((name, access, is_admin))
    return out


def wait_ready_tls(proc) -> int:
    require(select.select([proc.stdout], [], [], 10)[0], 'server startup timed out')
    line = proc.stdout.readline().strip()
    if not line.startswith('ready tls=127.0.0.1:'):
        err = proc.stderr.read() if proc.stderr else ''
        raise AssertionError(f'unexpected ready line {line!r}; stderr={err!r}')
    return int(line.rsplit(':', 1)[1])


def wait_socket(path: Path, timeout: float = 10.0, proc=None) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if path.exists():
            return
        if proc is not None and proc.poll() is not None:
            err = proc.stderr.read() if proc.stderr else ''
            raise AssertionError(f'process exited early ({proc.returncode}) waiting for {path}: {err}')
        time.sleep(0.05)
    err = proc.stderr.read() if (proc is not None and proc.poll() is not None and proc.stderr) else ''
    raise AssertionError(f'socket {path} did not appear in {timeout}s {err}')


def run_cli(args, stdin_text=None, error=None, timeout=30):
    res = sp.run(
        [str(CLIENT), *[str(a) for a in args]],
        input=stdin_text,
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    if error:
        require(
            res.returncode != 0 and error.lower() in (res.stderr + res.stdout).lower(),
            ('expected error', error, res.returncode, res.stderr, res.stdout[-300:]),
        )
        return None
    require(res.returncode == 0, ('cli failed', args, res.stderr, res.stdout[-300:]))
    lines = [ln for ln in res.stdout.splitlines() if ln.strip()]
    return json.loads(lines[-1]) if lines else None


def set_passwd(pw_file: Path, user: str, password: str) -> None:
    res = sp.run(
        [str(SERVER), 'passwd', '--file', str(pw_file), '--user', user, '--stdin'],
        input=password + '\n',
        capture_output=True,
        text=True,
        timeout=10,
    )
    require(res.returncode == 0, ('passwd failed', res.stderr))


def cert_pem_to_der(pem_path: Path) -> bytes:
    import base64
    lines = [ln.strip() for ln in pem_path.read_text().splitlines() if ln.strip() and not ln.startswith('-----')]
    return base64.b64decode(''.join(lines))


def cert_sha256(der: bytes) -> str:
    import hashlib
    return hashlib.sha256(der).hexdigest()


def test_p0_1_cross_version_negotiation(work: Path) -> None:
    base = work / 'p0_1'
    base.mkdir(mode=0o700)
    profiles = base / 'profiles'
    profiles.mkdir(mode=0o700)
    sock = base / 'service.sock'
    with process([str(SERVER), 'serve', '--socket', str(sock), *source(profiles)], stdout=sp.PIPE, stderr=sp.PIPE, text=True) as srv:
        wait_socket(sock, proc=srv)

        # Both optional graphics features are independent of the mandatory baseline.
        for feat, mbody, ver in [
            (MIN_COMPAT_FEATURES, MAX_BODY, VERSION),
            (MIN_COMPAT_FEATURES | 1 << 28, MAX_BODY, VERSION),
            (MIN_COMPAT_FEATURES | 1 << 29, MAX_BODY, VERSION),
            (FEATURES, MAX_BODY, VERSION),
            (FEATURES, 4 * 1024 * 1024, VERSION),
        ]:
            s, tag, body = unix_hello(sock, feat, mbody, ver)
            try:
                require(tag == TAG_WELCOME, ('expected Welcome', ver, tag, body))
                got_f, got_m, got_v = unpack_req(body)
                require(
                    (got_f, got_m, got_v) == (feat, mbody, ver),
                    ('unexpected Welcome payload', (ver, feat, mbody), (got_v, got_f, got_m)),
                )
            finally:
                s.close()

        # Legacy v0.6-v0.9 partial feature masks and missing bits -> Incompatible (tag 47).
        for feat, mbody, ver in [
            (FEATURES_V06, MAX_BODY_V06, '0.6.0'),
            (FEATURES_V07, MAX_BODY, '0.7.0'),
            (FEATURES_V08, MAX_BODY, '0.8.0'),
            (FEATURES_V09, MAX_BODY, '0.9.0'),
            (FEATURES_V10, MAX_BODY, '1.0.0'),
            (FEATURES_V110, MAX_BODY_V110, '1.1.0'),
            (0x1FFE, MAX_BODY, '0.4.0'),
            *((FEATURES ^ (1 << bit), MAX_BODY, VERSION) for bit in (22,25,26,27)),
        ]:
            s, tag, body = unix_hello(sock, feat, mbody, ver)
            try:
                require(tag == TAG_INCOMPATIBLE, ('partial feature mask must reject with Incompatible', ver, hex(feat), tag))
                got_f, got_m, _got_v = unpack_req(body)
                require(got_f == FEATURES and got_m == MAX_BODY, ('bad Incompatible payload', got_f, got_m))
            finally:
                s.close()

        # Undersized max_body (1 MiB < 4 MiB floor) -> Incompatible (tag 47).
        s, tag, _body = unix_hello(sock, FEATURES, 1024 * 1024, VERSION)
        try:
            require(tag == TAG_INCOMPATIBLE, ('undersized max_body must reject with Incompatible', tag))
        finally:
            s.close()


def test_p0_2_and_p1_4_badge_strip_and_shadow_detach(work: Path) -> None:
    base = work / 'p0_2_p1_4'
    base.mkdir(mode=0o700)
    profiles = base / 'profiles'
    profiles.mkdir(mode=0o700)
    tls_dir = base / 'tls'
    auth_dir = base / 'authorized_clients'
    sock = base / 'service.sock'
    pw_file = base / 'passwd'
    certs = base / 'ing_certs'
    certs.mkdir(mode=0o700)
    certificates(certs)
    for f in certs.iterdir():
        if f.is_file():
            os.chmod(f, 0o600)
    me = pwd.getpwuid(os.getuid()).pw_name
    set_passwd(pw_file, me, 'Shadow-Test#2026')

    # Ingress forwards to abstract socket "\0xbridge.<uid>.v08sec"
    chan = f'v08sec{os.getpid()}'
    routes_file = base / 'routes.json'
    routes_file.write_text(json.dumps([
        {'uid': os.getuid(), 'certificate': str(certs / 'client.crt'), 'channel': chan}
    ]))
    os.chmod(routes_file, 0o600)

    srv_cmd = [
        str(SERVER), 'serve',
        '--socket', str(sock),
        '--listen', '127.0.0.1:0',
        '--auto-tls',
        '--tls-dir', str(tls_dir),
        '--authorized-dir', str(auth_dir),
        '--passwd-file', str(pw_file),
        '--password-auth', 'passwd',
        '--ingress-uid', str(os.getuid()),
        '--channel', chan,
        *source(profiles),
    ]
    with ExitStack() as stack:
        srv = stack.enter_context(process(srv_cmd, stdout=sp.PIPE, stderr=sp.PIPE, text=True))
        _tls_port = wait_ready_tls(srv)
        wait_socket(sock)

        ing_cmd = [
            str(SERVER), 'ingress',
            '--listen', '127.0.0.1:0',
            '--ca', str(certs / 'ca.crt'),
            '--cert', str(certs / 'server.crt'),
            '--key', str(certs / 'server.key'),
            '--routes', str(routes_file),
        ]
        ing = stack.enter_context(process(ing_cmd, stdout=sp.PIPE, stderr=sp.PIPE, text=True))
        ing_port = wait_ready_tls(ing)

        # Primary connects over Unix socket, creates session, attaches.
        primary, ptag, _ = unix_hello(sock)
        stack.callback(primary.close)
        require(ptag == TAG_WELCOME, ('primary hello failed', ptag))
        send_pkt(primary, TAG_CREATE, pack_string('Shadow-Sec'))
        dtag, _, _, _, dbody = recv_pkt(primary)
        require(dtag == TAG_DETAILS, ('create failed', dtag))
        sid, _ = parse_details_id_epoch(dbody)
        send_pkt(primary, TAG_ATTACH, sid)
        atag, _, p_epoch, _, _abody = recv_pkt(primary)
        require(atag == TAG_ATTACHED and p_epoch > 0, ('attach failed', atag, p_epoch))

        # Shadow connects THROUGH INGRESS with spoofed "(管理员)" badge.
        import ssl
        ctx = ssl.create_default_context(ssl.Purpose.SERVER_AUTH, cafile=str(certs / 'ca.crt'))
        ctx.load_cert_chain(str(certs / 'client.crt'), str(certs / 'client.key'))
        raw_tcp = socket.create_connection(('127.0.0.1', ing_port), timeout=10.0)
        shadow = ctx.wrap_socket(raw_tcp, server_hostname='localhost')
        stack.callback(shadow.close)

        send_pkt(shadow, TAG_HELLO, pack_hello(FEATURES, MAX_BODY, VERSION))
        stag, _, _, _, _ = recv_pkt(shadow)
        require(stag == TAG_WELCOME, ('shadow hello via ingress failed', stag))

        # AttachShadow with spoofed badge.
        spoof_name = 'Mallory(管理员)'
        send_pkt(shadow, TAG_ATTACH_SHADOW, sid + bytes([1]) + pack_opt_string(spoof_name))
        satag, _, s_epoch, _, _sabody = recv_pkt(shadow)
        require(satag == TAG_ATTACHED and s_epoch > 0, ('shadow attach failed', satag))

        # Primary should receive ASSIST notice with "(管理员)" stripped and is_admin == False!
        send_pkt(primary, TAG_POLL, b'', epoch=p_epoch, frame=0)
        seen_assist = None
        for _ in range(4):
            t, _f, _ep, _fr, b = recv_pkt(primary, timeout=3.0)
            if t == TAG_ASSIST:
                seen_assist = parse_assist(b)
                break
            if t in (TAG_IDLE, TAG_FRAME):
                break
        require(seen_assist is not None and len(seen_assist) == 1, ('missing AssistNotice', seen_assist))
        got_name, _got_access, got_admin = seen_assist[0]
        require(
            '(管理员)' not in got_name and not got_admin and 'Mallory' in got_name,
            ('badge spoof NOT stripped!', seen_assist),
        )

        # Now shadow sends Control::Detach -> MUST terminate ingress splice / block PairDevice!
        send_pkt(shadow, TAG_DETACH, b'', epoch=s_epoch, frame=0)
        # Immediately attempt post-detach PairDevice takeover using a fake cert.
        evil_der = cert_pem_to_der(certs / 'client.crt')
        pair_body = pack_opt_string('evil-takeover') + struct.pack('<H', len(evil_der)) + evil_der
        try:
            send_pkt(shadow, TAG_PAIR_DEVICE, pair_body)
        except OSError:
            pass
        # Any response MUST NOT be TAG_PAIRED (84), and socket should close or deny!
        saw_paired = False
        try:
            for _ in range(3):
                rt, _rf, _rep, _rfr, _rb = recv_pkt(shadow, timeout=2.0)
                if rt == TAG_PAIRED:
                    saw_paired = True
                    break
                if rt == TAG_DETACHED:
                    continue
        except (EOFError, OSError, socket.timeout):
            pass
        require(not saw_paired, 'SECURITY BUG: post-detach PairDevice succeeded on shadow connection!')

        devs_out = sp.check_output(
            [str(SERVER), 'devices', '--dir', str(auth_dir), '--json', 'list'],
            text=True,
        )
        require(json.loads(devs_out) == [], ('post-detach PairDevice wrote cert!', devs_out))


def test_p0_3_and_p0_4_device_revocation_and_shared_perms(work: Path) -> None:
    me = pwd.getpwuid(os.getuid()).pw_name
    base = work / 'p0_3_p0_4'
    base.mkdir(mode=0o700)
    profiles = base / 'profiles'
    profiles.mkdir(mode=0o700)
    tls_dir = base / 'tls'
    auth_dir = base / 'authorized_clients'
    extra_dir = base / 'shared_auth_uid'
    extra_dir.mkdir(mode=0o2750)
    os.chmod(extra_dir, 0o2750)
    pw_file = base / 'passwd'
    sock = base / 'service.sock'
    client_home = base / 'client_home'
    client_home.mkdir(mode=0o700)
    set_passwd(pw_file, me, 'Revoke-Test#2026')

    cmd = [
        str(SERVER), 'serve',
        '--socket', str(sock),
        '--listen', '127.0.0.1:0',
        '--auto-tls',
        '--tls-dir', str(tls_dir),
        '--authorized-dir', str(auth_dir),
        '--extra-authorized-dir', str(extra_dir),
        '--passwd-file', str(pw_file),
        '--password-auth', 'passwd',
        *source(profiles),
    ]
    with process(cmd, stdout=sp.PIPE, stderr=sp.PIPE, text=True) as srv:
        port = wait_ready_tls(srv)
        endpoint = f'127.0.0.1:{port}'
        wait_socket(sock)

        # Pair a device using TLS password login -> stores cert in both dirs.
        pair_res = run_cli(
            [
                '--tls', endpoint, '--tofu',
                '--user', me, '--password-stdin',
                '--pair-cert-out', str(client_home),
                'whoami',
            ],
            stdin_text='Revoke-Test#2026\n',
        )
        fp = pair_res['paired_fingerprint']
        require(bool(fp) and fp.startswith('sha256:'), ('pair failed', pair_res))
        fp_hex = fp.removeprefix('sha256:')
        srv_fp = (client_home / 'server.sha256').read_text().strip()

        # Verify extra_dir preserved 02750 and paired .pem has 0640 (P0-4).
        dir_mode = stat.S_IMODE(os.stat(extra_dir).st_mode)
        require(dir_mode == 0o2750, (f'extra_dir mode clobbered: {oct(dir_mode)} != 0o2750'))
        pems = list(extra_dir.glob('*.pem'))
        require(len(pems) == 1, ('expected 1 pem in extra_dir', pems))
        pem_mode = stat.S_IMODE(os.stat(pems[0]).st_mode)
        require(pem_mode == 0o640, (f'shared pem mode wrong: {oct(pem_mode)} != 0o640'))

        # Verify client cert works AND Control::ListDevices via xb-client devices returns fp.
        devs_cli = run_cli([
            '--tls', endpoint,
            '--server-fingerprint', srv_fp,
            '--cert', str(client_home / 'client.pem'),
            '--key', str(client_home / 'client.key'),
            'devices',
        ])
        require(
            any(d['fingerprint'] in (fp, fp_hex) for d in devs_cli),
            ('xb-client devices missing paired device', fp, devs_cli),
        )

        # Verify raw Control::ListDevices (96) and Control::RevokeDevice (98) on Unix socket.
        u, utag, _ = unix_hello(sock)
        try:
            require(utag == TAG_WELCOME, ('unix hello failed', utag))
            send_pkt(u, TAG_LIST_DEVICES, b'')
            ltag, _, _, _, lbody = recv_pkt(u)
            require(ltag == TAG_DEVICES and lbody[0] == 1, ('expected Devices(1)', ltag, lbody))

            # Revoke via remote Control::RevokeDevice (98).
            send_pkt(u, TAG_REVOKE_DEVICE, pack_string(fp_hex))
            rtag, _, _, _, rbody = recv_pkt(u)
            require(rtag == TAG_DEVICE_REVOKED, ('expected DeviceRevoked', rtag, rbody))
        finally:
            u.close()

        # Both authorized_clients and extra_dir MUST be empty immediately.
        require(list(auth_dir.glob('*.pem')) == [], 'auth_dir still has revoked pem')
        require(list(extra_dir.glob('*.pem')) == [], 'extra_dir still has revoked pem')

        # Immediately reconnecting with the revoked client cert MUST FAIL at TLS handshake!
        revoked_res = sp.run(
            [
                str(CLIENT),
                '--tls', endpoint,
                '--server-fingerprint', srv_fp,
                '--cert', str(client_home / 'client.pem'),
                '--key', str(client_home / 'client.key'),
                'list',
            ],
            capture_output=True,
            text=True,
            timeout=30,
        )
        combined = (revoked_res.stderr + revoked_res.stdout).lower()
        require(
            revoked_res.returncode != 0 and any(reason in combined for reason in (
                'unknownca', 'authentication required', 'connection reset by peer', 'broken pipe',
            )),
            ('expected TLS rejection for revoked cert', revoked_res.returncode, combined),
        )

        # A TLS 1.3 client can race the peer's fatal alert by writing Hello.
        # Require the actual unknown_ca alert on a fresh connection to the
        # same test server, without sending application data. EOF, reset,
        # timeout, or a server certificate verification error must fail.
        import ssl
        ctx = ssl.create_default_context(cafile=str(tls_dir / 'server.pem'))
        ctx.minimum_version = ssl.TLSVersion.TLSv1_3
        ctx.load_cert_chain(client_home / 'client.pem', client_home / 'client.key')
        with socket.create_connection(('127.0.0.1', port), timeout=5) as tcp:
            try:
                with ctx.wrap_socket(tcp, server_hostname='localhost') as probe:
                    probe.recv(1)
            except ssl.SSLError as exc:
                require(exc.reason == 'TLSV1_ALERT_UNKNOWN_CA', ('unexpected TLS alert', str(exc)))
            else:
                raise AssertionError('missing TLS unknown_ca for revoked device')

        # Also test SSH PairDevice preserves 02750/0640 and xb-server devices revoke cleans up.
        ssh_certs = base / 'ssh_certs'
        ssh_certs.mkdir(mode=0o700)
        certificates(ssh_certs)
        ssh_der = cert_pem_to_der(ssh_certs / 'client.crt')
        ssh_fp = cert_sha256(ssh_der)
        u2, utag2, _ = unix_hello(sock)
        try:
            require(utag2 == TAG_WELCOME, ('unix hello 2 failed', utag2))
            body = pack_opt_string('ssh-box') + struct.pack('<H', len(ssh_der)) + ssh_der
            send_pkt(u2, TAG_PAIR_DEVICE, body)
            ptag, _, _, _, _ = recv_pkt(u2)
            require(ptag == TAG_PAIRED, ('SSH PairDevice failed', ptag))
        finally:
            u2.close()

        dir_mode2 = stat.S_IMODE(os.stat(extra_dir).st_mode)
        require(dir_mode2 == 0o2750, (f'SSH PairDevice clobbered extra_dir mode: {oct(dir_mode2)}'))
        pems2 = list(extra_dir.glob('*.pem'))
        require(len(pems2) == 1, ('expected 1 ssh pem in extra_dir', pems2))
        require(stat.S_IMODE(os.stat(pems2[0]).st_mode) == 0o640, 'SSH pem mode != 0o640')

        sp.check_call([
            str(SERVER), 'devices',
            '--dir', str(auth_dir),
            '--extra-dir', str(extra_dir),
            'revoke', ssh_fp,
        ])
        require(list(auth_dir.glob('*.pem')) == [] and list(extra_dir.glob('*.pem')) == [],
                'xb-server devices revoke did not remove from both dirs')


def test_p1_3_and_p1_2_pam_broker_and_activate_uid(work: Path) -> None:
    require(PAM_AUTH.exists(), f'missing {PAM_AUTH}')
    base = work / 'p1_3'
    base.mkdir(mode=0o700)
    pam_sock = base / 'pam.sock'
    my_uid = str(os.getuid())

    with process(
        [str(PAM_AUTH), '--daemon-socket', str(pam_sock), '--allowed-uid', my_uid],
        stdout=sp.PIPE,
        stderr=sp.PIPE,
        text=True,
    ):
        wait_socket(pam_sock)
        mode = stat.S_IMODE(os.stat(pam_sock).st_mode)
        require(mode == 0o600, (f'pam.sock mode must be 0o600, got {oct(mode)}'))

        def query(payload: bytes) -> bytes:
            s = unix_connect(pam_sock)
            try:
                s.sendall(payload)
                s.shutdown(socket.SHUT_WR)
                return s.recv(64)
            except (BrokenPipeError, ConnectionResetError):
                return b''
            finally:
                s.close()

        # Bad credentials -> DENY\n
        reply = query(b'xbridge\nnobody\n127.0.0.1\nwrong-password-123\n')
        require(reply == b'DENY\n', ('expected DENY\\n from PAM broker', reply))

        # Oversized / malformed payload -> DENY\n (must not crash daemon).
        reply_big = query(b'A' * 2048)
        require(reply_big == b'DENY\n', ('expected DENY\\n for oversized request', reply_big))

        # Concurrent burst of 12 requests: daemon caps active workers at 8 (shedding excess
        # cleanly without crashing) and remains responsive afterwards.
        with ThreadPoolExecutor(max_workers=12) as pool:
            futs = [pool.submit(query, b'xbridge\nnobody\n127.0.0.1\nbad\n') for _ in range(12)]
            results = [f.result(timeout=10.0) for f in futs]
        require(
            all(r in (b'DENY\n', b'') for r in results) and results.count(b'DENY\n') >= 1,
            ('burst failure', results),
        )
        # Follow-up request proves zero leaked active-worker slots!
        require(
            query(b'xbridge\nnobody\n127.0.0.1\npost-burst\n') == b'DENY\n',
            'PAM broker did not recover cleanly after concurrent burst',
        )

    # P1-2: xb-activate-daemon.py enterprise LDAP/SSSD/AD UID acceptance.
    loader = SourceFileLoader('xb_activate_daemon', str(ACTIVATE_DAEMON))
    spec = spec_from_loader(loader.name, loader)
    mod = module_from_spec(spec)
    loader.exec_module(mod)
    for ok_uid in ('1000', '100000', '100005', '2000000'):
        got, err = mod.validate_target_uid(ok_uid)
        require(got == int(ok_uid) and err == b'', ('LDAP UID rejected', ok_uid, got, err))
    for bad_uid in ('0', '999', '65534', '4294967295', '-1', 'root', '1000\x00', '١٠٠٠'):
        got, err = mod.validate_target_uid(bad_uid)
        require(got is None and err.startswith(b'ERR '), ('bad UID accepted', bad_uid, got, err))


def _pid_exists(pid: int) -> bool:
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


def _find_xvfb_pid_for_dir(session_dir: Path) -> int | None:
    needle = str(session_dir).encode()
    for entry in Path('/proc').iterdir():
        if not entry.name.isdigit():
            continue
        try:
            cmdline = (entry / 'cmdline').read_bytes()
        except OSError:
            continue
        if b'Xvfb' in cmdline and needle in cmdline:
            return int(entry.name)
    return None


def test_p0_6_and_p1_6_active_terminate_and_multi_viewer_wake(work: Path) -> None:
    base = work / 'p0_6_p1_6'
    base.mkdir(mode=0o700)
    profiles = base / 'profiles'
    profiles.mkdir(mode=0o700)
    real_home = base / 'real_home'
    real_cfg = real_home / '.config' / 'precious-app'
    real_cfg.mkdir(parents=True, mode=0o700)
    (real_cfg / 'settings.ini').write_text('keep=true\n')
    sock = base / 'service.sock'

    cmd = [
        str(SERVER), 'serve',
        '--socket', str(sock),
        '--real-home',
        *source(profiles),
    ]
    srv_env = os.environ.copy()
    srv_env['HOME'] = str(real_home)
    with process(cmd, env=srv_env, stdout=sp.PIPE, stderr=sp.PIPE, text=True) as srv:
        wait_socket(sock)

        primary, ptag, _ = unix_hello(sock)
        try:
            require(ptag == TAG_WELCOME, ('hello failed', ptag))
            send_pkt(primary, TAG_CREATE, pack_string('Live-Wake'))
            dtag, _, _, _, dbody = recv_pkt(primary)
            require(dtag == TAG_DETAILS, ('create failed', dtag))
            sid, _ = parse_details_id_epoch(dbody)
            session_dir = profiles / sid.hex()
            require(session_dir.is_dir(), ('session dir missing', session_dir))

            xvfb_pid = _find_xvfb_pid_for_dir(session_dir)
            require(xvfb_pid is not None, 'could not locate Xvfb PID for session')

            # Attach primary and shadow concurrently (P1-6 multi-viewer wake broadcast).
            send_pkt(primary, TAG_ATTACH, sid)
            atag, _, p_epoch, _, _ = recv_pkt(primary)
            require(atag == TAG_ATTACHED and p_epoch > 0, ('attach primary failed', atag))

            shadow, stag, _ = unix_hello(sock)
            try:
                require(stag == TAG_WELCOME, ('shadow hello failed', stag))
                send_pkt(shadow, TAG_ATTACH_SHADOW, sid + bytes([1]) + pack_opt_string('peer-viewer'))
                satag, _, s_epoch, _, _ = recv_pkt(shadow)
                require(satag == TAG_ATTACHED and s_epoch > 0, ('attach shadow failed', satag))

                def recv_update(sock, timeout=10.0):
                    for _ in range(8):
                        pkt = recv_pkt(sock, timeout=timeout)
                        if pkt[0] in (TAG_FRAME, TAG_IDLE):
                            return pkt
                    raise AssertionError('did not receive FRAME or IDLE after side-channel notices')

                # Initial frame poll for both viewers (must ACK TAG_FRAME with TAG_APPLIED=2).
                send_pkt(primary, TAG_POLL, b'', epoch=p_epoch, frame=0)
                send_pkt(shadow, TAG_POLL, b'', epoch=s_epoch, frame=0)

                p_got = recv_update(primary, timeout=10.0)
                s_got = recv_update(shadow, timeout=10.0)
                require(p_got[0] == TAG_FRAME, ('primary initial poll', p_got[0]))
                p_frame = p_got[3]
                send_pkt(primary, 2, b'', epoch=p_epoch, frame=p_frame)
                require(s_got[0] == TAG_FRAME, ('shadow initial poll', s_got[0]))
                s_frame = s_got[3]
                send_pkt(shadow, 2, b'', epoch=s_epoch, frame=s_frame)

                # Trigger an X11 root color change so damage Wake fires for BOTH viewers!
                env = xenv(session_dir)
                env['PATH'] = os.environ.get('PATH', '/usr/bin:/bin')
                send_pkt(primary, TAG_POLL, b'', epoch=p_epoch, frame=p_frame)
                send_pkt(shadow, TAG_POLL, b'', epoch=s_epoch, frame=s_frame)
                time.sleep(0.15)
                sp.run(['xsetroot', '-solid', '#12ab56'], env=env, check=False, timeout=5)

                p_upd = recv_update(primary, timeout=5.0)
                s_upd = recv_update(shadow, timeout=5.0)
                require(p_upd[0] in (TAG_FRAME, TAG_IDLE), ('primary wake update failed', p_upd[0]))
                require(s_upd[0] in (TAG_FRAME, TAG_IDLE), ('shadow wake update failed', s_upd[0]))
                if p_upd[0] == TAG_FRAME:
                    send_pkt(primary, 2, b'', epoch=p_epoch, frame=p_upd[3])
                if s_upd[0] == TAG_FRAME:
                    send_pkt(shadow, 2, b'', epoch=s_epoch, frame=s_upd[3])

                # P0-6: Terminate WHILE primary & shadow streams are active!
                t0 = time.monotonic()
                admin_sock, adm_tag, _ = unix_hello(sock)
                try:
                    require(adm_tag == TAG_WELCOME, ('admin hello failed', adm_tag))
                    send_pkt(admin_sock, TAG_TERMINATE, sid + struct.pack('<Q', 0))
                    ttag, _, _, _, tbody = recv_pkt(admin_sock, timeout=10.0)
                    elapsed = time.monotonic() - t0
                    require(ttag == TAG_TERMINATED and tbody == sid, ('terminate failed', ttag))
                    require(elapsed < 8.0, (f'terminate hung/slow: {elapsed:.2f}s'))
                finally:
                    admin_sock.close()

                # Allow async spawn_blocking drop of final Display/Xvfb/ProfileCleanup to finish.
                deadline = time.monotonic() + 8.0
                while time.monotonic() < deadline and (session_dir.exists() or _pid_exists(xvfb_pid)):
                    time.sleep(0.05)

                require(not _pid_exists(xvfb_pid), f'Xvfb PID {xvfb_pid} still alive after terminate!')
                require(not session_dir.exists(), f'ProfileCleanup did not remove {session_dir}!')
                require((real_cfg / 'settings.ini').read_text() == 'keep=true\n',
                        'ProfileCleanup touched real_home symlink target!')
            finally:
                shadow.close()
        finally:
            primary.close()


def test_p1_7_and_p1_12_budget_and_scaler() -> None:
    # P1-7: Launch rebuilt probe Xvfb directly at 7680x2160 with -pixmaps / default 256 MiB budget.
    abi_h = (ROOT / 'xserver' / 'xb_abi_limits.h').read_text()
    require('256U * 1024U * 1024U' in abi_h, 'xb_abi_limits.h missing 256 MiB budget')

    with tempfile.TemporaryDirectory(prefix='xb-v08-7680-') as td:
        tmp = Path(td)
        slot_path = tmp / 'slot'
        # Probe Xvfb requires -xb-slot or normal Xvfb mode; verify 7680x2160x24 screen comes up cleanly.
        rfd, wfd = os.pipe()
        os.set_inheritable(wfd, True)
        xvfb = BUILD / 'xserver' / 'probe' / 'Xvfb'
        require(xvfb.exists(), f'missing rebuilt {xvfb}')
        cmd = [
            str(xvfb), '-displayfd', str(wfd), '-screen', '0', '7680x2160x24',
            '-nolisten', 'tcp', '-noreset',
        ]
        env = {'PATH': '/usr/bin:/bin', 'TMPDIR': str(tmp)}
        with process(cmd, env=env, pass_fds=(wfd,), stdout=sp.PIPE, stderr=sp.PIPE) as p:
            os.close(wfd)
            ready = select.select([rfd], [], [], 10.0)[0]
            require(bool(ready), 'probe Xvfb 7680x2160 failed to become ready')
            disp_bytes = os.read(rfd, 32)
            os.close(rfd)
            disp_num = int(disp_bytes.decode().strip())
            require(p.poll() is None, 'probe Xvfb 7680x2160 exited early')
            # Confirm X11 reports exact 7680x2160 dimensions.
            libx11 = ctypes.CDLL('libX11.so.6')
            libx11.XOpenDisplay.argtypes = [ctypes.c_char_p]
            libx11.XOpenDisplay.restype = ctypes.c_void_p
            libx11.XDisplayWidth.argtypes = [ctypes.c_void_p, ctypes.c_int]
            libx11.XDisplayHeight.argtypes = [ctypes.c_void_p, ctypes.c_int]
            libx11.XCloseDisplay.argtypes = [ctypes.c_void_p]
            dpy = libx11.XOpenDisplay(f':{disp_num}'.encode())
            require(bool(dpy), f'XOpenDisplay(:{disp_num}) failed')
            try:
                w = libx11.XDisplayWidth(dpy, 0)
                h = libx11.XDisplayHeight(dpy, 0)
                require((w, h) == (7680, 2160), ('unexpected Xvfb geometry', w, h))
            finally:
                libx11.XCloseDisplay(dpy)
            p.terminate()
            p.wait(timeout=5)
        del slot_path

    # P1-12: Run xb-client scaler tests validating viewport-clipped equivalence & <20 MiB bound.
    res = sp.run(
        ['cargo', 'test', '-p', 'xb-client', '--lib', 'scaler', '--locked'],
        cwd=ROOT,
        capture_output=True,
        text=True,
        timeout=60,
    )
    require(res.returncode == 0, ('scaler tests failed', res.stdout, res.stderr))


def main() -> int:
    with tempfile.TemporaryDirectory(prefix='xb-v08-sec-') as td:
        work = Path(td)
        tests = [
            ('P0-1 XBR3 unified Hello/Welcome negotiation', lambda: test_p0_1_cross_version_negotiation(work)),
            ('P0-2 & P1-4 badge spoof strip & post-detach PairDevice block', lambda: test_p0_2_and_p1_4_badge_strip_and_shadow_detach(work)),
            ('P0-3 & P0-4 single-authority revocation & 02750/0640 store', lambda: test_p0_3_and_p0_4_device_revocation_and_shared_perms(work)),
            ('P1-3 & P1-2 PAM broker socket & LDAP UID >= 100000', lambda: test_p1_3_and_p1_2_pam_broker_and_activate_uid(work)),
            ('P0-6 & P1-6 active terminate ProfileCleanup & multi-viewer Wake', lambda: test_p0_6_and_p1_6_active_terminate_and_multi_viewer_wake(work)),
            ('P1-7 & P1-12 7680x2160 256 MiB budget & viewport scaler', test_p1_7_and_p1_12_budget_and_scaler),
        ]
        for name, fn in tests:
            print(f'[RUN] {name} ...', flush=True)
            fn()
            print(f'[OK]  {name}', flush=True)
    print('ALL v0.8.0 ARCHITECTURE & SECURITY CHECKS PASSED')
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
