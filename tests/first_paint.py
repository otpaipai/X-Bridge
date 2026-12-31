#!/usr/bin/env python3
"""Check the first-paint gate on a private armed Xvfb slot."""
from array import array
from contextlib import ExitStack
from pathlib import Path
import select
import socket
import struct
import subprocess as sp
import tempfile
import time

from capture import BUILD, IMAGE_OFFSET, Slot, display, load, process, store
from grab import line
from links import require
from wake_slot import pair


def check():
    with ExitStack() as stack:
        work = Path(stack.enter_context(tempfile.TemporaryDirectory(dir=BUILD, prefix='paint-gate-')))
        driver = work / 'paint'
        sp.run(['cc', '-Wall', '-Wextra', '-Werror', Path(__file__).with_suffix('.c'),
                '-o', driver, '-lX11', '-lXext'], check=True)
        log = stack.enter_context((work / 'xvfb.log').open('wb'))
        slot = Slot(tree=True, masks=True, layers=True)
        stack.callback(slot.close)
        channel, child = pair(stack, socket.SOCK_SEQPACKET)
        channel.settimeout(4)
        hints, wake = pair(stack, socket.SOCK_DGRAM)
        wake.setblocking(False)
        hints.settimeout(.5)
        channel.sendmsg([b'W'], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array('i', [wake.fileno()]))])
        wake.close()
        _, env = stack.enter_context(display(BUILD / 'xserver/probe/Xvfb', log,
                                             live=(slot, child), pixmaps=True, raster=True,
                                             no_background=True))
        child.close()
        app = stack.enter_context(process([driver], env=env, stdin=sp.PIPE, stdout=sp.PIPE, bufsize=0))
        require(line(app) == b'ready', 'fixture start')
        frame = 0

        def draw(cmd):
            app.stdin.write(cmd.encode())
            require(line(app) == b'ok', ('draw', cmd))

        def capture(expected, control=64, color=None, *, expose=False):
            nonlocal frame
            while select.select([hints], [], [], 0)[0]:
                hints.recv(1)
            frame += 1
            channel.sendall(struct.pack('<II', frame, control))
            require(channel.recv(8) == struct.pack('<I', frame) and load(slot.addr, 2) == frame,
                    ('publish', frame))
            u = struct.unpack_from('<32I', slot.mem)
            require(u[29] == expected and u[30] != 1, ('scene', frame, u[29], expected, u[30]))
            if not expected:
                require(not u[28] and (expose or not (u[8] or u[9])), ('premature root/clip update', frame))
            if color is not None:
                start = IMAGE_OFFSET + sum(u[i] for i in (9, 17, 21, 23, 25))
                require(color.to_bytes(3, 'little') in slot.mem[start:start+u[28]], ('paint', frame))
            store(slot.addr, 0, 3)

        capture(1, 72)
        for _ in range(2):
            draw('m')
            capture(0)  # A painted decoration alone must not carve out the sibling.
            draw('p')
            require(hints.recv(1) == b'D', 'client paint wake')
            capture(2, color=0x1122cc)
            draw('u')
            capture(1)
        draw('m')
        draw('r')
        capture(0)
        draw('p')
        capture(2, color=0x1122cc)
        draw('u')
        capture(1)
        draw('a')
        draw('m')
        capture(0)
        draw('p')
        capture(2, color=0x1122cc)
        draw('u')
        capture(1)
        for cmd in ('c', 'z'):
            draw('b')
            capture(0)
            draw(cmd)
            capture(2)
            draw('h')
            capture(1)
        # Keep more unmapped windows alive than there are layer slots.
        draw('w')
        draw('t')
        draw('w')
        capture(0, expose=True)
        draw('b')
        capture(0)
        draw('g')
        draw('d')
        capture(2, color=0x5a88ee)
        draw('h')
        capture(1)
        start = time.monotonic()
        draw('b')
        capture(0)
        require(hints.recv(1) == b'D', 'no paint timeout wake')
        elapsed = time.monotonic() - start
        require(.025 <= elapsed < .3, ('gate interval', elapsed))
        capture(2)
        draw('h')
        capture(1)
        # Unmapping after an unarmed poll or forced baseline must not
        # restore a menu's private pixmap into a background-less ROOT.
        draw('j')
        for control in (0, 8):
            draw('b')
            draw('g')
            capture(2, control, color=0x5a88ee)
            draw('h')
            draw('w')
            capture(1)
        draw('b')
        capture(0)
        draw('x')
        capture(0, expose=True)  # X may repaint the exposed root on destroy.
        draw('s')
        capture(0)
        capture(2, 72)  # Forced baselines must never wait for another paint.
        draw('u')
        capture(1)
        draw('m')
        capture(2, 0)  # Unarmed compatibility path.
        app.stdin.write(b'q')
        require(app.wait(timeout=4) == 0, 'fixture exit')
        print('first paint passed', frame, 'frames, timeout wake %.1f ms' % (elapsed * 1000))


if __name__ == '__main__':
    check()
