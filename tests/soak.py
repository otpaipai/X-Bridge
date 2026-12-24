#!/usr/bin/env python3
"""Sustained, audited XFCE use with repeated control changes and periodic resize.
Only synthetic data and child-process resource counters are retained.
"""
import argparse
import csv
import json
from pathlib import Path
import re
import tempfile
import time

from capture import BUILD,process,on_termination,sha
from desktop import desktop_ready,state,terminal,windows,xenv
from links import BIN_DIR,CLIENT,SERVER,certificates,cli,require,service,ssh_pair,ssh,tls,portable
from panning import pan
from resize import check_geometry


def usage(prefix,pid):
    proc=Path('/proc',str(pid))
    status=(proc/'status').read_text()
    values={f'{prefix}_{k}':int(re.search(rf'^{k}:\s+(\d+)',status,re.MULTILINE)[1])
            for k in ['VmRSS','VmHWM','Threads']}
    values[f'{prefix}_fds']=len(list((proc/'fd').iterdir()))
    return values


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument('--seconds',type=int,default=600)
    parser.add_argument('--resize-every',type=int,default=10)
    parser.add_argument('--hold',type=int,default=0,help='Extra connected seconds per cycle')
    parser.add_argument('--separate-input',action='store_true')
    args=parser.parse_args()
    require(1<=args.seconds<=72*3600 and args.resize_every>=0 and 0<=args.hold<=3600,'soak arguments')
    out=Path(tempfile.mkdtemp(prefix='soak-',dir=BUILD))
    print('output',out,flush=True)
    xvfb=BIN_DIR/'Xvfb' if (BIN_DIR/'Xvfb').is_file() else BUILD/'xserver/probe/Xvfb'
    programs=[CLIENT,SERVER,xvfb,BUILD/'scene']
    (out/'sha256.txt').write_text(''.join(f'{sha(p)}  {p.name}\n' for p in programs))
    (out/'options.json').write_text(json.dumps(vars(args),indent=2)+'\n')
    with on_termination(), tempfile.TemporaryDirectory(dir=BUILD,prefix='soak-home-') as base:
        work=Path(base)
        profiles=work/'profiles'
        profiles.mkdir(mode=0o700)
        certificates(work,1+args.seconds//86400)
        launch=['--xvfb',xvfb,'--profiles',profiles,'--audit','--pixmaps']
        with service(work,source=launch,include_process=True) as (sock,port,daemon),ssh_pair(work,sock):
            native=tls(work,port)
            routes=[('tls',native),('ssh',ssh(work)),('jump',portable(work,True))]
            sid=cli(native,'create','Soak')['id']
            home=profiles/sid
            xid=terminal(desktop_ready(home))[0]
            ident=(home/'.run/status').read_text()
            number,xserver,_=map(int,ident.split())
            require(300<=number<3000,'display outside fixture')
            epoch=cycle=0
            with process([BUILD/'scene','panning'],env=xenv(home)) as app, \
                    (out/'samples.csv').open('w',newline='') as output:
                for _ in range(100):
                    if 'XBridge PAN' in windows(home):
                        break
                    time.sleep(.05)
                require(app.poll() is None,'canvas process not available')
                start=time.monotonic()
                while time.monotonic()-start<args.seconds or cycle%len(routes):
                    route,ep=routes[cycle%len(routes)]
                    t=time.monotonic()
                    cycle+=1
                    if args.resize_every and cycle%args.resize_every==0:
                        resize=cli(ep,'resize',sid,'1365x767','1920x1080')
                        epoch+=1
                        require(resize['epoch']==epoch and resize['resets']==3,'resize not recovered')
                        check_geometry(home,'1920x1080')
                    epoch+=1
                    record=pan(work,sid,ep,epoch,'pixmaps',route,paced=True,
                               hold=args.hold,separate=args.separate_input)
                    require(state(home)[2:]==(0,0) and app.poll() is None,'input/application state')
                    require(ident==(home/'.run/status').read_text(),'new process identity')
                    require(terminal(windows(home))[0]==xid,'terminal window replaced')
                    info=cli(native,'info',sid)
                    require(info['epoch']==epoch and not info['busy'],'lease not released')
                    elapsed=round(time.monotonic()-start,3)
                    row=dict(cycle=cycle,elapsed_s=elapsed,cycle_s=round(time.monotonic()-t,3),**record,
                             **usage('service',daemon.pid),**usage('xvfb',xserver),**usage('app',app.pid))
                    if cycle==1:
                        writer=csv.DictWriter(output,fieldnames=row.keys())
                        writer.writeheader()
                    writer.writerow(row)
                    output.flush()
                    (work/f'pan-{epoch}.csv').unlink()
            cli(native,'terminate',sid,'--epoch',str(epoch))
            require(not cli(native,'list'),'stale session')
            require(not Path(f'/tmp/.X11-unix/X{number}').exists(),'leftover display')
            result=dict(cycles=cycle,epochs=epoch,elapsed_s=elapsed,transitions=cycle*12)
            (out/'complete.json').write_text(json.dumps(result,indent=2)+'\n')
            print('complete',result,flush=True)


if __name__=='__main__':
    main()
