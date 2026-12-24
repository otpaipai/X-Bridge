"""Local-clock and image checks for an X-Bridge desktop on another host."""
from contextlib import ExitStack,contextmanager
import csv
import hashlib
from pathlib import Path
import subprocess as sp
import time

import eda
import eda_motion
from capture import BUILD,process,sha
from files import wait_detach
from grab import line
from links import cli,require
from paint_viewer import region
from viewer import OUTER_WIDTH,screen,send
from wine import BIN,WINE,wine_display,winpath


class Observer:
    """Only compare stable pixels across machines, never absolute clocks."""
    def __init__(self,lab,env,pos,remote_probe):
        self.lab=lab
        self.env=env
        self.pos=pos
        self.remote_probe=remote_probe
        self.checks=[0,0]

    def match(self,full=False):
        index=0 if full else 1
        x,y=self.pos
        area=(x,y,1280,800) if full else (x+340,y+200,730,410)
        deadline=time.monotonic()+6
        while time.monotonic()<deadline:
            expected=self.lab.request('image')[index]
            pixels=region(screen(self.env),OUTER_WIDTH,*area)
            if hashlib.sha256(pixels).hexdigest()==expected:
                self.checks[index]+=1
                return
            time.sleep(.08)
        raise RuntimeError('unsettled or unequal remote image')

    def forget(self):
        self.remote_probe.stdin.write(b'Z')

    def calibrate(self,expected):
        require(eda_motion.remember(self.remote_probe)==expected,'different reference ordering')

    def arm(self):
        self.remote_probe.stdin.write(b'W')
        require(line(self.remote_probe)==b'armed','remote input probe')

    def delivery(self,codes):
        self.remote_probe.stdin.write(b'.')
        counts,stamps=eda_motion.check_delivery(self.remote_probe,True,codes)
        return counts['received'],stamps['received'],eda_motion.read_trace(self.remote_probe,'server')


@contextmanager
def remote_eye(command):
    with process(command,stdin=sp.PIPE,stdout=sp.PIPE,bufsize=0) as probe:
        # The SSH login shell may print a site banner before the test starts.
        for _ in range(60):
            text=line(probe,25)
            if text==b'ready':
                break
            require(probe.poll() is None,'could not start remote probe')
        else:
            raise RuntimeError('missing probe header')
        yield probe
        probe.stdin.close()
        require(probe.wait(timeout=12)==0,'remote probe failed to exit')


def position(env):
    command=[WINE,winpath(BUILD/'view_control.exe')]
    with process(command,env=env,stdin=sp.PIPE,stdout=sp.PIPE,bufsize=0) as tool:
        require(line(tool,12)==b'ready','viewer geometry fixture')
        tool.stdin.write(b'p')
        x,y,w,h,left,top,icon=map(int,line(tool).split())
        require((w,h,left,top,icon)==(1280,800,0,0,0),'non-native viewer geometry')
        tool.stdin.write(b'q')
        require(tool.wait(timeout=6)==0,'geometry exit')
        return x,y


