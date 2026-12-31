#!/usr/bin/env python3
"""Run independent, authenticated Xvfb displays and drain the probe slot."""
import argparse
import contextlib
import ctypes
import fcntl
import hashlib
import json
import mmap
import os
from pathlib import Path
import secrets
import select
import signal
import struct
import subprocess as sp
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
BUILD = Path(os.environ.get('XBRIDGE_BUILD_DIR', ROOT / 'build'))
WIDTH, HEIGHT = 1920, 1080
HEADER, OPS, OP = 128, 4096, 48
IMAGE_OFFSET = HEADER + OPS * OP
SCREEN = WIDTH * HEIGHT * 4
MAX_TREE = 192 * 1024
MAX_MASK_BYTES = 64 * 1024
FIELDS = ('frame losses limit control magic flags width height count bytes dirty '
          'examined accepted rejected accepted_area rejected_area').split()
KINDS = ['invalid', 'create', 'drop', 'fill', 'copy', 'move', 'patch', 'save', 'logic', 'line', 'glyph']
load = ctypes.CDLL('libatomic.so.1').__atomic_load_4
store = ctypes.CDLL('libatomic.so.1').__atomic_store_4
load.argtypes = [ctypes.c_void_p, ctypes.c_int]
load.restype = ctypes.c_uint32
store.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_int]
store.restype = None


class Slot:
    def __init__(self, tree=False, masks=False, *, layers=False):
        self.fd = os.memfd_create('xbridge-test', os.MFD_CLOEXEC | os.MFD_ALLOW_SEALING)
        self.tree=tree
        self.masks=masks
        self.layers=layers
        # Optional XBA1 + XBL1 body and metadata, matching xb_abi_limits.h.
        extra = (1024 + 256 * 1024 + 256) * 1024 if layers else 0
        os.ftruncate(self.fd, IMAGE_OFFSET + SCREEN + (MAX_TREE if tree else 0)
                     + (MAX_MASK_BYTES if masks else 0) + extra)
        fcntl.fcntl(self.fd, fcntl.F_ADD_SEALS,
                    fcntl.F_SEAL_GROW | fcntl.F_SEAL_SHRINK | fcntl.F_SEAL_SEAL)
        self.mem = mmap.mmap(self.fd, 0)
        self.addr = ctypes.addressof(ctypes.c_uint32.from_buffer(self.mem))

    def close(self):
        self.mem.close()
        os.close(self.fd)

    def arm(self, frame, mode, faults, force=False):
        # The producer latches the next operation budget at publication.
        store(self.addr + 8, 1 if faults and frame == 5 else 0, 3)
        control = 16 if mode == 'pixels' else 0
        if force or (faults and frame in (3, 5)):
            control |= 8
        store(self.addr + 12, control, 3)

    def drain(self, frame, out, faults):
        ready = load(self.addr, 2)
        if faults and frame == 8:
            if ready != 7 or load(self.addr + 4, 2) != 1 or self.snapshot() != self.held:
                raise RuntimeError("busy slot was overwritten, or loss was not reported")
            store(self.addr, 0, 3)
            return {'lost': True}
        if ready != frame:
            raise RuntimeError(f"slot publication {ready} != {frame}")
        fields = dict(zip(FIELDS, struct.unpack_from('<16I', self.mem)))
        if self.masks:
            fields['mask_bytes']=struct.unpack_from('<I',self.mem,84)[0]
            if fields['mask_bytes']>MAX_MASK_BYTES:
                raise RuntimeError('mask data limit exceeded')
        if self.tree:
            magic, length, count=struct.unpack_from('<3I',self.mem,64)
            if fields['count'] and not (magic==0x31474258 and 0<length<=MAX_TREE and 0<count<=1024):
                raise RuntimeError(f'incomplete tree: {magic:x}, {length}, {count}')
            fields.update(tree_bytes=length,windows=count)
        if (fields['magic'], fields['width'], fields['height']) != (0x31434258, WIDTH, HEIGHT):
            raise RuntimeError("invalid capture header")
        if fields['count'] > OPS or fields['bytes'] > SCREEN:
            raise RuntimeError("slot capacity exceeded")
        if out:
            data = self.snapshot()
            (out / f'{frame:06}.cap').write_bytes(data)
            if faults and frame == 7:
                self.held = data
            counts, areas = {}, {}
            for i in range(fields['count']):
                kind, dst, _, _, _, _, _, w, h, *_ = struct.unpack_from('<12I', data, HEADER + i * OP)
                key = KINDS[kind]
                counts[key] = counts.get(key, 0) + 1
                if dst == 0:
                    areas[key] = areas.get(key, 0) + w*h
            fields.update(ops=counts, areas=areas)
        if not faults or frame != 7:
            store(self.addr, 0, 3)
        return fields

    def snapshot(self):
        count, nbytes = struct.unpack_from('<II', self.mem, 32)
        if self.tree:
            nbytes+=struct.unpack_from('<I', self.mem, 68)[0]
        if self.masks:
            nbytes+=struct.unpack_from('<I', self.mem, 84)[0]
        # Only the readiness and the payload belong to this frame. Loss and
        # control words are out of band and can change while a slot is held.
        return (self.mem[:4] + bytes(12) + self.mem[16:HEADER + OP * count] +
                self.mem[IMAGE_OFFSET:IMAGE_OFFSET + nbytes])


