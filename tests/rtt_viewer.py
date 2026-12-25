#!/usr/bin/env python3
"""Detect visible ticker changes on an isolated Wine X server. Uses neither
the Rust client's frame count nor a remote frame ACK as the display oracle.
"""
import argparse
import netem
import host_pressure
import csv
import functools
import json
from pathlib import Path
import select
import subprocess as sp
import tempfile
import time

from bandwidth import DelaySteps,PathSteps,SharedLink
from capture import BUILD,process,on_termination,sha
from desktop import desktop_ready,source,state,terminal,windows,xenv
from drag import cpu
from files import wait_detach
from links import CLIENT,SERVER,BIN_DIR,certificates,cli,require,service,ssh_pair,tls
from rtt import Delayed,TICKER,align
from rtt_report import numeric
from slow_link import endpoint
from viewer import compare,send
from wine import BIN,WINE,wine_display,winpath


def measure(base,env,home,pos,viewer,config):
    warm=config.warm
    seconds=config.seconds
    source_env=dict(xenv(home),XB_TEST_PERIOD_US=str(config.tick_us))
    calibration={}
    if config.align_us is not None:
        source_env['XB_TEST_ALIGN']='1'
        trace=base.parent/'capture.csv'
        position=trace.stat().st_size
    started=time.monotonic()
    with base.with_suffix('.tx').open('x') as tx,base.with_suffix('.rx').open('x') as rx, \
            process([TICKER,'--hold-after',str(warm+seconds+1)],
                    env=source_env,stdin=sp.PIPE,stdout=tx,stderr=sp.PIPE) as app:
        if config.align_us is not None:
            calibration['target_us']=align(app,trace,position,int(base.name),config.align_us)
        remaining=started+warm-time.monotonic()
        require(remaining>0,'ticker warmup overrun')
        time.sleep(remaining)
        require(viewer.poll() is None and app.poll() is None,'early exit')
        x,y=pos
        start=cpu(viewer.pid)
        result=sp.run([BUILD/'marker_probe',str(x+222),str(y+172),str(seconds)],
                      env=env,stdout=rx,timeout=seconds+8)
        used=round(cpu(viewer.pid)-start,3)
        require(not result.returncode,('outer sample failed',result.returncode))
        require(select.select([app.stderr],[],[],6)[0],'ticker did not reach hold')
        marker=app.stderr.readline().strip().split()
        require(len(marker)==2 and marker[0]==b'held',marker)
        require(compare(env,home)==pos,'final viewport shifted')
        return dict(client_ms=used,final_marker=int(marker[1]),final_diff=0,**calibration)


def measure_clicks(base,env,home,pos,viewer,config,cut):
    """Click a separate target while the original ticker keeps running."""
    clock=BUILD/'turn_clock'
    with base.with_suffix('.press').open('x') as tx, base.with_suffix('.click').open('x') as rx, \
            process([clock,'target'],env=xenv(home),stdout=tx,stderr=sp.PIPE) as app:
        require(select.select([app.stderr],[],[],1)[0] and app.stderr.readline()==b'ready\n',
                'button target did not map')
        x,y=pos
        command=[clock,'probe',str(x+940),str(y+180),'1']
        with process(command,env=dict(env,XB_BRIDGE_TEST_CUT=str(cut)),stdout=rx) as probe:
            result=measure(base,env,home,pos,viewer,config)
            require(probe.wait(timeout=1)==0 and app.poll() is None,'button probe failed')
    presses=numeric(base.with_suffix('.press'))
    clicks=numeric(base.with_suffix('.click'))
    result.update(check_clicks(presses,clicks,cut))
    return result


def check_clicks(presses,clicks,cut):
    require(len(presses)==5 and len(clicks)==4 and presses[0]['seq']==0,'missing button event')
    fields={}
    for i,(a,b,offset) in enumerate(zip(presses[1:],clicks,(-1500,0,500,1500),strict=True),1):
        require(a['seq']==b['seq']==i and a['button']==b['button']==1,'button event order')
        start=b['sent_us']
        require(cut+offset*1000<=start<=a['received_us']<=a['submitted_us']<=b['seen_us']
                and a['submitted_us']<=a['synced_us']<=a['released_us']
                and start<=b['flushed_us']<=b['seen_us'] and start<=b['previous_us']<=b['seen_us'],
                'button timestamps')
        fields[f'click_{i}_late_us']=start-cut-offset*1000
        fields[f'click_{i}_input_us']=a['received_us']-start
        fields[f'click_{i}_visible_us']=b['seen_us']-start
    return fields


