#!/usr/bin/env python3
"""Move a real xfwm4 window via Win32, observe both X screens independently."""
import argparse
import netem
from contextlib import ExitStack
import csv
import functools
import itertools
import json
from pathlib import Path
import select
from statistics import median
import subprocess as sp
import tempfile
import time

import host_pressure
from capture import BUILD,process,on_termination,sha
from desktop import desktop_ready,source,state,terminal,windows,xenv
from drag import cpu,position
from files import wait_detach
from links import CLIENT,SERVER,certificates,cli,require,service,ssh_pair,tls
from rtt import Delayed
from slow_link import endpoint
from viewer import screen
from wine import BIN,WINE,wine_display,winpath

SCENE=BUILD/'scene'
PROBE=BUILD/'drag_probe'


def offsets(width,count):
    # 256 unique positions per cycle. Stagger the two directions so that
    # even the two visits to a neighbourhood have different coordinates.
    loop=[6*(j+1) for j in range(128)]+[6*j+3 for j in reversed(range(128))]
    return [loop[i%len(loop)]*width//1920 for i in range(count)]


def canvas(env,home,w,x,y,viewer):
    """Find the marker, then compare every row at native scale including the panel."""
    h=w*9//16
    stride=(w+384)*4
    stamp=bytes.fromhex('7d49efff')*7
    deadline=time.monotonic()+18
    while time.monotonic()<deadline:
        require(viewer.poll() is None,'viewer exited')
        inner=screen(xenv(home))
        outer=screen(env)
        require(len(inner)==w*h*4 and len(outer)==stride*(h+256),'wrong screen size')
        off=outer.find(stamp)
        if off>=0:
            left=(off%stride)//4-x-17
            top=off//stride-y-23
            if 0<=left<=384 and 0<=top<=256 and all(
                    outer[(top+i)*stride+left*4:(top+i)*stride+(left+w)*4]==inner[i*w*4:(i+1)*w*4]
                    for i in range(h)):
                return left,top
        time.sleep(.12)
    raise RuntimeError(('display comparison failed',w,x,y,off))


def drive(driver,base,env,data,timeout,offset):
    with base.with_suffix('.tx').open('x') as log:
        if offset is None:
            sp.run(driver,input=data,text=True,env=env,stdout=log,check=True,timeout=timeout)
            return {}
        # Use a private stream. Neither the timed trace nor X11 needs a
        # control connection. Calibrate once and then leave the driver alone.
        driver[1]='align'
        capture=base.parent/'capture.csv'
        start=capture.stat().st_size
        with process(driver,env=env,stdin=sp.PIPE,stdout=log,stderr=sp.PIPE,text=True) as proc:
            proc.stdin.write(data+'-1\n')
            proc.stdin.flush()
            require(select.select([proc.stderr],[],[],6)[0] and proc.stderr.readline().strip()=='phase',
                    'input calibration')
            with capture.open() as f:
                columns=f.readline().strip().split(',')
                f.seek(start)
                samples=[int(r['publish_us']) for r in csv.DictReader(f,fieldnames=columns)
                         if r.get('epoch')==str(int(base.name)) and r.get('publish_us')]
            require(len(samples)>=24,'too few slots to align')
            ref=samples[-1]
            phase=(ref+int(median((v-ref+8000)%16000-8000 for v in samples[-24:])))%16000
            target=(phase+offset)%16000
            proc.stdin.write(str(target)+'\n')
            proc.stdin.close()
            require(proc.wait(timeout=timeout)==0,'input driver')
            return dict(ref_us=ref,phase_us=phase,target_us=target)


def measure(base,config,env,home,pos,viewer,daemon,offset):
    w=config.width
    x,y=position(home,w)
    left,top=pos
    step=config.period_ms*1000
    count=(config.warm+config.seconds)*1000000//step
    path=offsets(w,count)+[0]
    data=''.join(f'{v}\n' for v in path)
    probes=[]
    with ExitStack() as ctx:
        for name,display,row in [('source',xenv(home),y+26),('outer',env,top+y+26)]:
            log=ctx.enter_context(base.with_suffix('.'+name).open('x'))
            p=ctx.enter_context(process([PROBE,'body' if config.body else 'watch',str(w),str(row)],env=display,
                                stdin=sp.PIPE,stdout=log,stderr=sp.PIPE))
            require(select.select([p.stderr],[],[],4)[0] and p.stderr.readline()==b'ready\n',
                    ('missing marker',name,p.poll()))
            probes.append(p)
        xid=int((home/'.run/status').read_text().split()[1])
        pids=[xid,daemon.pid,viewer.pid]
        initial=list(map(cpu,pids))
        start=time.monotonic_ns()
        pressure=host_pressure.sample()
        driver=[PROBE,'drive',str(w),str(left+x+155),str(top+y-14),str(step)]
        adjustment=drive(driver,base,env,data,config.warm+config.seconds+10,offset)
        result=dict(**adjustment,align_us=offset,marker=x+20,left=left,pressure_pct=host_pressure.elapsed(pressure),
                    elapsed_us=(time.monotonic_ns()-start)//1000)
        for key,pid,t in zip(('xserver','daemon','viewer'),pids,initial):
            result[key+'_cpu_ms']=round(cpu(pid)-t,3)
        time.sleep(.6)
        for p in probes:
            p.stdin.close()
        for p in probes:
            require(p.wait(timeout=5)==0,'observer failed')
    require(position(home,w)==(x,y),'wrong last position')
    require(canvas(env,home,w,x,y,viewer)==pos and state(home)[2:]==(0,0),'drag did not settle')
    return result


def trial(work,out,env,cfg,port,sid,epoch,route,rtt,depth,paint,covered,block,daemon,offset):
    home=work/'profiles'/sid
    native=tls(work,port)
    base=out/f'{epoch:04d}'
    relay=netem.relay(cfg) if cfg.netem else Delayed
    row=dict(epoch=epoch,route=route,rtt_ms=rtt,depth=depth,paint=paint,covered=int(covered),block=block)
    with process([SCENE,'covered' if covered else 'managed'],env=xenv(home)) as app, \
            endpoint(work,route,port,relay=functools.partial(relay,rtt_ms=rtt)) as (link,ep):
        x,y=position(home,cfg.width)
        args=[BIN/'xb-viewer.exe',*ep,'--open',sid,'--window',str(depth),
              '--presentation-log',base.with_suffix('.log')]
        cmd=[WINE]+[winpath(a) if isinstance(a,Path) else a for a in args]
        with process(cmd,env=dict(env,XBRIDGE_PAINT=paint),stdout=sp.DEVNULL) as viewer:
            deadline=time.monotonic()+45
            while not cli(native,'info',sid)['busy']:
                require(app.poll() is None and viewer.poll() is None and
                        time.monotonic()<deadline,'viewer attach failed')
                time.sleep(.15)
            pos=canvas(env,home,cfg.width,x,y,viewer)
            row.update(measure(base,cfg,env,home,pos,viewer,daemon,offset))
            sp.run([PROBE,'close',str(cfg.width)],env=env,check=True,timeout=5)
            require(viewer.wait(timeout=10)==0 and app.poll() is None,'viewer detach')
    row.update(link.stats())
    wait_detach(native,sid)
    require(cli(native,'info',sid)['epoch']==epoch and state(home)[2:]==(0,0),'controller state')
    row.update(final_diff=0)
    print(epoch,route,rtt,depth,paint,covered,'complete',flush=True)
    return row


def run(work,out,env,cfg):
    certificates(work)
    profiles=work/'profiles'
    profiles.mkdir(mode=0o700)
    launch=source(profiles,audit=cfg.audit,pixels=cfg.graphics=='pixels')
    launch[launch.index('--width')+1]=str(cfg.width)
    launch[launch.index('--height')+1]=str(cfg.width*9//16)
    launch+=['--capture-stats',out/'capture.csv']
    if cfg.graphics=='split':
        launch.append('--split')
    if cfg.graphics=='layers':
        launch.append('--layers')
    if cfg.graphics=='optimized':
        launch+=['--pixmaps','--masks','--raster','--xeda','--delta','--scroll']
    if cfg.idle_wake:
        launch.append('--idle-wake')
    if cfg.merge_moves:
        launch.append('--merge-moves')
    if cfg.adaptive:
        launch.append('--adaptive-window')
    programs=[CLIENT,SERVER,launch[1],SCENE,PROBE,BIN/'xb-viewer.exe']
    hashes={p.name:sha(p) for p in programs}
    cases=list(itertools.product(cfg.routes,cfg.rtt,cfg.depths,cfg.paint,cfg.scene,cfg.align_us or [None]))
    rows=[]
    with service(work,source=launch,include_process=True) as (sock,port,daemon),ssh_pair(work,sock):
        native=tls(work,port)
        sid=cli(native,'create','Visible drag')['id']
        home=profiles/sid
        xid=terminal(desktop_ready(home))[0]
        for block in range(cfg.blocks):
            for route,rtt,depth,paint,scene,offset in cases if block%2==0 else reversed(cases):
                rows.append(trial(work,out,env,cfg,port,sid,len(rows)+1,route,rtt,depth,paint,
                                  scene=='covered',block+1,daemon,offset))
        require(terminal(windows(home))[0]==xid,'lost terminal')
        cli(native,'terminate',sid,'--epoch',str(len(rows)))
        require(not cli(native,'list'),'session cleanup')
    report=dict(options=vars(cfg),runs=rows,sha256=hashes,
                files={p.name:sha(p) for p in sorted(out.iterdir()) if p.suffix in
                       ('.csv','.source','.outer','.log','.tx')})
    (out/'report.json').write_text(json.dumps(report,indent=2)+'\n')


def main():
    p=argparse.ArgumentParser()
    netem.options(p)
    p.add_argument('--width',type=int,choices=[1920,2560,3840],default=1920)
    p.add_argument('--period-ms',type=int,choices=[8,10,16,20,32],default=16)
    p.add_argument('--routes',choices=['tls','ssh','jump'],nargs='+',default=['tls'])
    p.add_argument('--rtt',type=int,nargs='+',default=[0])
    p.add_argument('--depths',type=int,nargs='+',default=[6])
    p.add_argument('--paint',choices=['dirty','full'],nargs='+',default=['dirty'])
    p.add_argument('--graphics',choices=['pixels','default','split','layers','optimized'],default='default')
    p.add_argument('--scene',choices=['managed','covered'],nargs='+',default=['managed','covered'])
    p.add_argument('--body',action='store_true',
                   help='independently locate window contents on the same scanline')
    p.add_argument('--align-us',type=int,nargs='+',default=[],
                   help='adjust the input clock once relative to a 16 ms slot during warmup')
    p.add_argument('--warm',type=int,default=2)
    p.add_argument('--seconds',type=int,default=8)
    p.add_argument('--blocks',type=int,default=1)
    for key in ('audit','adaptive','idle-wake','merge-moves','require-merge'):
        p.add_argument('--'+key,action='store_true')
    cfg=p.parse_args()
    require(1<=cfg.warm<=10 and 2<=cfg.seconds<=120 and 1<=cfg.blocks<=20 and
            all(0<=n<=300 for n in cfg.rtt) and all(1<=n<=8 for n in cfg.depths),'options')
    require(not cfg.require_merge or cfg.merge_moves,'require-merge needs --merge-moves')
    require(not cfg.merge_moves or cfg.graphics!='pixels','copy merging requires drawing commands')
    require(not cfg.align_us or (cfg.period_ms==16 and cfg.warm>=2 and min(cfg.depths)>1 and
            all(-8000<=v<8000 for v in cfg.align_us)),'phase alignment')
    for axis in [cfg.routes,cfg.rtt,cfg.depths,cfg.paint,cfg.scene,cfg.align_us]:
        require(len(axis)==len(set(axis)),'duplicate axis')
    netem.prepare(cfg)
    root=Path(tempfile.mkdtemp(prefix='drag-viewer-',dir=BUILD))
    print('output',root,flush=True)
    size=cfg.width+384,cfg.width*9//16+256
    with on_termination(),tempfile.TemporaryDirectory(dir=BUILD,prefix='drag-home-') as tmp:
        with wine_display(Path(tmp),log_path=Path(tmp)/'wine.log',screen_size=size) as env:
            run(Path(tmp),root,env,cfg)
    from drag_visible_report import report
    report(root)


if __name__=='__main__':
    main()
