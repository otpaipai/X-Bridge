#!/usr/bin/env python3
"""End-to-end v0.9.0 commercial-readiness verification suite.

1. Universal glibc 2.28 build + .rpm + XFCE-decoupled .deb: all five compat
   binaries need GLIBC <= 2.28, Xvfb has no libmd/libcrypto NEEDED, no builder
   $HOME leaks, .deb Depends/Recommends split, .rpm --verify + cpio payload +
   sh -n scriptlets + deterministic rebuild, and the 4-entry dist/SHA256SUMS.
2. Cleanroom DLP + SHA-256 SIEM JSON audit: live `xb-server serve` with
   c2s-only/upload-only (QueryPolicy, Clipboard Write/Read/Watch, Upload/List/
   Download, JSON audit with exact sha256 + bytes, dlp_blocked lines), the
   s2c-only/download-only, off/off and bidirectional polarities, and the
   `xb-server node` gateway enforcing a stricter node policy over a looser
   per-user backend.
3. Interactive multi-round 2FA: a mock INTERACTIVE PAM broker on XB_PAM_SOCKET
   behind `xb-server node` (2-round OTP, 3-round Duo banner/option/OTP,
   2FA + one-click TLS device pairing through the CLI prompter, wrong OTP,
   token mismatch, abrupt disconnect cleanup, 6-round cap) and a Wine GUI run
   of xb-viewer.exe answering the "Two-Factor Authentication" modal.

Every server is disposable, unprivileged and bound to 127.0.0.1; no host
systemd unit, PAM stack or user display is touched.
"""
import argparse
import gzip
import hashlib
import json
import os
from contextlib import ExitStack, contextmanager
from pathlib import Path
import re
import secrets
import select
import socket
import ssl
import string
import struct
import subprocess as sp
import tempfile
import threading
import time
import tomllib

from capture import BUILD, ROOT, process
from desktop import desktop_ready, source
from links import CLIENT, SERVER, require
from v08_architecture_security import (
    FEATURES, MAX_BODY, TAG_ATTACH, TAG_ATTACHED, TAG_DENIED, TAG_HELLO, TAG_WELCOME,
    pack_hello, recv_pkt, send_pkt, wait_ready_tls, wait_socket,
)

TAG_AUTHORIZE = 35
TAG_GRANTED = 36
TAG_BIND = 37
TAG_BOUND = 38
TAG_CLIP_READ, TAG_CLIP_WRITE, TAG_CLIP_VALUE, TAG_CLIP_UNSUPPORTED, TAG_CLIP_DONE, TAG_CLIP_WATCH = range(40, 46)
TAG_IDENTITY = 81
TAG_AUTHENTICATE = 82
TAG_AUTH_CHALLENGE = 100
TAG_AUTH_RESPOND = 101
TAG_QUERY_POLICY = 102
TAG_POLICY = 103
UNAUTHORIZED = 7

CLIP = {'bidirectional': 0, 'c2s-only': 1, 's2c-only': 2, 'off': 3}
FILES = {'bidirectional': 0, 'upload-only': 1, 'download-only': 2, 'off': 3}
COMPAT_BIN = ROOT / 'build' / 'compat' / 'bin'
EL7_COMPAT_BIN = ROOT / 'build' / 'compat-el7' / 'bin'
DIST = ROOT / 'dist'
VERSION = tomllib.loads((ROOT / 'Cargo.toml').read_text())['workspace']['package']['version']
DEB = DIST / f'xbridge_{VERSION}.preview-1_amd64.deb'
RPM = DIST / f'xbridge-{VERSION}.preview-1.el8.x86_64.rpm'
RPM_EL7 = DIST / f'xbridge-{VERSION}.preview-1.el7_9.x86_64.rpm'
TARBALL = DIST / f'X-Bridge-{VERSION}-preview-linux-glibc2.28-x64.tar.gz'
TARBALL_EL7 = DIST / f'X-Bridge-{VERSION}-preview-linux-rhel7.9-x64.tar.gz'
WINZIP = DIST / f'X-Bridge-{VERSION}-preview-windows-x64.zip'
EL7_ALLOWED_NEEDED = {
    'libc.so.6', 'libm.so.6', 'libpthread.so.0', 'libdl.so.2', 'ld-linux-x86-64.so.2',
    'libpixman-1.so.0', 'libxkbfile.so.1', 'libXfont2.so.2', 'libxshmfence.so.1',
    'libXau.so.6', 'libXdmcp.so.6', 'libdrm.so.2', 'libGL.so.1',
}


def log(*args):
    print(*args, flush=True)


# --------------------------------------------------------------------------
# Item 1: universal glibc 2.28 build, .deb and .rpm
# --------------------------------------------------------------------------

def newest_glibc(path: Path) -> str:
    out = sp.check_output(['readelf', '--version-info', str(path)], text=True, timeout=30)
    versions = re.findall(r'Name: GLIBC_([0-9.]+)', out)
    require(versions, f'{path.name}: no GLIBC version needs')
    return max(versions, key=lambda v: tuple(int(x) for x in v.split('.')))


def rpm_header(data: bytes, pos: int):
    require(data[pos:pos + 3] == b'\x8e\xad\xe8', ('rpm header magic', pos))
    nindex, hsize = struct.unpack_from('>II', data, pos + 8)
    index = data[pos + 16:pos + 16 + 16 * nindex]
    store = data[pos + 16 + 16 * nindex:pos + 16 + 16 * nindex + hsize]
    entries = {}
    for i in range(nindex):
        tag, typ, off, count = struct.unpack_from('>IIII', index, 16 * i)
        entries[tag] = (typ, off, count)
    return entries, store, pos + 16 + 16 * nindex + hsize


def rpm_string(entries, store, tag):
    if tag not in entries:
        return None
    typ, off, _ = entries[tag]
    require(typ in (6, 9), ('unexpected rpm string type', tag, typ))
    return store[off:store.index(b'\0', off)].decode()


