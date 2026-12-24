#!/usr/bin/env python3
"""Independent loopback controls. Never attach to an existing desktop.
TigerVNC uses a private UNIX socket. The older Xpra Windows client uses the
same test sshd and byte relay as X-Bridge, pointed at a private Xpra socket.
"""
import argparse
import host_pressure
from contextlib import contextmanager, suppress, ExitStack
import json
import re
import os
from pathlib import Path
import secrets
import shutil
import signal
import socket
import struct
import subprocess as sp
import tempfile
import time
from urllib.parse import urlencode

import clicks
import click_report
import rtt_viewer
import visible_report
from summarize import write_csv

from capture import BUILD,ROOT,display,on_termination,process,sha
from desktop import desktop_ready,source,state,terminal,windows,xenv
from eda import match_screen
from files import wait_detach
from links import CLIENT,SERVER,certificates,cli,portable,require,service,ssh_pair,tls
from viewer import send
from wine import BIN,WINE,wine_display,winpath

XDIR=ROOT.parent/'xpra'
OLD=XDIR/'rust-client/target/x86_64-pc-windows-gnu/release/xpra-client.exe'
TIGER_SERVER=Path('/usr/bin/Xtigervnc')
VIEWER=Path('/usr/bin/xtigervncviewer')


@contextmanager
def group(command,env,log):
    """Own exactly the processes in this isolated test process group."""
    child=sp.Popen(command,env=env,cwd=env['HOME'],stdin=sp.DEVNULL,
                   stdout=log,stderr=sp.STDOUT,start_new_session=True)
    try:
        yield child
    finally:
        with suppress(ProcessLookupError):
            os.killpg(child.pid,signal.SIGTERM)
        try:
            child.wait(timeout=6)
        except sp.TimeoutExpired:
            with suppress(ProcessLookupError):
                os.killpg(child.pid,signal.SIGKILL)
            child.wait(timeout=4)


def profile(home):
    home.mkdir(mode=0o700)
    for d in ('.run','.config-defaults','.config/autostart'):
        (home/d).mkdir(mode=0o700,parents=True)
    for d in ('/etc/xdg/autostart','/usr/local/etc/xdg/autostart'):
        for f in Path(d).glob('*.desktop'):
            (home/'.config/autostart'/f.name).write_text(
                '[Desktop Entry]\nType=Application\nName=Disabled\nHidden=true\n')
    settings=home/'.config/xfce4/xfconf/xfce-perchannel-xml'
    settings.mkdir(parents=True)
    for name in ['xfce4-session','xfce4-panel','xfce4-desktop','xfwm4']:
        shutil.copyfile(ROOT/'server/config'/f'{name}.xml',settings/f'{name}.xml')
    while True:
        number=300+secrets.randbelow(2700)
        if not (Path(f'/tmp/.X11-unix/X{number}').exists() or Path(f'/tmp/.X{number}-lock').exists()):
            break
    (home/'.run/status').write_text(f'{number} 0 0\n')
    env=dict(xenv(home),SHELL='/bin/bash',XDG_CONFIG_DIRS=str(home/'.config-defaults'),
             XDG_CURRENT_DESKTOP='XFCE',XDG_SESSION_TYPE='x11',NO_AT_BRIDGE='1',
             XDG_DATA_DIRS='/usr/local/share:/usr/share',GIO_USE_VFS='local',
             GIO_USE_VOLUME_MONITOR='unix',GTK_USE_PORTAL='0',
             LIBGL_ALWAYS_SOFTWARE='1',GALLIUM_DRIVER='llvmpipe')
    Path(env['XAUTHORITY']).touch(mode=0o600)
    sp.run(['xauth','-q'],input=f'add :{number} MIT-MAGIC-COOKIE-1 {secrets.token_hex(16)}\n',
           env=env,text=True,check=True,timeout=5)
    return env


