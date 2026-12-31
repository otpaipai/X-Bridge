#!/usr/bin/env python3
"""Exercise isolated, real XFCE sessions across TLS, SSH and SSH ProxyJump."""
from contextlib import contextmanager
import errno
import json
import os
import re
import select
import stat
import subprocess as sp
import tempfile
import time
from pathlib import Path
from capture import BUILD, process
from links import CLIENT, certificates, cli, service, ssh, ssh_pair, tls, require

WIDTH, HEIGHT = 1280, 800
TRAJECTORY = [(20,0),(43,12),(92,39),(133,23),(133,56),(96,108),(54,108),(0,0)]


@contextmanager
def display_cleanup(number):
    # Display numbers can be reused immediately by another X server. Pin
    # this socket inode and require its link to be gone at teardown.
    fd=os.open(f'/tmp/.X11-unix/X{number}',os.O_PATH|os.O_NOFOLLOW)
    try:
        require(stat.S_ISSOCK(os.fstat(fd).st_mode),'expected display socket')
        yield
        require(os.fstat(fd).st_nlink==0,('original X socket not removed',number))
    finally:
        os.close(fd)


def xenv(home):
    number,_,_=(home/'.run/status').read_text().split()
    require(0<=int(number)<65536,'display guard')
    return dict(PATH='/usr/bin:/bin', HOME=str(home), XDG_RUNTIME_DIR=str(home/'.run'),
                DISPLAY=':'+number, XB_TEST_DISPLAY=':'+number,
                XAUTHORITY=str(home/'.run/Xauthority'),LANG='C.UTF-8')


def windows(home):
    # A mapped GTK child can disappear while xwininfo walks the tree.
    for _ in range(12):
        attempt=sp.run(['xwininfo','-tree','-root'],env=xenv(home),text=True,capture_output=True,timeout=5)
        if not attempt.returncode:
            return attempt.stdout
        time.sleep(.03)
    raise RuntimeError(attempt.stderr)


def state(home):
    data=sp.check_output([BUILD/'inspect_x11'],env=xenv(home),text=True,timeout=5)
    return tuple(map(int,data.split()))


def terminal(tree):
    pattern=r'([0-9a-fx]+) "[^"]*": \("xterm" "XTerm"\)\s+\d+x\d+\+\d+\+\d+\s+\+(\d+)\+(\d+)'
    item=re.search(pattern,tree)
    require(item is not None,'no xterm geometry')
    return item[1],int(item[2]),int(item[3])


def desktop_ready(home,timeout=30):
    """Wait for managed X11 windows. A tick count is not a readiness signal."""
    start=time.monotonic()
    required=['xfwm4','xfce4-panel','xfdesktop','xterm']
    last=None
    while True:
        tree=windows(home)
        elapsed=time.monotonic()-start
        missing=[app for app in required if app not in tree.lower()]
        if not missing:
            try:
                xid,x,y=terminal(tree)
            except RuntimeError:
                missing=['xterm geometry']
            else:
                props=sp.run(['xprop','-id',xid,'_NET_FRAME_EXTENTS','WM_STATE'],
                             env=xenv(home),text=True,capture_output=True,timeout=5)
                ext=re.search(r'_NET_FRAME_EXTENTS\(CARDINAL\) = (\d+), \d+, (\d+),',props.stdout)
                framed=(props.returncode==0 and ext and int(ext[2])>=20 and
                        'window state: Normal' in props.stdout and
                        re.search(rf'^[ \t]*{re.escape(xid)} .*\+{ext[1]}\+{ext[2]}\s+\+{x}\+{y}$',
                                  tree, re.MULTILINE))
                current=(xid,x,y) if framed else None
                if current and last==current:
                    print(f'desktop ready after {elapsed:.3f}s of waiting',flush=True)
                    return tree
                last=current
                missing=['stable xfwm4 frame',props.stdout]
        if elapsed>=timeout:
            (BUILD/'tree-timeout.log').write_text(tree)
            raise RuntimeError(('desktop readiness timeout',missing,round(elapsed,3)))
        time.sleep(.1)


def source(profiles,pixels=False,audit=True,*,isolated=False):
    # Preserve the no-optimizations baseline in tests comparing individual
    # algorithms. Normal callers exercise the same defaults as a bare serve.
    baseline=['--profile','default'] if isolated and not pixels else []
    xvfb=Path(os.environ['XBRIDGE_TEST_LINUX'])/'Xvfb' if 'XBRIDGE_TEST_LINUX' in os.environ else BUILD/'xserver/probe/Xvfb'
    return ['--xvfb',xvfb,'--profiles',profiles,
            '--width',str(WIDTH),'--height',str(HEIGHT)] + baseline + (['--audit'] if audit else []) + (['--pixels'] if pixels else [])