def test_item1_packaging(work: Path) -> None:
    programs = ['Xvfb', 'xb-server', 'xb-client', 'xb-pam-auth', 'xb-replay']
    home = os.environ['HOME'].encode()
    for name in programs:
        path = COMPAT_BIN / name
        require(path.is_file(), f'missing compat binary {path}')
        newest = newest_glibc(path)
        require(tuple(int(x) for x in newest.split('.')) <= (2, 28), f'{name} needs GLIBC_{newest}')
        require(home not in path.read_bytes(), f'builder $HOME leaked into {name}')
        log(f'  {name}: GLIBC_{newest}, no $HOME leak')
    dynamic = sp.check_output(['readelf', '-d', str(COMPAT_BIN / 'Xvfb')], text=True, timeout=30)
    needed = re.findall(r'\(NEEDED\)\s+Shared library: \[([^\]]+)\]', dynamic)
    require(needed and not any(n.startswith(('libmd.so', 'libcrypto.so')) for n in needed),
            ('Xvfb must not need libmd/libcrypto', needed))
    version = sp.check_output([str(COMPAT_BIN / 'xb-server'), '--version'], text=True, timeout=5).split()
    require(version[-1] == VERSION, ('compat xb-server version', version))

    # .deb control metadata: filename uses .preview (#05), control Version keeps ~preview
    require(DEB.is_file(), f'missing {DEB}')
    deb_version = sp.check_output(['dpkg-deb', '-f', str(DEB), 'Version'], text=True, timeout=30).strip()
    require(deb_version == f'{VERSION}~preview-1', ('.deb control Version', deb_version))
    depends = sp.check_output(['dpkg-deb', '-f', str(DEB), 'Depends'], text=True, timeout=30).strip()
    recommends = sp.check_output(['dpkg-deb', '-f', str(DEB), 'Recommends'], text=True, timeout=30).strip()
    require('libc6 (>= 2.28)' in depends, ('.deb Depends lacks libc6 (>= 2.28)', depends))
    require(not re.search(r'\bxfce4-session\b', depends), ('xfce4-session must not be a hard Depends', depends))
    require(re.search(r'\bxfce4-session\b', recommends), ('xfce4-session must be Recommended', recommends))
    log('  .deb: libc6 (>= 2.28) in Depends, xfce4-session in Recommends only')

    # .rpm: built-in validator, payload extraction and scriptlets
    require(RPM.is_file(), f'missing {RPM}')
    sp.run(['python3', str(ROOT / 'packaging/rpm.py'), '--verify', str(RPM)], check=True, timeout=120)
    data = RPM.read_bytes()
    require(data[:4] == bytes.fromhex('edabeedb'), 'rpm lead magic')
    _sig, _sig_store, end = rpm_header(data, 96)
    end += (-end) % 8
    main, store, payload_at = rpm_header(data, end)
    require(rpm_string(main, store, 1000) == 'xbridge', 'rpm NAME')
    require(rpm_string(main, store, 1001) == f'{VERSION}~preview', 'rpm VERSION')
    require(rpm_string(main, store, 1125) == 'gzip', 'rpm PAYLOADCOMPRESSOR')
    payload = gzip.decompress(data[payload_at:])
    root = work / 'rpm-root'
    root.mkdir()
    sp.run(['cpio', '-idm', '--quiet', '--no-absolute-filenames'], input=payload, cwd=root,
           check=True, timeout=120, capture_output=True)
    for rel in ['opt/xbridge/xb-server', 'opt/xbridge/Xvfb', 'opt/xbridge/xb-pam-auth',
                'etc/xbridge/node.env']:
        require((root / rel).is_file(), f'.rpm payload lacks {rel}')
    node_env = (root / 'etc/xbridge/node.env').read_text()
    require("XBRIDGE_NODE_EXTRA_ARGS='--clipboard-policy c2s-only --file-policy upload-only --audit-log /var/lib/xbridge-node/audit.jsonl'" in node_env,
            'node.env DLP example must be single-quoted for bash source')
    require("XBRIDGE_SESSION_EXTRA_ARGS='--clipboard-policy c2s-only --file-policy upload-only'" in node_env,
            'node.env session DLP example must be single-quoted for bash source')
    # Verify extracted activator script obeys Python 3.6 constraints (#02).
    act_txt = (root / 'opt/xbridge/xb-activate-daemon').read_text()
    require('from typing import Optional, Tuple' in act_txt and 'isascii()' not in act_txt
            and 'capture_output=' not in act_txt, 'activator must stay Python 3.6 compatible')
    scripts = 0
    for tag in (1023, 1024, 1025, 1026):  # PREIN, POSTIN, PREUN, POSTUN
        body = rpm_string(main, store, tag)
        if body:
            sp.run(['sh', '-n'], input=body, text=True, check=True, timeout=10)
            scripts += 1
    require(scripts >= 3, ('expected POSTIN/PREUN/POSTUN scriptlets', scripts))
    log(f'  .rpm: --verify OK, cpio payload extracted, {scripts} scriptlets pass sh -n')
    # Dedicated RHEL 7.9 (glibc 2.17) binaries and .el7_9.x86_64.rpm
    for name in programs:
        path = EL7_COMPAT_BIN / name
        require(path.is_file(), f'missing EL7 compat binary {path}')
        newest = newest_glibc(path)
        require(tuple(int(x) for x in newest.split('.')) <= (2, 17), f'EL7 {name} needs GLIBC_{newest}')
        require(home not in path.read_bytes(), f'builder $HOME leaked into EL7 {name}')
        dyn = sp.check_output(['readelf', '-d', str(path)], text=True, timeout=30)
        el7_needed = set(re.findall(r'\(NEEDED\)\s+Shared library: \[([^\]]+)\]', dyn))
        extra = el7_needed - EL7_ALLOWED_NEEDED
        require(not extra, f'EL7 {name} has unexpected NEEDED libraries: {sorted(extra)}')
        log(f'  EL7 {name}: GLIBC_{newest}, no $HOME leak, NEEDED OK')
    require(RPM_EL7.is_file(), f'missing {RPM_EL7}')
    sp.run(['python3', str(ROOT / 'packaging/rpm.py'), '--verify', str(RPM_EL7)], check=True, timeout=120)

    # Repack from just the shipped Linux archive. A different checkout time
    # or an unrelated caller environment must not supply the original epoch.
    env = os.environ.copy()
    env.pop('SOURCE_DATE_EPOCH', None)
    out = work / 'rebuilt'
    for package, tar_in, extra_args in (
        (DEB, TARBALL, []),
        (RPM, TARBALL, []),
        (RPM_EL7, TARBALL_EL7, ['--el7']),
    ):
        script = ROOT / 'packaging' / (package.suffix[1:] + '.py')
        sp.run(['python3', str(script), *extra_args, '--linux-tar', str(tar_in), '--out-dir', str(out)],
               check=True, timeout=300, env=env)
        require((out / package.name).read_bytes() == package.read_bytes(),
                f'{package.name} differs from its deterministic rebuild')
        log(f'  {package.name}: byte-identical rebuild from Linux archive')

    # 6-entry release checksum list
    lines = (DIST / 'SHA256SUMS').read_text().splitlines()
    listed = {}
    for line in lines:
        digest, name = line.split('  ', 1)
        listed[name] = digest
    expected_entries = {TARBALL.name, TARBALL_EL7.name, WINZIP.name, DEB.name, RPM.name, RPM_EL7.name}
    require(set(listed) == expected_entries, ('dist/SHA256SUMS entries', listed))
    for name, digest in listed.items():
        require(hashlib.sha256((DIST / name).read_bytes()).hexdigest() == digest, f'{name} checksum mismatch')
    log('  dist/SHA256SUMS covers all 6 deliverables')


