#!/usr/bin/env python3
"""Verify client-coordinate clipping against raw X11 output. The Win32
fixture can address only the designated test window on its own Wine desktop.
"""
import argparse
import csv
import json
from pathlib import Path
import select
import subprocess as sp
import tempfile
import time

from capture import BUILD,on_termination,process,sha
from desktop import WIDTH,HEIGHT,desktop_ready,source,xenv,state
from exchange_viewer import hot,chord
from links import CLIENT,SERVER,cli,require,certificates,service,tls
from viewer import compare,screen,OUTER_WIDTH,OUTER_HEIGHT
from wine import BIN,WINE,wine_display,winpath


def line(p):
    require(select.select([p.stdout],[],[],8)[0],('fixture timeout',p.poll()))
    msg=p.stdout.readline().strip()
    require(msg,('fixture EOF',p.poll()))
    return msg


def command(p,c):
    p.stdin.write(c.encode())
    p.stdin.flush()
    return line(p)


def predictive_move(env):
    users = Path(env['WINEPREFIX'])/'drive_c/users'
    files = list(users.glob('*/AppData/Local/X-Bridge/viewer.json'))
    require(len(files) == 1, ('viewer preferences', files))
    return json.loads(files[0].read_bytes())['predictive_move']


def paint_samples(log, env):
    """Verify the renderer used, including after device and resize transitions."""
    with log.open() as f:
        draws = [r for r in csv.DictReader(f) if r['event'] == 'paint']
    backends = {r['presenter'] for r in draws}
    expected = 'd3d11' if env.get('XBRIDGE_RENDER') in ('d3d11-warp', 'warp', 'd3d11', 'gpu') else 'gdi'
    require(backends == {expected}, ('unexpected presenter', backends, expected))
    print('Verified presenter', expected, flush=True)
    return [int(r['source_pixels']) for r in draws]


def region(image,stride,x,y,w,h):
    require(x>=0 and y>=0 and x+w<=stride and (y+h)*stride*4<=len(image),'probe outside image')
    return b''.join(image[(j*stride+x)*4:(j*stride+x+w)*4] for j in range(y,y+h))


