#!/usr/bin/env python3
"""Opt-in, read-only Virtuoso layout test. The application runs via SSH -Y
on a private test display. No screenshot or geometry goes into the report.
"""
import argparse
import host_pressure
from contextlib import contextmanager, ExitStack
import csv
import json
import os
from pathlib import Path
import queue
import re
import shlex
import subprocess as sp
import tempfile
import threading
import time

import capture_stats
import eda_motion
import eda_selection
from virtuoso.lab import managed
from capture import BUILD, ROOT, on_termination, process, sha
from desktop import desktop_ready, state, terminal, windows, xenv, source, WIDTH, HEIGHT
from files import wait_detach
from links import (BIN_DIR, CLIENT, SERVER, certificates, cli, portable,
                   require, service, ssh_pair, tls)
from viewer import screen,send,locate,OUTER_WIDTH
from wine import BIN,WINE,winpath,wine_display
from grab import line

CODE=ROOT/'tests'/'virtuoso'
KEYS={'right':114,'left':113,'up':111,'down':116,'fit':41,'toggle':73,'refresh':76,
      'expand':41,'collapse':41,'detail':74}
WHEEL={'in':4,'out':5}
STEPS=['expand','in','right','up','left','down','in','out','fit','toggle','toggle',
       'refresh','collapse','expand']
TARGET=(680,393)


def sequence(detail):
    if not detail:
        return STEPS
    return STEPS[:9]+['detail','in','right','up','left','down','toggle','toggle',
                      'out','refresh','fit','collapse','expand']


class Application:
    def __init__(self,proc):
        self.proc=proc
        self.queue=queue.Queue()
        self.views=[]
        self.level=None
        self.display=None
        self.thread=threading.Thread(target=self.listen,daemon=True)
        self.thread.start()

    def listen(self):
        for line in self.proc.stdout:
            if line.startswith('XB: '):
                self.queue.put(line[4:].strip())
        self.queue.put('EOF')

    def receive(self,timeout):
        msg=self.queue.get(timeout=timeout)
        if msg.startswith('VIEW '):
            _,label,*values=msg.split()
            require(len(values) in (9,12),'invalid view')
            self.selection=list(map(int,values[9:]))
            level,quality,size,pr=values[5:9]
            self.level=int(level)
            if self.views:
                expected={'collapse':0,'expand':31}.get(label,31)
                require(self.level==expected,('wrong display depth',label,self.level))
            self.display=(quality,float(size),int(pr))
            expect=('Medium',6.,0) if label=='medium' else ('VeryHigh',0.,1)
            require(self.display==expect,('display settings',label,self.display))
            self.views.append((label,*map(float,values[:5])))
        else:
            print('site',msg,flush=True)
        return msg

    def ready(self,home,manager_seen=None):
        requested=started=acknowledged=False
        self.manager=False
        self.manager_selected=False
        self.readonly=False
        self.xshm=False
        end=time.monotonic()+190
        seen=set()
        while time.monotonic()<end:
            if manager_seen is None:
                tree=windows(home)
                active=managed(xenv(home))['manager']==1 if started else False
            else:
                active=manager_seen()
                tree=''
            if started and active and not acknowledged:
                self.proc.stdin.write('manager\n')
                self.proc.stdin.flush()
                acknowledged=True
            self.manager=self.manager or active
            for row in tree.splitlines():
                title=re.search(r'0x\w+ "([^"]+)"',row)
                if not title:
                    continue
                name=title[1].lower()
                # Titles may include site-specific paths, users and cell names.
                for kind in ('library manager','warning','error','prompt','license',
                             'question','information','layout','virtuoso','cadence'):
                    if kind in name and kind not in seen:
                        print('window',kind,flush=True)
                        seen.add(kind)
            try:
                msg=self.receive(.45)
            except queue.Empty:
                continue
            require(msg!='EOF','site exited')
            require(msg not in ('MANAGER_MISMATCH','MANAGER_FAILED','MANAGER_TIMEOUT'),
                    'Library Manager did not select the requested design')
            if msg=='MANAGER_REQUESTED':
                require(not requested,'duplicate manager activation')
                requested=True
            if msg=='MANAGER_STARTED':
                require(requested and not started,'unrequested Library Manager')
                started=True
            if msg=='MANAGER_SELECTED':
                require(acknowledged and not self.manager_selected,'no managed window')
                self.manager_selected=True
            if msg=='LOCAL_SHM_ALLOWED':
                self.xshm=True
            if msg=='READONLY':
                self.readonly=True
            if msg=='READY':
                require(self.readonly and self.views and
                        self.views[-1][0]=='fit','initial view')
                print('effective display',self.display,flush=True)
                time.sleep(2)
                return
        raise RuntimeError('Virtuoso readiness timeout')

    def responses(self,steps):
        for label in steps:
            try:
                msg=self.receive(8)
            except queue.Empty:
                raise RuntimeError('no response to '+label) from None
            require(msg.startswith('VIEW '),('unexpected site event',msg))
            require(self.views[-1][0]==label,('unexpected layout action',label,self.views[-1][0]))
            validate(self.views[-2],self.views[-1],self.views[0])
        return len(steps)


