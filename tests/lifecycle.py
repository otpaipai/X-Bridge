#!/usr/bin/env python3
"""Exercise only child sessions created in a private high-display fixture."""
import json
import os
from pathlib import Path
import signal
import subprocess as sp
import tempfile
import time

from capture import BUILD
from desktop import display_cleanup, xenv, desktop_ready, observe, source
from links import SERVER, certificates, cli, require, service, ssh_pair, ssh, tls


def status(home):
    display, server, manager = map(int, (home/'.run/status').read_text().split())
    require(0 <= display < 65536, 'unexpected display')
    return display, server, manager


def child_home(pid, home):
    require(Path('/proc', str(pid), 'cwd').resolve(strict=True) == home.resolve(strict=True),
            'process outside fixture')


def session_env(home):
    env = xenv(home)
    _, _, leader = status(home)
    # dbus-run-session created a NEW bus. Only use the address inherited by
    # our own child xfce4-session, never the testing user's default bus.
    child_home(leader, home)
    for child in Path(f'/proc/{leader}/task/{leader}/children').read_text().split():
        proc = Path('/proc', child)
        if (proc/'exe').resolve().name != 'xfce4-session':
            continue
        fields = (proc/'environ').read_bytes().split(b'\0')
        for k in ('HOME', 'XAUTHORITY', 'DISPLAY'):
            require(f'{k}={env[k]}'.encode() in fields, 'wrong session manager')
        address = next(record.split(b'=',1)[1].decode() for record in fields
                       if record.startswith(b'DBUS_SESSION_BUS_ADDRESS='))
        require(address.startswith('unix:path=/tmp/dbus-'), 'expected a private bus')
        env['DBUS_SESSION_BUS_ADDRESS'] = address
        for k in ['XMODIFIERS','GTK_IM_MODULE','QT_IM_MODULE']:
            for field in fields:
                if field.startswith((k+'=').encode()):
                    env[k]=field.split(b'=',1)[1].decode()
        return env
    raise RuntimeError('private session manager missing')


def logout(home):
    sp.run(['xfce4-session-logout','--logout','--fast'], check=True, timeout=8,
           env=session_env(home))


def stop_display(home):
    display, server, _ = status(home)
    fd = os.pidfd_open(server)
    try:
        child_home(server, home)
        proc = Path('/proc', str(server))
        require((proc/'exe').resolve().name == 'Xvfb', 'unexpected executable')
        args = (proc/'cmdline').read_bytes().split(b'\0')
        require((f':{display}'.encode() in args or b'-displayfd' in args)
                and os.fsencode(home/'.run/Xauthority') in args,
                'unauthorized display')
        signal.pidfd_send_signal(fd, signal.SIGTERM)
    finally:
        os.close(fd)


def lose(endpoint, profiles, sid, action):
    home = profiles/sid
    display, server, manager = status(home)
    marker = home/'Documents/retained'
    marker.write_text('keep profile')
    started = time.monotonic()
    with display_cleanup(display):
        action(home)
        while time.monotonic()-started < 18:
            listed = {item['id'] for item in cli(endpoint, 'list')}
            if sid not in listed and not (home/'.run/status').exists():
                break
            time.sleep(.2)
    elapsed = round(time.monotonic()-started, 3)
    require(sid not in listed, (action.__name__, 'stale session'))
    cli(endpoint, 'info', sid, error='session unavailable')
    require(marker.read_text() == 'keep profile', 'lost documents')
    for path in [home/'.run/status',home/'.run/Xauthority',
                 Path('/proc',str(server)), Path('/proc',str(manager))]:
        require(not path.exists(), ('not cleaned',path))
    print(action.__name__, elapsed, 's', flush=True)
    return elapsed