def exercise(home,env,tool,app):
    records=[]
    def geometry(c='p'):
        r=[int(n) for n in command(tool,c).split()]
        require(len(r)==7,('geometry',r))
        return r
    def draw(c):
        for letter in c:
            require(command(app,letter)==b'drawn','paint producer')
    def snap(name,c='p',at_end=False):
        x,y,w,h,reported_x,reported_y,iconic=geometry(c)
        require(not iconic and 0<w<=OUTER_WIDTH and 0<h<=OUTER_HEIGHT,('client area',x,y,w,h))
        width,height=min(w,WIDTH),min(h,HEIGHT)
        # The oracle comes from the requested endpoint, not from the
        # position reported by GetScrollPos on a foreign Wine window.
        sx,sy=(WIDTH-width,HEIGHT-height) if at_end else (0,0)
        left=x+max(0,(w-WIDTH)//2)
        top=y+max(0,(h-HEIGHT)//2)
        target=region(screen(xenv(home)),WIDTH,sx,sy,width,height)
        for i in range(25):
            outer=screen(env)
            observed=region(outer,OUTER_WIDTH,left,top,width,height)
            if observed==target:
                break
            time.sleep(.08)
        else:
            offset=next(k for k,(a,b) in enumerate(zip(target,observed)) if a!=b)//4
            raise RuntimeError(('paint mismatch',name,x,y,w,h,sx,sy,offset%width,offset//width))
        # Verify the unused margins, including an odd pixel on the far side.
        margins=[(x,y,w,top-y),(x,top+height,w,y+h-top-height),
                 (x,top,left-x,height),(left+width,top,x+w-left-width,height)]
        for a,b,l,t in margins:
            if l>0 and t>0:
                require(region(outer,OUTER_WIDTH,a,b,l,t)==b'\0\0\0\xff'*(l*t),('margin',name,a,b,l,t))
        row=dict(case=name,client=[w,h],offset=[sx,sy],reported=[reported_x,reported_y],
                 checked_pixels=w*h,diff=0)
        records.append(row)
        print(row,flush=True)
        return row
    snap('mapped')
    for k in 'bplctra':
        draw(k)
        snap('draw-'+k)
    draw('lbpcatr'*3)
    snap('coalesced')
    snap('partial-expose','a')
    with process([BUILD/'inspect_x11','noise'],env=env,stdin=sp.PIPE,stdout=sp.PIPE) as cover:
        require(line(cover)==b'ready','cover')
        draw('blt')
        time.sleep(.3)
    snap('covered-update-expose')
    hot(env,'1')
    time.sleep(.3)
    snap('centered','b')
    draw('pbr')
    snap('centered-update')
    odd=snap('one-pixel-margins','o')
    require(odd['client']==[WIDTH+1,HEIGHT+1],'one-pixel fixture')
    draw('pr')
    snap('one-pixel-update')
    small=snap('scrolled-start','s')
    require(small['client'][0]<WIDTH and small['client'][1]<HEIGHT,'missing clip')
    draw('rb')
    snap('partially-offscreen')
    snap('scrolled-end','e',True)
    draw('prlb')
    snap('scrolled-update',at_end=True)
    require(geometry('i')[-1],'did not minimize')
    draw('matclrb')
    time.sleep(.55)
    snap('restore','r',True)
    snap('back-to-origin','t')
    hot(env,'fit')
    time.sleep(.25)
    # In fit mode a full repaint is the interpolation oracle. Use a solid
    # base and a changed patch, and require both to affect the fitted image.
    x,y,w,h,_,_,iconic=geometry()
    require(not iconic and w<WIDTH and h<HEIGHT,'missing fitted layout')
    def image():
        return region(screen(env),OUTER_WIDTH,x,y,w,h)
    previous=image()
    for op in ['m','brl']:
        draw(op)
        time.sleep(.45)
        partial=image()
        require(partial!=previous,('missing scaled update',op))
        geometry('f')
        require(partial==image(),('scaling changed on exposure',op))
        records.append(dict(case='fit-'+op,client=[w,h],checked_pixels=w*h,diff=0))
        previous=partial
    hot(env,'1')
    time.sleep(.3)
    snap('native-return','b')
    return records


def main():
    p=argparse.ArgumentParser()
    p.add_argument('--depth',type=int,choices=range(1,9),default=6)
    p.add_argument('--paint',choices=['dirty','full'],default='dirty')
    p.add_argument('--optimized',action='store_true')
    p.add_argument('--idle-wake',action='store_true')
    p.add_argument('--language',choices=['zh','en'],default='en')
    args=p.parse_args()
    flags=['--delta','--raster','--masks','--xeda','--pixmaps'] if args.optimized else []
    if args.idle_wake:
        flags.append('--idle-wake')
    with on_termination(),tempfile.TemporaryDirectory(dir=BUILD,prefix='repaint-') as folder:
        work=Path(folder)
        certificates(work)
        profiles=work/'profiles'
        profiles.mkdir(mode=0o700)
        log=work/'draw.csv'
        with wine_display(work) as env,service(work,source=source(profiles,isolated=True)+flags) as (_,port):
            ep=tls(work,port)
            sid=cli(ep,'create','Paint Cases')['id']
            home=profiles/sid
            desktop_ready(home)
            env.update(XBRIDGE_PAINT=args.paint,XBRIDGE_PAINT_TEST='1',XBRIDGE_LANG=args.language)
            command=[BIN/'xb-viewer.exe',*ep,'--open',sid,'--window',str(args.depth),
                     '--presentation-log',log]
            cmd=[WINE]+[winpath(a) if isinstance(a,Path) else a for a in command]
            with process(cmd,env=env,stdout=sp.DEVNULL) as viewer:
                for _ in range(300):
                    if cli(ep,'info',sid)['busy']:
                        break
                    require(viewer.poll() is None,'viewer exited')
                    time.sleep(.1)
                compare(env,home)
                io=dict(stdin=sp.PIPE,stdout=sp.PIPE,bufsize=0)
                with process([WINE,winpath(BUILD/'view_control.exe')],env=env,**io) as tool, \
                        process([BUILD/'paint_cases'],env=xenv(home),**io) as app:
                    require(line(tool)==line(app)==b'ready','fixtures')
                    rows=exercise(home,env,tool,app)
                    tool.stdin.write(b'q')
                    require(tool.wait(timeout=5)==0,'window helper exit')
                chord(env,64,70)
                require(viewer.wait(timeout=10)==0,'viewer exit')
            require(state(home)[2:]==(0,0),'input state')
            cli(ep,'terminate',sid,'--epoch','1')
            samples=paint_samples(log,env)
            require(samples and (min(samples)<5000 if args.paint=='dirty' else min(samples)==WIDTH*HEIGHT),
                    ('no partial updates',samples))
            programs=[CLIENT,SERVER,BIN/'xb-viewer.exe',BUILD/'view_control.exe',BUILD/'paint_cases']
            result=dict(**vars(args),sha256={p.name:sha(p) for p in programs},
                        min_source_pixels=min(samples),draw_count=len(samples),cases=rows)
            dest=BUILD/f'paint-{args.paint}-{args.depth}-{int(args.optimized)}.json'
            dest.write_text(json.dumps(result,indent=2)+'\n')
            print('complete',len(rows),min(samples),flush=True)


if __name__=='__main__':
    main()
