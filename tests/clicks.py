#!/usr/bin/env python3
"""Synthetic button action to visible response, CLOCK_MONOTONIC on this host.
The same X11 probe also measures the fixture on an unmodified local Xvfb.
"""
import argparse
import netem
import csv
import json
from pathlib import Path
import select
import subprocess as sp
import tempfile
import time

from capture import BUILD,display,process,on_termination,sha
from desktop import desktop_ready,source,terminal,windows,xenv
from drag import cpu
from links import CLIENT,SERVER,BIN_DIR,certificates,cli,require,service,ssh_pair,tls
from rtt_viewer import trial
from viewer import compare
from wine import BIN,wine_display

CLOCK=BUILD/'button_clock'


def measure(base,env,home,pos,viewer,config):
    remote=xenv(home) if home else env
    if 'XB_TEST_SHIFT' in env:
        remote=dict(remote,XB_TEST_SHIFT='1')
    with base.with_suffix('.tx').open('x') as tx, base.with_suffix('.rx').open('x') as rx, \
            process([CLOCK,'target'],env=remote,stdout=tx,stderr=sp.PIPE) as app:
        require(select.select([app.stderr],[],[],5)[0] and app.stderr.readline()==b'ready\n',
                'button target did not map')
        try:
            if home:
                require(compare(env,home)==pos,'initial placement')
            x,y=pos
            start=time.monotonic()
            before=cpu(viewer.pid) if viewer else 0
            r=sp.run([CLOCK,'probe',str(x+220),str(y+170),str(config.cycles)],
                     env=env,stdout=rx,timeout=config.cycles*15+20)
            elapsed=time.monotonic()-start
            used=cpu(viewer.pid)-before if viewer else 0
            require(r.returncode==0 and app.poll() is None,('probe',r.returncode,app.poll()))
            # Include the last release, even if the first drawing beat it.
            events=config.cycles*18
            for _ in range(100):
                if len(base.with_suffix('.tx').read_text().splitlines())==events+2:
                    break
                time.sleep(.01)
            else:
                raise AssertionError('unmatched release')
            if home:
                require(viewer.poll() is None and compare(env,home)==pos,'final image')
            return dict(events=events,elapsed_ms=round(1000*elapsed,3),
                        client_ms=round(used,3),final_diff=0 if home else '')
        except BaseException:
            if app.poll() is not None:
                print(app.stderr.read().decode(errors='replace')[-600:])
            raise


def run(work,out,env,config):
    certificates(work)
    profiles=work/'profiles'
    profiles.mkdir(mode=0o700)
    flags=['--idle-wake'] if config.idle_wake else []
    if config.adaptive:
        flags.append('--adaptive-window')
    with service(work,source=source(profiles,audit=config.audit)+flags) as (sock,port),ssh_pair(work,sock):
        native=tls(work,port)
        sid=cli(native,'create','Button Clock')['id']
        home=profiles/sid
        xid=terminal(desktop_ready(home))[0]
        epoch=0
        with (out/'runs.csv').open('x') as log:
            for block in range(config.blocks):
                cases=[(route,rtt) for route in config.routes for rtt in config.rtt]
                offset=block%len(cases)
                for route,rtt in cases[offset:]+cases[:offset]:
                    reverse=(block+cases.index((route,rtt)))%2
                    for depth in config.depths[::-1] if reverse else config.depths:
                        epoch+=1
                        row=trial(work,out,env,config,port,sid,epoch,route,rtt,depth,block+1,
                                  config.paint,measure_fn=measure)
                        if epoch==1:
                            writer=csv.DictWriter(log,fieldnames=list(row))
                            writer.writeheader()
                        writer.writerow(row)
                        log.flush()
                        print(row,flush=True)
        require(terminal(windows(home))[0]==xid,'original application changed')
        cli(native,'terminate',sid,'--epoch',str(epoch))
        require(not cli(native,'list'),'catalog not empty')


def main():
    p=argparse.ArgumentParser()
    netem.options(p)
    p.add_argument('--cycles',type=int,default=1)
    p.add_argument('--blocks',type=int,default=1)
    p.add_argument('--routes',nargs='+',choices=['tls','ssh','jump'],default=['tls'])
    p.add_argument('--rtt',type=int,nargs='+',default=[0,60])
    p.add_argument('--depths',type=int,nargs='+',default=[1,6])
    p.add_argument('--paint',choices=['dirty','full'],default='dirty')
    p.add_argument('--idle-wake',action='store_true')
    p.add_argument('--adaptive',action='store_true')
    p.add_argument('--audit',action='store_true')
    p.add_argument('--local-only',action='store_true')
    args=p.parse_args()
    require(1<=args.blocks<=10 and 1<=args.cycles<=30 and all(1<=n<=8 for n in args.depths)
            and all(0<=r<=200 for r in args.rtt),'invalid trial options')
    for values in (args.routes,args.rtt,args.depths):
        require(len(values)==len(set(values)),'duplicate axis')
    netem.prepare(args)
    out=Path(tempfile.mkdtemp(dir=BUILD,prefix='clicks-'))
    print('output',out,flush=True)
    (out/'options.json').write_text(json.dumps(vars(args),indent=2)+'\n')
    xvfb=BIN_DIR/'Xvfb' if (BIN_DIR/'Xvfb').is_file() else BUILD/'xserver/probe/Xvfb'
    stock=BUILD/'xserver/stock/Xvfb'
    programs=[('Xvfb.stock',stock),('button_clock',CLOCK)]
    if not args.local_only:
        programs.extend([(p.name,p) for p in [CLIENT,SERVER,xvfb,BIN/'xb-viewer.exe']])
    (out/'sha256.txt').write_text(''.join(f'{sha(p)}  {name}\n' for name,p in programs))
    with on_termination(),tempfile.TemporaryDirectory(dir=BUILD,prefix='actions-') as temp:
        work=Path(temp)
        with (work/'local.log').open('wb') as log,display(stock,log) as (_,env):
            local=measure(out/'0000',env,None,(0,0),None,args)
            (out/'local.json').write_text(json.dumps(local,indent=2)+'\n')
            print('local control',local,flush=True)
        if not args.local_only:
            with wine_display(work) as env:
                run(work,out,env,args)
    print('complete',flush=True)


if __name__=='__main__':
    main()
