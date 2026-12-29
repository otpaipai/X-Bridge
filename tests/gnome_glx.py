#!/usr/bin/env python3
"""Exercise packaged GLX on a Debian x86-64 builder with bwrap and glxinfo.

Mount the same Mesa modules under each target layout. Only the Xsession
entry is a fixture. The server, Xvfb, GLX context and DRI loader are real.
"""
import argparse
import os
from pathlib import Path
import subprocess as sp

DRI = '/usr/lib/x86_64-linux-gnu/dri'
PROBE = r'''
set -eu
mkdir -p /tmp/.X11-unix "$HOME" /run/user/"$(id -u)" /dev/shm
chmod 1777 /tmp/.X11-unix
chmod 700 "$HOME"
mkdir -m 700 /tmp/desktops
printf 'tester:x:%s:%s:test:%s:/bin/bash\n' "$(id -u)" "$(id -g)" "$HOME" >/etc/passwd
printf 'tester:x:%s:\n' "$(id -g)" >/etc/group
printf 'passwd: files\ngroup: files\n' >/etc/nsswitch.conf
cat >/usr/share/xsessions/gnome-classic.desktop <<'SESSION'
[Desktop Entry]
Name=GNOME Classic
DesktopNames=GNOME-Classic;GNOME;
Exec=/usr/bin/sleep 60
Type=Application
SESSION
/opt/xb-server serve --profiles /tmp/desktops --socket /tmp/tester/service.sock --real-home \
    --desktop auto --numa off --cluster-dir /tmp/cluster --profile eda \
    --xvfb /opt/Xvfb >/tmp/service.log 2>&1 &
pid=$!
trap 'kill "$pid" 2>/dev/null || true; wait "$pid" || true' EXIT
trap 'cat /tmp/service.log >&2' ERR
for i in {1..100}; do
    if test -S /tmp/tester/service.sock; then break; fi
    kill -0 "$pid"
    sleep 0.05
done
if /opt/xb-server create --socket /tmp/tester/service.sock --size 1280x800 probe >/tmp/result 2>&1; then
    test "$1" != missing
else
    cat /tmp/result
    test "$1" = missing
    grep -F 'GNOME Shell needs GLX' /tmp/service.log
    test "$(/opt/xb-server list --socket /tmp/tester/service.sock --json)" = '[]'
    exit 0
fi
d=(/tmp/desktops/*/.run)
grep -Fxq 'GNOME-Classic:GNOME' "$d/desktop"
export XAUTHORITY="$d/Xauthority"
DISPLAY=$(cat "$d/display")
export DISPLAY
xdpyinfo | grep -w 'GLX'
# Only the test client uses a path override. Xvfb must find the driver itself.
LIBGL_DRIVERS_PATH="$1" LIBGL_ALWAYS_SOFTWARE=1 glxinfo -B >/tmp/glx
grep -Ei 'OpenGL renderer string: .*llvmpipe' /tmp/glx
'''


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('bin', type=Path, help='directory containing xb-server and Xvfb')
    args = parser.parse_args()
    if os.getuid() == 0 or not (Path(DRI) / 'swrast_dri.so').is_file():
        parser.error('run as an ordinary user on a Debian multiarch x86-64 Mesa builder')
    for layout in (DRI, '/usr/lib64/dri', 'missing'):
        print('Testing', layout, flush=True)
        command = ['bwrap', '--unshare-all', '--die-with-parent', '--dev', '/dev', '--proc', '/proc',
                   '--tmpfs', '/etc', '--tmpfs', '/tmp', '--tmpfs', '/run',
                   '--symlink', 'usr/bin', '/bin', '--symlink', 'usr/lib', '/lib',
                   '--symlink', 'usr/lib64', '/lib64']
        for path in ('/usr/bin', '/usr/lib', '/usr/share', '/usr/lib64/ld-linux-x86-64.so.2',
                     '/etc/ld.so.cache'):
            command.extend(['--ro-bind', path, path])
        for program in ('xb-server', 'Xvfb'):
            command.extend(['--ro-bind', str((args.bin / program).resolve()), '/opt/' + program])
        command.extend(['--tmpfs', '/usr/share/xsessions'])
        # There is deliberately no GPU in this namespace.
        mesa = Path('/usr/share/glvnd/egl_vendor.d/50_mesa.json')
        if mesa.is_file():
            command.extend(['--tmpfs', str(mesa.parent), '--ro-bind', str(mesa), str(mesa)])
        if layout != DRI:
            command.extend(['--tmpfs', DRI])
        if layout == '/usr/lib64/dri':
            command.extend(['--ro-bind', DRI, layout])
        if Path('/usr/lib/dri').exists():
            command.extend(['--tmpfs', '/usr/lib/dri'])
        command.extend(['--clearenv', '--setenv', 'HOME', '/tmp/tester', '--setenv', 'PATH', '/usr/bin',
                        '--setenv', 'LP_NUM_THREADS', '2', '/bin/bash', '-c', PROBE, 'probe', layout])
        sp.run(command, check=True, timeout=25)


if __name__ == '__main__':
    main()
