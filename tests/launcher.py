#!/usr/bin/env python3
"""Drive native session controls with XTEST inside the disposable Wine desktop."""
import ctypes as ct
import json
import os
import re
import shutil
import subprocess as sp
import tempfile
import time
from pathlib import Path
from unittest.mock import patch

from capture import BUILD, process
from desktop import source, xenv
from links import certificates, cli, service, tls, require
from viewer import send, screen
from wine import WINE, BIN, wine_display, winpath


def wait_for(check,limit=15):
    deadline=time.monotonic()+limit
    while time.monotonic()<deadline:
        value=check()
        if value:
            return value
        time.sleep(.12)
    raise TimeoutError(check.__name__)


def position(env):
    text=sp.run(['xwininfo','-root','-tree'],env=env,text=True,capture_output=True,timeout=4).stdout
    (BUILD/'launcher-tree.log').write_text(text)
    match=re.search(r'"X-Bridge": .*? 944x606[+\d]+\s+\+(\d+)\+(\d+)',text)
    if match:
        return tuple(map(int,match.groups()))


def raise_launcher(env):
    """Bring the covered launcher forward in this isolated, WM-less Wine display."""
    require(env['DISPLAY']==env['XB_TEST_DISPLAY'] and env['WINEPREFIX'],'disposable display')
    tree=sp.check_output(['xwininfo','-root','-tree'],env=env,text=True,timeout=4)
    match=re.search(r'(0x[0-9a-f]+) "X-Bridge": .*?944x606',tree)
    require(match,tree)
    x=ct.CDLL('libX11.so.6')
    x.XOpenDisplay.restype=ct.c_void_p
    with patch.dict(os.environ,XAUTHORITY=env['XAUTHORITY']):
        dpy=ct.c_void_p(x.XOpenDisplay(env['DISPLAY'].encode()))
    require(dpy,'XOpenDisplay')
    try:
        x.XRaiseWindow(dpy,ct.c_ulong(int(match[1],16)))
        x.XSync(dpy,0)
    finally:
        x.XCloseDisplay(dpy)
    time.sleep(.25)


def check_clipboard(env, background, foreground):
    from clipboard import provide, read_x
    def contains(display, text):
        try:
            return read_x(display)==text
        except sp.CalledProcessError:
            return False
    with provide(background,b'first desktop'):
        time.sleep(.4)
        with provide(env,b'only for the active desktop'):
            wait_for(lambda:contains(foreground,b'only for the active desktop'),6)
            time.sleep(.4)
            require(contains(background,b'first desktop'),'local clipboard leaked to the background')
        with provide(foreground,b'from second desktop'):
            wait_for(lambda:contains(env,b'from second desktop'),6)
            time.sleep(.4)
            require(contains(background,b'first desktop'),'remote clipboard crossed desktops')
    print('Clipboard isolated between two live viewers',flush=True)