@contextmanager
def application(config,home,forwarding,*,onsite=None,manager_seen=None):
    setting={k:getattr(config,k) for k in ['lib','cell','site','tech','layer','manager']}
    setting['selection']=getattr(config,'selection',False)
    setting['ciw_editors']=getattr(config,'ciw_closes_editors',False)
    require(not setting['ciw_editors'] or onsite is not None,'CIW requires an isolated lab')
    for f in [CODE/'check'/'main.il',CODE/'layout.il',CODE/'start.il']:
        setting[f.name]=f.read_text()
    if onsite is None:
        env=xenv(home)
        command=['ssh','-T','-Y','-o','BatchMode=yes','-o','ForwardAgent=no',
                 '-o','ConnectTimeout=15','-o','StrictHostKeyChecking=yes',
                 '-o','ClearAllForwardings=yes','-o','ControlPath=none',
                 '-o','ServerAliveInterval=15','-o','ServerAliveCountMax=3',
                 config.host,'python3 -u -c '+shlex.quote((CODE/'site.py').read_text())]
        ssh_env=dict(os.environ,DISPLAY=env['DISPLAY'],XAUTHORITY=env['XAUTHORITY'])
        ssh_env.pop('WAYLAND_DISPLAY',None)
    else:
        require(home is None and manager_seen is not None,'missing remote display check')
        command=onsite
        setting['xshm']=config.xshm
        ssh_env=None
    proc=forwarding.enter_context(process(command,env=ssh_env,text=True,
                                          stdin=sp.PIPE,stdout=sp.PIPE,bufsize=1))
    app=Application(proc)
    app.exit_ok=False
    app.lingering=False

    def finish_forwarding():
        # The login environment may open X11 connections before the CAD
        # process exists. Tear down only our test display first, after the
        # app explicitly reports a clean exit and intact files. Never signal
        # the remote session's D-Bus processes.
        try:
            status=proc.wait(timeout=12)
        except sp.TimeoutExpired:
            app.lingering=True
            proc.terminate()
            status=proc.wait(timeout=6)
        app.thread.join(timeout=3)
        print('ssh exit',status,'process and input checks',app.exit_ok,flush=True)
        if app.exit_ok:
            require(status==0 and not app.lingering,'forwarding did not exit cleanly')

    forwarding.callback(finish_forwarding)
    try:
        proc.stdin.write(json.dumps(setting)+'\n')
        proc.stdin.flush()
        app.ready(home,manager_seen)
        require(app.manager==app.manager_selected==config.manager,'Library Manager selection mismatch')
        require(app.xshm==getattr(config,'xshm',False),'unexpected shared-memory mode')
        yield app
    finally:
        if proc.poll() is None:
            try:
                proc.stdin.write('stop\n')
                proc.stdin.flush()
            except BrokenPipeError:
                pass
        deadline=time.monotonic()+65
        app.exit_ok=False
        timed_out=False
        app.manager_closed=False
        app.editors_closed=False
        app.editors_open=0
        app.exit_ms=None
        app.sources_closed=None
        app.exit_after=False
        stopped=False
        while time.monotonic()<deadline:
            try:
                msg=app.receive(1)
            except queue.Empty:
                continue
            if msg=='EOF':
                break
            if msg.startswith('SOURCE_CLOSED '):
                app.sources_closed=int(msg.split()[1])
            if msg.startswith('EDITORS_OPEN '):
                app.editors_open=int(msg.split()[1])
            if msg=='EDITORS_CLOSED':
                app.editors_closed=True
            if msg=='MANAGER_CLOSED':
                app.manager_closed=True
            if msg.startswith('EXIT_MS '):
                app.exit_ms=int(msg.split()[1])
            if msg=='EXIT_TIMEOUT':
                timed_out=True
            if msg=='STOP':
                stopped=True
            if msg=='EXIT_AFTER':
                app.exit_after=stopped
            if msg.startswith('EXIT '):
                if setting['ciw_editors']:
                    editors=(app.editors_open in (1,2) and not app.editors_closed and
                             app.sources_closed is None)
                else:
                    editors=(app.editors_open==0 and app.editors_closed and app.sources_closed is not None)
                app.exit_ok=(msg=='EXIT 0 1' and not timed_out and app.exit_ms is not None and
                             0<app.exit_ms<=46000 and app.exit_after and editors and
                             (not config.manager or app.manager_closed))
                print('source integrity',msg.endswith(' 1'),flush=True)
                break
        try:
            proc.stdin.close()
        except BrokenPipeError:
            pass
    require(app.exit_ok,'remote cleanup or input integrity check failed')