def observe(work,endpoint,sid,ticks,actions='',snapshot=False,interval=24):
    args=['observe',sid,'--ticks',str(ticks),'--interval-ms',str(interval)]
    if actions:
        (work/'actions.txt').write_text(actions)
        args+=['--inputs',work/'actions.txt']
    if snapshot:
        args+=['--out',work/'screen.bgra']
    result=cli(endpoint,*args)
    require(result['resets']>=1 and result['frames']+result['idle']==ticks, result)
    require(result['compressed']>0, 'no compressed baseline')
    if snapshot:
        require((work/'screen.bgra').stat().st_size==WIDTH*HEIGHT*4,'missing snapshot')
        (work/'screen.bgra').replace(BUILD/'desktop.bgra')
    print('live',result,flush=True)
    return result


def drag(x,y):
    x+=150
    y-=15
    actions=[f'1 move {x} {y}','2 button 1 down']
    for i,(dx,dy) in enumerate(TRAJECTORY):
        actions.append(f'{4+i*3} move {x+dx} {y+dy}')
    actions.append('29 button 1 up')
    return '\n'.join(actions)+'\n'


def type_apps():
    # An ordinary terminal command typed into the test session via XTEST.
    keys={c:i+start for start,row in [(24,'qwertyuiop'),(38,'asdfghjkl'),(52,'zxcvbnm'),
                                      (10,'1234567890')] for i,c in enumerate(row)}
    keys.update({' ':65,'\n':36})
    actions=[]
    for tick,ch in enumerate('sleep 2 && thunar & mousepad\n',4):
        if ch=='&':
            for key,action in [(50,'down'),(16,'down'),(16,'up'),(50,'up')]:
                actions.append(f'{tick} key {key} {action}')
        else:
            actions += [f'{tick} key {keys[ch]} down',f'{tick} key {keys[ch]} up']
    return '\n'.join(actions)+'\n'


def crash_with_held_input(work,endpoint,sid,home):
    inputs=work/'held.txt'
    inputs.write_text('1 move 850 350\n1 key 50 down\n1 button 1 down\n')
    with process([CLIENT,*endpoint,'observe',sid,'--ticks','500','--interval-ms','40','--inputs',inputs],
                 stdout=sp.PIPE,text=True) as client:
        for _ in range(2):
            require(select.select([client.stdout],[],[],10)[0],'input never sent')
            require(client.stdout.readline(),'input session terminated')
        require(state(home)==(850,350,1,1),('keys not held',state(home)))
        # The process context kills the viewer with no Detach.
    for _ in range(100):
        if state(home)[2:]==(0,0) and not cli(endpoint,'info',sid)['busy']:
            return
        time.sleep(.025)
    raise RuntimeError(('input remains held',state(home)))


def execute(work,profiles,pixels,options=()):
    results=[]
    with service(work,source=source(profiles,pixels)+list(options)) as (path,port):
        native=tls(work,port)
        created=cli(native,'create','XFCE')
        require(created['live'],created)
        sid=created['id']
        home=profiles/sid
        identity=(home/'.run/status').read_text()
        number,server,manager=identity.split()
        results.append(observe(work,native,sid,220))
        tree=desktop_ready(home)
        (BUILD/'tree.log').write_text(tree)
        original,x,y=terminal(tree)
        with ssh_pair(work,path):
            direct=ssh(work)
            jump=ssh(work,True)
            require(cli(direct,'list')[0]['id']==sid,'not same registry')
            moved=observe(work,direct,sid,40,drag(x,y),snapshot=True,interval=35)
            results.append(moved)
            # A redirected top-level can move via SetScene with no ROOT blit.
            # Only a changed position for the same generation counts.
            moved_pixels = moved['copies'] or moved.get('scene_moves', 0)
            require((moved_pixels == 0) == pixels, ('unexpected move result',moved))
            require(terminal(windows(home))[0]==original,'replaced terminal')
            require(state(home)[2:]==(0,0),'button not released')
            crash_with_held_input(work,native,sid,home)
            _,x,y=terminal(windows(home))
            def active():
                return sp.check_output(['xprop','-root','_NET_ACTIVE_WINDOW'],env=xenv(home),text=True,timeout=4).strip()
            # Shift-click on xfdesktop can leave an application-owned grab.
            # Escape is explicit remote user input, never injected by cleanup.
            require(state(home)[2:]==(0,0),'input state after crash')
            focus=f'1 key 9 down\n2 key 9 up\n4 move {x+170} {y-15}\n6 button 1 down\n9 button 1 up\n'
            focused=observe(work,jump,sid,14,focus,interval=35)
            results.append(focused)
            require(original in active(), 'terminal did not regain focus')
            results.append(observe(work,jump,sid,38,type_apps(),snapshot=True,interval=40))

            # An application starts while no viewer is attached.
            require(not cli(native,'info',sid)['busy'],'did not detach')
            for _ in range(210):
                tree=windows(home).lower()
                if ' - mousepad' in tree and ' - thunar' in tree:
                    break
                time.sleep(.1)
            (BUILD/'apps.log').write_text(tree)
            require(' - mousepad' in tree and ' - thunar' in tree,'missing editor or file manager')
            results.append(observe(work,native,sid,60,snapshot=True))
            require((home/'.run/status').read_text()==identity,'different session')
            require(terminal(windows(home))[0]==original,'terminal not preserved')
            require([r['epoch'] for r in results]==[1,2,4,5,6],'reattach epochs')
            require(not (home/'.run/gvfs').is_mount(),'unexpected FUSE mount in session')
            with display_cleanup(number):
                cli(jump,'terminate',sid,'--epoch','6')
                require(cli(native,'list')==[],'session still listed')
                require(not (home/'.run/status').exists(),'stale session metadata')
                for pid in [server,manager]:
                    require(not Path('/proc',pid).exists(),('child still active',pid))
    return results


