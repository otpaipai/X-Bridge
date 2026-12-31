#!/usr/bin/env python3
"""Exercise Fit mode while unrelated paints race incoming desktop frames.

Run make drag-repaint with xfce4-terminal and Wine. Compare the settled
client image to a fresh resample at the same size. Redrawing the window
alone can expose the very same stale cache, so it is not the reference.
"""
import math
from pathlib import Path
import subprocess as sp
import tempfile
import time

from capture import BUILD, on_termination, process
from desktop import WIDTH, HEIGHT, desktop_ready, source, state, xenv
from drag_composite import COLOR, geometry
from exchange_viewer import chord, hot
from links import certificates, cli, require, service, tls
from paint_viewer import command, line, predictive_move, region
from viewer import OUTER_WIDTH, screen, send
from wine import BIN, WINE, wine_display, winpath


def fitted(tool):
    x, y, w, h, _, _, iconic = map(int, command(tool, 's').split())
    require(not iconic and 0 < w < WIDTH and 0 < h < HEIGHT, 'expected downscaled window')
    dw, dh = min(w, h * WIDTH // HEIGHT), min(h, w * HEIGHT // WIDTH)
    return x + (w - dw) // 2, y + (h - dh) // 2, dw, dh


def drag(home, env, app, tool, view, path, disable=False):
    left, top, w, h = view
    x, y, _, _ = geometry(home, app, 32)
    ox = left + round((x + 125) * w / WIDTH)
    oy = top + round((y - 14) * h / HEIGHT)
    send(env, f'm {ox} {oy}\nb 1 1\n')
    try:
        time.sleep(.08)
        # The helper runs on its own thread of execution in the private
        # Wine desktop. Read its acknowledgment only after moving.
        tool.stdin.write(b'D' if disable else b'd')
        middle = len(path) // 2
        for index, segment in enumerate((path[:middle], path[middle:])):
            send(env, ''.join(f'm {ox + round(dx*w/WIDTH)} {oy + round(dy*h/HEIGHT)}\n'
                              for dx, dy in segment))
            if index == 0:
                require(abs(geometry(home, app, 32)[0] - x) > 40, 'terminal did not move')
        time.sleep(.08)
    finally:
        send(env, 'b 1 0\n')
    line(tool)
    time.sleep(.3)
    end_x, end_y, _, _ = geometry(home, app, 32)
    dx, dy = path[-1]
    require(abs(end_x - x - dx) <= 8 and abs(end_y - y - dy) <= 8,
            ('wrong drag endpoint', x, y, end_x, end_y))
    require(state(home)[2:] == (0, 0), 'button still pressed')


def compare_settled(home, env, tool, view):
    left, top, w, h = view

    def client():
        return region(screen(env), OUTER_WIDTH, left, top + h//10, w, h*8//10)

    def source_pixels():
        # Exclude the panel clock, keep a halo around the compared area.
        return region(screen(xenv(home)), WIDTH, 0, 72, WIDTH, 655)

    original = source_pixels()
    partial = client()
    command(tool, 'f')
    exposed = client()
    command(tool, 'b')
    time.sleep(.16)
    require(fitted(tool) == view, 'different Fit geometry after resize')
    time.sleep(.24)
    rebuilt = client()
    require(original == source_pixels(), 'reference desktop changed while checking repaint')
    return tuple(sum(a != b for a, b in zip(memoryview(img).cast('I'), memoryview(rebuilt).cast('I')))
                 if img != rebuilt else 0 for img in (partial, exposed))


def exercise(home, env, app, tool):
    view = fitted(tool)
    failures = []
    paths = {
        'right': [(8*i, 0) for i in range(1, 42)],
        'left': [(-8*i, 0) for i in range(1, 42)],
        'circle': [(round(135*(1-math.cos(i*math.pi/50))), round(94*math.sin(i*math.pi/50)))
                   for i in range(1, 101)],
    }
    for attempt in range(2):
        for name, path in paths.items():
            # Switch off while dragging. The button must stay held, subsequent
            # frames must keep arriving, and the restored image must be exact.
            disable = attempt == 1 and name == 'right'
            drag(home, env, app, tool, view, path, disable)
            if disable:
                require(predictive_move(env) is False, 'drag prediction still on')
            partial, exposed = compare_settled(home, env, tool, view)
            print(name, attempt + 1, 'different pixels', partial, 'after expose', exposed, flush=True)
            if partial or exposed:
                failures.append((name, partial, exposed))
    return failures


def trial(work):
    certificates(work)
    profiles = work/'profiles'
    profiles.mkdir(mode=0o700)
    flags = source(profiles, audit=True) + ['--cluster-dir', work/'cluster']
    with wine_display(work, log_path=work/'wine.log') as env, service(work, source=flags) as (_, port):
        ep = tls(work, port)
        sid = cli(ep, 'create', 'Paint Cases')['id']
        home = profiles/sid
        desktop_ready(home)
        env.update(XBRIDGE_PAINT='dirty', XBRIDGE_PAINT_TEST='1', XBRIDGE_LANG='en')
        terminal = ['xfce4-terminal', '--disable-server', '--hide-menubar', '--hide-toolbar',
                    '--hide-scrollbar', '--geometry=54x13+128+249', '--title=DragProbe',
                    f'--color-bg=#{COLOR}', '--color-text=black', '-x', '/bin/sh', '-c',
                    r'printf "\033[?25l"; seq 1 10 | while read n; do echo "line $n  0123456789"; done; exec sleep 95']
        args = [BIN/'xb-viewer.exe', *ep, '--open', sid, '--window', '6']
        viewer = [WINE] + [winpath(a) if isinstance(a, Path) else a for a in args]
        with process(terminal, env=xenv(home)) as app, process(viewer, env=env, stdout=sp.DEVNULL) as p:
            geometry(home, app, 32)
            for _ in range(100):
                if bytes.fromhex('7d49efff') * 55 in screen(env):
                    break
                require(p.poll() is None, 'viewer exited')
                time.sleep(.1)
            else:
                raise RuntimeError('terminal never became visible')
            with process([WINE, winpath(BUILD/'view_control.exe')], env=env,
                         stdin=sp.PIPE, stdout=sp.PIPE, bufsize=0) as tool:
                require(line(tool) == b'ready', 'window helper')
                failures = exercise(home, env, app, tool)
                hot(env, 'prediction')
                require(predictive_move(env) is True, 'F8 did not restore drag prediction')
                tool.stdin.write(b'q')
                require(tool.wait(timeout=5) == 0, 'helper exit')
            chord(env, 64, 70)
            require(p.wait(timeout=10) == 0, 'viewer exit')
        cli(ep, 'terminate', sid, '--epoch', '1')
        require(not failures, ('stale pixels after moving a scaled terminal', failures))


if __name__ == '__main__':
    with on_termination(), tempfile.TemporaryDirectory(dir=BUILD, prefix='drag-repaint-') as folder:
        trial(Path(folder))