def validate(previous,current,fit):
    def geometry(v):
        _,x,y,r,b,_=v
        return ((x+r)/2,(y+b)/2,r-x,b-y)
    x,y,w,h=geometry(previous)
    nx,ny,nw,nh=geometry(current)
    label=current[0]
    require(w>0 and h>0 and nw>0 and nh>0,'nonpositive viewport')
    if label=='detail':
        require(abs(nx-259)<.1 and abs(ny-134)<.1 and 27.9<nw<52 and 15.9<nh<23,
                'wrong detail extent')
        require(previous[-1]==current[-1],'unexpected layer change')
        return
    if label=='fit':
        tx,ty,tw,th=geometry(fit)
    else:
        scale={'in':.8,'out':1.25}.get(label,1)
        tw,th=w*scale,h*scale
        tx=x+w*({'right':1,'left':-1}.get(label,0)/16)
        ty=y+h*({'up':1,'down':-1}.get(label,0)/16)
    errors=[abs(nx-tx)/w,abs(ny-ty)/h,abs(nw-tw)/w,abs(nh-th)/h]
    require(max(errors)<.004,('wrong viewport',label,errors))
    require((previous[-1]!=current[-1])==(label=='toggle'),('layer state',label))


def trace(steps,space):
    actions=[f'3 move {TARGET[0]} {TARGET[1]}']
    for index,label in enumerate(steps):
        device,code=('key',KEYS[label]) if label in KEYS else ('button',WHEEL[label])
        tick=15+space*index
        modifier={'expand':50,'collapse':37}.get(label)
        if modifier:
            actions.append(f'{tick} key {modifier} down')
        actions.extend([f'{tick} {device} {code} down',f'{tick} {device} {code} up'])
        if modifier:
            actions.append(f'{tick} key {modifier} up')
    return '\n'.join(actions)+'\n',15+space*len(steps)+45


def measure_cli(work,home,app,ep,sid,steps,space=40,stats_file=None):
    actions,ticks=trace(steps,space)
    with tempfile.TemporaryDirectory(dir=work) as tmp:
        inp=Path(tmp)/'keys'
        stats=Path(tmp)/'ticks.csv'
        img=Path(tmp)/'final'
        inp.write_text(actions)
        pressure=host_pressure.sample()
        result=cli(ep,'observe',sid,'--inputs',inp,'--separate-input','--ticks',str(ticks),
                   '--interval-ms','16','--paced','--timings',stats,'--out',img,timeout=90)
        pressure=host_pressure.elapsed(pressure)
        require(result['resets']==1,'unexpected baseline')
        print('observed',result['frames'],result['bytes'],'responses',app.queue.qsize(),flush=True)
        app.responses(steps)
        with stats.open() as f:
            rows=[{k:int(v) for k,v in r.items()} for r in csv.DictReader(f)]
        require(len(rows)==ticks and state(home)[2:]==(0,0),'incomplete trace or stuck input')
        # Ignore the panel clock and outside of the layout for this settled check.
        final=img.read_bytes()
        source_pixels=screen(xenv(home))
        require(len(final)==len(source_pixels)==WIDTH*HEIGHT*4,'screen size')
        mismatch=0
        for y in range(200,610):
            lo=(y*WIDTH+340)*4
            hi=lo+730*4
            if final[lo:hi]!=source_pixels[lo:hi]:
                mismatch+=sum(final[k:k+3]!=source_pixels[k:k+3] for k in range(lo,hi,4))
        require(not mismatch,('final canvas differs',mismatch))
        measured = capture_stats.read(stats_file,result['epoch'],rows) if stats_file else None
        # Persist only numeric timing and accounting data. The final framebuffer
        # and the site-specific input file stay in the temporary directory.
        receipt=None
        if stats_file:
            timing=stats_file.with_name(f"client-{result['epoch']}.csv")
            with timing.open('xb') as f:
                f.write(stats.read_bytes())
            receipt=sha(timing)
        return dict(epoch=result['epoch'],frames=result['frames'],actions=len(steps),
                    host_pressure_pct=pressure,slot_spacing=space,client_timing_sha256=receipt,
                    bytes=result['bytes'],copies=result['copies'],resets=result['resets'],
                    final_diff=mismatch,steps=costs(rows,steps,space,measured))


