#!/usr/bin/env python3
"""Drive one Windows viewer on Wine and verify unscaled GDI output."""
import json
import select
from pathlib import Path
import subprocess as sp
import tempfile
import time
from capture import BUILD, process
from cursor import cursor
from desktop import WIDTH, HEIGHT, source, state, terminal, windows, xenv, desktop_ready
from wine import WINE, BIN, wine_display, winpath
from links import certificates, cli, service, tls, require, ssh_pair, portable
from wine import native

OUTER_WIDTH=1920
OUTER_HEIGHT=1080


def screen(env):
    return sp.check_output([BUILD/'inspect_x11','screen'],env=env,timeout=4)


def send(env,actions):
    sp.run([BUILD/'wine_input'],input=actions,text=True,env=env,check=True,timeout=4)


def button_events(sink,expected):
    for value in expected.split():
        require(select.select([sink.stdout],[],[],4)[0],('missing button event',value))
        got=sink.stdout.readline().decode().strip()
        require(got==value,('button event mismatch',got,value))


def check_buttons(env,home,x,y,viewer):
    with process([BUILD/'inspect_x11','buttons'],env=xenv(home),stdout=sp.PIPE,bufsize=0) as sink:
        button_events(sink,'ready')
        send(env,f'm {x+820} {y+404}\nb 8 1\nb 8 0\nb 8 1\nb 8 0\nb 9 1\nb 9 0\n')
        button_events(sink,'P8 R8 P8 R8 P9 R9')
        remote=cursor(xenv(home))
        require(remote==(23,17,20,6,39),remote)
        for _ in range(40):
            local=cursor(env)
            if local==remote:
                break
            time.sleep(.05)
        require(local==remote,('actual Wine cursor', local, remote))
        send(env,'b 8 1\nb 9 1\nb 8 0\nb 9 0\nb 4 1\nb 4 0\nb 5 1\nb 5 0\n')
        button_events(sink,'P8 P9 R8 R9 P4 R4 P5 R5')
        send(env,'b 9 1\n')
        button_events(sink,'P9')
        # Closing with a side button down must release it remotely. Send
        # the physical release to the outer display only after that check.
        try:
            send(env,'k 64 1\nk 70 1\nk 70 0\nk 64 0\n')
            require(viewer.wait(timeout=10)==0,'viewer shutdown')
            button_events(sink,'R9')
            require(not select.select([sink.stdout],[],[],.1)[0],'spurious button')
        finally:
            send(env,'b 9 0\n')