@contextlib.contextmanager
def process(cmd, **kwargs):
    p = sp.Popen(cmd, **kwargs)
    try:
        yield p
    finally:
        if p.poll() is None:
            p.terminate()
            try:
                p.wait(timeout=4)
            except sp.TimeoutExpired:
                p.kill()
                p.wait()
        for stream in [p.stdin, p.stdout, p.stderr]:
            if stream:
                stream.close()


def isolated_env(home):
    return dict(PATH='/usr/bin:/bin', HOME=str(home), LANG='C.UTF-8',
                XDG_RUNTIME_DIR=str(home), XAUTHORITY=str(home / 'Xauthority'),
                LIBGL_ALWAYS_SOFTWARE='1', GALLIUM_DRIVER='llvmpipe')


@contextlib.contextmanager
def on_termination():
    # Turn a normal supervisor shutdown into stack unwinding. These fixtures
    # own both a child server and a temporary Xauthority. Preserve outer
    # handlers (e.g. nested Wine and XFCE tests).
    def stop(sig,_frame):
        raise SystemExit(128+sig)
    previous=signal.getsignal(signal.SIGTERM)
    if previous==signal.SIG_DFL:
        signal.signal(signal.SIGTERM,stop)
    try:
        yield
    finally:
        if previous==signal.SIG_DFL:
            signal.signal(signal.SIGTERM,previous)


@contextlib.contextmanager
def display(binary, log, slot=None, split=False, pixmaps=False, raster=False, flat=False,
            live=None, *, screen_size=None, no_background=False):
    if screen_size is not None and (slot or live):
        raise ValueError('variable size is only available for an outer display')
    width,height=screen_size or (WIDTH,HEIGHT)
    if not (1<=width<=8192 and 1<=height<=4320):
        raise ValueError('invalid test screen')
    with on_termination(), tempfile.TemporaryDirectory(prefix='xb-', dir=BUILD) as tmp:
        home = Path(tmp)
        env = isolated_env(home)
        while True:
            n = 300 + secrets.randbelow(2700)
            if not (Path(f'/tmp/.X11-unix/X{n}').exists() or Path(f'/tmp/.X{n}-lock').exists()):
                break
        env['DISPLAY'] = env['XB_TEST_DISPLAY'] = f':{n}'
        Path(env['XAUTHORITY']).touch(mode=0o600)
        sp.run(['xauth', '-q'], check=True, env=env, text=True,
               input=f'add :{n} MIT-MAGIC-COOKIE-1 {secrets.token_hex(16)}\n')
        server_env = env.copy()
        if live:
            if slot:
                raise ValueError('choose one publication channel')
            slot=live[0]
            server_env.update(XB_LIVE_CAPTURE='1', XB_IDLE_WAKE='1')
        elif slot:
            server_env['XB_CAPTURE_FD'] = str(slot.fd)
        if slot:
            if slot.layers:
                server_env.update(XB_LAYERS='1', XB_ALPHA_GLYPHS='1')
                if 'XB_FAST_LAYER_READ' in os.environ:
                    server_env['XB_FAST_LAYER_READ'] = os.environ['XB_FAST_LAYER_READ']
            if slot.tree:
                server_env['XB_SCENE'] = '1'
            if slot.masks:
                server_env['XB_MASKS']='1'
        if split:
            server_env['XB_SPLIT_COPIES'] = '1'
        if flat:
            server_env['XB_ROOT_ONLY'] = '1'
        if pixmaps:
            server_env['XB_VISIBLE_PIXMAPS'] = '1'
        if raster:
            server_env['XB_RASTER'] = '1'
        cmd = [binary, f':{n}', '-nolisten', 'tcp', '-noreset', '-auth', env['XAUTHORITY'],
               '-screen', '0', f'{width}x{height}x24', '-nocursor']
        if no_background:
            cmd.extend(['-background', 'none'])
        if live:
            handles = dict(stdin=slot.fd, stdout=live[1])
        else:
            handles = dict(stdout=log, pass_fds=(slot.fd,) if slot else ())
        with process(cmd, stderr=log, env=server_env, **handles) as srv:
            for _ in range(200):
                if srv.poll() is not None:
                    raise RuntimeError(f"Xvfb failed ({srv.returncode}), see {log.name}")
                if Path(f'/tmp/.X11-unix/X{n}').exists():
                    result = sp.run(['xdpyinfo'], env=env, stdout=sp.PIPE,
                                    stderr=sp.DEVNULL, timeout=5)
                    if not result.returncode:
                        (Path(log.name).parent / 'xdpyinfo.txt').write_bytes(result.stdout)
                        break
                time.sleep(.025)
            else:
                raise TimeoutError('no isolated X server')
            yield srv, env