def costs(rows,steps,space,measured):
    result=[]
    for i,label in enumerate(steps):
        seq=rows[15+i*space:15+(i+1)*space]
        result.append(dict(action=label,**{k:sum(r[k] for r in seq)
                         for k in ('updated','bytes','copied','patched','restored')}))
        if measured:
            result[-1]['producer'] = capture_stats.totals(measured[15+i*space:15+(i+1)*space])
    return result


PROBE=BUILD/'eda_probe'
SYMBOLS={'right':'r','left':'l','up':'u','down':'d','in':'i','out':'o','detail':'z',
         'medium':'m','maximum':'v','pick':'j','extend':'k','clear':'h',
         'fit':'f','toggle':'t','refresh':'R','expand':'e','collapse':'c'}


def pixel_checks(home,app,env,pos,config):
    local=xenv(home)
    fixture=dict(env,XB_EDA_DISPLAY=local['DISPLAY'],XB_EDA_GUARD=local['XB_TEST_DISPLAY'],
                 XB_EDA_AUTHORITY=local['XAUTHORITY'],XB_EDA_ACTIVE='1')
    pressure=host_pressure.sample()
    with process([PROBE,*map(str,pos)],env=fixture,stdin=sp.PIPE,
                 stdout=sp.PIPE,bufsize=0) as probe:
        require(line(probe)==b'ready','probe unavailable')
        direct=env['DISPLAY']==local['DISPLAY']
        series,motion=measure_probe(probe,app,config,direct)
        probe.stdin.close()
        require(probe.wait(timeout=5)==0,'probe exit')
    require(state(home)[2:]==(0,0),'input remained held')
    return series,motion,host_pressure.elapsed(pressure)


def measure_probe(probe,app,config,direct,observer=None):
    series=[]
    motion=[]
    time.sleep(1.0)
    for j in range(config.blocks):
        # Start from fit with all layers, then exercise the hierarchy and
        # complete one closed loop of navigation before the next block.
        actions=['collapse',*sequence(config.detail)]
        if config.compare_resolution:
            actions[2:2]=['medium','maximum']
        selection=getattr(config,'selection',False)
        if selection:
            if getattr(config,'selection_only',False):
                actions=['collapse','expand',*eda_selection.ACTIONS]
            else:
                eda_selection.insert(actions)
            start=actions.index('pick')
        for i,label in enumerate(actions):
            if selection and label=='pick':
                probe.stdin.write(b'Z')
                require(eda_motion.remember(probe)==1,'selection baseline')
            op=SYMBOLS[label]
            probe.stdin.write(op.encode())
            try:
                app.responses([label])
            except Exception:
                print('probe state',probe.poll(),label,flush=True)
                raise
            probe.stdin.write(b'.')
            values=line(probe,14).decode().split()
            require(len(values)==8 and values[0]==op,('probe',label,probe.poll(),values))
            keys=['inner_first_us','first_us','inner_last_us','last_us',
                  'max_sample_gap_us','changed_pixels','samples']
            rec=dict(zip(keys,map(int,values[1:]),strict=True),action=label,block=j+1)
            require(rec['samples']>1,'insufficient samples')
            print('visible',j+1,label,rec['first_us'],rec['last_us'],rec['changed_pixels'],flush=True)
            if label in ('in','out','left','right','up','down','fit','expand','detail') or (
                    config.detail and label in ('toggle','medium','maximum')):
                require(rec['changed_pixels']>=256 and rec['first_us'] and
                        rec['inner_first_us'],('no visible result',label))
            if observer:
                observer.match()
            if selection:
                rec['selected']=app.selection
                if i-start in (0,1,4,5,6):
                    rec['selection_ref']=eda_motion.remember(probe)
                    print('selection',j+1,label,app.selection,rec['selection_ref'],flush=True)
            series.append(rec)
        if selection:
            eda_selection.check(series[-len(actions):])
            probe.stdin.write(b'Z')
    if config.motion:
        def settle(label):
            op=SYMBOLS[label]
            probe.stdin.write(op.encode())
            app.responses([label])
            probe.stdin.write(b'.')
            values=line(probe,14).decode().split()
            require(len(values)==8 and values[0]==op and int(values[-1])>1,
                    ('calibration',label))
            if observer:
                observer.match()
        motion=eda_motion.sequence(probe,app,config,SYMBOLS,settle,
                                   direct,observer)
    return series,motion