def ready(home,env,server,desktop,log):
    display=env['DISPLAY'][1:]
    path=Path(f'/tmp/.X11-unix/X{display}')
    for _ in range(150):
        require(server.poll() is None,'reference X server stopped')
        if path.exists():
            with socket.socket(socket.AF_UNIX) as s:
                s.settimeout(2)
                s.connect(str(path))
                pid,uid,_=struct.unpack('3i',s.getsockopt(socket.SOL_SOCKET,socket.SO_PEERCRED,12))
                require((pid,uid)==(server.pid,os.getuid()),'X socket owner')
            if not sp.call(['xdpyinfo'],env=env,stdout=sp.DEVNULL,stderr=log,timeout=4):
                break
        time.sleep(.04)
    else:
        raise RuntimeError('no X socket')
    session=desktop.enter_context(group(['dbus-run-session','--','xfce4-session'],env,log))
    (home/'.run/status').write_text(f'{display} {server.pid} {session.pid}\n')
    desktop_ready(home)
    return session


def tiger(work,env,stack,log):
    path=work/'rfb'
    password=work/'vnc.pass'
    with password.open('xb') as out:
        sp.run(['tigervncpasswd','-f'],input=secrets.token_urlsafe(9).encode()+b'\n',
               env=env,stdout=out,stderr=log,timeout=5,check=True)
    args=[TIGER_SERVER,env['DISPLAY'],'-geometry','1280x800','-depth','24','-nocursor',
          '-auth',env['XAUTHORITY'],'-nolisten','tcp','-noreset','-localhost',
          '-rfbport','-1','-rfbunixpath',path,'-rfbunixmode','0600',
          '-SecurityTypes','VncAuth','-PasswordFile',password,'-FrameRate','60',
          '-AcceptCutText=0','-SendCutText=0']
    server=stack.enter_context(group(args,env,log))
    session=ready(work/'home',env,server,stack,log)
    require(path.is_socket() and path.stat().st_mode&0o077==0,'RFB socket permissions')
    outer=stack.enter_context(display(BUILD/'xserver/stock/Xvfb',log))[1]
    # The layout fixture uses F8 for a detail view. Reserve an unused key
    # for the viewer's own menu throughout the comparison.
    cmd=[VIEWER,'-passwd',password,'-MenuKey=F12','-AutoSelect=0','-PreferredEncoding=Tight','-NoJPEG=1',
         '-FullColor=1','-RemoteResize=0','-AcceptClipboard=0','-SendClipboard=0',path]
    info=dict(server=sha(TIGER_SERVER),viewer=sha(VIEWER),encoding='Tight',jpeg=False,
              transport='unix',menu_key='F12')
    outer['XB_EDA_NATIVE_FIXTURE']='tiger'
    return session,outer,cmd,info


def stock_desktop(work,env,stack,log):
    binary=BUILD/'xserver/stock/Xvfb'
    args=[binary,env['DISPLAY'],'-auth',env['XAUTHORITY'],'-nolisten','tcp','-noreset',
          '-screen','0','1280x800x24','-nocursor']
    server=stack.enter_context(group(args,env,log))
    session=ready(work/'home',env,server,stack,log)
    return binary,server,session


@contextmanager
def standalone(work):
    """Unmodified Xvfb and XFCE without a viewer, service or capture plugin."""
    home=work/'home'
    env=profile(home)
    with (work/'control.log').open('x') as log,ExitStack() as stack:
        binary,server,session=stock_desktop(work,env,stack,log)
        yield home,dict(transport='x11',Xvfb=sha(binary))
        require(session.poll() is None and server.poll() is None and
                state(home)[2:]==(0,0),'stock desktop or held input')


