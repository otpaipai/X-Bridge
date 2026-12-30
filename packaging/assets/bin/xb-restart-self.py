#!/usr/bin/python3 -I
"""Restart only your own idle, system-managed X-Bridge desktop service."""
import argparse
import errno
import json
import os
from pathlib import Path
import signal
import socket
import stat
import subprocess
import sys
import time

ACTIVATOR = '/run/xbridge-activate/activate.sock'
SERVER = '/opt/xbridge/xb-server'


class Refused(Exception):
    pass


def require(ok, detail):
    if not ok:
        raise Refused(detail)


def state(unit):
    raw = subprocess.check_output(['/usr/bin/systemctl', '--system', 'show', '-p', 'MainPID',
                                   '-p', 'ActiveState', unit], timeout=8)
    values = dict(line.split('=', 1) for line in raw.decode('ascii').splitlines() if '=' in line)
    return values.get('ActiveState', ''), int(values.get('MainPID', '0'))


def check_idle(sock):
    try:
        raw = subprocess.check_output([SERVER, 'list', '--socket', sock, '--json'],
                                      stderr=subprocess.PIPE, timeout=8)
    except subprocess.CalledProcessError as exc:
        err = (exc.stderr or b'').decode('utf-8', 'replace')
        if 'version mismatch' in err or 'Incompatible' in err or 'incompatible' in err:
            raise Refused(
                'Running session daemon uses an older incompatible protocol and cannot be queried. '
                'Save work if possible, or run xb-restart-self --force to close old desktops and restart.'
            )
        raise
    require(json.loads(raw.decode('utf-8')) == [],
            'Desktops still exist, including disconnected ones. Save your work and log out of each desktop first '
            '(or pass --force to close all desktops and restart).')


def verify_process(pid, uid, sock):
    require(pid > 1, 'No service MainPID. Try again after startup completes.')
    proc = Path('/proc') / str(pid)
    expected = [SERVER, 'serve', '--managed', '--socket', sock]
    args = (proc / 'cmdline').read_bytes().split(b'\0')
    require(proc.stat().st_uid == uid and args[:len(expected)] == [os.fsencode(s) for s in expected],
            'MainPID does not match your managed X-Bridge service.')


def activate(uid):
    # Use the existing start-only helper. It verifies the caller via SO_PEERCRED.
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as conn:
        conn.settimeout(15)
        conn.connect(ACTIVATOR)
        conn.sendall(('{}\n'.format(uid)).encode('ascii'))
        with conn.makefile('rb') as stream:
            reply = stream.readline(512).strip()
    require(reply == b'OK', 'Activation failed: ' + reply.decode('utf-8', 'replace'))


def stop_idle(unit, pid, uid, sock, force=False):
    # Pin the process on newer kernels. EL8's Python 3.6 has no pidfd API.
    fd = None
    if hasattr(os, 'pidfd_open') and hasattr(signal, 'pidfd_send_signal'):
        try:
            fd = os.pidfd_open(pid)
        except OSError as exc:
            if exc.errno != errno.ENOSYS:
                raise
    try:
        require(state(unit) == ('active', pid), 'Service changed during preflight. Retry.')
        if not force:
            check_idle(sock)
        verify_process(pid, uid, sock)
        if fd is None:
            os.kill(pid, signal.SIGTERM)
        else:
            signal.pidfd_send_signal(fd, signal.SIGTERM)
    finally:
        if fd is not None:
            os.close(fd)


def restart(check_only, force=False):
    uid = os.getuid()
    require(uid == os.geteuid() and 1000 <= uid < 4294967295 and uid != 65534,
            'Run as your own regular desktop account, without sudo.')
    unit = 'xbridge-session@{}.service'.format(uid)
    sock = '/run/xbridge-{}/service.sock'.format(uid)
    require(not Path('/run/user/{}/xbridge/service.sock'.format(uid)).exists(),
            'Personal service detected. Check systemctl --user status xbridge.service.')
    require(stat.S_ISSOCK(os.lstat(ACTIVATOR).st_mode), 'The system activator is unavailable.')
    status, pid = state(unit)
    require(status == 'active', '{} is {}. Connect normally to start it on demand.'.format(unit, status))
    verify_process(pid, uid, sock)
    if force:
        print('Forcing restart of {} (PID {}); closing any existing desktops under this account.'.format(unit, pid),
              flush=True)
    else:
        check_idle(sock)
        print('{} is idle (PID {}).'.format(unit, pid), flush=True)
    if check_only:
        return
    # Confirm that on-demand start works before stopping the current process.
    activate(uid)
    stop_idle(unit, pid, uid, sock, force=force)
    deadline = time.monotonic() + 35
    while True:
        status, current = state(unit)
        if status == 'inactive':
            activate(uid)
            status, current = state(unit)
            break
        if status == 'active' and current != pid:
            break  # A concurrent login already started the replacement.
        require(status not in ('failed', '') and time.monotonic() < deadline,
                'Restart incomplete. Check systemctl status ' + unit)
        time.sleep(0.25)
    require(status == 'active' and current != pid, 'Activation incomplete. Check systemctl status ' + unit)
    verify_process(current, uid, sock)
    print('{} restarted (PID {} -> {}).'.format(unit, pid, current))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    group = parser.add_mutually_exclusive_group()
    group.add_argument('--check', action='store_true', help='check only, do not stop or start anything')
    group.add_argument('--force', action='store_true',
                       help='close all existing desktops under your account (including across incompatible protocol upgrades) and restart your session daemon')
    try:
        parsed = parser.parse_args()
        restart(parsed.check, parsed.force)
    except (OSError, Refused, ValueError, subprocess.SubprocessError) as exc:
        sys.exit('xb-restart-self: {}'.format(exc))
