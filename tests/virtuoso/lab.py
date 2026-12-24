"""Ephemeral SSH test host, Python 3.6+. Never attach to a preexisting display.

The controller sends only its own test executables. Keep a single temporary
home and Unix socket for one test. No installed files or TCP listeners.
"""
from contextlib import contextmanager,suppress
import secrets
import hashlib
import json
import os
from pathlib import Path
import re
import select
import signal
import shutil
import subprocess as sp
import sys
import tempfile
import time


def check(value, error):
    if not value:
        raise RuntimeError(error)


def event(value):
    print('XB-LAB '+json.dumps(value),flush=True)


def receive():
    value=sys.stdin.buffer.readline(65536)
    if not value:
        return {'command':'stop'}
    check(value.endswith(b'\n'),'truncated request')
    return json.loads(value)


def receive_files(root,info):
    files=info['files']
    reference=info['mode']=='stock'
    expected=({'inspect_x11'}|CHANNELS) if reference else {'Xvfb','xb-server','inspect_x11'}
    if info['application']:
        expected.update(['eda_probe','site.py'])
    check(set(files)==expected,'unexpected files')
    for name in sorted(files):
        length,digest=files[name]
        check(0<length<32*1024**2 and re.fullmatch('[0-9a-f]{64}',digest),'bad file header')
        content=bytearray()
        while len(content)<length:
            chunk=sys.stdin.buffer.read(min(length-len(content),65536))
            check(chunk,'file truncated')
            content.extend(chunk)
        check(hashlib.sha256(content).hexdigest()==digest,'file mismatch')
        path=root/name
        with path.open('xb') as stream:
            stream.write(content)
        if name!='site.py' and name not in CHANNELS:
            path.chmod(0o700)
    if not reference:
        check(sp.check_output([str(root/'xb-server'),'--version'],timeout=5).strip().startswith(
            b'xb-server '),'service version')
    for name in sorted(expected-{'site.py'}-CHANNELS):
        proc=sp.run(['/usr/bin/ldd',str(root/name)],stdout=sp.PIPE,stderr=sp.STDOUT,timeout=8)
        missing=[s.split('=>')[0].strip() for s in proc.stdout.decode(errors='replace').splitlines()
                 if 'not found' in s]
        check(proc.returncode==0 and not missing,('runtime dependencies',name,missing))


def display(root,session):
    check(re.fullmatch('[0-9a-f]{32}',session),'bad test session')
    home=root/'profiles'/session
    run=home/'.run'
    number,xserver,desktop=(run/'status').read_text().split()
    check(300<=int(number)<3000 and Path('/proc/'+xserver+'/exe').samefile(root/'Xvfb'),
          'unverified X server')
    check((run/'Xauthority').is_file(),'missing test authority')
    env=dict(PATH='/usr/bin:/bin',HOME=str(home),XDG_RUNTIME_DIR=str(run),
             DISPLAY=':'+number,XB_TEST_DISPLAY=':'+number,
             XAUTHORITY=str(run/'Xauthority'),LANG='C')
    return env,(int(xserver),int(desktop))


def tree(env):
    for _ in range(10):
        cmd=sp.run(['xwininfo','-root','-tree'],stdout=sp.PIPE,stderr=sp.DEVNULL,env=env,timeout=4)
        if not cmd.returncode:
            return cmd.stdout.decode(errors='replace').lower()
        time.sleep(.05)
    raise RuntimeError('cannot inspect test display')


def desktop_ready(env):
    deadline=time.monotonic()+45
    required=['xfwm4','xfdesktop','xfce4-panel','xterm']
    while time.monotonic()<deadline:
        windows=tree(env)
        missing=[label for label in required if label not in windows]
        if not missing:
            return
        time.sleep(.25)
    raise RuntimeError(('desktop incomplete',missing))


def fingerprint(root,env):
    # Digest only for in-memory comparison with our private viewer.
    data=sp.check_output([str(root/'inspect_x11'),'screen'],env=env,timeout=4)
    check(len(data)==1280*800*4,'wrong desktop size')
    roi=b''.join(data[(i*1280+340)*4:(i*1280+1070)*4] for i in range(200,610))
    return [hashlib.sha256(buf).hexdigest() for buf in (data,roi)]