# --------------------------------------------------------------------------
# Wire helpers
# --------------------------------------------------------------------------

def hello(sock):
    send_pkt(sock, TAG_HELLO, pack_hello(FEATURES, MAX_BODY, VERSION))
    tag, _f, _e, _fr, body = recv_pkt(sock)
    require(tag == TAG_WELCOME, ('expected Welcome', tag, body))
    return sock


def unix(path: Path):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(10)
    s.connect(str(path))
    return hello(s)


def tls(endpoint: str):
    host, port = endpoint.rsplit(':', 1)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    ctx.check_hostname = False
    ctx.verify_mode = ssl.CERT_NONE
    raw = socket.create_connection((host, int(port)), timeout=10)
    return hello(ctx.wrap_socket(raw, server_hostname='localhost'))


def query_policy(sock):
    send_pkt(sock, TAG_QUERY_POLICY)
    tag, _f, _e, _fr, body = recv_pkt(sock)
    require(tag == TAG_POLICY and len(body) == 2, ('expected Policy', tag, body))
    return body[0], body[1]


def pack_authenticate(user: str, password: str) -> bytes:
    u, p = user.encode(), password.encode()
    return bytes([len(u)]) + u + struct.pack('<H', len(p)) + p + b'\0'


def pack_respond(token: str, response: str) -> bytes:
    t, r = token.encode(), response.encode()
    return bytes([len(t)]) + t + struct.pack('<H', len(r)) + r


def parse_challenge(body: bytes):
    n = body[0]
    token = body[1:1 + n].decode()
    pos = 1 + n
    (plen,) = struct.unpack_from('<H', body, pos)
    prompt = body[pos + 2:pos + 2 + plen].decode()
    pos += 2 + plen
    echo = bool(body[pos])
    (ilen,) = struct.unpack_from('<H', body, pos + 1)
    info = body[pos + 3:pos + 3 + ilen].decode()
    return token, prompt, echo, info


def parse_identity(body: bytes):
    flags = body[0]
    n = body[1]
    user = body[2:2 + n].decode()
    return bool(flags & 1), user


def reply(sock, timeout=20):
    tag, _f, _e, _fr, body = recv_pkt(sock, timeout)
    if tag == TAG_AUTH_CHALLENGE:
        return 'challenge', parse_challenge(body)
    if tag == TAG_IDENTITY:
        return 'identity', parse_identity(body)
    if tag == TAG_DENIED:
        return 'denied', struct.unpack('<I', body)[0]
    raise AssertionError(('unexpected auth reply', tag, body))


def cli(endpoint, *action, password=None, env=None, error=False, timeout=60):
    if password is not None and not password.endswith('\n'):
        password += '\n'
    r = sp.run([str(CLIENT), *map(str, endpoint), *map(str, action)], input=password, capture_output=True,
               text=True, timeout=timeout, env=env)
    if error:
        require(r.returncode != 0, ('expected failure', action, r.stdout[-300:]))
        return r.stderr
    require(r.returncode == 0, ('cli failed', action, r.stderr[-600:], r.stdout[-300:]))
    lines = [ln for ln in r.stdout.splitlines() if ln.strip()]
    return json.loads(lines[-1]) if lines else None


def audit_records(path: Path):
    if not path.exists():
        return []
    out = []
    for line in path.read_text().splitlines():
        rec = json.loads(line)
        require({'ts_ms', 'event', 'user', 'peer', 'node', 'session', 'outcome', 'details'} <= set(rec),
                ('audit schema', rec))
        out.append(rec)
    return out


def blocked(path: Path):
    return [(r['details']['channel'], r['details']['operation']) for r in audit_records(path)
            if r['event'] == 'dlp_blocked']


def wait_idle(endpoint, sid, password):
    for _ in range(80):
        if not cli(endpoint, 'info', sid, password=password)['busy']:
            return
        time.sleep(0.1)
    raise AssertionError('controller still busy')


def watch_probe(sock_path: Path, sid: str, hold: float):
    """Attach, authorize and bind a clipboard channel, then send Watch.

    Returns ('eof', values) if the server closed the watch stream or
    ('open', values) if it was still open after `hold` seconds."""
    owner = unix(sock_path)
    try:
        send_pkt(owner, TAG_ATTACH, bytes.fromhex(sid))
        tag, _f, _e, _fr, body = recv_pkt(owner)
        require(tag == TAG_ATTACHED and body[:16] == bytes.fromhex(sid), ('attach for watch', tag, body))
        (epoch,) = struct.unpack_from('<Q', body, 16)  # Info: id[16], epoch u64, ...
        send_pkt(owner, TAG_AUTHORIZE, epoch=epoch)
        tag, _f, gepoch, _fr, body = recv_pkt(owner)
        require(tag == TAG_GRANTED and gepoch == epoch and len(body) == 48, ('granted', tag, body))
        chan = unix(sock_path)
        try:
            send_pkt(chan, TAG_BIND, body + b'\x01', epoch=epoch)
            tag, _f, _e, _fr, bbody = recv_pkt(chan)
            require(tag == TAG_BOUND, ('bound', tag, bbody))
            send_pkt(chan, TAG_CLIP_WATCH, epoch=epoch)
            values = []
            deadline = time.monotonic() + hold
            while time.monotonic() < deadline:
                try:
                    tag, _f, _e, _fr, vbody = recv_pkt(chan, max(0.05, deadline - time.monotonic()))
                except (socket.timeout, TimeoutError):
                    return 'open', values
                except (EOFError, ConnectionError, ssl.SSLError):
                    return 'eof', values
                if tag == TAG_CLIP_VALUE:
                    values.append(vbody.decode())
            return 'open', values
        finally:
            chan.close()
    finally:
        owner.close()


# --------------------------------------------------------------------------
# Item 2: cleanroom DLP + SIEM JSON audit
# --------------------------------------------------------------------------

@contextmanager
def dlp_server(work: Path, clip: str, files: str, password: str):
    base = work / f's{CLIP[clip]}{FILES[files]}'
    base.mkdir(mode=0o700)
    for d in ['profiles', 'tls', 'allowed']:
        (base / d).mkdir(mode=0o700)
    pw = base / 'passwd'
    sp.run([str(SERVER), 'passwd', '--stdin', '--user', 'demo', '--file', str(pw)],
           input=password + '\n', text=True, check=True, timeout=10, capture_output=True)
    audit = base / 'audit.jsonl'
    sock = base / 'service.sock'
    args = [str(SERVER), 'serve', '--socket', str(sock), '--listen', '127.0.0.1:0', '--auto-tls',
            '--tls-dir', str(base / 'tls'), '--authorized-dir', str(base / 'allowed'),
            '--password-auth', 'passwd', '--passwd-file', str(pw), '--owner-user', 'demo',
            '--clipboard-policy', clip, '--file-policy', files, '--audit-log', str(audit),
            *map(str, source(base / 'profiles', audit=False))]
    with process(args, stdout=sp.PIPE, stderr=sp.PIPE, text=True) as srv:
        port = wait_ready_tls(srv)
        wait_socket(sock, proc=srv)
        endpoint = ['--tls', f'127.0.0.1:{port}', '--tofu', '--user', 'demo', '--password-stdin']
        yield base, sock, endpoint, audit