def xpra(work,env,stack,log):
    binary,server,session=stock_desktop(work,env,stack,log)
    sock=work/'desktop.sock'
    config=dict(env,PYTHONPATH=str(XDIR),PYTHONDONTWRITEBYTECODE='1',XPRA_TILE_CACHE='0',XPRA_EDA_ENCODING='1',
                XPRA_EDA_LOSSLESS_PROTECT='1',XPRA_EDA_PROTECT_ALL='1',
                XPRA_SYSTEM_CONF_DIRS=str(work/'home/.config-defaults'))
    check=['/usr/bin/python3','-B','-c',
           'from xpra.net.tile_cache import is_tile_cache_enabled as active\n'
           'from xpra.codecs.eda import codec\nassert not active()\nprint(codec.__file__)']
    codec=Path(sp.check_output(check,env=config,text=True,timeout=8).strip()).resolve()
    require(codec.is_relative_to(XDIR),'different Xpra checkout')
    command=['/usr/bin/xpra','desktop',env['DISPLAY'],'--use-display=yes','--daemon=no',
             '--systemd-run=no','--mdns=no','--mmap=no','--pulseaudio=no','--opengl=no',
             '--dbus=no','--dbus-control=no','--html=no','--notifications=no','--video=no',
             '--printing=no','--file-transfer=no','--clipboard=no','--xsettings=no',
             '--input-method=none','--start-new-commands=no',
             f'--bind={sock}',f'--socket-dir={work}',f'--socket-dirs={work}',
             f'--sessions-dir={work}/sessions']
    daemon=stack.enter_context(group(command,config,log))
    for _ in range(300):
        require(daemon.poll() is None,'reference daemon stopped')
        if sock.is_socket():
            break
        time.sleep(.05)
    else:
        raise RuntimeError('no private Xpra socket')
    stack.enter_context(ssh_pair(work,sock))
    target=json.loads((work/'portable-none.json').read_text())[0]
    params=urlencode({'identity':winpath(work/'identity'),'known-hosts':winpath(work/'hosts-none'),
                      'encoding':'eda','scaling':'native'})
    url=f"ssh://{target['user']}@127.0.0.1:{target['port']}/{env['DISPLAY'][1:]}?{params}"
    outer=stack.enter_context(wine_display(work,work/'wine.log'))
    cmd=[WINE,winpath(OLD),'attach',url,'--no-tile-cache','--no-auto-reconnect','--scaling','native']
    info=dict(server=sha(binary),viewer=sha(OLD),codec=sha(codec),encoding='eda',
              tile_cache=False,transport='ssh',
              head=sp.check_output(['git','-C',XDIR,'rev-parse','HEAD'],text=True).strip())
    return session,outer,cmd,info


def check_xpra(work,info):
    env=dict(xenv(work/'home'),PYTHONDONTWRITEBYTECODE='1',PYTHONPATH=str(XDIR),
             XPRA_TILE_CACHE='0',XPRA_EDA_ENCODING='1')
    raw=sp.check_output(['/usr/bin/xpra','info',f'socket://{work}/desktop.sock',
                         f'--socket-dir={work}',f'--socket-dirs={work}'],
                        env=env,stderr=sp.DEVNULL,timeout=15,text=True)
    # Do not retain the full Xpra info response.
    fields={}
    for row in raw.splitlines():
        k,_,v=row.partition('=')
        if re.fullmatch(r'(window|client)[.0-9a-zA-Z_-]{1,96}',k) and (
                'total_pixels' in k or 'total_frames' in k or k.endswith('encoding') or
                'tile-cache' in k or 'tile_cache' in k):
            if v.isdecimal() or v.lower() in ('eda','true','false'):
                fields[k]=int(v) if v.isdecimal() else v
    info['counters']=fields
    require(any(k.endswith('.encoding') and v=='eda' for k,v in fields.items()) and
            any(k.endswith('.total_frames.eda') and v>0 for k,v in fields.items()),
            'could not confirm Xpra EDA encoder')
    require(not any('.total_frames.tile' in k and v for k,v in fields.items()),'tile encoding')