def match_screen(env,home,pos=None):
    # All checks stay in memory. A panel clock tick may race the reads.
    for i in range(50):
        desktop=screen(xenv(home))
        image=screen(env)
        hit=locate(image,desktop)
        if hit and (pos is None or pos==hit):
            x,y=hit
            if all(desktop[r*WIDTH*4:(r+1)*WIDTH*4]==image[
                    ((y+r)*OUTER_WIDTH+x)*4:((y+r)*OUTER_WIDTH+x+WIDTH)*4]
                   for r in range(HEIGHT)):
                return hit
        time.sleep(.1)
    raise RuntimeError('unsettled or unequal 1:1 viewer')


def measure_viewer(work,home,app,env,ep,sid,native,route,config):
    with tempfile.TemporaryDirectory(dir=work) as run:
        log=Path(run)/'times.csv'
        args=[BIN/'xb-viewer.exe',*ep,'--open',sid,'--window',str(config.depth),
              '--presentation-log',log]
        command=[WINE]+[winpath(a) if isinstance(a,Path) else a for a in args]
        env=dict(env,XBRIDGE_PAINT=config.paint)
        with process(command,env=env,stdout=sp.DEVNULL) as viewer:
            deadline=time.monotonic()+45
            while not cli(native,'info',sid)['busy']:
                require(viewer.poll() is None and time.monotonic()<deadline,'viewer attach failed')
                time.sleep(.1)
            pos=match_screen(env,home)
            print('attached viewer',route,'initial pixels match',flush=True)
            series,motion,pressure=pixel_checks(home,app,env,pos,config)
            require(viewer.poll() is None,'viewer closed')
            match_screen(env,home,pos)
            send(env,'k 64 1\nk 70 1\nk 70 0\nk 64 0\n')
            require(viewer.wait(timeout=10)==0,'viewer detach failed')
        wait_detach(native,sid)
        with log.open() as f:
            timings=list(csv.DictReader(f))
        frames=[int(r['frame']) for r in timings if r['event']=='frame']
        require(frames and frames==list(range(1,len(frames)+1)),'non-contiguous viewer frames')
        return dict(route=route,epoch=cli(native,'info',sid)['epoch'],steps=series,motion=motion,
                    host_pressure_pct=pressure,frames=len(frames),draws=sum(r['event']=='paint' for r in timings),
                    screen_checks=2,final_diff=0,depth=config.depth,paint=config.paint)