def new_session(base: Path, endpoint, pw, name):
    sid = cli(endpoint, 'create', name, password=pw)['id']
    home = base / 'profiles' / sid
    desktop_ready(home)
    return sid, home


def test_item2_dlp(work: Path) -> None:
    pw = 'Dlp-' + secrets.token_hex(6)
    text = work / 'paste.txt'
    text.write_text('cleanroom paste 洁净室 ' + secrets.token_hex(4))
    payload = work / '版图 upload.bin'
    payload.write_bytes(os.urandom(300_017))

    # c2s-only + upload-only: paste/upload in, nothing out.
    with dlp_server(work, 'c2s-only', 'upload-only', pw) as (base, sock, ep, audit):
        s = unix(sock)
        require(query_policy(s) == (CLIP['c2s-only'], FILES['upload-only']), 'QueryPolicy (c2s-only, upload-only)')
        s.close()
        sid, home = new_session(base, ep, pw, 'Cleanroom')
        cli(ep, 'clipboard-set', sid, text, password=pw)
        wait_idle(ep, sid, pw)
        err = cli(ep, 'clipboard-get', sid, '--out', work / 'leak.txt', password=pw, error=True)
        require(not (work / 'leak.txt').exists(), ('remote clipboard leaked under c2s-only', err))
        wait_idle(ep, sid, pw)
        state, values = watch_probe(sock, sid, 3.0)
        require(state == 'eof' and not values, ('Watch under c2s-only must close with no text', state, values))
        wait_idle(ep, sid, pw)
        result = cli(ep, 'send', sid, payload, password=pw)
        require(result['bytes'] == payload.stat().st_size, ('upload bytes', result))
        inbox = home / 'X-Bridge/Inbox' / payload.name
        require(inbox.read_bytes() == payload.read_bytes(), 'uploaded bytes differ')
        wait_idle(ep, sid, pw)
        outbox = home / 'X-Bridge/Outbox' / 'secret.gds'
        outbox.write_bytes(b'tape-out data')
        cli(ep, 'rename', sid, payload.name, 'other', '--inbox', password=pw, error=True)
        require(inbox.read_bytes()==payload.read_bytes() and ('files','manage') in blocked(audit),
                'upload-only must deny edits')
        wait_idle(ep,sid,pw)
        cli(ep, 'files', sid, password=pw, error=True)
        wait_idle(ep, sid, pw)
        cli(ep, 'receive', sid, 'secret.gds', '--out', work / 'secret.gds', password=pw, error=True)
        require(not (work / 'secret.gds').exists(), 'download leaked under upload-only')
        wait_idle(ep, sid, pw)
        recs = audit_records(audit)
        uploads = [r for r in recs if r['event'] == 'file_upload']
        require(len(uploads) == 1, ('file_upload audit', recs))
        up = uploads[0]
        require(up['details']['sha256'] == 'sha256:' + hashlib.sha256(payload.read_bytes()).hexdigest()
                and up['details']['bytes'] == payload.stat().st_size and up['details']['filename'] == payload.name
                and up['outcome'] == 'ok' and up['session'] == sid and up['user'] == 'demo', ('upload record', up))
        got = blocked(audit)
        for want in [('clipboard', 'read'), ('clipboard', 'watch'), ('files', 'list'), ('files', 'download')]:
            require(want in got, ('missing dlp_blocked', want, got))
        require(('clipboard', 'write') not in got and ('files', 'upload') not in got, ('over-blocking', got))
        dl = next(r for r in recs if r['event'] == 'dlp_blocked' and r['details']['operation'] == 'download')
        require(dl['details']['filename'] == 'secret.gds' and dl['details']['policy'] == 'upload-only', dl)
        log('  c2s-only/upload-only: QueryPolicy, Write ok, Read/Watch blocked, Upload ok + sha256 audit, '
            'List/Download rejected + dlp_blocked')

    # s2c-only + download-only: the mirror image.
    with dlp_server(work, 's2c-only', 'download-only', pw) as (base, sock, ep, audit):
        s = unix(sock)
        require(query_policy(s) == (CLIP['s2c-only'], FILES['download-only']), 'QueryPolicy (s2c-only, download-only)')
        s.close()
        sid, home = new_session(base, ep, pw, 'Mirror')
        cli(ep, 'clipboard-set', sid, text, password=pw, error=True)
        wait_idle(ep, sid, pw)
        state, _values = watch_probe(sock, sid, 1.5)
        require(state == 'open', ('Watch must stay open under s2c-only', state))
        wait_idle(ep, sid, pw)
        cli(ep, 'send', sid, payload, password=pw, error=True)
        require(not (home / 'X-Bridge/Inbox' / payload.name).exists(), 'upload under download-only')
        wait_idle(ep, sid, pw)
        out = home / 'X-Bridge/Outbox' / 'result.csv'
        out.write_bytes(os.urandom(70_001))
        cli(ep, 'delete', sid, 'result.csv', '--yes', password=pw, error=True)
        require(out.exists() and ('files','manage') in blocked(audit), 'download-only must deny edits')
        wait_idle(ep,sid,pw)
        require(cli(ep, 'files', sid, password=pw)['names'] == ['result.csv'], 'List under download-only')
        wait_idle(ep, sid, pw)
        got_file = work / 'result.csv'
        require(cli(ep, 'receive', sid, 'result.csv', '--out', got_file, password=pw)['bytes'] == 70_001, 'download')
        require(got_file.read_bytes() == out.read_bytes(), 'downloaded bytes differ')
        wait_idle(ep, sid, pw)
        recs = audit_records(audit)
        down = [r for r in recs if r['event'] == 'file_download']
        require(len(down) == 1 and down[0]['details']['sha256'] == 'sha256:' + hashlib.sha256(out.read_bytes()).hexdigest()
                and down[0]['details']['bytes'] == 70_001, ('file_download audit', down))
        got = blocked(audit)
        require(('clipboard', 'write') in got and ('files', 'upload') in got, ('missing dlp_blocked', got))
        require(not {('clipboard', 'read'), ('clipboard', 'watch'), ('files', 'list'), ('files', 'download')} & set(got),
                ('over-blocking under s2c-only/download-only', got))
        log('  s2c-only/download-only: Write/Upload blocked, Watch open, List/Download ok + sha256 audit')

    # off + off: every channel closed.
    with dlp_server(work, 'off', 'off', pw) as (base, sock, ep, audit):
        s = unix(sock)
        require(query_policy(s) == (CLIP['off'], FILES['off']), 'QueryPolicy (off, off)')
        s.close()
        sid, home = new_session(base, ep, pw, 'Sealed')
        for action in (['clipboard-set', sid, text], ['clipboard-get', sid, '--out', work / 'never.txt'],
                       ['send', sid, payload], ['files', sid]):
            cli(ep, *action, password=pw, error=True)
            wait_idle(ep, sid, pw)
        require({('clipboard', 'write'), ('clipboard', 'read'), ('files', 'upload'), ('files', 'list')} <= set(blocked(audit)),
                ('off/off dlp_blocked', blocked(audit)))
        log('  off/off: clipboard and files fully blocked')

    # bidirectional default keeps the 0.8 behaviour.
    with dlp_server(work, 'bidirectional', 'bidirectional', pw) as (base, sock, ep, audit):
        s = unix(sock)
        require(query_policy(s) == (0, 0), 'QueryPolicy (bidirectional)')
        s.close()
        sid, _home = new_session(base, ep, pw, 'Open')
        cli(ep, 'clipboard-set', sid, text, password=pw)
        wait_idle(ep, sid, pw)
        cli(ep, 'clipboard-get', sid, '--out', work / 'roundtrip.txt', password=pw)
        require((work / 'roundtrip.txt').read_text() == text.read_text(), 'bidirectional clipboard round trip')
        require(not blocked(audit), ('bidirectional must not block', blocked(audit)))
        log('  bidirectional: clipboard round trip, zero dlp_blocked')