def check_initial_paint(env, home, name):
    """Check the fitted desktop before any input, resize or screen mode change."""
    def displayed():
        tree=sp.check_output(['xwininfo','-root','-tree'],env=env,text=True,timeout=4)
        line=next((s for s in tree.splitlines() if ('"'+name+'  ·  X-Bridge') in s),'')
        bounds=re.search(r'(\d+)x(\d+)[+-]\d+[+-]\d+\s+\+(\d+)\+(\d+)',line)
        if not bounds:
            return False
        w,h,x,y=map(int,bounds.groups())
        require(w>=1200 and h>=600 and x+w<=1920 and y+h<=1080,line)
        # The 3440x1440 desktop is letterboxed on the 1920x1080 Wine display.
        # Exclude the window decorations and sample only inside the canvas.
        pixels=screen(env)
        def sample(data,width,i,j):
            start=4*(width*j+i)
            return data[start:start+3]
        # Use the actual desktop as the reference. A healthy XFCE desktop
        # often has only two solid colors across most of the client area.
        points=[(i,j) for i in range(120,3320,64) for j in range(360,1080,48)]
        local=[sample(pixels,1920,x+i*w//3440,y+h//2+(j-720)*w//3440) for i,j in points]
        if sum(max(c)>16 for c in local)<len(local)//2:
            return False
        remote=screen(xenv(home))
        require(len(remote)==3440*1440*4,'unexpected size of the remote desktop')
        matches=sum(max(abs(a-b) for a,b in zip(c,sample(remote,3440,i,j)))<=3
                    for (i,j),c in zip(points,local))
        return matches>=len(points)*.85
    wait_for(displayed)


def run(work,env):
    profiles=work/'profiles'
    profiles.mkdir(mode=0o700)
    shutil.copyfile(work/'ca.crt',work/'ca.pem')
    shutil.copyfile(work/'client.crt',work/'client.pem')
    userdirs=[p for p in (work/'wineprefix/drive_c/users').iterdir() if p.name.lower() not in ['public','default']]
    require(len(userdirs)==1,userdirs)
    user=userdirs[0]
    local=user/'AppData/Local/X-Bridge'
    require(local.resolve().is_relative_to(work),'unexpected prefix redirection')
    local.mkdir(parents=True,exist_ok=True)
    config=local/'connection.json'
    identity=user/'.xbridge'
    identity.mkdir(mode=0o700)
    for name in ['ca.pem','client.pem','client.key']:
        shutil.copyfile(work/name,identity/name)
    env['XBRIDGE_LANG']='zh'
    # A parallel user service must not add unrelated sessions to this list.
    flags=['--cluster-dir',work/'nodes','--node-name','cad01','--owner-user','demo']
    with service(work,source=source(profiles)+flags) as (_,port):
        endpoint=tls(work,port)
        config.write_text(json.dumps({'ssh':False,'native':{'host':f'localhost:{port}'}}))
        with process([WINE,winpath(BIN/'xb-viewer.exe')],env=env) as window:
            try:
                x,y=wait_for(lambda:position(env))
                def click(dx,dy,count=1):
                    send(env,f'm {x+dx} {y+dy}\n'+('b 1 1\nb 1 0\n'*count))
                def attached():
                    rows=cli(endpoint,'list')
                    return rows[0] if len(rows)==1 and rows[0]['busy'] else None
                time.sleep(.4)
                (BUILD/'launcher-initial.bgra').write_bytes(screen(env))
                click(257,170)
                time.sleep(.25)
                (BUILD/'launcher-ssh.bgra').write_bytes(screen(env))
                click(115,170)
                time.sleep(.25)
                click(160,510)
                wait_for(lambda:'jump' in config.read_text())
                # End -> Portrait, Up -> Ultrawide, then select 3440 x 1440.
                click(670,548)
                time.sleep(.3)
                for code in (115,111,114,110,116):
                    send(env,f'k {code} 1\nk {code} 0\n')
                time.sleep(.3)
                (BUILD/'launcher-wide.bgra').write_bytes(screen(env))
                send(env,'k 36 1\nk 36 0\n')
                time.sleep(.3)
                click(835,548)
                first=wait_for(attached)
                require((first['width'],first['height'])==(3440,1440),first)
                require(first['epoch']==1 and first['live'],first)
                sid=first['id']
                print('created with Windows UI',first['name'],flush=True)
                check_initial_paint(env,profiles/sid,first['name'])
                def detach(epoch):
                    time.sleep(1)
                    send(env,'m 280 175\nb 1 1\nb 1 0\nk 64 1\nk 70 1\nk 70 0\nk 64 0\n')
                    wait_for(lambda:not cli(endpoint,'info',sid)['busy'])
                    wait_for(lambda:json.loads(config.read_text()).get('last')==sid)
                    time.sleep(.8)
                    require(window.poll() is None,'launcher closed with viewer')
                    require(cli(endpoint,'info',sid)['epoch']==epoch,'wrong desktop')
                detach(1)
                require(json.loads(config.read_text())['recent'][0]['desktop_size']=='3440x1440',
                        'selected preset not persisted')
                (BUILD/'launcher-list.bgra').write_bytes(screen(env))
                click(520,180,2)
                second=wait_for(attached)
                require(second['id']==sid and second['epoch']==2,second)
                check_initial_paint(env,profiles/sid,second['name'])
                print('Fitted XFCE first paint on create and resume passed without a resize',flush=True)
                detach(2)
                click(453,445)
                time.sleep(.4)
                (BUILD/'launcher-end.bgra').write_bytes(screen(env))
                # Dismiss the default-No confirmation. The session must survive.
                send(env,'k 9 1\nk 9 0\n')
                time.sleep(.4)
                require(cli(endpoint,'info',sid)['epoch']==2,'cancelled termination changed session')
                click(453,445)
                time.sleep(.4)
                send(env,'k 36 1\nk 36 0\n')
                time.sleep(.4)
                require(cli(endpoint,'info',sid)['epoch']==2,'default choice ended session')
                click(453,445)
                time.sleep(.4)
                # Select Yes with the left arrow, then accept the confirmation.
                send(env,'k 113 1\nk 113 0\nk 36 1\nk 36 0\n')
                wait_for(lambda:not cli(endpoint,'list'))
                time.sleep(.8)
                # A live viewer must not own the launcher's pending request.
                click(835,548)
                one=wait_for(attached)
                wait_for(lambda:json.loads(config.read_text()).get('last')==one['id'])
                raise_launcher(env)
                before=config.stat().st_mtime_ns
                click(160,510)
                wait_for(lambda:config.stat().st_mtime_ns>before)
                click(835,548)
                def both():
                    rows=cli(endpoint,'list')
                    return rows if len(rows)==2 and all(r['busy'] for r in rows) else None
                rows=wait_for(both)
                other=next(r for r in rows if r['id']!=one['id'])
                require(other['name']!=one['name'],'suggested name did not advance')
                wait_for(lambda:json.loads(config.read_text()).get('last')==other['id'])
                if shutil.which('xclip'):
                    check_clipboard(env,xenv(profiles/one['id']),xenv(profiles/other['id']))
                before=config.stat().st_mtime_ns
                close='k 64 1\nk 70 1\nk 70 0\nk 64 0\n'
                send(env,close)
                wait_for(lambda:not cli(endpoint,'info',other['id'])['busy'])
                wait_for(lambda:config.stat().st_mtime_ns>before)
                require(cli(endpoint,'info',one['id'])['busy'],'first viewer was disconnected')
                # Closing the launcher hides it until the remaining viewer exits.
                raise_launcher(env)
                click(150,38)
                send(env,close)
                time.sleep(.35)
                require(window.poll() is None and cli(endpoint,'info',one['id'])['busy'],
                        'closing the launcher terminated a live viewer')
                send(env,'m 280 175\nb 1 1\nb 1 0\n'+close)
                require(window.wait(timeout=6)==0,'launcher exit')
                print('launcher list, create, resume, cancel, terminate, live refresh and two viewers passed')
            except BaseException:
                (BUILD/'launcher-failure.bgra').write_bytes(screen(env))
                position(env)
                raise


def main():
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='launch-') as folder:
        work=Path(folder)
        certificates(work)
        with wine_display(work) as env:
            run(work,env)


if __name__=='__main__':
    main()
