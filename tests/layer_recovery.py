#!/usr/bin/env python3
"""Check XBL1 admission, flattened pixels and re-entry using a private probe Xvfb."""
from array import array
from contextlib import ExitStack
from pathlib import Path
import socket
import struct
import subprocess as sp
import tempfile

from capture import BUILD, HEADER, IMAGE_OFFSET, OP, SCREEN, Slot, display, load, process, store
from grab import line
from links import require
from wake_slot import pair


def check():
    with ExitStack() as stack:
        work = Path(stack.enter_context(tempfile.TemporaryDirectory(dir=BUILD, prefix='layers-')))
        driver = work / 'layers'
        sp.run(['cc', '-Wall', '-Wextra', '-Werror', Path(__file__).with_suffix('.c'),
                '-o', driver, '-lXrender', '-lXext', '-lX11', '-l:libXcomposite.so.1'], check=True)
        log = stack.enter_context((work / 'xvfb.log').open('wb'))
        slot = Slot(tree=True, masks=True, layers=True)
        stack.callback(slot.close)
        channel, child = pair(stack, socket.SOCK_SEQPACKET)
        channel.settimeout(8)
        _, wake = pair(stack, socket.SOCK_DGRAM)
        wake.setblocking(False)
        channel.sendmsg([b'W'], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array('i', [wake.fileno()]))])
        wake.close()
        _, env = stack.enter_context(display(BUILD / 'xserver/probe/Xvfb', log,
                                             live=(slot, child), pixmaps=True, raster=True))
        child.close()
        app = stack.enter_context(process([driver], env=env, stdin=sp.PIPE, stdout=sp.PIPE, bufsize=0))
        frame = 0
        last_gen = 0

        def step(cmd, mode, reset=False, *, defs=0, pixels=False):
            nonlocal frame, last_gen
            frame += 1
            app.stdin.write(cmd.encode())
            require(line(app) == b'ok', ('draw', frame))
            channel.sendall(struct.pack('<II', frame, 8 if frame == 1 else 0))
            require(channel.recv(8) == struct.pack('<I', frame) and load(slot.addr, 2) == frame,
                    ('publish', frame))
            u = struct.unpack_from('<32I', slot.mem)
            require(u[1] == 0 and u[30] == mode and bool(u[5] & 1) == reset,
                    ('mode', frame, u[5], u[30]))
            require(bool(u[28]) == (mode == 2), ('XBL1', frame))
            if reset or pixels:
                kinds = [struct.unpack_from('<I', slot.mem, HEADER + i*OP)[0] for i in range(u[8])]
                require(kinds and set(kinds) == {6} and not u[25], ('pixel fallback', frame, kinds))
                require(u[9] == SCREEN if reset else 0 < u[9] < SCREEN, ('patch size', frame))
            if cmd == '.' and not reset:
                require(not u[8] and not u[9] and not u[28], ('idle', frame))
            if mode == 2:
                start = IMAGE_OFFSET + sum(u[i] for i in (9, 17, 21, 23, 25))
                drops, created = struct.unpack_from('<II', slot.mem, start)
                require(created == defs, ('creates', frame, created))
                for i in range(created):
                    gen, = struct.unpack_from('<I', slot.mem, start + 16 + drops*8 + i*20 + 4)
                    require(gen > last_gen, ('late reveal', frame, last_gen, gen))
                    last_gen = gen
            if reset and mode == 2:
                # The root at (100,110) must not contain the previous flattened layer.
                offset = IMAGE_OFFSET + (110*u[6] + 100)*4
                require(not any(slot.mem[offset:offset+3]), ('stale root', frame))
            store(slot.addr, 0, 3)

        step('.', 0, True)
        step('w', 1, True)  # Four partially visible 5120x3168 windows exceed 192 MiB.
        step('.', 1)
        step('m', 1, pixels=True)
        step('x', 2, True, defs=2)
        step('x', 2, defs=0)  # Hidden window remains covered by wins[1].
        step('x', 2, defs=1)  # Older window was fully hidden during re-entry.
        step('s', 1, True)  # 65 disjoint clips exceed the per-layer budget.
        step('.', 1)
        step('u', 2, True, defs=1)
        step('x', 2)
        step('n', 1, True)  # Thirty-three manual redirects force software composition.
        step('g', 1, pixels=True)
        step('.', 1)
        step('x', 2, True, defs=32)
        step('m', 2)
        step('.', 0)
        app.stdin.write(b'q')
        require(app.wait(timeout=4) == 0, 'fixture exit')
        print('layer recovery passed', frame, 'frames')


if __name__ == '__main__':
    check()