def run(work,out,config):
    certificates(work)
    profiles=work/'profiles'
    profiles.mkdir(mode=0o700)
    args=source(profiles,pixels=config.mode=='pixels',audit=config.audit)
    if config.mode=='pixmaps':
        args+=['--pixmaps']
    if config.mode in ('delta','xeda'):
        args+=['--'+config.mode]
    if config.scroll:
        args+=['--scroll']
    if config.mode=='optimized':
        args+=['--pixmaps','--masks','--raster','--xeda','--delta']
    if config.adaptive:
        args+=['--adaptive-window']
    if config.wake:
        args+=['--idle-wake']
    stats_file=out/'capture.csv' if config.capture_stats else None
    if stats_file:
        args+=['--capture-stats',stats_file]
    xvfb=Path(args[1])
    result=dict(mode=config.mode,scroll=config.scroll,audit=config.audit,wake=config.wake,
                adaptive=config.adaptive,detail=config.detail,
                size=[WIDTH,HEIGHT],linux=[],visible=[],complete=False,
                programs={p.name:sha(p) for p in (CLIENT,SERVER,xvfb,CODE/'check'/'main.il',
                                                   CODE/'layout.il',CODE/'site.py',CODE/'start.il')})
    if config.single_viewer:
        result.update(single_viewer=True,blocks=1,viewer_route=config.routes[0],
                      source_input=False,direct=[],direct_motion=[])
    def save():
        (out/'report.json').write_text(json.dumps(result,indent=2)+'\n')
    save()
    with ExitStack() as forwarding,service(work,source=args) as (socket,port),ssh_pair(work,socket):
        native=tls(work,port)
        sid=cli(native,'create','Isolated layout')['id']
        home=profiles/sid
        xid=terminal(desktop_ready(home))[0]
        with application(config,home,forwarding) as app:
            result.update(manager=app.manager,manager_selected=app.manager_selected,readonly=app.readonly,
                          resolution=app.display[0],filter_px=app.display[1],
                          highest_pr=bool(app.display[2]),comparison=config.compare_resolution)
            # Keep the same SSH -Y application topology, but omit CLI
            # playback in a fresh, single-trajectory viewer comparison.
            for route in ([] if config.single_viewer else config.routes):
                ep=native if route=='tls' else portable(work,route=='jump')
                rec=measure_cli(work,home,app,ep,sid,sequence(config.detail),stats_file=stats_file)
                wait_detach(native,sid)
                rec.update(route=route)
                result['linux'].append(rec)
                print('checked',route,len(rec['steps']),'operations',flush=True)
                save()
            if config.visible:
                result['programs'].update({p.name:sha(p) for p in [PROBE,BIN/'xb-viewer.exe']})
                result['motion_intervals_ms']=config.motion
                result['motion_count']=config.motion_count
                result['motion_zoom']=config.motion_zoom
                if not config.single_viewer:
                    result['direct'],result['direct_motion'],result['direct_pressure_pct']=pixel_checks(
                        home,app,xenv(home),(0,0),config)
                save()
                with wine_display(work) as env:
                    for route in config.routes:
                        ep=native if route=='tls' else portable(work,route=='jump')
                        rec=measure_viewer(work,home,app,env,ep,sid,native,route,config)
                        result['visible'].append(rec)
                        save()
        require(terminal(windows(home))[0]==xid and app.exit_ok,'session changed')
        last=cli(native,'info',sid)
        cli(native,'terminate',sid,'--epoch',str(last['epoch']))
        require(not cli(native,'list'),'catalogue not empty')
    if stats_file:
        result['capture_sha256']=sha(stats_file)
    result.update(complete=True,inputs_unchanged=True,lingering_x11=app.lingering,exit_ms=app.exit_ms,
                  hierarchy=app.level,manager_closed=app.manager_closed,
                  editors_closed=app.editors_closed,sources_closed=app.sources_closed,exit_after=app.exit_after)
    save()


def reference(work,out,config):
    """The same direct and outer probes without relying on peer frame counters."""
    from peers import pair,standalone
    from eda_report import check_run
    from eda_motion_report import analyze
    programs={p.name:sha(p) for p in [PROBE,CODE/'check'/'main.il',CODE/'layout.il',
                                      CODE/'site.py',CODE/'start.il']}
    report=dict(mode=config.reference,detail=config.detail,complete=False,programs=programs,
                size=[WIDTH,HEIGHT],linux=[],visible=[],audit=False,comparison=config.compare_resolution,
                motion_intervals_ms=config.motion,motion_count=config.motion_count,motion_zoom=config.motion_zoom)
    # Shut down the whole test desktop before waiting on the SSH forwarding socket.
    with ExitStack() as forwarding,ExitStack() as desktop:
        if config.reference=='x11':
            home,info=desktop.enter_context(standalone(work))
        else:
            home,outer,pos,client,info=desktop.enter_context(
                pair(work,out,config.reference,private=True))
        xid=terminal(windows(home))[0]
        with application(config,home,forwarding) as app:
            report.update(manager=app.manager,manager_selected=app.manager_selected,readonly=app.readonly,
                          resolution=app.display[0],filter_px=app.display[1],
                          highest_pr=bool(app.display[2]))
            report['direct'],report['direct_motion'],report['direct_pressure_pct']=pixel_checks(home,app,xenv(home),(0,0),config)
            if config.repeat_direct:
                steps,motion,pressure=pixel_checks(home,app,xenv(home),(0,0),config)
                report['repeat_direct']=dict(steps=steps,motion=motion,pressure_pct=pressure)
            if config.reference!='x11':
                match_screen(outer,home,pos)
                series,motion,pressure=pixel_checks(home,app,outer,pos,config)
                match_screen(outer,home,pos)
                require(client.poll() is None,'reference viewer closed')
                report['visible'].append(dict(route=config.reference,steps=series,motion=motion,
                                              screen_checks=2,final_diff=0,host_pressure_pct=pressure))
        require(terminal(windows(home))[0]==xid and app.exit_ok,'session changed')
    report.update(complete=True,inputs_unchanged=True,lingering_x11=app.lingering,exit_ms=app.exit_ms,
                  hierarchy=app.level,reference=info,manager_closed=app.manager_closed,
                  editors_closed=app.editors_closed,sources_closed=app.sources_closed,exit_after=app.exit_after)
    check_run(report)
    analyze(report)
    (out/'report.json').write_text(json.dumps(report,indent=2)+'\n')