@contextmanager
def pair(work,out,peer,private=False):
    home=work/'home'
    env=profile(home)
    target=work if private else out
    with (target/'control.log').open('x') as log,ExitStack() as stack:
        require(peer in ('xpra','tiger'),'reference')
        session,outer,cmd,info=(xpra if peer=='xpra' else tiger)(work,env,stack,log)
        client=stack.enter_context(process(cmd,env=outer,cwd=work,stdin=sp.DEVNULL,
                                           stdout=log,stderr=sp.STDOUT))
        time.sleep(.5)
        require(client.poll() is None,'viewer early exit')
        try:
            pos=match_screen(outer,home)
            require(client.poll() is None and session.poll() is None,'reference not active')
            print(peer,'ready, initial pixels identical',flush=True)
            yield home,outer,pos,client,info
            require(client.poll() is None and session.poll() is None and
                    state(home)[2:]==(0,0),'session or held input')
            if peer=='xpra':
                check_xpra(work,info)
        except Exception:
            if not private:
                sp.run(['xwininfo','-root','-tree'],env=outer,stdout=log,stderr=log,timeout=5)
            raise


@contextmanager
def bridge(work,out,config):
    """Run the same fixture on the project Win32 client, including SSH."""
    certificates(work)
    profiles=work/'profiles'
    profiles.mkdir(mode=0o700)
    args=source(profiles,pixels=config.peer=='pixels',audit=config.audit)
    if config.peer in ('optimized','scroll'):
        args+=['--pixmaps','--masks','--raster','--xeda','--delta']
    if config.peer=='scroll':
        args+=['--scroll']
    if config.wake:
        args+=['--idle-wake']
    if getattr(config,'capture_stats',False):
        args+=['--capture-stats',out/'capture.csv']
    gap=getattr(config,'wheel_gap_ms',None)
    if gap is not None:
        args+=['--wheel-gap-ms',str(gap)]
    xvfb=Path(args[1])
    executable=BIN/'xb-viewer.exe'
    info=dict(server=sha(xvfb),service=sha(SERVER),cli=sha(CLIENT),viewer=sha(executable),
              encoding=config.peer,transport=config.route,paint=config.paint,wake=config.wake,
              depth=config.depth,wheel_gap_ms=gap)
    with service(work,source=args,include_process=True) as (sock,port,daemon),ssh_pair(work,sock), \
            wine_display(work,work/'wine.log') as env:
        native=tls(work,port)
        sid=cli(native,'create','Reference desktop')['id']
        home=profiles/sid
        xid=terminal(desktop_ready(home))[0]
        # A recording must name the running daemon and X server, even when
        # several comparison binaries are installed in the same test tree.
        xpid=int((home/'.run/status').read_text().split()[1])
        require(sha(Path(f'/proc/{daemon.pid}/exe'))==info['service'] and
                sha(Path(f'/proc/{xpid}/exe'))==info['server'],'executable mismatch')
        info['processes_verified']=True
        ep=native if config.route=='tls' else portable(work,config.route=='jump')
        log=out/'present.csv'
        argv=[executable,*ep,'--open',sid,'--window',str(config.depth),'--presentation-log',log]
        cmd=[WINE]+[winpath(p) if isinstance(p,Path) else p for p in argv]
        outer=dict(env,XBRIDGE_PAINT=config.paint)
        with process(cmd,env=outer,cwd=work,stdin=sp.DEVNULL,stdout=sp.DEVNULL) as viewer:
            deadline=time.monotonic()+45
            while not cli(native,'info',sid)['busy']:
                require(viewer.poll() is None and time.monotonic()<deadline,'attach')
                time.sleep(.1)
            pos=match_screen(outer,home)
            print(config.peer,'ready, initial pixels identical',flush=True)
            yield home,outer,pos,viewer,info
            require(viewer.poll() is None,'viewer closed')
            send(outer,'k 64 1\nk 70 1\nk 70 0\nk 64 0\n')
            require(viewer.wait(timeout=10)==0,'viewer detach failed')
        wait_detach(native,sid)
        require(terminal(windows(home))[0]==xid and state(home)[2:]==(0,0),'session state')
        require(cli(native,'info',sid)['epoch']==1,'unexpected reconnect')
        cli(native,'terminate',sid,'--epoch','1')
        require(not cli(native,'list'),'session cleanup')