def client(work,config,lab,ep,sid,app=None,probe=None,finish=None):
    log=work/'paint.csv'
    args=[BIN/'xb-viewer.exe',*ep,'--open',sid,'--window',str(config.depth),
          '--presentation-log',log]
    cmd=[WINE]+[winpath(a) if isinstance(a,Path) else a for a in args]
    series=[]
    motion=[]
    idle_us=0
    exit_failure=None
    with wine_display(work,work/'private-wine.log') as env:
        env.update(XBRIDGE_PAINT=config.paint,XBRIDGE_PAINT_TEST='layout')
        with process(cmd,env=env,stdout=sp.DEVNULL) as viewer:
            deadline=time.monotonic()+45
            while not cli(ep,'info',sid)['busy']:
                require(viewer.poll() is None and time.monotonic()<deadline,'viewer attach failed')
                time.sleep(.12)
            time.sleep(1)
            pos=position(env)
            observer=Observer(lab,env,pos,probe)
            observer.match(full=True)
            print('remote desktop and local viewer identical',flush=True)
            if config.source_input:
                # Change only the input path. Timings here stay entirely on
                # the server. The outer observer still checks settled pixels.
                series,motion=eda.measure_probe(probe,app,config,True,observer)
                require(lab.request('held')==[0,0],'source control input')
            elif app is not None:
                # Both Win32 input and visible changes are timed on this host.
                # A second probe on the server checks raw ordering independently.
                fixture=dict(env,XB_EDA_DISPLAY=env['DISPLAY'],XB_EDA_GUARD=env['XB_TEST_DISPLAY'],
                             XB_EDA_AUTHORITY=env['XAUTHORITY'],XB_EDA_ACTIVE='1',XB_EDA_WINE_ONLY='1')
                with process([eda.PROBE,*map(str,pos)],env=fixture,
                             stdin=sp.PIPE,stdout=sp.PIPE,bufsize=0) as eye:
                    require(line(eye)==b'ready','outer probe')
                    series,motion=eda.measure_probe(eye,app,config,True,observer)
                    eye.stdin.close()
                    require(eye.wait(timeout=5)==0,'outer probe exit')
                for row in series:
                    del row['inner_first_us'],row['inner_last_us']
                for row in motion:
                    row['viewer']=row.pop('source')
            observer.match(full=True)
            if finish is not None:
                # This is the usual interactive exit order. Keep the same
                # controller and verify the desktop after the application exits.
                require(viewer.poll() is None and cli(ep,'info',sid)['busy'],'viewer before exit')
                if config.exit_idle_ms:
                    start=time.monotonic_ns()
                    time.sleep(config.exit_idle_ms/1000)
                    idle_us=(time.monotonic_ns()-start)//1000
                    print('pre-exit idle us',idle_us,flush=True)
                try:
                    finish()
                except RuntimeError as exc:
                    # The application and viewer are different processes.
                    # Still verify the recovered XFCE desktop and detach the
                    # viewer normally before propagating a failed native exit.
                    if app.exit_ms is None or app.exit_ok:
                        raise
                    exit_failure=exc
                    print('application exit failed, checking surviving viewer',flush=True)
                require(viewer.poll() is None and cli(ep,'info',sid)['busy'],
                        'viewer during application exit')
                observer.match(full=True)
                print('desktop after application exit identical',flush=True)
            send(env,'k 64 1\nk 70 1\nk 70 0\nk 64 0\n')
            require(viewer.wait(timeout=15)==0,'viewer detach failed')
        wait_detach(ep,sid)
    if exit_failure is not None:
        require(lab.request('held')==[0,0],'input remained held after application failure')
        print('viewer detached after application failure',flush=True)
        raise exit_failure
    if finish is not None:
        require(app.exit_ok,'missing application exit')
    with log.open() as f:
        timings=list(csv.DictReader(f))
    frames=[int(r['frame']) for r in timings if r['event']=='frame']
    require(frames and frames==list(range(1,len(frames)+1)),'non-contiguous viewer frames')
    return dict(steps=series,motion=motion,exit_idle_us=idle_us,frames=len(frames),depth=config.depth,paint=config.paint,
                draws=sum(r['event']=='paint' for r in timings),full_checks=observer.checks[0],
                area_checks=observer.checks[1],epoch=cli(ep,'info',sid)['epoch'])