def locate(image,desktop):
    # A full-screen grid can cover the panel and repeat the same scanline
    # hundreds of times. Check independent anchors before choosing an origin.
    stride=WIDTH*4
    for row in (15,0,16,HEIGHT-1):
        needle=desktop[row*stride:(row+1)*stride]
        off=image.find(needle)
        if off<0 or off%4:
            continue
        x,y=off//4%OUTER_WIDTH,off//4//OUTER_WIDTH-row
        if x+WIDTH>OUTER_WIDTH or y<0 or y+HEIGHT>OUTER_HEIGHT:
            continue
        if all(image[((y+i)*OUTER_WIDTH+x)*4:((y+i)*OUTER_WIDTH+x)*4+stride]
               ==desktop[i*stride:(i+1)*stride] for i in (0,15,HEIGHT//2,HEIGHT-1)):
            return x,y
    return None


def compare(env,home,stats=None):
    busy=0
    for attempt in range(40):
        started=time.monotonic()
        desktop=screen(xenv(home))
        image=screen(env)
        pos=locate(image,desktop)
        if pos:
            x,y=pos
            current=b''.join(image[((y+r)*OUTER_WIDTH+x)*4:((y+r)*OUTER_WIDTH+x+WIDTH)*4]
                             for r in range(HEIGHT))
            if current==desktop:
                if stats is not None:
                    stats.update(attempts=attempt+1,check_ms=round(1000*(busy+time.monotonic()-started),3))
                (BUILD/'viewer.bgra').write_bytes(image)
                return pos
        busy+=time.monotonic()-started
        time.sleep(.1)
    (BUILD/'viewer.bgra').write_bytes(image)
    (BUILD/'expected.bgra').write_bytes(desktop)
    raise RuntimeError(('GDI mismatch',pos))


def attach(env,endpoint,home,sid,monitor):
    _,tx,ty=terminal(windows(home))
    args=[BIN/'xb-viewer.exe',*endpoint,'--open',sid]
    cmd=[WINE]+[winpath(p) if isinstance(p,Path) else p for p in args]
    with process(cmd,env=env,stdout=sp.DEVNULL) as viewer:
        for _ in range(120):
            if cli(monitor,'info',sid)['busy']:
                break
            require(viewer.poll() is None,'viewer died')
            time.sleep(.08)
        time.sleep(.4)
        (BUILD/'wine-tree.log').write_text(sp.run(['xwininfo','-root','-tree'],env=env,text=True,capture_output=True).stdout)
        x,y=compare(env,home)
        send(env,f'm {x+tx+120} {y+ty+80}\nb 1 1\nb 1 0\nk 50 1\n')
        time.sleep(.35)
        held=state(home)
        require(held==(tx+120,ty+80,1,0),('Windows input mapping',held,tx,ty))
        send(env,'k 50 0\nk 38 1\nk 38 0\n')
        time.sleep(.3)
        require(state(home)[2:]==(0,0),'remote key held')
        require(compare(env,home)==(x,y),'unexpected movement')
        check_buttons(env,home,x,y,viewer)
    require(not cli(monitor,'info',sid)['busy'],'lease leaked')
    return dict(width=WIDTH,height=HEIGHT,x=x,y=y,frames_checked=2,pixel_diff=0,
                mouse=True,keyboard=True,detach=True,side_buttons=[8,9],wheel=[4,5],release_held=9,
                cursor=[23,17,20,6,39])


def cycle(work,env,profiles,routes,results):
    def request(ep,*args):
        return native(env,[BIN/'xb-client.exe',*ep,*args],True)
    monitor=routes[0][1]
    require(request(monitor,'list')==[],'unexpected sessions')
    sid=request(monitor,'create','Viewer QA')['id']
    home=profiles/sid
    identity=(home/'.run/status').read_text()
    original=terminal(desktop_ready(home))[0]
    for epoch,(route,ep) in enumerate(routes,1):
        require(request(ep,'list')[0]['id']==sid,'missing session')
        result=attach(env,ep,home,sid,monitor)
        require(request(ep,'info',sid)['epoch']==epoch,'reconnect epoch')
        require((home/'.run/status').read_text()==identity,'session changed')
        require(terminal(windows(home))[0]==original,'xterm changed')
        result.update(route=route,epoch=epoch)
        print('Win32 GDI on Wine',result,flush=True)
        results.append(result)
    request(routes[-1][1],'terminate',sid,'--epoch',str(len(routes)))
    require(request(monitor,'list')==[],'stale session')


def run(work,env):
    results=[]
    profiles=work/'profiles'
    profiles.mkdir(mode=0o700)
    with service(work,source=source(profiles)) as (path,port):
        direct=tls(work,port)
        cycle(work,env,profiles,[('tls',direct)],results)
        with ssh_pair(work,path):
            cycle(work,env,profiles,[('tls',direct),('ssh',portable(work)),
                  ('jump',portable(work,True)),('tls',direct)],results)
    only=work/'only'
    only.mkdir(mode=0o700)
    with service(only,'ssh',source(profiles)) as (path,port):
        require(port is None,'native listener unexpectedly active')
        with ssh_pair(only,path):
            for jump in [False,True]:
                ep=portable(only,jump)
                route='jump-only' if jump else 'ssh-only'
                cycle(only,env,profiles,[(route,ep),(route,ep)],results)
    (BUILD/'viewer.json').write_text(json.dumps(results,indent=2)+'\n')


def main():
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='gui-') as folder:
        work=Path(folder)
        certificates(work)
        with wine_display(work) as env:
            run(work,env)


if __name__=='__main__':
    main()