def test_item2_node_intersection(work: Path) -> None:
    base = work / 'node-dlp'
    base.mkdir(mode=0o700)
    uid, gid = os.getuid(), os.getgid()
    home = base / 'home-alice'
    home.mkdir(mode=0o700)
    cluster = base / 'cluster'
    cluster.mkdir(mode=0o700)
    pw_file = base / 'passwd'
    password = 'Alice-' + secrets.token_hex(5)
    sp.run([str(SERVER), 'passwd', '--file', str(pw_file), '--user', 'alice', '--stdin'],
           input=password + '\n', text=True, check=True, timeout=10, capture_output=True)
    accounts = base / 'accounts.json'
    accounts.write_text(json.dumps([{'uid': uid, 'gid': gid, 'user': 'alice', 'home': str(home),
                                     'groups': [], 'channel': 'chan_alice_v09'}]))
    accounts.chmod(0o600)
    profiles = home / 'profiles'
    profiles.mkdir(mode=0o700)
    node_audit = base / 'node-audit.jsonl'
    text = base / 'paste.txt'
    text.write_text('gateway paste')
    payload = base / 'in.bin'
    payload.write_bytes(os.urandom(50_000))
    with ExitStack() as stack:
        backend = stack.enter_context(process([
            str(SERVER), 'serve', '--socket', str(home / 'cad.sock'), '--owner-user', 'alice',
            '--node-name', 'cad09', '--cluster-dir', str(cluster), '--ingress-uid', str(uid),
            '--channel', 'chan_alice_v09', *map(str, source(profiles, audit=False))],
            stdout=sp.PIPE, stderr=sp.PIPE, text=True))
        require(select.select([backend.stdout], [], [], 10)[0], 'backend start timeout')
        require(backend.stdout.readline().startswith('ready tls=off'), 'backend ready')
        node = stack.enter_context(process([
            str(SERVER), 'node', '--listen', '127.0.0.1:0', '--auto-tls', '--tls-dir', str(base / 'tls'),
            '--passwd-file', str(pw_file), '--password-auth', 'passwd', '--accounts-file', str(accounts),
            '--node-name', 'cad09', '--cluster-dir', str(cluster),
            '--clipboard-policy', 'c2s-only', '--file-policy', 'upload-only', '--audit-log', str(node_audit)],
            stdout=sp.PIPE, stderr=sp.PIPE, text=True))
        port = wait_ready_tls(node)
        ep_addr = f'127.0.0.1:{port}'
        s = tls(ep_addr)
        send_pkt(s, TAG_AUTHENTICATE, pack_authenticate('alice', password))
        kind, value = reply(s)
        require(kind == 'identity' and value == (True, 'alice'), ('node login', kind, value))
        require(query_policy(s) == (CLIP['c2s-only'], FILES['upload-only']),
                'node QueryPolicy must intersect looser backend with stricter node policy')
        s.close()
        ep = ['--tls', ep_addr, '--tofu', '--user', 'alice', '--password-stdin']
        sid = cli(ep, 'create', 'GatewayDLP', password=password + '\n')['id']
        shome = profiles / sid
        desktop_ready(shome)
        pwn = password + '\n'
        cli(ep, 'clipboard-set', sid, text, password=pwn)
        wait_idle(ep, sid, pwn)
        cli(ep, 'clipboard-get', sid, '--out', base / 'leak.txt', password=pwn, error=True)
        require(not (base / 'leak.txt').exists(), 'gateway let the looser backend leak clipboard text')
        wait_idle(ep, sid, pwn)
        require(cli(ep, 'send', sid, payload, password=pwn)['bytes'] == 50_000, 'gateway upload')
        wait_idle(ep, sid, pwn)
        (shome / 'X-Bridge/Outbox/out.txt').write_text('no')
        cli(ep, 'delete', sid, 'out.txt', '--yes', password=pwn, error=True)
        require((shome / 'X-Bridge/Outbox/out.txt').read_text()=='no'
                and ('files','manage') in blocked(node_audit), 'gateway must deny edits')
        wait_idle(ep,sid,pwn)
        cli(ep, 'files', sid, password=pwn, error=True)
        wait_idle(ep, sid, pwn)
        cli(ep, 'receive', sid, 'out.txt', '--out', base / 'out.txt', password=pwn, error=True)
        require(not (base / 'out.txt').exists(), 'gateway download leak')
        got = blocked(node_audit)
        for want in [('clipboard', 'read'), ('files', 'list'), ('files', 'download')]:
            require(want in got, ('node dlp_blocked', want, got))
        events = {r['event'] for r in audit_records(node_audit)}
        require({'auth_login', 'session_create'} <= events, ('node audit events', events))
        log('  node gateway: backend (bidirectional) ∩ node (c2s-only, upload-only) enforced on QueryPolicy and channels')


# --------------------------------------------------------------------------
# Item 3: interactive multi-round 2FA
# --------------------------------------------------------------------------