# Match the test desktop without loading the patched X server, starting an
# X-Bridge process, or giving this control a network listener. Reuse the
# authenticated SSH lifetime and the guarded application and probe roles.
CHANNELS={'xfce4-session.xml','xfwm4.xml','xfce4-panel.xml','xfce4-desktop.xml'}


@contextmanager
def owned_group(command,env):
    proc=sp.Popen(command,env=env,stdin=sp.DEVNULL,stdout=sp.DEVNULL,
                  stderr=sp.DEVNULL,cwd=env['HOME'],start_new_session=True)
    try:
        yield proc
    finally:
        # Only this new private process group, never a user's desktop.
        with suppress(ProcessLookupError):
            os.killpg(proc.pid,signal.SIGTERM)
        try:
            proc.wait(timeout=8)
        except sp.TimeoutExpired:
            with suppress(ProcessLookupError):
                os.killpg(proc.pid,signal.SIGKILL)
            proc.wait(timeout=4)
            raise


def stock(root):
    sid=secrets.token_hex(16)
    home=root/'profiles'/sid
    run=home/'.run'
    settings=home/'.config/xfce4/xfconf/xfce-perchannel-xml'
    for folder in (run,home/'.config-defaults',home/'.config/autostart',settings):
        folder.mkdir(mode=0o700,parents=True)
    for base in ('/etc/xdg/autostart','/usr/local/etc/xdg/autostart'):
        for entry in Path(base).glob('*.desktop'):
            (home/'.config/autostart'/entry.name).write_text(
                '[Desktop Entry]\nType=Application\nName=Disabled\nHidden=true\n')
    for name in CHANNELS:
        shutil.copyfile(str(root/name),str(settings/name))
    # Both child roles check that /proc/PID/exe matches this exact server.
    binary=Path('/usr/bin/Xvfb')
    check(binary.is_file() and binary.stat().st_uid==0,'system Xvfb required')
    (root/'Xvfb').symlink_to(binary)
    for _ in range(100):
        number=300+secrets.randbelow(2700)
        lock=Path('/tmp/.X%d-lock'%number)
        socket=Path('/tmp/.X11-unix/X%d'%number)
        if not os.path.lexists(str(socket)) and not os.path.lexists(str(lock)):
            break
    else:
        raise RuntimeError('no free private display')
    auth=run/'Xauthority'
    auth.touch(mode=0o600,exist_ok=False)
    env=dict(PATH='/usr/local/bin:/usr/bin:/bin',HOME=str(home),XDG_RUNTIME_DIR=str(run),
             SHELL='/bin/bash',DISPLAY=':'+str(number),XB_TEST_DISPLAY=':'+str(number),
             XAUTHORITY=str(auth),LANG='C.UTF-8',XDG_CONFIG_DIRS=str(home/'.config-defaults'),
             XDG_CURRENT_DESKTOP='XFCE',XDG_SESSION_TYPE='x11',NO_AT_BRIDGE='1',
             XDG_DATA_DIRS='/usr/local/share:/usr/share',GIO_USE_VFS='local',
             GIO_USE_VOLUME_MONITOR='unix',GTK_USE_PORTAL='0',GVFS_DISABLE_FUSE='1',
             LIBGL_ALWAYS_SOFTWARE='1',GALLIUM_DRIVER='llvmpipe')
    sp.run(['xauth','-q'],env=env,check=True,timeout=5,
           input=('add :%d MIT-MAGIC-COOKIE-1 %s\n'%(number,secrets.token_hex(16))).encode())
    args=[str(binary),env['DISPLAY'],'-screen','0','1280x800x24','-noreset',
          '-nolisten','tcp','-auth',str(auth)]
    with owned_group(args,env) as xserver:
        for _ in range(120):
            check(xserver.poll() is None,'system Xvfb stopped')
            if lock.is_file() and socket.is_socket():
                break
            time.sleep(.05)
        check(lock.is_file() and int(lock.read_text())==xserver.pid and
              socket.is_socket() and socket.stat().st_uid==os.getuid(),'wrong display owner')
        with owned_group(['dbus-run-session','--','xfce4-session'],env) as desktop:
            (run/'status').write_text('%d %d %d\n'%(number,xserver.pid,desktop.pid))
            desktop_ready(env)
            event({'stock':str(root),'session':sid,'Xvfb':hashlib.sha256(binary.read_bytes()).hexdigest()})
            while True:
                request=receive()['command']
                check(xserver.poll() is None and desktop.poll() is None,'control stopped')
                if request=='stop':
                    break
                x,pids=display(root,sid)
                check(pids==(xserver.pid,desktop.pid),'control changed')
                observe(root,x,request)
    check(not socket.exists() and not lock.exists(),'X server cleanup')