@contextmanager
def desktop_directory():
    temp=tempfile.TemporaryDirectory(dir=BUILD,prefix='xf-')
    try:
        yield Path(temp.name)
    finally:
        # Mousepad can save accels.scm just after the desktop exits.
        # Retry only that cleanup race. Still fail on a persistent writer.
        for attempt in range(11):
            try:
                temp.cleanup()
                break
            except OSError as error:
                if error.errno!=errno.ENOTEMPTY or attempt==10:
                    raise
                time.sleep(.05)


def main():
    import argparse
    parser=argparse.ArgumentParser()
    strategy=parser.add_mutually_exclusive_group()
    strategy.add_argument('--pixels', action='store_true')
    strategy.add_argument('--raster', action='store_true',help='Enable raster and visible pixmap commands together')
    strategy.add_argument('--masks', action='store_true',help='Combine glyphs, patterns, raster and visible pixmaps')
    parser.add_argument('--layers', action='store_true', help='Also enable verified background restores')
    parser.add_argument('--capture-stats', type=Path, help='Record local XBD1 counters in a new CSV')
    parser.add_argument('--delta',action='store_true')
    parser.add_argument('--scroll',action='store_true')
    parser.add_argument('--xeda',action='store_true')
    parser.add_argument('--image-cache',action='store_true')
    parser.add_argument('--compression',choices=['lz4','zstd1','zstd4','auto'])
    parser.add_argument('--numa')
    parser.add_argument('--profile',choices=['default','eda'])
    args=parser.parse_args()
    if args.layers and args.pixels:
        parser.error('--layers conflicts with --pixels')
    with desktop_directory() as work:
        certificates(work)
        profiles=work/'profiles'
        profiles.mkdir(mode=0o700)
        try:
            options=['--raster','--pixmaps'] if args.raster or args.masks else []
            if args.masks:
                options.append('--masks')
            if args.layers:
                options.append('--layers')
            if args.capture_stats:
                options.extend(['--capture-stats', args.capture_stats.resolve()])
            if args.scroll:
                options.append('--scroll')
            if args.delta:
                options.append('--delta')
            if args.xeda:
                options.append('--xeda')
            if args.image_cache:
                options.append('--image-cache')
            if args.compression:
                options.extend(['--compression',args.compression])
            if args.numa:
                options.extend(['--numa',args.numa])
            if args.profile:
                options.extend(['--profile',args.profile])
            records=execute(work,profiles,args.pixels,options)
            for r in records:
                r.pop('id')
            filename=('desktop-eda.json' if args.profile=='eda'
                      else 'desktop-masks.json' if args.masks else 'desktop-raster.json' if args.raster
                      else 'desktop-pixels.json' if args.pixels else 'desktop.json')
            if args.layers:
                filename=filename[:-5]+'-layers.json'
            if args.scroll:
                filename=filename[:-5]+'-scroll.json'
            if args.delta or args.xeda:
                filename=filename[:-5]+('-delta' if args.delta else '')+('-xeda' if args.xeda else '')+'.json'
            if args.image_cache:
                filename=filename[:-5]+'-cache.json'
            if args.compression:
                filename=filename[:-5]+f'-{args.compression}.json'
            (BUILD/filename).write_text(json.dumps(records,indent=2)+'\n')
        finally:
            for log in profiles.glob('*/.run/session.log'):
                (BUILD/'desktop.log').write_bytes(log.read_bytes())


if __name__=='__main__':
    main()
