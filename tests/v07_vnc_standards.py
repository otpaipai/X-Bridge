#!/usr/bin/env python3
"""Comprehensive v0.7.0 VNC-standards E2E verification suite:
1. Atomic `-displayfd` & `~/.Xauthority` SSH `DISPLAY=:<N>` workflow (`P0-4`).
2. Ultrawide `5120x1440` & Portrait `1440x2560` session creation (`P0-8`) +
   `xrandr --newmode` / `--addmode` dynamic resize survival (`P1-12`).
3. XFCE Lock-Screen Brick Guard (`P0-7`).
4. Same-Owner Automatic Primary Takeover (`P0-2`) & Busy-Session Force-Terminate (`P1-14`).
5. Per-Lease Shadow `SharedInput` Key Isolation (`P0-3` / `P1-5`).
6. Clean Desktop Logout `Control::Complete` (`P1-13`).
7. Auto-Clipboard `Clipboard::Watch` + Dual `CLIPBOARD` & `PRIMARY` Selection Sync (`P1-6`).
8. Lock-Key Sync (`Input::SyncLocks`, `P1-2`).
"""
from contextlib import contextmanager
import ctypes
import json
import os
from pathlib import Path
import pwd
import select
import socket
import struct
import subprocess as sp
import tempfile
import time

from capture import BUILD, process
from desktop import source, xenv
from links import CLIENT, SERVER, require

HEADER_FMT = '<4sHHIIQQ'
HEADER_LEN = 32
MAGIC = b'XBR1'
PROTO_VERSION = 1
NEGOTIATE = (1 << 16) - 1  # bits 0..15 including v0.7.0 bit 32768
MAX_BODY = 72 * 1024 * 1024

TAG_FRAME = 1
TAG_APPLIED = 2
TAG_HELLO = 16
TAG_WELCOME = 17
TAG_ATTACH = 23
TAG_ATTACHED = 24
TAG_DETACH = 25
TAG_TERMINATE = 27
TAG_TERMINATED = 28
TAG_COMPLETE = 29
TAG_POLL = 32
TAG_IDLE = 33
TAG_CURSOR = 34
TAG_AUTHORIZE = 35
TAG_GRANTED = 36
TAG_BIND = 37
TAG_BOUND = 38
TAG_RESIZE = 39
TAG_CLIP_WRITE = 41
TAG_CLIP_VALUE = 42
TAG_CLIP_DONE = 44
TAG_CLIP_WATCH = 45
TAG_RESIZED = 45
TAG_ATTACH_SHADOW = 89
TAG_ASSIST = 92


class XkbStateRec(ctypes.Structure):
    _fields_ = [
        ('group', ctypes.c_ubyte),
        ('locked_group', ctypes.c_ubyte),
        ('base_group', ctypes.c_ushort),
        ('latched_group', ctypes.c_ushort),
        ('mods', ctypes.c_ubyte),
        ('base_mods', ctypes.c_ubyte),
        ('latched_mods', ctypes.c_ubyte),
        ('locked_mods', ctypes.c_ubyte),
        ('compat_state', ctypes.c_ubyte),
        ('grab_mods', ctypes.c_ubyte),
        ('compat_grab_mods', ctypes.c_ubyte),
        ('lookup_mods', ctypes.c_ubyte),
        ('compat_lookup_mods', ctypes.c_ubyte),
        ('ptr_buttons', ctypes.c_ushort),
    ]


_LIBX11 = ctypes.CDLL('libX11.so.6')
_LIBX11.XOpenDisplay.argtypes = [ctypes.c_char_p]
_LIBX11.XOpenDisplay.restype = ctypes.c_void_p
_LIBX11.XCloseDisplay.argtypes = [ctypes.c_void_p]
_LIBX11.XCloseDisplay.restype = ctypes.c_int
_LIBX11.XQueryKeymap.argtypes = [ctypes.c_void_p, ctypes.c_char * 32]
_LIBX11.XQueryKeymap.restype = ctypes.c_int
_LIBX11.XkbGetState.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.POINTER(XkbStateRec)]
_LIBX11.XkbGetState.restype = ctypes.c_int


@contextmanager
def x11_display_for_session(session_dir):
    env = xenv(session_dir)
    old_xauth = os.environ.get('XAUTHORITY')
    os.environ['XAUTHORITY'] = env['XAUTHORITY']
    dpy = None
    try:
        dpy = _LIBX11.XOpenDisplay(env['DISPLAY'].encode())
        require(bool(dpy), f"XOpenDisplay failed for {env['DISPLAY']}")
        yield dpy
    finally:
        if dpy:
            _LIBX11.XCloseDisplay(dpy)
        if old_xauth is None:
            os.environ.pop('XAUTHORITY', None)
        else:
            os.environ['XAUTHORITY'] = old_xauth


