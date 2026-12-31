#!/usr/bin/env python3
"""Verify fresh and resumed windowed XFCE before any input or resize.

The local display is larger than the remote desktop. This exercises the
native 1:1 path on a 3440x1440 monitor, unlike the downscaled launcher case.
"""
from pathlib import Path
import subprocess as sp
import tempfile
import time

from capture import BUILD, process
from desktop import desktop_ready, source, xenv
from links import certificates, cli, require, service, tls
from paint_viewer import command, line, paint_samples, predictive_move, region
from viewer import screen
from wine import BIN, WINE, winpath, wine_display

OUTER = (3440, 1440)
DESKTOP = (1920, 1080)


def native_frame(env, home, tool):
    x, y, width, height, _, _, iconic = map(int, command(tool, 'p').split())
    print('Client geometry', (x, y, width, height), flush=True)
    require(not iconic and (width, height) == DESKTOP, 'unexpected initial viewport')
    for _ in range(30):
        src = screen(xenv(home))
        require(len(src) == width * height * 4, 'remote size')
        if any(src[0::64]) and region(screen(env), OUTER[0], x, y, width, height) == src:
            return
        time.sleep(.1)
    raise RuntimeError('initial desktop invisible or stale before any resize')


def main():
    with tempfile.TemporaryDirectory(dir=BUILD, prefix='init-paint-') as folder:
        work = Path(folder)
        certificates(work)
        profiles = work / 'profiles'
        profiles.mkdir(mode=0o700)
        flags = source(profiles)
        flags[flags.index('--width') + 1] = str(DESKTOP[0])
        flags[flags.index('--height') + 1] = str(DESKTOP[1])
        with wine_display(work, screen_size=OUTER) as env, service(work, source=flags) as (_, port):
            env.update(XBRIDGE_PAINT='dirty', XBRIDGE_PAINT_TEST='1', XBRIDGE_LANG='zh')
            ep = tls(work, port)
            sid = cli(ep, 'create', 'Paint Cases')['id']
            home = profiles / sid
            for attach in ['new', 'resume']:
                log = work / (attach + '.csv')
                args = [BIN / 'xb-viewer.exe', *ep, '--open', sid, '--window', '6', '--presentation-log', log]
                cmd = [WINE] + [winpath(a) if isinstance(a, Path) else a for a in args]
                with process(cmd, env=env, stdout=sp.DEVNULL) as viewer:
                    desktop_ready(home)
                    for _ in range(150):
                        if cli(ep, 'info', sid)['busy']:
                            break
                        require(viewer.poll() is None, 'viewer died')
                        time.sleep(.1)
                    time.sleep(.55)
                    with process([WINE, winpath(BUILD / 'view_control.exe')], env=env,
                                 stdin=sp.PIPE, stdout=sp.PIPE, bufsize=0) as tool:
                        require(line(tool) == b'ready', 'geometry helper')
                        native_frame(env, home, tool)
                        # A fresh user gets prediction. Reopening the same desktop
                        # loads the disabled preference saved by the first viewer.
                        command(tool, 'T')
                        require(predictive_move(env) is (attach == 'resume'), 'drag preference')
                        native_frame(env, home, tool)
                        print(attach, 'saved drag prediction', predictive_move(env), flush=True)
                        tool.stdin.write(b'x')
                        require(tool.wait(timeout=5) == 0, 'window helper exit')
                    require(viewer.wait(timeout=10) == 0, 'viewer exit')
                samples = paint_samples(log, env)
                full = sum(n >= DESKTOP[0] * DESKTOP[1] for n in samples)
                require(full >= 2, ('initial frame not confirmed', samples))
                print(attach, '1920x1080 pixels match,', full, 'full paints', flush=True)
            cli(ep, 'terminate', sid, '--epoch', str(cli(ep, 'info', sid)['epoch']))


if __name__ == '__main__':
    main()