DUO_MENU = ('Duo two-factor login for bob\n\nEnter a passcode or select one of the following options:\n\n'
            ' 1. Duo Push to XXX-XXX-1234\n 2. SMS passcodes to XXX-XXX-1234\n\nPasscode or option (1-2): ')

SCENARIOS = {
    # user: (password, [(echo, prompt, info, expected_answer)])
    'alice': ('Alice-Pass!1', [(0, 'Verification code: ', '', '123456')]),
    'bob': ('Bob-Pass!2', [(1, DUO_MENU, '', '2'),
                           (1, 'Press Enter to continue: ', 'New SMS passcodes sent to XXX-XXX-1234.', ''),
                           (0, 'Passcode: ', '', '654321')]),
    'carol': ('Carol-Pass!3', [(0, 'Verification code: ', '', '246810')]),
    'mallory': ('Mallory-Pass!4', [(0, 'Verification code: ', '', '111111')]),
    'trudy': ('Trudy-Pass!5', [(0, 'Verification code: ', '', '222222')]),
    'dave': ('Dave-Pass!6', [(0, 'Verification code: ', '', '333333')]),
    'erin': ('Erin-Pass!7', [(1, f'Step {i}: ', '', 'x') for i in range(1, 9)]),
}


class MockPamBroker:
    """Unix-socket broker for interactive authentication and account checks."""

    def __init__(self, path: Path, scenarios):
        # AF_UNIX paths are limited to 108 bytes; keep the socket in a short private dir.
        self.dir = Path(tempfile.mkdtemp(prefix='xbpam-'))
        path = self.dir / 'pam.sock'
        self.path = path
        self.scenarios = scenarios
        self.account_reply = b'ACCOUNT\tOK\n'
        self.events = []
        self.lock = threading.Lock()
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.bind(str(path))
        os.chmod(path, 0o600)
        self.sock.listen(16)
        self.thread = threading.Thread(target=self.serve, daemon=True)
        self.thread.start()

    def close(self):
        self.sock.close()
        self.path.unlink(missing_ok=True)
        self.dir.rmdir()

    def serve(self):
        while True:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            threading.Thread(target=self.handle, args=(conn,), daemon=True).start()

    def record(self, **kw):
        with self.lock:
            self.events.append(kw)

    def last(self, user, timeout=10.0):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            with self.lock:
                for ev in reversed(self.events):
                    if ev['user'] == user:
                        return ev
            time.sleep(0.05)
        raise AssertionError(f'no broker outcome for {user}')

    def handle(self, conn):
        f = conn.makefile('rwb', buffering=0)
        user = '?'
        answers = []
        try:
            mode, service, user, rhost = [f.readline().decode().rstrip('\n') for _ in range(4)]
            if mode == '@ACCOUNT/1':
                self.record(user=user, end='account', answers=answers, service=service, rhost=rhost)
                f.write(self.account_reply)
                return
            if mode != 'INTERACTIVE':
                self.record(user=user, end='bad-mode', answers=answers)
                return
            hexpw = f.readline().decode().rstrip('\n')
            password = bytes.fromhex(hexpw).decode()
            expected_pw, steps = self.scenarios.get(user, (None, []))
            if password != expected_pw:
                f.write(b'DENY\n')
                self.record(user=user, end='deny-password', answers=answers, service=service, rhost=rhost)
                return
            for echo, prompt, info, expected in steps:
                f.write(f'CHALLENGE\t{echo}\t{prompt.encode().hex()}\t{info.encode().hex()}\n'.encode())
                line = f.readline().decode()
                if not line:
                    self.record(user=user, end='eof', answers=answers)
                    return
                if line.strip() == 'CANCEL':
                    self.record(user=user, end='cancel', answers=answers)
                    return
                verb, _, hexans = line.rstrip('\n').partition('\t')
                require(verb == 'RESPOND', ('broker expected RESPOND', line))
                answer = bytes.fromhex(hexans).decode()
                answers.append(answer)
                if answer != expected:
                    f.write(b'DENY\n')
                    self.record(user=user, end='deny', answers=answers)
                    return
            f.write(b'OK\n')
            self.record(user=user, end='ok', answers=answers, service=service, rhost=rhost)
        except OSError:
            self.record(user=user, end='eof', answers=answers)
        finally:
            try:
                f.close()
                conn.close()
            except OSError:
                pass


def mfa_login(endpoint, user, password, answers, bad_token=False, disconnect=False):
    s = tls(endpoint)
    try:
        send_pkt(s, TAG_AUTHENTICATE, pack_authenticate(user, password))
        seen = []
        tokens = set()
        for answer in answers:
            kind, value = reply(s)
            if kind != 'challenge':
                return kind, value, seen
            token, prompt, echo, info = value
            require(re.fullmatch(r'[0-9a-f]{32}', token), ('challenge token must be 32 hex', token))
            require(token not in tokens, 'challenge token reused across rounds')
            tokens.add(token)
            seen.append((prompt, echo, info))
            if disconnect:
                s.close()
                return 'disconnected', None, seen
            send_pkt(s, TAG_AUTH_RESPOND, pack_respond('f' * 32 if bad_token else token, answer))
        kind, value = reply(s)
        return kind, value, seen
    finally:
        s.close()


