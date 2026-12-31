#!/usr/bin/env python3
"""Real Wine transfers and marker clicks sharing a rate-limited loopback link.
The producer observes the button release and checks alternating Shift states.
"""
import argparse
import csv
import functools
import json
from pathlib import Path
import random
import tempfile
import time

from bandwidth import SharedLink
from capture import BUILD,on_termination,sha
import clicks
from desktop import desktop_ready,source,state,terminal,windows
from exchange_viewer import hot,chord,save_dialog,tree
from launcher import wait_for
from links import BIN_DIR,SERVER,CLIENT,certificates,cli,require,service,ssh_pair,tls
from rtt_viewer import trial
from wine import BIN,wine_display


def progress(dest):
    parts=list(dest.parent.glob('.*.part'))
    require(len(parts)<=1,'unexpected staged files')
    if parts:
        return parts[0].stat().st_size
    return dest.stat().st_size if dest.exists() else 0


def start_transfer(env,work,home,action,size,epoch):
    src=work/f'payload{epoch}.dat'
    if action=='download':
        src=home/'X-Bridge/Outbox'/src.name
    with src.open('xb') as handle:
        rng=random.Random(8191)
        for i in range(0,size,65536):
            handle.write(rng.randbytes(min(size-i,65536)))
    if action=='upload':
        dest=home/'X-Bridge/Inbox'/src.name
        hot(env,'u')
        wait_for(lambda:'Send one file to' in tree(env))
        save_dialog(env,src)
    else:
        dest=work/f'copy{epoch}.dat'
        hot(env,'d')
        wait_for(lambda:'"Viewer Exchange  ·  X-Bridge"' in tree(env))
        time.sleep(.3)
        chord(env,116)
        chord(env,36)
        wait_for(lambda:'Save Outbox file' in tree(env))
        save_dialog(env,dest)
    wait_for(lambda:progress(dest)>=65536)
    return src,dest


def exercise(base,env,home,pos,viewer,config,*,work,action):
    active=action!='idle'
    size=config.mbps*125000*10*config.cycles if active else 0
    start=stop=duration=0
    if active:
        src,dest=start_transfer(env,work,home,action,size,int(base.name))
        start=progress(dest)
        begin=time.monotonic_ns()
    result=clicks.measure(base,dict(env,XB_TEST_SHIFT='1'),home,pos,viewer,config)
    require(state(home)[2:]==(0,0),'held modifier or button')
    if active:
        stop=progress(dest)
        require(0<start<stop<size,('file did not overlap all clicks',start,stop,size))
        wait_for(lambda:dest.exists(),30*config.cycles)
        duration=(time.monotonic_ns()-begin)//1000
        wait_for(lambda:'Transferred' in tree(env))
        require(dest.stat().st_size==size and sha(src)==sha(dest),'transfer contents')
        require(not list(dest.parent.glob('.*.part')),'leftover file')
        src.unlink()
        dest.unlink()
    return dict(result,action=action,file_bytes=size,start_bytes=start,end_bytes=stop,
                remaining_us=duration,matched=int(active),held=0)


def run(work,out,env,config):
    certificates(work)
    profiles=work/'profiles'
    profiles.mkdir(mode=0o700)
    env=dict(env,XBRIDGE_LANG='en')
    launch=source(profiles,audit=config.audit,isolated=True)
    if config.wake:
        launch.append('--idle-wake')
    if config.scroll:
        launch+=['--scroll','--xeda','--pixmaps','--raster','--masks']
    relay=functools.partial(SharedLink,mbps=config.mbps,kib=config.kib)
    programs=[CLIENT,SERVER,launch[1],BIN/'xb-viewer.exe',clicks.CLOCK,BUILD/'wine_input']
    (out/'sha256.txt').write_text(''.join(f'{sha(p)}  {p.name}\n' for p in programs))
    with service(work,source=launch) as (sock,port),ssh_pair(work,sock):
        native=tls(work,port)
        sid=cli(native,'create','Viewer Exchange')['id']
        home=profiles/sid
        xid=terminal(desktop_ready(home))[0]
        epoch=0
        with (out/'runs.csv').open('x') as log:
            for block in range(config.blocks):
                for i,route in enumerate(config.routes):
                    offset=(block+i)%len(config.actions)
                    cases=[]
                    for action in config.actions[offset:]+config.actions[:offset]:
                        rates=[0] if action=='idle' else config.file_mbps
                        for rate in (rates[::-1] if (block+i+config.actions.index(action))%2 else rates):
                            cases.append((action,rate))
                    for action,rate in cases:
                        epoch+=1
                        measure=functools.partial(exercise,work=work,action=action)
                        local=dict(env,XBRIDGE_FILE_MBPS=str(rate))
                        row=trial(work,out,local,config,port,sid,epoch,route,config.rtt,config.depth,
                                  block+1,config.paint,measure_fn=measure,relay_type=relay)
                        row['file_mbps']=rate
                        if epoch==1:
                            writer=csv.DictWriter(log,fieldnames=list(row))
                            writer.writeheader()
                        writer.writerow(row)
                        log.flush()
                        print(row,flush=True)
        require(terminal(windows(home))[0]==xid,'lost original desktop')
        cli(native,'terminate',sid,'--epoch',str(epoch))
        require(not cli(native,'list'),'stale session')


def main():
    p=argparse.ArgumentParser()
    p.add_argument('--routes',nargs='+',choices=['tls','ssh','jump'],default=['tls','ssh','jump'])
    p.add_argument('--actions',nargs='+',choices=['idle','upload','download'],
                   default=['idle','upload','download'])
    p.add_argument('--blocks',type=int,choices=range(1,11),default=1)
    p.add_argument('--cycles',type=int,choices=range(1,5),default=1)
    p.add_argument('--mbps',type=int,choices=range(2,33),default=8)
    p.add_argument('--file-mbps',type=int,nargs='+',default=[0],help='maximum file payload rate, 0 for unlimited')
    p.add_argument('--kib',type=int,choices=(8,16,32,64,128),default=64)
    p.add_argument('--rtt',type=int,choices=range(0,101),default=60)
    p.add_argument('--depth',type=int,choices=range(1,9),default=6)
    p.add_argument('--paint',choices=('full','dirty'),default='dirty')
    p.add_argument('--audit',action='store_true')
    p.add_argument('--wake',action='store_true')
    p.add_argument('--scroll',action='store_true')
    args=p.parse_args()
    require(all(v==0 or args.mbps<=v*2<=args.mbps*2 for v in args.file_mbps),
            'choose 50-100 percent of the link rate to fit the test deadline')
    for values in (args.routes,args.actions,args.file_mbps):
        require(len(set(values))==len(values),'repeated axis')
    out=Path(tempfile.mkdtemp(dir=BUILD,prefix='mixed-'))
    print('output',out,flush=True)
    (out/'options.json').write_text(json.dumps(vars(args),indent=2)+'\n')
    with on_termination(),tempfile.TemporaryDirectory(dir=BUILD,prefix='shared-') as d:
        work=Path(d)
        with wine_display(work) as env:
            run(work,out,env,args)
    import mixed_report
    mixed_report.report(mixed_report.analyze(out))
    print('complete',flush=True)


if __name__=='__main__':
    main()
