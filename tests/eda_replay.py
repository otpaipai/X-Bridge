#!/usr/bin/env python3
"""Private, opt-in 3440x1440 Xfce -> gateway -> Wine/GDI replay. No desktop screenshots saved."""
import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import subprocess as sp
import tempfile
import time

from capture import BUILD, on_termination, process
from desktop import xenv
from eda_latency import analyze
from links import certificates, cli, require, service, tls
from paint_viewer import line, command, region
from quic_wan import gateway
from viewer import screen
from wine import BIN, WINE, winpath, wine_display

CASES = {
    'motion': [('m', 84, 16000), ('Z', 40, 42000), ('k', 12, 0), ('x', 84, 16000)],
    'tiers': [('Z', 12, 400000), ('k', 12, 0)],
    'smoke': [('m', 8, 80000), ('Z', 4, 200000), ('k', 4, 0), ('x', 8, 80000)],
}
OUTER = 3840, 1760


def exercise(driver, app, outer, out, x, y, case):
    op, count, period = case
    app.stdin.write(f'{op} {count} {period}\n'.encode())
    if op == 'k':
        time.sleep(1.1)
        markers = sp.check_output([driver, 'keys', str(x), str(y), str(count)], env=outer, timeout=45)
        require(len(markers.splitlines()) == count, 'lost key')
        (out/'timing.csv').write_bytes(markers)
    records = [line(app) for _ in range(count)]
    require(line(app) == b'end', 'incomplete source trace')
    (out/f'test-{op}-{count}-{period}.csv').write_bytes(b'\n'.join(records)+b'\n')


def exact(inner, outer, x, y, w, h):
    for _ in range(4):
        if screen(inner) == region(screen(outer), OUTER[0], x, y, w, h):
            return
        time.sleep(.45)
    raise RuntimeError('settled pixels differ from source display')


def run(args, work):
    out = args.out.resolve()
    out.mkdir(mode=0o700)
    driver = work/'driver'
    sp.run(['cc', '-std=c11', '-O2', '-Wall', '-Wextra', '-Werror',
            Path(__file__).with_suffix('.c'), '-o', driver,
            '-lX11', '-lXext', '-lXtst', '-lpng'], check=True)
    certificates(work)
    profiles = work/'profiles'
    profiles.mkdir(mode=0o700)
    channel = 'cc'+work.name
    xvfb = (Path(os.environ['XBRIDGE_TEST_LINUX'])/'Xvfb' if 'XBRIDGE_TEST_LINUX' in os.environ
            else BUILD/'xserver/probe/Xvfb')
    src = ['--xvfb', xvfb, '--profiles', profiles, '--width', '3440', '--height', '1440',
           '--channel', channel, '--ingress-uid', str(os.getuid()), '--owner-user', 'viewer',
           '--owner-home', work, '--node-name', 'test-node', '--profile', 'eda',
           '--compression', args.compression, '--desktop', 'xfce']
    if not args.reference:
        src += ['--strict-lossless']
    if not args.no_stats:
        src += ['--capture-stats', out/'capture.csv']
    with ExitStack() as stack:
        enter = stack.enter_context
        enter(service(work, 'ssh', src))
        port = enter(gateway(work, channel, 'node'))
        endpoint = tls(work, port)
        sid = cli(endpoint, 'create', 'Paint Cases')['id']
        inner = xenv(profiles/sid)
        time.sleep(4)
        cmd = [driver] + ([args.image.resolve()] if args.image else [])
        app = enter(process(cmd, env=inner, stdin=sp.PIPE, stdout=sp.PIPE, bufsize=0))
        require(line(app) == b'ready', 'fixture startup')
        outer = enter(wine_display(work, log_path=work/'wine.log', screen_size=OUTER))
        outer.update(XBRIDGE_PAINT='dirty', XBRIDGE_RENDER='gdi', XBRIDGE_PAINT_TEST='1',
                     XBRIDGE_LANG='zh', XB_LZ4_PARALLEL_DECODE=os.getenv('XB_LZ4_PARALLEL_DECODE', '0'))
        launch = [BIN/'xb-viewer.exe', *endpoint, '--open', sid, '--window', '6']
        if not args.no_stats:
            launch += ['--presentation-log', out/'view.csv']
        viewer = enter(process([WINE]+[winpath(a) if isinstance(a, Path) else a for a in launch],
                               env=outer, stdout=sp.DEVNULL))
        for _ in range(100):
            require(viewer.poll() is None, 'viewer exited early')
            if cli(endpoint, 'info', sid)['busy']:
                break
            time.sleep(.1)
        else:
            raise RuntimeError('viewer did not connect')
        time.sleep(.9)
        tool = enter(process([WINE, winpath(BUILD/'view_control.exe')], env=outer,
                             stdin=sp.PIPE, stdout=sp.PIPE, bufsize=0))
        require(line(tool) == b'ready', 'viewer control')
        x, y, w, h, *_ = map(int, command(tool, 'p').split())
        require((w, h) == (3440, 1440), 'expected 1:1 viewport')
        exact(inner, outer, x, y, w, h)
        for case in CASES[args.case]:
            exercise(driver, app, outer, out, x, y, case)
            time.sleep(1.05)
            exact(inner, outer, x, y, w, h)
        tool.stdin.write(b'x')
        require(tool.wait(timeout=6) == viewer.wait(timeout=12) == 0, 'viewer shutdown')
    if not args.no_stats:
        print(json.dumps(analyze(out, strict=not args.reference), indent=2))
    print('all settled pixel checks passed', flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('out', type=Path, help='new private directory for timing logs')
    parser.add_argument('--image', type=Path, help='optional local 3250-wide PNG, height 1125..8192')
    parser.add_argument('--case', choices=CASES, default='smoke')
    parser.add_argument('--compression', choices=('auto', 'lz4', 'zstd1', 'zstd4'), default='auto')
    parser.add_argument('--reference', action='store_true', help='omit --strict-lossless for 1.2.0')
    parser.add_argument('--no-stats', action='store_true', help='disable capture and presentation logs')
    os.umask(0o077)
    with on_termination(), tempfile.TemporaryDirectory(prefix='eda-') as temp:
        run(parser.parse_args(), Path(temp))