def test_item3_mfa_node(work: Path) -> None:
    base = work / 'mfa-node'
    base.mkdir(mode=0o700)
    uid, gid = os.getuid(), os.getgid()
    rows = []
    for user in SCENARIOS:
        h = base / f'home-{user}'
        h.mkdir(mode=0o700)
        rows.append({'uid': uid, 'gid': gid, 'user': user, 'home': str(h), 'groups': [], 'channel': f'chan_{user}'})
    accounts = base / 'accounts.json'
    accounts.write_text(json.dumps(rows))
    accounts.chmod(0o600)
    broker = MockPamBroker(base / 'pam.sock', SCENARIOS)
    audit = base / 'audit.jsonl'
    env = dict(os.environ, XB_PAM_SOCKET=str(broker.path))
    try:
        with process([str(SERVER), 'node', '--listen', '127.0.0.1:0', '--auto-tls', '--tls-dir', str(base / 'tls'),
                      '--quic', '--password-auth', 'pam', '--accounts-file', str(accounts), '--node-name', 'mfa09',
                      '--audit-log', str(audit)], stdout=sp.PIPE, stderr=sp.PIPE, text=True, env=env) as node:
            ep = f'127.0.0.1:{wait_ready_tls(node)}'

            kind, value, seen = mfa_login(ep, 'alice', 'Alice-Pass!1', ['123456'])
            require(kind == 'identity' and value == (True, 'alice'), ('2-round login', kind, value))
            require(seen == [('Verification code: ', False, '')], seen)
            require(broker.last('alice')['end'] == 'ok', broker.last('alice'))
            log('  2-round password -> AuthChallenge(OTP) -> AuthRespond -> Identity passed')

            kind, value, seen = mfa_login(ep, 'bob', 'Bob-Pass!2', ['2', '', '654321'])
            require(kind == 'identity' and value == (True, 'bob'), ('3-round Duo login', kind, value, seen))
            require(len(seen) == 3 and seen[0][0].strip() == 'Passcode or option (1-2):' and seen[0][1]
                    and 'Duo two-factor login for bob' in seen[0][2] and '2. SMS passcodes' in seen[0][2],
                    ('Duo menu must be sanitized into prompt + info', seen[0]))
            require(seen[1][2] == 'New SMS passcodes sent to XXX-XXX-1234.' and not seen[2][1], seen)
            bob = broker.last('bob')
            require(bob['end'] == 'ok' and bob['answers'] == ['2', '', '654321'] and bob['service'] == 'xbridge'
                    and '127.0.0.1' in bob['rhost'], bob)
            log('  3-round Duo banner + option + OTP passed (multi-line menu sanitized)')

            pair_dir = base / 'carol-device'
            cenv = dict(os.environ, XB_OTP_RESPONSE='246810')
            r = cli(['--tls', ep, '--tofu', '--user', 'carol', '--password-stdin', '--pair-cert-out', pair_dir],
                    'whoami', password='Carol-Pass!3\n', env=cenv)
            require(r['user'] == 'carol' and r['authenticated'] and r['paired_fingerprint'], ('2FA + pairing', r))
            require(broker.last('carol')['answers'] == ['246810'], broker.last('carol'))
            cert = pair_dir / 'client.pem'
            key = pair_dir / 'client.key'
            require(cert.is_file() and key.is_file() and not (key.stat().st_mode & 0o077), 'paired device files')
            device = ['--tls', ep, '--tofu', '--cert', cert, '--key', key]
            for transport in ('--tls', '--quic'):
                device[0] = transport
                r2 = cli(device, 'whoami')
                require(r2['user'] == 'carol' and r2['paired_fingerprint'] == r['paired_fingerprint'], ('paired mTLS login', r2))
                event = broker.last('carol')
                require(event == dict(user='carol', end='account', answers=[], service='xbridge', rhost='127.0.0.1'), event)
                broker.account_reply = b'ACCOUNT\tDENY\n'
                for command in ('whoami', 'cluster-list'):
                    err = cli(device, command, error=True)
                    require('authentication required or login denied' in err, (transport, command, err))
                broker.account_reply = b'ACCOUNT\tOK\n'
            device[0] = '--tls'
            for malformed in (b'ACCOUNT\tERROR\n', b'OK\n', b''):
                broker.account_reply = malformed
                err = cli(device, 'whoami', error=True)
                require('authentication required or login denied' in err, err)
            broker.account_reply = b'ACCOUNT\tOK\n'
            require(cli(device, 'whoami')['authenticated'], 'account permission restored')
            log('  MFA pairing, TLS/QUIC device rechecks, denial, backend failure and policy restoration passed')

            kind, value, _ = mfa_login(ep, 'mallory', 'Mallory-Pass!4', ['000000'])
            require(kind == 'denied' and value == UNAUTHORIZED, ('wrong OTP', kind, value))
            require(broker.last('mallory')['end'] == 'deny', broker.last('mallory'))
            log('  wrong OTP -> Denial::Unauthorized passed')

            kind, value, _ = mfa_login(ep, 'trudy', 'Trudy-Pass!5', ['222222'], bad_token=True)
            require(kind == 'denied' and value == UNAUTHORIZED, ('token mismatch', kind, value))
            require(broker.last('trudy')['end'] in ('cancel', 'eof') and not broker.last('trudy')['answers'],
                    ('token mismatch must cancel PAM without forwarding the answer', broker.last('trudy')))
            log('  AuthRespond token mismatch rejected, PAM conversation cancelled')

            kind, _value, _ = mfa_login(ep, 'dave', 'Dave-Pass!6', ['333333'], disconnect=True)
            require(kind == 'disconnected', kind)
            require(broker.last('dave', timeout=10)['end'] in ('cancel', 'eof'), broker.last('dave'))
            log('  abrupt client disconnect cancels the pending PAM conversation')

            kind, value, seen = mfa_login(ep, 'erin', 'Erin-Pass!7', ['x'] * 8)
            require(kind == 'denied' and value == UNAUTHORIZED and len(seen) <= 6, ('round cap', kind, value, len(seen)))
            log(f'  >6-round PAM conversation fails closed after {len(seen)} challenges')

            recs = audit_records(audit)
            challenges = [r for r in recs if r['event'] == 'auth_mfa_challenge']
            require(len([r for r in challenges if r['user'] == 'bob']) == 3, ('mfa challenge audit', challenges))
            logins = {(r['user'], r['outcome']) for r in recs if r['event'] == 'auth_login'}
            require({('alice', 'ok'), ('bob', 'ok'), ('carol', 'ok'), ('mallory', 'denied'), ('trudy', 'denied')} <= logins,
                    ('auth_login audit', logins))
            require(any(r['event'] == 'device_pair' and r['user'] == 'carol' for r in recs), 'device_pair audit')
            device_reasons = [r['details'].get('reason') for r in recs if r['event'] == 'auth_login'
                              and r['user'] == 'carol' and r['details'].get('method') == 'device']
            require(device_reasons.count('pam_account_denied') == 4 and device_reasons.count('auth_backend_error') == 3
                    and device_reasons.count(None) == 3, ('device audit reasons', device_reasons))
            raw = audit.read_text() + (node.stderr.read() if node.poll() is not None else '')
            for secret in ('123456', '654321', '246810', 'Alice-Pass!1', 'Carol-Pass!3'):
                require(secret not in raw, f'secret {secret!r} leaked into audit log')
            log('  audit: auth_mfa_challenge per round, auth_login outcomes, device_pair, no secrets logged')
    finally:
        broker.close()