def managed(x):
    # Keep raw window titles on this isolated X server. Tooltips and other
    # unmapped windows are not evidence of a running Library Manager.
    output=sp.check_output(['xprop','-root','_NET_CLIENT_LIST'],env=x,timeout=4)
    ids={int(key,16) for key in re.findall(b'0x[0-9a-fA-F]+',output)}
    check(ids,'missing window manager client list')
    names=tree(x)
    active={int(key,16) for key in re.findall(
        r'^\s*(0x[0-9a-f]+)\s+"[^"\n]*library manager[^"\n]*"',names,re.M)}
    # WM_NAME can be absent or use a different encoding from _NET_WM_NAME.
    # Classify the managed windows without exporting any title or property.
    kinds={}
    for wid in sorted(ids):
        fields=sp.run(['xprop','-id',hex(wid),'WM_NAME','_NET_WM_NAME','WM_CLASS'],
                      env=x,stdout=sp.PIPE,stderr=sp.DEVNULL,timeout=3)
        info=fields.stdout.decode(errors='replace').lower()
        if 'library manager' in info or 'cdslibmgr' in info:
            active.add(wid)
        kind='manager' if wid in active else next((key for key in
              ('xfce4-panel','xfdesktop','xterm','layout','schematic','virtuoso','cadence',
               'xfce4','dbus','xmessage','ibus') if key in info),'other')
        kinds[kind]=kinds.get(kind,0)+1
    return {'clients':sorted(ids),'manager':len(ids&active),'titles':len(active),
            'classes':kinds,'tree_hits':names.count('library manager')}


def observe(root,x,op):
    if op=='managed':
        event(managed(x))
    elif op=='image':
        event(fingerprint(root,x))
    elif op=='held':
        state=sp.check_output([str(root/'inspect_x11')],env=x,timeout=4).split()
        event(list(map(int,state[2:])))
    else:
        raise RuntimeError('unknown operation')


def run(root,info):
    profiles=root/'profiles'
    profiles.mkdir(mode=0o700)
    sock=root/'bridge'
    args=[str(root/'xb-server'),'serve','--socket',str(sock),'--xvfb',str(root/'Xvfb'),
          '--profiles',str(profiles),'--width','1280','--height','800']
    modes={'default':[], 'pixels':['--pixels'], 'optimized':['--masks','--raster','--pixmaps',
            '--delta','--xeda']}
    args.extend(modes[info['mode']])
    if info['scroll']:
        check(info['mode']=='optimized','unexpected scroll mode')
        args.append('--scroll')
    if info['adaptive']:
        args.append('--adaptive-window')
    if info['wake']:
        args.append('--idle-wake')
    if info['audit']:
        args.append('--audit')
    env=dict(PATH='/usr/bin:/bin',LANG='C',HOME=str(root),TMPDIR=str(root))
    server=sp.Popen(args,env=env,cwd=str(root),stdin=sp.DEVNULL,stdout=sp.PIPE)
    pids=None
    sid=None
    try:
        check(select.select([server.stdout],[],[],12)[0] and
              server.stdout.readline()==b'ready tls=off\n','Unix-only service not ready')
        event({'socket':str(sock)})
        while True:
            request=receive()
            op=request['command']
            if op=='stop':
                break
            check(server.poll() is None,'service stopped')
            if op=='select':
                check(sid is None,'one session per test')
                sid=request['session']
                x,pids=display(root,sid)
                desktop_ready(x)
                event('ready')
                continue
            check(sid,'no desktop selected')
            if op=='retired':
                check(not (profiles/sid/'.run/status').exists(),'session still active')
                event('retired')
                continue
            x,active=display(root,sid)
            check(active==pids,'test session changed')
            observe(root,x,op)
    finally:
        if server.poll() is None:
            server.terminate()
        try:
            code=server.wait(timeout=15)
        except sp.TimeoutExpired:
            server.kill()
            server.wait(timeout=5)
            raise
        check(code==0 and not sock.exists(),'service cleanup')
        if pids:
            for _ in range(60):
                if all(not Path('/proc/'+str(pid)).exists() for pid in pids):
                    break
                time.sleep(.1)
            else:
                raise RuntimeError('test processes did not exit')