def main():
    p=argparse.ArgumentParser()
    p.add_argument('--reference',choices=['tiger','xpra','x11'],
                   help='isolated loopback peer, or unmodified Xvfb without any viewer for x11')
    for name in ('host','site','lib','cell','tech','layer'):
        p.add_argument('--'+name,required=True)
    p.add_argument('--mode',choices=['default','pixels','pixmaps','delta','xeda','optimized'],default='default')
    p.add_argument('--routes',nargs='+',choices=['tls','ssh','jump'],default=['tls'])
    p.add_argument('--visible',action='store_true')
    p.add_argument('--single-viewer',action='store_true',
                   help='start a fresh editor for one Win32 route with no earlier input pass')
    p.add_argument('--repeat-direct',action='store_true',
                   help='repeat all operations in the same unmodified X11 application')
    p.add_argument('--detail',action='store_true',help='test the generated XBridgeStress close-up')
    p.add_argument('--motion',nargs='+',type=int,default=[],metavar='MS',
                   help='closed loops with this many ms between physical inputs')
    p.add_argument('--motion-count',type=int,default=24)
    p.add_argument('--motion-zoom',choices=['wheel','keys'],default='wheel',
                   help='dedicated F2/F3 control for bursts only, keep individual wheel checks')
    p.add_argument('--compare-resolution',action='store_true',
                   help='switch Medium and Very High at the same fully expanded view')
    p.add_argument('--blocks',type=int,choices=range(1,11),default=1)
    p.add_argument('--depth',type=int,choices=range(1,9),default=1)
    p.add_argument('--paint',choices=['full','dirty'],default='full')
    p.add_argument('--manager',action='store_true')
    p.add_argument('--audit',action='store_true')
    p.add_argument('--wake',action='store_true')
    p.add_argument('--scroll',action='store_true')
    p.add_argument('--adaptive',action='store_true')
    p.add_argument('--capture-stats',action='store_true',help='verify local producer counters per CLI tick')
    config=p.parse_args()
    require(not config.single_viewer or (config.visible and not config.reference and
            not config.repeat_direct and len(config.routes)==config.blocks==1),
            'single-viewer requires one visible X-Bridge route and one block')
    require(not config.repeat_direct or config.reference=='x11','repeat-direct requires --reference x11')
    if config.reference:
        require(config.visible and config.routes==['tls'] and config.mode=='default' and
                config.depth==1 and config.paint=='full' and not any((config.audit,config.wake,
                config.scroll,config.capture_stats,config.adaptive)), 'use --reference with --visible and no X-Bridge flags')
    require(not config.scroll or config.mode!='pixels','scroll with pixels')
    require(not config.motion or (config.visible and len(set(config.motion))==len(config.motion)
            and all(12<=v<=200 for v in config.motion) and 4<=config.motion_count<=128 and
            config.motion_count%4==0),'motion requires --visible, 12..200 ms intervals and 4n inputs')
    require(not config.detail or config.cell=='XBridgeStress','detail needs XBridgeStress')
    require(not config.compare_resolution or config.visible,'resolution comparison needs --visible')
    require(re.fullmatch('[A-Za-z0-9][A-Za-z0-9_.-]*',config.host),'invalid SSH host alias')
    out=Path(tempfile.mkdtemp(dir=BUILD,prefix='eda-results-'))
    print('output',out,flush=True)
    with on_termination(),tempfile.TemporaryDirectory(dir=BUILD,prefix='eda-home-') as tmp:
        (reference if config.reference else run)(Path(tmp),out,config)
    print('complete',flush=True)


if __name__=='__main__':
    main()