def test_item3_personal_device(work: Path) -> None:
    base = work / 'personal-device'
    base.mkdir(mode=0o700)
    for name in ('profiles', 'tls', 'allowed', 'nodes'):
        (base / name).mkdir(mode=0o700)
    broker = MockPamBroker(base / 'pam.sock', {'demo': ('Demo-Local-test', [])})
    env = dict(os.environ, XB_PAM_SOCKET=str(broker.path))
    args = [str(SERVER), 'serve', '--socket', str(base / 'session.sock'), '--listen', '127.0.0.1:0',
            '--auto-tls', '--tls-dir', str(base / 'tls'), '--authorized-dir', str(base / 'allowed'),
            '--owner-user', 'demo', '--cluster-dir', str(base / 'nodes'), '--pam-service', 'site-pam',
            *map(str, source(base / 'profiles', audit=False))]
    pair = base / 'paired'
    try:
        for mode in (['--password-auth', 'pam'], ['--password-auth', 'off', '--pam-check-devices']):
            with process(args + mode, stdout=sp.PIPE, stderr=sp.PIPE, text=True, env=env) as service:
                target = ['--tls', f'127.0.0.1:{wait_ready_tls(service)}', '--tofu']
                if not pair.exists():
                    cli(target + ['--user', 'demo', '--password-stdin', '--pair-cert-out', pair], 'whoami',
                        password='Demo-Local-test')
                    require(broker.last('demo')['end'] == 'ok', 'no second check during pairing')
                device = target + ['--cert', pair / 'client.pem', '--key', pair / 'client.key']
                broker.account_reply = b'ACCOUNT\tDENY\n'
                require('authentication required' in cli(device, 'list', error=True), 'account denial before list')
                require(broker.last('demo')['service'] == 'site-pam', 'honor configured service')
                broker.account_reply = b'ACCOUNT\tOK\n'
                require(cli(device, 'whoami')['user'] == 'demo', 'personal device approval')
        log('  personal server rechecks even with password login disabled')
    finally:
        broker.close()


def test_item3_wine_gui(work: Path) -> None:
    from exchange_viewer import KEYS, chord, tree
    from launcher import position, wait_for
    from viewer import send
    from wine import BIN, WINE, wine_display, winpath

    base = work / 'mfa-gui'
    base.mkdir(mode=0o700)
    for d in ['profiles', 'tls', 'allowed', 'nodes']:
        (base / d).mkdir(mode=0o700)
    secret = ''.join(secrets.choice(string.ascii_lowercase) for _ in range(14))
    otp = '135790'
    broker = MockPamBroker(base / 'pam.sock', {'demo': (secret, [(0, 'Verification code: ', '', otp)])})
    audit = base / 'audit.jsonl'
    senv = dict(os.environ, XB_PAM_SOCKET=str(broker.path))
    args = [str(SERVER), 'serve', '--socket', str(base / 'session.sock'), '--listen', '127.0.0.1:0',
            '--auto-tls', '--tls-dir', str(base / 'tls'), '--authorized-dir', str(base / 'allowed'),
            '--password-auth', 'pam', '--owner-user', 'demo', '--cluster-dir', str(base / 'nodes'),
            '--node-name', 'node-a', '--desktop', 'xterm', '--audit-log', str(audit),
            *map(str, source(base / 'profiles', audit=False))]
    try:
        with process(args, stdout=sp.PIPE, text=True, env=senv) as service, wine_display(base) as env:
            require(select.select([service.stdout], [], [], 10)[0], 'server start timeout')
            ready = service.stdout.readline().strip()
            require(ready.startswith('ready tls=127.0.0.1:'), ready)
            host = ready.split('=')[1]
            env['XBRIDGE_LANG'] = 'en'
            users = base / 'wineprefix/drive_c/users'
            local, = [d / 'AppData/Local/X-Bridge' for d in users.iterdir()
                      if d.name.lower() not in ('public', 'default')]
            local.mkdir(parents=True, exist_ok=True)
            config = local / 'connection.json'
            config.write_text(json.dumps({'native': {'host': host}}))

            def click(dx, dy):
                send(env, f'm {x + dx} {y + dy}\nb 1 1\nb 1 0\n')
                time.sleep(.18)

            def type_text(value):
                send(env, ''.join(f'k {KEYS[c]} 1\nk {KEYS[c]} 0\n' for c in value))

            def recent():
                data = config.read_text()
                require(secret not in data and otp not in data, 'secret persisted in preferences')
                return json.loads(data).get('native') or {}

            with process([WINE, winpath(BIN / 'xb-viewer.exe')], env=env) as window:
                x, y = wait_for(lambda: position(env))
                time.sleep(.4)
                click(160, 290)
                type_text('demo')
                click(155, 333)
                type_text(secret)
                click(130, 375)
                click(145, 510)
                wait_for(lambda: 'Trust this server?' in tree(env))
                chord(env, 113)
                chord(env, 36)
                pattern = r'"Two-Factor Authentication": .*?(\d+)x(\d+)\+-?\d+\+-?\d+\s+\+(-?\d+)\+(-?\d+)'
                found = wait_for(lambda: re.search(pattern, tree(env)), 20)
                log('  Win32 "Two-Factor Authentication" modal appeared')
                w, h, dx0, dy0 = map(int, found.groups())
                time.sleep(.3)
                type_text(otp)
                time.sleep(.2)
                # Verify is the default button at DLU (126..186, 58..76) of a 264x86 dialog.
                border, client_h = 3, max(1, h - 26)
                cx = dx0 + border + round((156 / 264) * (w - 2 * border))
                cy = dy0 + h - border - round(((86 - 67) / 86) * client_h)
                send(env, f'm {cx} {cy}\nb 1 1\nb 1 0\n')
                clicked = True
                try:
                    wait_for(lambda: 'Two-Factor Authentication' not in tree(env), 3)
                except TimeoutError:
                    clicked = False
                    chord(env, 36)  # IDOK is the default push button
                    wait_for(lambda: 'Two-Factor Authentication' not in tree(env), 5)
                wait_for(lambda: recent().get('server_fp'), 20)
                require(recent().get('user') == 'demo', ('launcher login', recent()))
                outcome = broker.last('demo')
                require(outcome['end'] == 'ok' and outcome['answers'] == [otp], ('GUI OTP', outcome))
                logins = [r for r in audit_records(audit) if r['event'] == 'auth_login' and r['outcome'] == 'ok']
                require(logins and logins[-1]['user'] == 'demo', ('GUI login audit', logins))
                log(f'  OTP typed and {"Verify clicked" if clicked else "Verify (default button) pressed"}; '
                    'authenticated session list reached')
                click(80, 240)
                chord(env, 64, 70)
                require(window.wait(timeout=8) == 0, 'launcher shutdown failed')
    finally:
        broker.close()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--skip-gui', action='store_true')
    parser.add_argument('--only', choices=['1', '2', '3'])
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(dir=BUILD, prefix='v09-') as folder:
        work = Path(folder)
        if args.only in (None, '1'):
            log('[1] glibc 2.28 universal build, .deb and .rpm')
            test_item1_packaging(work)
        if args.only in (None, '2'):
            log('[2] cleanroom DLP + SHA-256 SIEM JSON audit')
            test_item2_dlp(work)
            test_item2_node_intersection(work)
        if args.only in (None, '3'):
            log('[3] interactive multi-round 2FA')
            test_item3_mfa_node(work)
            test_item3_personal_device(work)
            if not args.skip_gui:
                test_item3_wine_gui(work)
    log('v0.9 commercial readiness checks passed')


if __name__ == '__main__':
    main()