def query_held_keys(session_dir, *keycodes):
    with x11_display_for_session(session_dir) as dpy:
        buf = (ctypes.c_char * 32)()
        _LIBX11.XQueryKeymap(dpy, buf)
        raw = bytes(buf)
        return tuple(bool(raw[kc // 8] & (1 << (kc % 8))) for kc in keycodes)


def query_xkb_locked_mods(session_dir):
    with x11_display_for_session(session_dir) as dpy:
        st = XkbStateRec()
        rc = _LIBX11.XkbGetState(dpy, 0x0100, ctypes.byref(st))
        require(rc == 0, ('XkbGetState failed', rc))
        return st.locked_mods


class RawWire:
    def __init__(self, sock_path, timeout=8.0):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(timeout)
        self.sock.connect(str(sock_path))

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()

    def _recv_exact(self, n):
        chunks = bytearray()
        while len(chunks) < n:
            part = self.sock.recv(n - len(chunks))
            if not part:
                raise EOFError('unexpected EOF on X-Bridge stream')
            chunks.extend(part)
        return bytes(chunks)

    def send_pkt(self, tag, body=b'', epoch=0, frame=0, flags=0):
        hdr = struct.pack(HEADER_FMT, MAGIC, PROTO_VERSION, tag, len(body), flags, epoch, frame)
        self.sock.sendall(hdr + body)

    def recv_pkt(self):
        hdr = self._recv_exact(HEADER_LEN)
        magic, ver, tag, length, flags, epoch, frame = struct.unpack(HEADER_FMT, hdr)
        require(magic == MAGIC and ver == PROTO_VERSION, ('bad packet header', magic, ver))
        body = self._recv_exact(length) if length else b''
        return tag, flags, epoch, frame, body

    def hello(self):
        ver = b'0.7.0'
        body = struct.pack('<IIB', NEGOTIATE, MAX_BODY, len(ver)) + ver
        self.send_pkt(TAG_HELLO, body)
        tag, _, _, _, _ = self.recv_pkt()
        require(tag == TAG_WELCOME, ('expected Welcome(17), got', tag))

    def attach_primary(self, sid_hex):
        self.send_pkt(TAG_ATTACH, bytes.fromhex(sid_hex))
        tag, _, epoch, _, body = self.recv_pkt()
        require(tag == TAG_ATTACHED and epoch > 0, ('expected Attached(24), got', tag, epoch, body))
        w, h = struct.unpack_from('<II', body, 24)
        return epoch, (w, h)

    def attach_shadow(self, sid_hex, access=2, assistant='shadow-helper'):
        ab = assistant.encode()
        body = bytes.fromhex(sid_hex) + bytes([access, len(ab)]) + ab
        self.send_pkt(TAG_ATTACH_SHADOW, body)
        tag, _, epoch, _, rbody = self.recv_pkt()
        require(tag == TAG_ATTACHED and epoch > 0, ('expected shadow Attached(24), got', tag, epoch))
        w, h = struct.unpack_from('<II', rbody, 24)
        return epoch, (w, h)

    def poll_step(self, epoch, prev_frame, events_bytes=b''):
        self.send_pkt(TAG_POLL, events_bytes, epoch=epoch, frame=prev_frame)
        while True:
            tag, _, r_epoch, r_frame, body = self.recv_pkt()
            if tag in (TAG_CURSOR, TAG_ASSIST):
                continue
            if tag == TAG_IDLE:
                return prev_frame, False
            if tag == TAG_FRAME:
                require(r_epoch == epoch and r_frame > prev_frame, ('bad frame stamp', r_epoch, r_frame))
                self.send_pkt(TAG_APPLIED, b'', epoch=epoch, frame=r_frame)
                return r_frame, True
            if tag == TAG_COMPLETE:
                return r_frame, 'COMPLETE'
            raise RuntimeError(('unexpected packet during poll_step', tag, r_epoch, r_frame, body[:32]))

    def establish_baseline(self, epoch):
        frame, got = self.poll_step(epoch, 0)
        require(got is True and frame >= 1, ('expected baseline reset frame', frame, got))
        return frame


def set_passwd(pw_file, user, password):
    res = sp.run(
        [str(SERVER), 'passwd', '--file', str(pw_file), '--user', user, '--stdin'],
        input=password + '\n',
        capture_output=True,
        text=True,
        timeout=10,
    )
    require(res.returncode == 0, ('passwd failed', res.stderr))


def wait_ready_server(proc):
    require(select.select([proc.stdout], [], [], 12)[0], 'server startup timed out')
    line = proc.stdout.readline().strip()
    require(line.startswith('ready tls='), ('unexpected ready line', line))
    return line


def run_cli(args, stdin_text=None, timeout=30):
    res = sp.run(
        [str(CLIENT), *[str(a) for a in args]],
        input=stdin_text,
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    require(res.returncode == 0, ('cli failed', args, res.stderr, res.stdout[-300:]))
    lines = [ln for ln in res.stdout.splitlines() if ln.strip()]
    return json.loads(lines[-1]) if lines else None


def verify_1_3_displayfd_xauthority_and_lock_screen_guard(work):
    """Items 1 & 3: Atomic `-displayfd`, `~/.Xauthority` SSH `DISPLAY=:<N>` workflow (`P0-4`),
    and XFCE Lock-Screen Brick Guard (`P0-7`)."""
    me = pwd.getpwuid(os.getuid()).pw_name
    base = work / 'real-home-p04-p07'
    base.mkdir(mode=0o700)
    temp_home = base / 'temp-home'
    temp_home.mkdir(mode=0o700)
    profiles = base / 'profiles'
    profiles.mkdir(mode=0o700)
    sock = base / 'service.sock'
    pw_file = base / 'passwd'
    set_passwd(pw_file, me, 'V07-Std#Pass')

    env_srv = os.environ.copy()
    env_srv['HOME'] = str(temp_home)

    cmd = [
        str(SERVER), 'serve',
        '--socket', str(sock),
        '--listen', '127.0.0.1:0',
        '--auto-tls',
        '--tls-dir', str(base / 'tls'),
        '--authorized-dir', str(base / 'auth'),
        '--passwd-file', str(pw_file),
        '--password-auth', 'passwd',
        '--owner-home', str(temp_home),
        '--real-home',
        *source(profiles, audit=False),
    ]
    with process(cmd, env=env_srv, stdout=sp.PIPE, stderr=sp.PIPE, text=True) as srv:
        ready = wait_ready_server(srv)
        port = int(ready.rsplit(':', 1)[1])
        ep = f'127.0.0.1:{port}'
        created = run_cli(
            ['--tls', ep, '--tofu', '--user', me, '--password-stdin',
             'create', 'RealHomeSshX11', '--desktop-profile', 'xterm'],
            stdin_text='V07-Std#Pass\n',
        )
        sid = created['id']
        sess_dir = profiles / sid
        run_dir = sess_dir / '.run'

        # 1a. Verify `<run_dir>/display` and `xb-server list` report `:<N>`
        disp_file = run_dir / 'display'
        require(disp_file.is_file(), 'missing <run_dir>/display')
        disp_str = disp_file.read_text().strip()
        require(disp_str.startswith(':') and disp_str[1:].isdigit(), ('invalid display file', disp_str))

        list_json = json.loads(sp.check_output(
            [str(SERVER), 'list', '--socket', str(sock), '--profiles', str(profiles), '--json'],
            text=True, timeout=10,
        ))
        require(len(list_json) == 1 and list_json[0].get('display') == disp_str,
                ('xb-server list --json display mismatch', list_json, disp_str))
        list_txt = sp.check_output(
            [str(SERVER), 'list', '--socket', str(sock), '--profiles', str(profiles)],
            text=True, timeout=10,
        )
        require(disp_str in list_txt, ('xb-server list human output missing :<N>', list_txt, disp_str))

        # 1b. Verify external SSH-like process with ONLY `HOME=<temp_home>` and `DISPLAY=:<N>`
        # (NO `XAUTHORITY` env var!) connects to X11 `xprop -root` and `xdpyinfo` via `~/.Xauthority`!
        require((temp_home / '.Xauthority').is_file(), 'missing synced ~/.Xauthority in temp_home')
        ssh_env = {
            'PATH': '/usr/bin:/bin',
            'HOME': str(temp_home),
            'DISPLAY': disp_str,
            'LANG': 'C.UTF-8',
        }
        require('XAUTHORITY' not in ssh_env, 'XAUTHORITY must not be set for SSH workflow check')
        xprop_res = sp.run(['xprop', '-root'], env=ssh_env, capture_output=True, text=True, timeout=8)
        require(xprop_res.returncode == 0, ('SSH DISPLAY=:<N> xprop -root failed via ~/.Xauthority', xprop_res.stderr))
        if Path('/usr/bin/xdpyinfo').is_file():
            xdpy_res = sp.run(['xdpyinfo'], env=ssh_env, capture_output=True, text=True, timeout=8)
            require(xdpy_res.returncode == 0 and disp_str in xdpy_res.stdout,
                    ('SSH DISPLAY=:<N> xdpyinfo failed', xdpy_res.stderr))

        # 3. Verify XFCE Lock-Screen Brick Guard (`P0-7`)
        xfce_sess_xml = (sess_dir / '.config/xfce4/xfconf/xfce-perchannel-xml/xfce4-session.xml').read_text()
        require(
            'name="LockCommand" type="string" value="/bin/true"' in xfce_sess_xml,
            ('LockCommand not pinned to /bin/true in xfce4-session.xml', xfce_sess_xml),
        )
        lock_desktop = (sess_dir / '.local/share/applications/xfce4-lock-screen.desktop').read_text()
        require(
            'Hidden=true' in lock_desktop and 'Exec=/bin/true' in lock_desktop,
            ('xfce4-lock-screen.desktop not masked', lock_desktop),
        )
        for svc in (
            'org.xfce.ScreenSaver.service',
            'org.freedesktop.ScreenSaver.service',
            'org.mate.ScreenSaver.service',
            'org.gnome.ScreenSaver.service',
        ):
            svc_txt = (sess_dir / '.local/share/dbus-1/services' / svc).read_text()
            require('Exec=/bin/true' in svc_txt, (f'{svc} does not point to /bin/true', svc_txt))
        for autostart_name in (
            'xfce4-screensaver.desktop',
            'light-locker.desktop',
            'xiccd.desktop',
            'update-notifier.desktop',
            'spice-vdagent.desktop',
        ):
            auto_txt = (sess_dir / '.config/autostart' / autostart_name).read_text()
            require('Hidden=true' in auto_txt, (f'{autostart_name} not masked', auto_txt))

        # Terminate and confirm ~/.Xauthority entry for `:<N>` is cleaned up
        run_cli(
            ['--tls', ep, '--tofu', '--user', me, '--password-stdin',
             'terminate', sid, '--epoch', str(created['epoch'])],
            stdin_text='V07-Std#Pass\n',
        )
        xauth_list = sp.check_output(
            ['xauth', '-f', str(temp_home / '.Xauthority'), 'list'],
            env=ssh_env, text=True, timeout=5,
        )
        require(f'{disp_str} ' not in xauth_list and f'unix{disp_str} ' not in xauth_list,
                ('stale cookie left in ~/.Xauthority after terminate', xauth_list))
    print('1 & 3. Atomic -displayfd + ~/.Xauthority SSH DISPLAY=:<N> workflow + XFCE Lock-Screen Brick Guard passed', flush=True)


def verify_2_ultrawide_portrait_and_xrandr_newmode_resize(work):
    """Item 2: Ultrawide `5120x1440` & Portrait `1440x2560` session creation (`P0-8`) +
    `xrandr --newmode` / `--addmode` dynamic resize survival (`P1-12`)."""
    base = work / 'ultrawide-xrandr'
    base.mkdir(mode=0o700)
    profiles = base / 'profiles'
    profiles.mkdir(mode=0o700)
    sock = base / 'service.sock'

    cmd = [
        str(SERVER), 'serve',
        '--socket', str(sock),
        '--desktop', 'xterm',
        *source(profiles, audit=False),
    ]
    with process(cmd, stdout=sp.PIPE, stderr=sp.PIPE, text=True) as srv:
        wait_ready_server(srv)

        s_ultra = json.loads(sp.check_output(
            [str(SERVER), 'create', 'Ultrawide5K', '--size', '5120x1440',
             '--socket', str(sock), '--profiles', str(profiles), '--json'],
            text=True, timeout=15,
        ))
        require((s_ultra['width'], s_ultra['height']) == (5120, 1440), ('ultrawide size mismatch', s_ultra))

        s_port = json.loads(sp.check_output(
            [str(SERVER), 'create', 'PortraitQHD', '--size', '1440x2560',
             '--socket', str(sock), '--profiles', str(profiles), '--json'],
            text=True, timeout=15,
        ))
        require((s_port['width'], s_port['height']) == (1440, 2560), ('portrait size mismatch', s_port))

        env_ultra = xenv(profiles / s_ultra['id'])
        env_port = xenv(profiles / s_port['id'])

        xr_ultra = sp.check_output(['xrandr', '--query'], env=env_ultra, text=True, timeout=8)
        require('current 5120 x 1440' in xr_ultra, ('ultrawide X11 screen mismatch', xr_ultra))
        xr_port = sp.check_output(['xrandr', '--query'], env=env_port, text=True, timeout=8)
        require('current 1440 x 2560' in xr_port, ('portrait X11 screen mismatch', xr_port))

        # Parse connected RandR output name inside the 5120x1440 session and add a custom mode!
        out_name = None
        for ln in xr_ultra.splitlines():
            if ' connected' in ln:
                out_name = ln.split()[0]
                break
        require(out_name is not None, ('no connected RandR output found', xr_ultra))

        sp.run(
            ['xrandr', '--newmode', 'Custom_5120x1440_75',
             '620.00', '5120', '5480', '6040', '6960', '1440', '1443', '1453', '1493', '-hsync', '+vsync'],
            env=env_ultra, check=True, capture_output=True, text=True, timeout=8,
        )
        sp.run(
            ['xrandr', '--addmode', out_name, 'Custom_5120x1440_75'],
            env=env_ultra, check=True, capture_output=True, text=True, timeout=8,
        )
        xr_with_custom = sp.check_output(['xrandr', '--query'], env=env_ultra, text=True, timeout=8)
        require('Custom_5120x1440_75' in xr_with_custom, ('custom mode not added', xr_with_custom))

        # Attach live primary viewer and run protocol `Control::Resize` to `3440x1440` and `2560x1440`!
        with RawWire(sock) as primary:
            primary.hello()
            epoch, sz = primary.attach_primary(s_ultra['id'])
            require(sz == (5120, 1440), ('attached size mismatch', sz))
            prev_frame = primary.establish_baseline(epoch)

            for target_w, target_h in ((3440, 1440), (2560, 1440)):
                primary.send_pkt(
                    TAG_RESIZE,
                    struct.pack('<II', target_w, target_h),
                    epoch=epoch,
                    frame=prev_frame,
                )
                rtag, _, repoch, rframe, rbody = primary.recv_pkt()
                require(
                    rtag == TAG_RESIZED and repoch == epoch and rframe == prev_frame,
                    ('Control::Resize failed after xrandr --addmode!', rtag, repoch, rframe, rbody),
                )
                actual_w, actual_h = struct.unpack('<II', rbody)
                require((actual_w, actual_h) == (target_w, target_h), ('resized dimensions mismatch', actual_w, actual_h))
                prev_frame, got = primary.poll_step(epoch, prev_frame)
                require(got is True, 'expected fresh baseline frame after Control::Resize')
                xr_after = sp.check_output(['xrandr', '--query'], env=env_ultra, text=True, timeout=8)
                require(f'current {target_w} x {target_h}' in xr_after, ('xrandr did not update after resize', xr_after))

            primary.send_pkt(TAG_DETACH, b'', epoch=epoch, frame=prev_frame)

        sp.run([str(SERVER), 'kill', s_ultra['id'], '--socket', str(sock)], check=True, capture_output=True)
        sp.run([str(SERVER), 'kill', s_port['id'], '--socket', str(sock)], check=True, capture_output=True)
    print('2. Ultrawide 5120x1440 + Portrait 1440x2560 + xrandr --newmode/--addmode Control::Resize survival passed', flush=True)


def verify_4_5_7_8_takeover_force_terminate_key_isolation_clipboard_and_synclocks(work):
    """Items 4, 5, 7, 8:
    - Item 5: Per-lease Shadow `SharedInput` key isolation (`Shift_L` vs `a`).
    - Item 8: Lock-Key Sync (`Input::SyncLocks`).
    - Item 7: Auto-Clipboard `Clipboard::Watch` + dual `CLIPBOARD` & `PRIMARY` sync without echo.
    - Item 4: Same-owner automatic primary takeover (`epoch` bump, old stream closes cleanly) +
      busy-session `Control::Terminate` while Client B is actively attached."""
    base = work / 'proto-live-v07'
    base.mkdir(mode=0o700)
    profiles = base / 'profiles'
    profiles.mkdir(mode=0o700)
    sock = base / 'service.sock'

    cmd = [
        str(SERVER), 'serve',
        '--socket', str(sock),
        '--desktop', 'xterm',
        *source(profiles, audit=False),
    ]
    with process(cmd, stdout=sp.PIPE, stderr=sp.PIPE, text=True) as srv:
        wait_ready_server(srv)
        created = json.loads(sp.check_output(
            [str(SERVER), 'create', 'LiveV07Checks', '--socket', str(sock), '--profiles', str(profiles), '--json'],
            text=True, timeout=15,
        ))
        sid = created['id']
        sess_dir = profiles / sid
        env = xenv(sess_dir)

        with RawWire(sock) as client_a:
            client_a.hello()
            epoch_a, _ = client_a.attach_primary(sid)
            require(epoch_a == 1, ('expected epoch 1 for Client A', epoch_a))
            frame_a = client_a.establish_baseline(epoch_a)

            # --- Item 8: Lock-Key Sync (`Input::SyncLocks`) ---
            for caps, num, expected_bits in (
                (True, True, 0x12),
                (False, True, 0x10),
                (True, False, 0x02),
                (False, False, 0x00),
            ):
                frame_a, _ = client_a.poll_step(epoch_a, frame_a, bytes([5, int(caps), int(num)]))
                deadline = time.monotonic() + 2.0
                locked = 0
                while time.monotonic() < deadline:
                    locked = query_xkb_locked_mods(sess_dir) & 0x12
                    if locked == expected_bits:
                        break
                    time.sleep(0.02)
                require(
                    locked == expected_bits,
                    (f'Input::SyncLocks(caps={caps}, num={num}) mismatch: got {locked:#x}, expected {expected_bits:#x}'),
                )
            print('8. Input::SyncLocks XKB CapsLock & NumLock state sync passed', flush=True)

            # --- Item 5: Per-Lease Shadow SharedInput Key Isolation ---
            # Primary holds Shift_L (X11 keycode 50) down
            frame_a, _ = client_a.poll_step(epoch_a, frame_a, bytes([3, 50, 1]))
            require(query_held_keys(sess_dir, 50, 38) == (True, False), 'Primary Shift_L not held')

            shadow = RawWire(sock)
            try:
                shadow.hello()
                epoch_s, _ = shadow.attach_shadow(sid, access=2, assistant='helper-shadow')
                frame_s = shadow.establish_baseline(epoch_s)
                # Shadow presses key 'a' (X11 keycode 38) down
                frame_s, _ = shadow.poll_step(epoch_s, frame_s, bytes([3, 38, 1]))
                require(query_held_keys(sess_dir, 50, 38) == (True, True),
                        ('expected both Primary Shift_L(50) and Shadow a(38) held', query_held_keys(sess_dir, 50, 38)))
            finally:
                # Abruptly disconnect Shadow without sending key-up or Detach!
                shadow.close()

            deadline = time.monotonic() + 2.5
            while time.monotonic() < deadline:
                if query_held_keys(sess_dir, 50, 38) == (True, False):
                    break
                time.sleep(0.025)
            require(
                query_held_keys(sess_dir, 50, 38) == (True, False),
                ('Shadow abrupt disconnect failed to release a(38) or released Primary Shift_L(50)!',
                 query_held_keys(sess_dir, 50, 38)),
            )
            # Release Primary's Shift_L cleanly
            frame_a, _ = client_a.poll_step(epoch_a, frame_a, bytes([3, 50, 0]))
            require(query_held_keys(sess_dir, 50, 38) == (False, False), 'Shift_L did not release')
            print('5. Per-lease Shadow SharedInput key isolation on abrupt disconnect passed', flush=True)

            # --- Item 7: Auto-Clipboard `Clipboard::Watch` + Dual `CLIPBOARD` & `PRIMARY` Sync ---
            client_a.send_pkt(TAG_AUTHORIZE, b'', epoch=epoch_a, frame=frame_a)
            gtag, _, gepoch, _, ticket_body = client_a.recv_pkt()
            require(gtag == TAG_GRANTED and gepoch == epoch_a and len(ticket_body) == 48,
                    ('Authorize -> Granted failed', gtag, len(ticket_body)))

            with RawWire(sock) as watch_wire:
                watch_wire.hello()
                watch_wire.send_pkt(TAG_BIND, ticket_body + b'\x01', epoch=epoch_a, frame=0)
                btag, _, bepoch, _, bbody = watch_wire.recv_pkt()
                require(btag == TAG_BOUND and bepoch == epoch_a and bbody == b'\x01', 'Bind Clipboard Watch failed')
                watch_wire.send_pkt(TAG_CLIP_WATCH, b'', epoch=epoch_a, frame=0)
                time.sleep(0.05)

                # Write "win-text" from X-Bridge client on a concurrent Clipboard stream
                with RawWire(sock) as write_wire:
                    write_wire.hello()
                    write_wire.send_pkt(TAG_BIND, ticket_body + b'\x01', epoch=epoch_a, frame=0)
                    wbtag, _, _, _, _ = write_wire.recv_pkt()
                    require(wbtag == TAG_BOUND, 'Bind Clipboard Write failed')
                    write_wire.send_pkt(TAG_CLIP_WRITE, b'win-text', epoch=epoch_a, frame=0)
                    dtag, _, _, _, _ = write_wire.recv_pkt()
                    require(dtag == TAG_CLIP_DONE, ('expected Clipboard::Done(44), got', dtag))

                # Both X11 CLIPBOARD and X11 PRIMARY (Linux middle-click paste!) MUST read "win-text"
                clip_val = sp.check_output(
                    ['xclip', '-selection', 'clipboard', '-target', 'UTF8_STRING', '-o'],
                    env=env, timeout=5,
                )
                prim_val = sp.check_output(
                    ['xclip', '-selection', 'primary', '-target', 'UTF8_STRING', '-o'],
                    env=env, timeout=5,
                )
                require(clip_val == b'win-text', ('X11 CLIPBOARD mismatch', clip_val))
                require(prim_val == b'win-text', ('X11 PRIMARY (middle-click) mismatch', prim_val))

                # Watch stream MUST NOT echo X-Bridge's own Clipboard::Write!
                readable, _, _ = select.select([watch_wire.sock], [], [], 0.3)
                require(not readable, 'Clipboard::Watch echoed X-Bridge own Clipboard::Write!')

                # Setting X11 CLIPBOARD from an X11 app MUST push Clipboard::Value over Watch
                with process(
                    ['xclip', '-selection', 'clipboard', '-target', 'UTF8_STRING', '-i', '-quiet'],
                    env=env, stdin=sp.PIPE, stderr=sp.PIPE,
                ) as xclip_c:
                    xclip_c.stdin.write(b'x11-clipboard-copy')
                    xclip_c.stdin.close()
                    vtag, _, vepoch, _, vbody = watch_wire.recv_pkt()
                    require(
                        vtag == TAG_CLIP_VALUE and vepoch == epoch_a and vbody == b'x11-clipboard-copy',
                        ('Watch did not push X11 CLIPBOARD update', vtag, vbody),
                    )

                # Setting X11 PRIMARY from an X11 app MUST push Clipboard::Value over Watch (after 150ms debounce)
                with process(
                    ['xclip', '-selection', 'primary', '-target', 'UTF8_STRING', '-i', '-quiet'],
                    env=env, stdin=sp.PIPE, stderr=sp.PIPE,
                ) as xclip_p:
                    xclip_p.stdin.write(b'x11-primary-highlight')
                    xclip_p.stdin.close()
                    vtag2, _, vepoch2, _, vbody2 = watch_wire.recv_pkt()
                    require(
                        vtag2 == TAG_CLIP_VALUE and vepoch2 == epoch_a and vbody2 == b'x11-primary-highlight',
                        ('Watch did not push X11 PRIMARY update', vtag2, vbody2),
                    )
            print('7. Auto-Clipboard Watch + Dual CLIPBOARD & PRIMARY sync (zero echo) passed', flush=True)

            # --- Item 4: Same-Owner Automatic Primary Takeover (`P0-2`) & Busy Force-Terminate (`P1-14`) ---
            with RawWire(sock) as client_b:
                client_b.hello()
                epoch_b, _ = client_b.attach_primary(sid)
                require(epoch_b == epoch_a + 1, ('Client B did not increment epoch on takeover', epoch_a, epoch_b))

                # Client A's stream MUST close cleanly within < 1.5s!
                client_a.sock.settimeout(1.5)
                require(select.select([client_a.sock], [], [], 1.5)[0], 'Client A stream did not close on takeover')
                eof_bytes = client_a.sock.recv(16)
                require(eof_bytes == b'', ('expected clean EOF on evicted Client A stream, got', eof_bytes))
                client_a.close()

                # Client B establishes baseline and confirms its lease wasn't clobbered by Client A's drop
                frame_b = client_b.establish_baseline(epoch_b)
                client_b.send_pkt(TAG_AUTHORIZE, b'', epoch=epoch_b, frame=frame_b)
                gtag_b, _, gepoch_b, _, _ = client_b.recv_pkt()
                require(gtag_b == TAG_GRANTED and gepoch_b == epoch_b,
                        'Client A drop clobbered Client B primary Grant!')

                # Now force-terminate the session while Client B is STILL actively attached!
                with RawWire(sock) as killer:
                    killer.hello()
                    killer.send_pkt(TAG_TERMINATE, bytes.fromhex(sid) + struct.pack('<Q', epoch_b))
                    ttag, _, _, _, tbody = killer.recv_pkt()
                    require(
                        ttag == TAG_TERMINATED and tbody == bytes.fromhex(sid),
                        ('Control::Terminate failed on busy attached session!', ttag, tbody),
                    )

                # Client B's attached stream closes cleanly after force-terminate
                client_b.sock.settimeout(2.0)
                require(select.select([client_b.sock], [], [], 2.0)[0],
                        'Client B stream did not close on busy force-terminate')
                require(client_b.sock.recv(16) == b'', 'expected clean EOF on Client B after terminate')
    print('4. Same-Owner Automatic Primary Takeover + Busy-Session Force-Terminate passed', flush=True)


def verify_6_clean_desktop_logout_complete(work):
    """Item 6: Clean Desktop Logout `Control::Complete` (`P1-13`) when root desktop exits."""
    base = work / 'clean-logout'
    base.mkdir(mode=0o700)
    profiles = base / 'profiles'
    profiles.mkdir(mode=0o700)
    sock = base / 'service.sock'
    xstartup = base / 'xstartup-logout.sh'
    xstartup.write_text(
        '#!/bin/sh\n'
        'printf "started\\n" > "$HOME/started_flag"\n'
        'while [ ! -f "$HOME/logout_trigger" ]; do\n'
        '  sleep 0.03\n'
        'done\n'
        'exit 0\n'
    )
    xstartup.chmod(0o755)

    cmd = [
        str(SERVER), 'serve',
        '--socket', str(sock),
        '--xstartup', str(xstartup),
        *source(profiles, audit=False),
    ]
    with process(cmd, stdout=sp.PIPE, stderr=sp.PIPE, text=True) as srv:
        wait_ready_server(srv)
        created = json.loads(sp.check_output(
            [str(SERVER), 'create', 'LogoutDesktop', '--socket', str(sock), '--profiles', str(profiles), '--json'],
            text=True, timeout=15,
        ))
        sid = created['id']
        sess_dir = profiles / sid

        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline and not (sess_dir / 'started_flag').is_file():
            time.sleep(0.03)
        require((sess_dir / 'started_flag').is_file(), 'xstartup logout helper did not start')

        with RawWire(sock) as viewer:
            viewer.hello()
            epoch, _ = viewer.attach_primary(sid)
            prev_frame = viewer.establish_baseline(epoch)

            # Trigger clean root desktop exit while primary viewer is attached!
            (sess_dir / 'logout_trigger').write_text('bye\n')

            # Server MUST push `Control::Complete(stamp)` (either proactively via receive() finish_poll
            # or in response to next poll) instead of dropping the connection with an error!
            got_complete = False
            c_epoch = 0
            c_frame = 0
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline:
                if select.select([viewer.sock], [], [], 0.15)[0]:
                    tag, _, r_epoch, r_frame, _ = viewer.recv_pkt()
                    if tag == TAG_COMPLETE:
                        got_complete = True
                        c_epoch = r_epoch
                        c_frame = r_frame
                        break
                else:
                    c_frame, outcome = viewer.poll_step(epoch, prev_frame)
                    if outcome == 'COMPLETE':
                        got_complete = True
                        c_epoch = epoch
                        break
                    prev_frame = c_frame

            require(
                got_complete and c_epoch == epoch and c_frame == prev_frame,
                ('expected Control::Complete(previous) on clean desktop exit', got_complete, c_epoch, c_frame, prev_frame),
            )
    print('6. Clean Desktop Logout Control::Complete(stamp) passed', flush=True)


def main():
    BUILD.mkdir(exist_ok=True)
    tmp_parent = BUILD if len(str(BUILD)) < 60 else None
    with tempfile.TemporaryDirectory(dir=tmp_parent, prefix='v07-std-') as folder:
        work = Path(folder)
        verify_1_3_displayfd_xauthority_and_lock_screen_guard(work)
        verify_2_ultrawide_portrait_and_xrandr_newmode_resize(work)
        verify_4_5_7_8_takeover_force_terminate_key_isolation_clipboard_and_synclocks(work)
        verify_6_clean_desktop_logout_complete(work)
    print('ALL 8 v0.7.0 VNC-standards E2E verification scenarios passed!', flush=True)


if __name__ == '__main__':
    main()