def sha(path):
    with open(path, 'rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()


def run(base, case, mode, repeats, hz=0):
    out = base / case / mode
    out.mkdir(parents=True, exist_ok=True)
    verify = case != 'perf'
    faults = case == 'faults'
    cmd = [BUILD / 'scene']
    if faults:
        cmd.append('faults')
    elif case in ('windows', 'resources', 'raster','text','budget','images'):
        cmd.append(case)
    elif not verify:
        cmd.append(str(repeats))
    variant = 'stock' if mode == 'stock' else 'probe'
    binary = BUILD / 'xserver' / variant / 'Xvfb'
    rows = []
    with contextlib.ExitStack() as stack:
        log = stack.enter_context((out / 'server.log').open('w'))
        slot = None if mode == 'stock' else stack.enter_context(contextlib.closing(
            Slot(mode in ('layers','unified'), mode in ('masks','unified'))))
        if slot:
            slot.arm(1, mode, faults)
        srv, env = stack.enter_context(display(binary, log, slot,
            split=mode in ('split','layers','pixmaps','raster','masks','flat','unified'),
            pixmaps=mode in ('pixmaps','unified'), raster=mode in ('raster','unified'),
            flat=mode == 'flat'))
        if verify:
            env['XB_TEST_ORACLE'] = str(out)
        # Linux dynamic process clock, independent of the driver and client.
        clockid = ((~srv.pid) << 3) | 2
        cpu = time.clock_gettime_ns(clockid)
        proc = stack.enter_context(process(cmd, env=env, stdin=sp.PIPE, stdout=sp.PIPE))
        deadline = time.monotonic()
        while True:
            if not select.select([proc.stdout], [], [], 15)[0]:
                raise TimeoutError("scene stopped responding")
            line = proc.stdout.readline()
            if not line:
                break
            end_cpu = time.clock_gettime_ns(clockid)
            num, label, elapsed = line.decode('ascii').split()
            i = int(num)
            if i != len(rows) + 1:
                raise RuntimeError("frame order")
            entry = dict(frame=i, label=label, barrier_ns=int(elapsed), cpu_ns=end_cpu-cpu)
            if slot:
                entry.update(slot.drain(i, out if verify else None, faults))
                slot.arm(i+1, mode, faults, force=case == 'resources' and label == 'copy-plane')
            if verify:
                path = out / f'{i:06}.bgra'
                entry['sha256'] = sha(path)
                if mode != 'stock':
                    reference = base / case / 'stock' / path.name
                    if not reference.exists() or sha(reference) != entry['sha256']:
                        raise RuntimeError(f"stock/probe mismatch at {i} {label}, kept {path}")
                    path.unlink()  # transient validation image from this run
            rows.append(entry)
            if hz:
                deadline += 1/hz
                wait = deadline - time.monotonic()
                if wait > 0:
                    time.sleep(wait)
                elif wait < -1/hz:
                    deadline = time.monotonic()
            cpu = time.clock_gettime_ns(clockid)
            proc.stdin.write(b'\n')
            proc.stdin.flush()
        if proc.wait(timeout=5) or not rows:
            raise RuntimeError(f"scene failed, see {log.name}")
        expected = {'faults':9,'suite':35,'windows':19,'resources':31,'raster':53,
                    'text':18,'images':18,'budget':7,'perf':7+16*repeats}[case]
        if len(rows) != expected:
            raise RuntimeError(f'expected {expected} frames, got {len(rows)}')
    (out / 'frames.json').write_text(json.dumps(rows, indent=1) + '\n')
    (out / 'binary.sha256').write_text(sha(binary) + '\n')
    print(case, mode, len(rows), 'frames,', sum(r.get('bytes', 0) for r in rows),
          'capture bytes, resets:', [r['frame'] for r in rows if r.get('flags', 0) & 1], flush=True)
    return rows


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--out', type=Path, default=BUILD/'traces')
    parser.add_argument('--case', choices=['suite','faults','perf','windows','resources','raster','text','budget','images'],default='suite')
    parser.add_argument('--modes', nargs='+', choices=['stock','probe','pixels','split','layers','pixmaps','raster','masks','flat','unified'])
    parser.add_argument('--repeats', type=int, default=60)
    args = parser.parse_args()
    if not 1 <= args.repeats <= 100000:
        parser.error('invalid repeat count')
    modes = args.modes or (['stock','probe','split','pixels','layers'] if args.case == 'windows'
                           else ['stock','pixels','split','pixmaps'] if args.case == 'resources'
                           else ['stock','pixels','split','raster'] if args.case == 'raster'
                           else ['stock','pixels','flat','masks'] if args.case == 'text'
                           else ['stock','probe','flat'] if args.case == 'budget'
                           else ['stock','flat'] if args.case == 'images'
                           else ['stock', 'probe'] if args.case == 'faults'
                           else ['stock', 'probe', 'pixels'])
    for mode in modes:
        run(args.out.resolve(), args.case, mode, args.repeats)


if __name__ == '__main__':
    main()