@contextmanager
def window_audit(lab,config,report):
    # Allow the panel and desktop to map after XFCE first creates their
    # windows. Record the managed set only after it stops changing.
    baseline=lab.request('managed')
    stable=0
    for _ in range(24):
        time.sleep(.25)
        found=lab.request('managed')
        stable=stable+1 if found['clients']==baseline['clients'] else 0
        baseline=found
        if stable>=8:
            break
    require(stable>=8,'unstable initial desktop')
    print('managed baseline',baseline['classes'],flush=True)
    require(baseline['clients'] and not baseline['manager'],'unexpected initial manager')
    before=set(baseline['clients'])
    report['windows']=dict(baseline=len(before))

    last=None

    def snapshot():
        nonlocal last
        current=lab.request('managed')
        if last!=current['classes']:
            print('managed snapshot',current['classes'],'title hits',current['tree_hits'],flush=True)
            last=current['classes']
        ids=set(current['clients'])
        values=dict(opened=len(ids-before),missing=len(before-ids),
                    manager=current['manager'],titles=current['titles'])
        return values

    def audit():
        report['windows']['running']=snapshot()
        print('managed running',report['windows']['running'],flush=True)

    try:
        yield audit
    finally:
        deadline=time.monotonic()+6
        while True:
            end=snapshot()
            if not any(end.values()) or time.monotonic()>=deadline:
                break
            time.sleep(.1)
        report['windows']['after']=end
        print('managed after',end,flush=True)
    require(not any(end.values()),'desktop not restored')


def test_layout(work,config,lab,ep,sid,report,remote):
    command=remote(config.host,lab.root,sid,'application')
    require(sha(eda.CODE/'site.py')==lab.files['site.py'],'site driver changed')
    report.update(detail=config.detail,selection=config.selection,
                  single_viewer=config.single_viewer,selection_only=config.selection_only,xshm_allowed=config.xshm,
                  concurrent_server=bool(config.visible and config.motion and not config.source_input),motion_intervals_ms=config.motion,
                  motion_count=config.motion_count,motion_zoom=config.motion_zoom,
                  blocks=config.blocks,comparison=config.compare_resolution,
                  exit_attached=config.exit_attached,source_input=config.source_input,
                  exit_idle_ms=config.exit_idle_ms)
    report['local'].update({p.name:sha(p) for p in [eda.CODE/'layout.il',eda.CODE/'start.il',
                                                   eda.CODE/'check'/'main.il',eda.PROBE]})
    with window_audit(lab,config,report) as audit,ExitStack() as forwarding,ExitStack() as application:
        def manager():
            current=lab.request('managed')
            state=(current['classes'],current['tree_hits'])
            if getattr(manager,'last',None)!=state:
                print('managed startup',*state,flush=True)
                manager.last=state
            return current['manager']==1
        app=application.enter_context(eda.application(
            config,None,forwarding,onsite=command,manager_seen=manager))
        application.callback(audit)
        probe=application.enter_context(remote_eye(remote(config.host,lab.root,sid,'probe')))
        # Keep the independent server observer even for a single viewer-driven
        # pass. Do not warm the application with another copy of the trajectory.
        if config.single_viewer:
            report['direct'],report['direct_motion']=[],[]
        else:
            report['direct'],report['direct_motion']=eda.measure_probe(probe,app,config,True)
        require(lab.request('held')==[0,0],'direct probe left input held')
        if config.repeat_direct:
            steps,bursts=eda.measure_probe(probe,app,config,True)
            report['repeat_direct']=dict(steps=steps,motion=bursts)
            require(lab.request('held')==[0,0],'repeated direct probe left input held')
        if config.visible:
            finish=application.close if config.exit_attached else None
            report['visible']=client(work,config,lab,ep,sid,app,probe,finish)
        require(app.level==31 and app.readonly and app.display==('VeryHigh',0.,1),
                'layout status')
        require(app.manager==config.manager,'unexpected manager observation')
    require(not app.lingering and app.exit_ok,'site process exit')
    report.update(ciw_closes_editors=config.ciw_closes_editors,editors_open=app.editors_open,
                  manager_request=config.manager,manager=app.manager,readonly=app.readonly,
                  manager_selected=app.manager_selected,exit_ms=app.exit_ms,
                  display=app.display,hierarchy=app.level,
                  manager_closed=app.manager_closed,editors_closed=app.editors_closed,
                  sources_closed=app.sources_closed,exit_after=app.exit_after,inputs_unchanged=True)