def trial(work,out,env,config,port,sid,epoch,route,rtt,depth,block,extra,measure_fn=measure,relay_type=Delayed):
    native=tls(work,port)
    home=work/'profiles'/sid
    record=dict(epoch=epoch,route=route,rtt_ms=rtt,depth=depth,pair=block,paint=extra)
    if getattr(config,'netem',False):
        relay_type=netem.relay(config)
    relay=functools.partial(relay_type,rtt_ms=rtt)
    base=out/f'{epoch:04d}'
    with endpoint(work,route,port,relay=relay) as (link,ep):
        args=[BIN/'xb-viewer.exe',*ep,'--open',sid,'--window',str(depth),
              '--presentation-log',base.with_suffix('.log')]
        cmd=[WINE]+[winpath(a) if isinstance(a,Path) else a for a in args]
        started=time.monotonic()
        with process(cmd,env=dict(env,XBRIDGE_PAINT=extra),stdout=sp.DEVNULL) as viewer:
            while time.monotonic()-started<45:
                require(viewer.poll() is None,'viewer exited before attach')
                if link.failed:
                    raise link.failed
                if cli(native,'info',sid)['busy']:
                    break
                time.sleep(.1)
            else:
                raise RuntimeError('controller timeout')
            require(link.connected_at is not None,'missing relay')
            pos=compare(env,home)
            record['startup_ms']=round(1000*(time.monotonic()-started),2)
            pressure=host_pressure.sample()
            steps=getattr(config,'switch_mbps',None) or getattr(config,'switch_rtt',None)
            if steps:
                origin=time.monotonic_ns()//1000+config.warm*1000000
                shape={}
                if getattr(config,'pulse_ms',None):
                    shape=dict(pulse_ms=config.pulse_ms,pulse_period_ms=config.pulse_period_ms)
                link.vary(origin,config.seconds//(1+len(steps)),steps,**shape)
                record['switch_origin_us']=origin
            if getattr(config,'return_clicks',False):
                cut=origin+config.seconds*1000000//(1+len(steps))*len(steps)
                record.update(measure_clicks(base,env,home,pos,viewer,config,cut))
            else:
                record.update(measure_fn(base,env,home,pos,viewer,config))
            record['host_pressure_pct']=host_pressure.elapsed(pressure)
            closing=time.monotonic_ns()
            send(env,'k 64 1\nk 70 1\nk 70 0\nk 64 0\n')
            require(viewer.wait(timeout=10)==0,'viewer detach failed')
            record['close_us']=(time.monotonic_ns()-closing)//1000
    record.update(link.stats())
    if getattr(config,'return_clicks',False):
        record.update(link.crossing(cut))
    wait_detach(native,sid)
    require(cli(native,'info',sid)['epoch']==epoch and state(home)[2:]==(0,0),'session state')
    return record


def run(work,out,env,config):
    certificates(work)
    profiles=work/'profiles'
    profiles.mkdir(mode=0o700)
    xvfb=BIN_DIR/'Xvfb' if (BIN_DIR/'Xvfb').is_file() else BUILD/'xserver/probe/Xvfb'
    programs=[CLIENT,SERVER,xvfb,TICKER,BUILD/'marker_probe',BIN/'xb-viewer.exe']
    if getattr(config,'return_clicks',False):
        programs.append(BUILD/'turn_clock')
    (out/'sha256.txt').write_text(''.join(f'{sha(p)}  {p.name}\n' for p in programs))
    launch=source(profiles,audit=config.audit)
    if config.capture_stats:
        launch+=['--capture-stats',out/'capture.csv']
    if config.idle_wake:
        launch.append('--idle-wake')
    if config.scroll:
        launch.append('--scroll')
    if config.adaptive:
        launch.append('--adaptive-window')
    relay=functools.partial(SharedLink,mbps=config.mbps,kib=config.queue_kib) if config.mbps else Delayed
    if config.switch_rtt:
        relay=functools.partial(PathSteps,mbps=config.mbps,kib=config.queue_kib,
                                rtt_steps=config.switch_rtt) if config.mbps else DelaySteps
    with service(work,source=launch) as (sock,port),ssh_pair(work,sock):
        native=tls(work,port)
        sid=cli(native,'create','Visible ticker')['id']
        home=profiles/sid
        xid=terminal(desktop_ready(home))[0]
        epoch=0
        with (out/'runs.csv').open('x') as log:
            for block in range(config.blocks):
                cases=[(route,rtt) for route in config.routes for rtt in config.rtt]
                for route,rtt in cases[block%len(cases):]+cases[:block%len(cases)]:
                    order=config.depths[::-1] if (block+cases.index((route,rtt)))%2 else config.depths
                    for depth in order:
                        reverse=(block+cases.index((route,rtt))+config.depths.index(depth))%2
                        for paint in config.paint[::-1] if reverse else config.paint:
                            epoch+=1
                            row=trial(work,out,env,config,port,sid,epoch,route,rtt,depth,block+1,paint,
                                      relay_type=relay)
                            if epoch==1:
                                writer=csv.DictWriter(log,fieldnames=list(row))
                                writer.writeheader()
                            writer.writerow(row)
                            log.flush()
                            print(row,flush=True)
        require(terminal(windows(home))[0]==xid,'different terminal')
        cli(native,'terminate',sid,'--epoch',str(epoch))
        require(not cli(native,'list'),'catalog not empty')


def main():
    p=argparse.ArgumentParser()
    p.add_argument('--routes',choices=['tls','ssh','jump'],nargs='+',default=['tls'])
    p.add_argument('--rtt',type=int,nargs='+',default=[60])
    p.add_argument('--depths',type=int,nargs='+',default=[1,6])
    p.add_argument('--paint',choices=['full','dirty'],nargs='+',default=['full'])
    p.add_argument('--idle-wake',action='store_true')
    netem.options(p)
    p.add_argument('--mbps',type=int,default=0,help='symmetric serialization limit, 0 disables')
    p.add_argument('--queue-kib',type=int,default=64)
    p.add_argument('--switch-mbps',type=int,nargs='+',default=[],
                   help='rates after --mbps, equal phases within --seconds on a single connection')
    p.add_argument('--pulse-ms',type=int,nargs='+',default=[],
                   help='ms serving the first half of each cycle budget, one per --switch-mbps')
    p.add_argument('--pulse-period-ms',type=int,choices=[100,200],default=100,
                   help='modulation cycle (half the period in --pulse-ms gives a uniform rate)')
    p.add_argument('--switch-rtt',type=int,nargs='+',default=[],
                   help='RTT steps after --rtt, one per phase after the initial rate if shaping')
    p.add_argument('--scroll',action='store_true')
    p.add_argument('--return-clicks',action='store_true',
                   help='time four synthetic clicks around the final RTT and bandwidth switch')
    p.add_argument('--adaptive',action='store_true')
    p.add_argument('--capture-stats',action='store_true')
    p.add_argument('--tick-us',type=int,default=16000,
                   help='producer period in microseconds. Use 16050 for a slow phase sweep')
    p.add_argument('--align-us',type=int,
                   help='one phase adjustment during warmup relative to server publication')
    p.add_argument('--seconds',type=int,default=4)
    p.add_argument('--warm',type=int,default=1)
    p.add_argument('--blocks',type=int,default=1)
    p.add_argument('--audit',action='store_true')
    args=p.parse_args()
    require((args.mbps==0 or 2<=args.mbps<=200) and 4<=args.queue_kib<=1024,'link settings')
    require(not args.switch_rtt or (not args.seconds%(1+len(args.switch_rtt))
            and args.seconds//(1+len(args.switch_rtt))>=4 and all(0<=v<=300 for v in args.switch_rtt)
            and (not args.mbps or len(args.switch_rtt)==len(args.switch_mbps))),
            'RTT switching requires equal phases of at least 4 s and one RTT per rate change')
    require(not args.switch_mbps or (args.mbps and not args.seconds%(len(args.switch_mbps)+1) and
            args.seconds//(1+len(args.switch_mbps))>=4 and all(2<=i<=200 for i in args.switch_mbps)),
            'switches require an initial rate and equal phases of at least 4 s')
    require((not args.pulse_ms and args.pulse_period_ms==100) or
            (args.pulse_ms and len(args.pulse_ms)==len(args.switch_mbps) and
             all(0<n<args.pulse_period_ms for n in args.pulse_ms)),
            'need a duration inside the pulse period for every rate switch')
    require(not args.return_clicks or (args.switch_rtt and args.switch_mbps and args.warm>=2
            and (BUILD/'turn_clock').is_file()),
            'return clicks require RTT and bandwidth switches, --warm >=2 and make build/turn_clock')
    require(args.align_us is None or (args.capture_stats and args.tick_us==16000 and
            args.warm>=2 and min(args.depths)>1 and -8000<=args.align_us<8000),
            'alignment needs --capture-stats, --tick-us 16000, --warm >=2 and an open window')
    require(8000<=args.tick_us<=100000 and 1<=args.warm<=30 and 1<=args.seconds<=120 and 1<=args.blocks<=20 and
            all(1<=n<=8 for n in args.depths) and all(0<=r<=300 for r in args.rtt),'options')
    for axis in [args.routes,args.rtt,args.depths,args.paint]:
        require(len(axis)==len(set(axis)),'repeated axis value')
    netem.prepare(args)
    out=Path(tempfile.mkdtemp(prefix='visible-',dir=BUILD))
    print('output',out,flush=True)
    (out/'options.json').write_text(json.dumps(vars(args),indent=2)+'\n')
    with on_termination(),tempfile.TemporaryDirectory(dir=BUILD,prefix='visible-home-') as tmp:
        work=Path(tmp)
        with wine_display(work) as env:
            run(work,out,env,args)
    print('complete',flush=True)


if __name__=='__main__':
    main()