def child(root,sid,role):
    check(os.environ.get('SSH_CONNECTION') and os.getuid()!=0,'SSH user required')
    check(root.name.startswith('xb-lab-') and root.stat().st_uid==os.getuid()
          and not root.stat().st_mode&0o077,'wrong test directory')
    x,_=display(root,sid)
    if role=='probe':
        x.update(XB_EDA_DISPLAY=x['DISPLAY'],XB_EDA_GUARD=x['DISPLAY'],
                 XB_EDA_AUTHORITY=x['XAUTHORITY'],XB_EDA_ACTIVE='1')
        os.execve(str(root/'eda_probe'),['eda_probe','0','0'],x)
    check(role=='application','unknown test role')
    env=dict(os.environ,DISPLAY=x['DISPLAY'],XAUTHORITY=x['XAUTHORITY'],
             XB_EDA_LOCAL_SESSION=sid,GVFS_DISABLE_FUSE='1')
    for key in ['WAYLAND_DISPLAY','DBUS_SESSION_BUS_ADDRESS','SESSION_MANAGER']:
        env.pop(key,None)
    os.execve(sys.executable,[sys.executable,'-u',str(root/'site.py')],env)


def main():
    os.umask(0o077)
    check(os.environ.get('SSH_CONNECTION') and os.getuid()!=0,'SSH user required')
    def interrupt(sig,frame):
        raise SystemExit(128+sig)
    for sig in (signal.SIGHUP,signal.SIGTERM):
        signal.signal(sig,interrupt)
    event('hello')
    info=receive()
    parent=Path(info['scratch']).expanduser().resolve(strict=True)
    owner=parent.stat().st_uid
    mode=parent.stat().st_mode
    check(parent.is_dir() and ((owner==os.getuid() and not mode&0o022)
          or (owner==0 and mode&0o1000)),'private or sticky scratch required')
    root=Path(tempfile.mkdtemp(prefix='xb-lab-',dir=str(parent)))
    try:
        check(len(str(root).encode())<84 and re.fullmatch(r'/[a-zA-Z0-9_./-]+',str(root)),
              'use a short ASCII scratch directory without whitespace')
        receive_files(root,info)
        if info['mode']=='stock':
            stock(root)
        else:
            run(root,info)
    finally:
        # Never descend through a mounted filesystem, including a stale
        # per-session GVFS mount on older XFCE installations.
        for entry in Path('/proc/self/mountinfo').read_text().splitlines():
            mount=entry.split()[4]
            if mount==str(root) or mount.startswith(str(root)+'/'):
                raise RuntimeError(('test mount still present',root.name))
        check(root.resolve(strict=True)==root and root.stat().st_uid==os.getuid(),
              'test directory changed')
        shutil.rmtree(str(root))
    check(not root.exists(),'scratch cleanup')
    event('clean')


if __name__=='__main__':
    if len(sys.argv)==4:
        child(Path(sys.argv[1]),sys.argv[2],sys.argv[3])
    else:
        main()
