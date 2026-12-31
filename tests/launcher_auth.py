#!/usr/bin/env python3
"""Verify the Windows password, TOFU, device and shadow UI on a disposable service."""
import json
import os
import re
from pathlib import Path
import secrets
import select
import string
import subprocess as sp
import tempfile
import time

from capture import BUILD, process
from desktop import source
from exchange_viewer import KEYS, chord, hot, tree
from launcher import position, wait_for
from links import CLIENT, SERVER, cli, require, ssh_pair
from viewer import send
from wine import BIN, WINE, wine_display, winpath


def run(work, service, env, secret):
    require(select.select([service.stdout], [], [], 10)[0], 'server start timeout')
    ready = service.stdout.readline().strip()
    require(ready.startswith('ready tls=127.0.0.1:'), ready)
    host = ready.split('=')[1]
    env['XBRIDGE_LANG'] = 'en'
    users = work/'wineprefix/drive_c/users'
    local, = [d/'AppData/Local/X-Bridge' for d in users.iterdir()
              if d.name.lower() not in ('public', 'default')]
    require(local.resolve().is_relative_to(work), 'unexpected Wine prefix path')
    local.mkdir(parents=True, exist_ok=True)
    config = local/'connection.json'
    config.write_text(json.dumps({'native': {'host': host}, 'openssh': {
        'host': 'target', 'config': winpath(work/'portable-none.json'), 'jump': 'jump'
    }}))
    cmd = [WINE, winpath(BIN/'xb-viewer.exe')]

    def click(dx, dy):
        send(env, f'm {x+dx} {y+dy}\nb 1 1\nb 1 0\n')
        time.sleep(.18)

    def transport(index):
        click(150, 460)
        chord(env, 110)
        for _ in range(index):
            chord(env, 116)
        chord(env, 36)
        time.sleep(.25)

    def type_letters(value):
        send(env, ''.join(f'k {KEYS[c]} 1\nk {KEYS[c]} 0\n' for c in value))

    def recent():
        data = config.read_text()
        require(secret not in data, 'unexpected secret in preferences')
        return json.loads(data).get('native') or {}

    def close():
        click(80, 240)
        chord(env, 64, 70)
        require(window.wait(timeout=8) == 0, 'launcher shutdown failed')

    with process(cmd, env=env) as window:
        x, y = wait_for(lambda: position(env))
        time.sleep(.4)
        click(160, 290)
        type_letters('demo')
        click(155, 333)
        type_letters(secret)
        click(130, 375)
        click(145, 510)
        wait_for(lambda: 'Trust this server?' in tree(env))
        require(not (local/'devices').exists(), 'paired before confirmation')
        chord(env, 113)
        chord(env, 36)
        wait_for(lambda: recent().get('server_fp'))
        require(recent()['user'] == 'demo' and not recent()['remember_device'], 'temporary login')
        require(not (local/'devices').exists() and not list((work/'allowed').glob('*.pem')),
                'temporary login retained a device')
        print('TOFU and temporary login without device files passed', flush=True)
        click(150, 366)
        click(150, 335)
        type_letters(secret)
        click(150, 376)
        click(150, 510)
        wait_for(lambda: recent().get('device_id'))
        site = recent()
        device = local/'devices'/site['device_id']
        require(site['remember_device'] and (device/'client.key').is_file(), 'pairing')
        with ssh_pair(work, work/'session.sock'):
            click(230, 160)
            click(145, 460)
            wait_for(lambda: recent().get('device_id') not in (None, site['device_id']))
            site = recent()
            require(site['host'] == host and not site['ssh'], 'SSH pairing did not switch to TLS')
            device = local/'devices'/site['device_id']
            print('SSH jump and one-click TLS pairing passed', flush=True)
        close()
    endpoint = ['--tls', host, '--server-fingerprint', site['server_fp'],
                '--cert', device/'client.pem', '--key', device/'client.key']
    require(cli(endpoint, 'whoami')['user'] == 'demo', 'saved device login')
    sid = cli(endpoint, 'create', 'ShadowCheck')['id']
    with process(cmd, env=env) as window:
        x, y = wait_for(lambda: position(env))
        time.sleep(.4)
        transport(2)  # Force QUIC before reusing the saved identity.
        click(150, 510)
        wait_for(lambda: recent().get('last') == sid and recent().get('host') == 'quic://' + host)
        click(815, 445)
        wait_for(lambda: cli(endpoint, 'info', sid)['busy'])
        wait_for(lambda: '"ShadowCheck  ·  X-Bridge"' in tree(env))
        time.sleep(.5)
        send(env, 'm 90 130\nb 1 1\nb 1 0\n')
        hot(env, 'f')
        wait_for(lambda: '1920x1080+0+0' in tree(env))
        # The capsule has to remain visible while the pointer is elsewhere.
        send(env, 'm 300 400\n')
        with process([CLIENT, *endpoint, 'observe', sid, '--shadow', 'view', '--hold-ms', '2200'],
                     stdout=sp.PIPE) as shadow:
            wait_for(lambda: 'Viewing' in tree(env))
            popup = wait_for(lambda: re.search(r'(0x[0-9a-f]+) "X-Bridge · QUIC".*480x76\+', tree(env))).group(1)
            require(shadow.wait(timeout=8) == 0, 'shadow detach')
        wait_for(lambda: 'Viewing' not in tree(env) and '480x76+' not in tree(env))
        wait_for(lambda: 'IsUnMapped' in sp.check_output(['xwininfo', '-id', popup], env=env, text=True))
        mtime = config.stat().st_mtime_ns
        hot(env, 'q')
        wait_for(lambda: not cli(endpoint, 'info', sid)['busy'])
        wait_for(lambda: config.stat().st_mtime_ns > mtime)
        print('QUIC capsule verified, full screen notice cleared and capsule hidden', flush=True)
        transport(1)
        wait_for(lambda: recent().get('host') == 'tcp://' + host)
        with process([CLIENT, *endpoint, 'observe', sid, '--hold-ms', '9000'], stdout=sp.PIPE) as owner:
            wait_for(lambda: cli(endpoint, 'info', sid)['busy'])
            mtime = config.stat().st_mtime_ns
            click(150, 510)
            wait_for(lambda: config.stat().st_mtime_ns > mtime)
            click(815, 445)
            wait_for(lambda: 'View only' in tree(env))
            wait_for(lambda: '"X-Bridge · TCP"' in tree(env))
            time.sleep(.45)

            def menu(mode):
                send(env, 'm 24 38\nb 1 1\nb 1 0\n')
                time.sleep(.25)
                chord(env, 110)
                if mode == 'Shared input':
                    chord(env, 116)
                chord(env, 36)
                wait_for(lambda: mode in tree(env), 4)

            send(env, 'm 300 400\nb 1 1\nb 1 0\n')
            menu('Shared input')
            menu('View only')
            mtime = config.stat().st_mtime_ns
            chord(env, 64, 70)
            wait_for(lambda: config.stat().st_mtime_ns > mtime)
            require(owner.wait(timeout=12) == 0, 'primary viewer exited early')
        close()
    print('Device login, cluster session selection, shadow notice and capsule passed', flush=True)


def main():
    with tempfile.TemporaryDirectory(dir=BUILD, prefix='login-ui-') as path:
        work = Path(path)
        for d in ['profiles', 'tls', 'allowed', 'nodes']:
            (work/d).mkdir(mode=0o700)
        secret = ''.join(secrets.choice(string.ascii_lowercase) for _ in range(14))
        server = os.environ.get('XBRIDGE_TEST_AUTH_SERVER', SERVER)
        sp.run([server, 'passwd', '--stdin', '--user', 'demo', '--file', work/'passwd'],
               check=True, input=secret+'\n', text=True, timeout=10)
        args = [server, 'serve', '--socket', work/'session.sock', '--listen', '127.0.0.1:0',
                '--auto-tls', '--tls-dir', work/'tls', '--authorized-dir', work/'allowed',
                '--password-auth', 'passwd', '--passwd-file', work/'passwd', '--owner-user', 'demo',
                '--cluster-dir', work/'nodes', '--node-name', 'node-a', '--desktop', 'xterm',
                *source(work/'profiles', audit=False)]
        with process(args, stdout=sp.PIPE, text=True) as service, wine_display(work) as env:
            run(work, service, env, secret)


if __name__ == '__main__':
    main()
