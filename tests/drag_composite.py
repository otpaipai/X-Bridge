#!/usr/bin/env python3
"""Exercise the same xfce4-terminal with and without X server Composite.

Run with make drag-composite, with xfce4-terminal and xdpyinfo installed.
Keep xfwm4's compositor disabled in both private desktops. Audit every
replayed frame and check pixel reuse independently of machine speed.
"""
import csv
from itertools import groupby
from pathlib import Path
import re
import shlex
import subprocess as sp
import tempfile
import time

import capture_stats
from capture import BUILD, on_termination, process
from desktop import desktop_ready, source, state, windows, xenv
from files import wait_detach
from links import certificates, cli, require, service, tls

COLOR = 'ef497d'
ROUTE = [*range(1, 9), *range(7, -1, -1)]
STEP = 18
HOLD = 4


def geometry(home, app, depth):
    for _ in range(80):
        require(app.poll() is None, 'terminal exited')
        match = re.search(r'(0x[\da-f]+) "DragProbe": .*? (\d+)x(\d+)\+\d+\+(\d+)\s+\+(\d+)\+(\d+)',
                          windows(home))
        if match and int(match[4]) >= 20:
            info = sp.check_output(['xwininfo', '-id', match[1]], env=xenv(home), text=True)
            require(re.search(rf'Depth: {depth}\b', info), ('unexpected terminal depth', depth))
            return tuple(map(int, (match[5], match[6], match[2], match[3])))
        time.sleep(.05)
    raise RuntimeError('unmanaged terminal')


def drag(work, endpoint, sid, home, app, depth):
    x, y, width, height = geometry(home, app, depth)
    # Cross the window manager's drag threshold before either measured pass.
    commands = [f'1 move {x+148} {y-14}', '3 button 1 down',
                f'6 move {x+148+STEP} {y-14}', f'10 move {x+148} {y-14}']
    begin = 16
    tick = begin
    for dy in (1, 6):
        for i in ROUTE:
            commands.append(f'{tick} move {x+148+i*STEP} {y-14-i*dy}')
            tick += HOLD
    commands.append(f'{tick} button 1 up')
    (work/'inputs').write_text('\n'.join(commands)+'\n')
    args = ['observe', sid, '--ticks', str(tick+7), '--interval-ms', '20',
            '--inputs', work/'inputs', '--timings', work/'timings', '--paced']
    # The first pink pixel along this row locates the left edge. The lower
    # third is blank, including after the steepest vertical displacement.
    for i in range(max(ROUTE)+1):
        args += ['--marker', f'{x+3+i*STEP},{y+height-64},{COLOR}']
    result = cli(endpoint, *args)
    wait_detach(endpoint, sid)
    require(result['resets'] == 1 and state(home)[2:] == (0, 0), 'reset or held button')
    require(geometry(home, app, depth) == (x, y, width, height), 'did not return to origin')
    with (work/'timings').open() as f:
        samples = [{k:int(v) for k,v in row.items()} for row in csv.DictReader(f)]
    captures = capture_stats.read(work/'capture', 1, samples)
    route = [key for key,_ in groupby(s['marker']-1 for s in samples[begin-1:])]
    require(route == [0, *ROUTE, *ROUTE], ('unexpected client positions', route))
    for i, name in enumerate(('drift', 'diagonal')):
        start = begin + i*HOLD*len(ROUTE)
        rows = captures[start:start+HOLD*len(ROUTE)]
        counts = capture_stats.totals(rows)
        if depth == 32:
            # With #1 auto-layers active, Composite-redirected windows move as
            # zero-readback XBL1 SetScene layers (suppressing compWindowUpdateAutomatic);
            # otherwise fall back to asserting the legacy root-copy path.
            if not counts['composite_auto']:
                # Since CopyLayer, patched includes small layer-local repaints
                # too. Require zero root patching and actual position changes.
                layer_pixels = sum(r.get('layer_patched', 0) for r in rows)
                require(counts['read_bytes']==counts['dirty']==0 and
                        counts['patched']==layer_pixels, ('unexpected root update', name, counts))
                if 'scene_moves' in samples[0]:
                    moves = sum(s['scene_moves'] for s in samples[start:start+len(rows)])
                    require(moves >= len(ROUTE), ('missing placement updates', moves))
                require(layer_pixels < len(ROUTE)*width*height//100,
                        ('window contents retransmitted', name, layer_pixels))
                print(depth, name, 'xbl1-layer', {k:counts[k] for k in
                      ('read_bytes','dirty','patched','wire_bytes')}, flush=True)
                continue
            require(bool(counts['composite_auto']), 'wrong drawing path')
        else:
            require(not counts['composite_auto'], 'wrong drawing path')
        print(depth, name, {k:counts[k] for k in ('copied','patched','wire_bytes')}, flush=True)
        # Coalescing several moves can count the same pixels more than once.
        # Exercise each direction separately and bound actual fallback too.
        area = len(ROUTE)*width*height
        require(counts['copied'] > area//2 and counts['patched'] < area//4,
                ('insufficient reuse', depth, name))


def trial(work, enabled):
    certificates(work)
    profiles = work/'profiles'
    profiles.mkdir(mode=0o700)
    launch = source(profiles, audit=True)
    wrapper = work/'Xvfb'
    switch = '+extension' if enabled else '-extension'
    wrapper.write_text(f'#!/bin/sh\nexec {shlex.quote(str(launch[1]))} "$@" {switch} COMPOSITE\n')
    wrapper.chmod(0o700)
    launch[1] = wrapper
    launch += ['--profile', 'eda', '--capture-stats', work/'capture']
    with service(work, source=launch) as (_, port):
        endpoint = tls(work, port)
        sid = cli(endpoint, 'create', 'Composite drag')['id']
        home = profiles/sid
        desktop_ready(home)
        env = xenv(home)
        ext = sp.check_output(['xdpyinfo', '-queryExtensions'], env=env, text=True)
        require(bool(re.search(r'(?im)^\s*Composite\s+\(opcode:', ext)) == enabled, switch)
        cmd = ['xfce4-terminal', '--disable-server', '--hide-menubar', '--hide-toolbar',
               '--hide-scrollbar', '--geometry=85x20+65+250', '--title=DragProbe',
               f'--color-bg=#{COLOR}', '--color-text=black', '-x', '/bin/sh', '-c',
               'seq 1 13 | while read n; do echo "line $n   X11 movement test   0123456789"; done; exec sleep 60']
        with process(cmd, env=env) as app:
            drag(work, endpoint, sid, home, app, 32 if enabled else 24)
        cli(endpoint, 'terminate', sid, '--epoch', '1')


if __name__ == '__main__':
    with on_termination():
        for enabled in (False, True):
            with tempfile.TemporaryDirectory(dir=BUILD, prefix='drag-composite-') as tmp:
                trial(Path(tmp), enabled)