def main():
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='lifecycle-') as folder:
        work = Path(folder)
        profiles = work/'profiles'
        profiles.mkdir(mode=0o700)
        certificates(work)
        unusable = source(profiles)
        unusable[1] = '/usr/bin/false'
        with service(work, source=unusable) as (_, port):
            endpoint = tls(work,port)
            cli(endpoint,'create','failed',error='session unavailable')
            require(not cli(endpoint,'list'), 'failed launch was published')
            require(not list(profiles.glob('*/.run/Xauthority')), 'failed launch kept cookie')
        with service(work,source=source(profiles)) as (sock,port), ssh_pair(work,sock):
            native, secure = tls(work,port), ssh(work)
            a = cli(native,'create','logout')['id']
            b = cli(secure,'create','survivor')['id']
            require(len(cli(native,'list')) == 2, 'independent catalog entries')
            desktop_ready(profiles/a)
            desktop_ready(profiles/b)
            original = status(profiles/b)
            observe(work,secure,b,4)
            results = {'logout_seconds':lose(native,profiles,a,logout)}
            require(cli(secure,'list')[0]['id']==b and status(profiles/b)==original, 'lost second session')
            require(observe(work,native,b,4)['epoch']==2, 'could not reconnect')
            results['display_exit_seconds'] = lose(secure,profiles,b,stop_display)
            require(not cli(native,'list'), 'dead sessions still visible')
            c = cli(native,'create','replacement')['id']
            require(c not in (a,b), 'identity reuse')
            observe(work,secure,c,3)
            cli(native,'terminate',c,'--epoch','1')
            require(not cli(secure,'list'), 'unexpected sessions')

        # Exercise server-side local CLI (xb-server create/list/kill) and VNC-style xstartup
        # with a non-/bin/sh shebang and exact trailing-space name disambiguation.
        custom_profiles = work/'custom_profiles'
        custom_profiles.mkdir(mode=0o700)
        xstartup = custom_profiles/'xstartup'
        xstartup.write_text(
            '#!/usr/bin/env python3\n'
            'import os, pathlib\n'
            'pathlib.Path(os.environ["HOME"], "desktop-tag").write_text(os.environ["XDG_CURRENT_DESKTOP"])\n'
            'os.execv("/usr/bin/xterm", ["/usr/bin/xterm"])\n'
        )
        xstartup.chmod(0o700)
        check = sp.check_output([SERVER, 'check-desktop', '--profiles', custom_profiles],
                                text=True, timeout=10)
        require(str(xstartup) in check and not (custom_profiles/'desktop-tag').exists(), check)
        with service(work, source=source(custom_profiles)) as (sock, _):
            original = xstartup.read_bytes()
            for delay in ("", "sleep 2\n"):
                xstartup.write_text("#!/bin/sh\nxterm &\n" + delay)
                failed = sp.run([SERVER, 'create', 'TooEarly', '--socket', sock],
                                text=True, capture_output=True, timeout=15)
                require(failed.returncode and "exec xterm" in failed.stderr and not failed.stdout,
                        ("false success for background-only xstartup", failed))
                require(json.loads(sp.check_output([SERVER, 'list', '--socket', sock, '--json'],
                                                   text=True, timeout=10)) == [], "failed session published")
            xstartup.write_bytes(original)
            created = json.loads(sp.check_output(
                [SERVER, 'create', 'Test', '--size', '1440x900',
                 '--socket', sock, '--profiles', custom_profiles, '--json'],
                text=True, timeout=15))
            sid = created['id']
            require(created['width'] == 1440 and created['height'] == 900, created)
            require(created['display'].startswith(':'), created)
            spaced = json.loads(sp.check_output(
                [SERVER, 'create', 'Test ',
                 '--socket', sock, '--profiles', custom_profiles, '--json'],
                text=True, timeout=15))
            spaced_id = spaced['id']
            require(spaced_id != sid, spaced)
            listed = json.loads(sp.check_output(
                [SERVER, 'list', '--socket', sock, '--profiles', custom_profiles, '--json'],
                text=True, timeout=10))
            require(len(listed) == 2, listed)
            tag_file = custom_profiles/sid/'desktop-tag'
            for _ in range(50):
                if tag_file.exists():
                    break
                time.sleep(.05)
            require(tag_file.read_text() == 'X-Bridge', 'python3 xstartup shebang did not execute')
            # Killing "Test " must terminate spaced_id and leave "Test" (sid) untouched.
            killed_spaced = json.loads(sp.check_output(
                [SERVER, 'kill', 'Test ', '--socket', sock, '--json'],
                text=True, timeout=10))
            require(killed_spaced['terminated'] == spaced_id, killed_spaced)
            remaining = json.loads(sp.check_output(
                [SERVER, 'list', '--socket', sock, '--json'],
                text=True, timeout=10))
            require(len(remaining) == 1 and remaining[0]['id'] == sid, remaining)
            killed = json.loads(sp.check_output(
                [SERVER, 'kill', sid[:8], '--socket', sock, '--json'],
                text=True, timeout=10))
            require(killed['terminated'] == sid, killed)
            after = json.loads(sp.check_output(
                [SERVER, 'list', '--socket', sock, '--json'],
                text=True, timeout=10))
            require(after == [], after)
            results['local_server_cli'] = True
            (BUILD/'lifecycle.json').write_text(json.dumps(results,indent=2)+'\n')


if __name__ == '__main__':
    main()