def exercise(out,config,home,outer,pos,client):
    records={}
    if config.seconds:
        directory=out/'ticker'
        directory.mkdir()
        rows=[]
        for i in range(1,config.blocks+1):
            label=directory/f'{i:04d}'
            pressure=host_pressure.sample()
            result=rtt_viewer.measure(label,outer,home,pos,client,config)
            result['host_pressure_pct']=host_pressure.elapsed(pressure)
            row=visible_report.markers(directory,vars(config),dict(epoch=i,**result))
            print(config.peer,'visible',row['visible_hz'],'age90',row['age_p90_us'],flush=True)
            rows.append(row)
        write_csv(directory/'summary.csv',rows)
        records['ticker']=rows
    if config.cycles:
        directory=out/'click'
        directory.mkdir()
        events=[]
        rows=[]
        for i in range(1,config.blocks+1):
            label=directory/f'{i:04d}'
            pressure=host_pressure.sample()
            result=clicks.measure(label,outer,home,pos,client,config)
            result['click_pressure_pct']=host_pressure.elapsed(pressure)
            row=dict(epoch=i,route=config.peer,rtt_ms=0,depth=config.depth,pair=i,**result)
            events.extend(click_report.correlate(directory,row,config.cycles))
            rows.append(row)
        click_report.report(events)
        write_csv(directory/'events.csv',events)
        records['click']=rows
    return records


def main():
    p=argparse.ArgumentParser()
    p.add_argument('peer',choices=('xpra','tiger','pixels','default','optimized','scroll'))
    p.add_argument('--route',choices=['ssh','jump','tls'])
    p.add_argument('--depth',type=int,choices=range(1,9))
    p.add_argument('--paint',choices=['full','dirty'])
    p.add_argument('--wake',action='store_true')
    p.add_argument('--capture-stats',action='store_true')
    p.add_argument('--seconds',type=int,choices=range(0,61),default=0)
    p.add_argument('--cycles',type=int,choices=range(0,21),default=0)
    p.add_argument('--blocks',type=int,choices=range(1,21),default=1)
    p.set_defaults(warm=2,tick_us=16000,align_us=None,audit=False)
    args=p.parse_args()
    external=args.peer in ('xpra','tiger')
    if external:
        require(not any([args.route,args.depth,args.paint,args.wake,args.capture_stats]),'X-Bridge-only option')
        args.depth=0
        args.route='unix' if args.peer=='tiger' else 'ssh'
    else:
        args.depth=args.depth or 1
        args.route=args.route or 'ssh'
        args.paint=args.paint or 'full'
    out=Path(tempfile.mkdtemp(dir=BUILD,prefix='peer-'))
    print('output',out,flush=True)
    with on_termination(),tempfile.TemporaryDirectory(dir=BUILD,prefix='control-') as d:
        fixture=pair(Path(d),out,args.peer) if external else bridge(Path(d),out,args)
        with fixture as (home,env,pos,client,info):
            records=exercise(out,args,home,env,pos,client)
            match_screen(env,home,pos)
    probes=[clicks.CLOCK,rtt_viewer.TICKER,BUILD/'marker_probe',BUILD/'inspect_x11',
            BUILD/'xserver/stock/Xvfb']
    result=dict(config=vars(args),reference=info,results=records,final_diff=0,held=0,
                probes={p.name:sha(p) for p in probes})
    (out/'summary.json').write_text(json.dumps(result,indent=2)+'\n')
    print('complete',flush=True)


if __name__=='__main__':
    main()
