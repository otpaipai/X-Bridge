#!/usr/bin/env python3
"""Verify raw press/release order on both ends of a private navigation replay."""
import argparse
from pathlib import Path
import subprocess as sp
import tempfile

from capture import BUILD,on_termination,process
from desktop import desktop_ready,source,state,xenv
from eda import PROBE
from eda_motion import check_delivery,read_trace,remember
from grab import line
from links import certificates,cli,service,ssh_pair,tls,require,portable
from files import wait_detach
from rtt_viewer import trial
from viewer import compare
from wine import wine_display


def check(base,env,home,pos,viewer,config):
    local=xenv(home)
    direct=viewer is None
    guard=dict(env,XB_EDA_DISPLAY=local['DISPLAY'],XB_EDA_GUARD=local['XB_TEST_DISPLAY'],
               XB_EDA_AUTHORITY=local['XAUTHORITY'],XB_EDA_ACTIVE='1')
    total=0
    with process([PROBE,*map(str,pos)],env=guard,stdin=sp.PIPE,stdout=sp.PIPE,bufsize=0) as p:
        require(line(p)==b'ready','unavailable')
        remember(p)
        for interval in config.intervals:
            for sequence in ('ruldruld','iiooiioo','iooirold','aabbaabb'):
                codes=sequence*config.repeats
                p.stdin.write(f'@{interval*1000} {codes}\n.'.encode())
                check_delivery(p,direct,codes)
                fields=line(p).split()
                require(fields[0]==b'sent' and len(fields)==len(codes)+2,'schedule')
                read_trace(p,'source')
                if not direct:
                    read_trace(p,'outer')
                require(line(p)==b'equal' and state(home)[2:]==(0,0),'held input')
                total+=len(codes)
        p.stdin.close()
        require(p.wait(timeout=4)==0,'probe')
    if not direct:
        require(compare(env,home)==pos,'final image')
    return dict(verified=total)


def batch(work,local,home,endpoint,sid,epoch,route,gap):
    """Submit several detents per packet, and more in the next packet."""
    codes='iiiiiioooooohhhhhhjjjjjj'
    inputs=['1 move 680 393']
    for i,c in enumerate(codes):
        button='iohj'.index(c)+4
        tick=2+i//3
        inputs.extend([f'{tick} button {button} {action}' for action in ['down','up']])
    script=work/'detents'
    script.write_text('\n'.join(inputs)+'\n')
    guard=dict(local,XB_EDA_DISPLAY=local['DISPLAY'],XB_EDA_GUARD=local['XB_TEST_DISPLAY'],
               XB_EDA_AUTHORITY=local['XAUTHORITY'],XB_EDA_ACTIVE='1')
    with process([PROBE,'0','0'],env=guard,stdin=sp.PIPE,stdout=sp.PIPE,bufsize=0) as p:
        require(line(p)==b'ready','input probe')
        p.stdin.write(b'P')
        require(line(p)==b'armed','observer')
        result=cli(endpoint,'observe',sid,'--inputs',script,'--interval-ms','1','--ticks','12',
                   '--separate-input')
        require(result['epoch']==epoch,'batch epoch')
        p.stdin.write(b'.')
        counts,times=check_delivery(p,True,codes)
        require(counts['received']==2*len(codes),'wheel pairs')
        p.stdin.close()
        require(p.wait(timeout=4)==0,'batch probe')
    stamps=times['received'][::2]
    intervals=[stamps[i]-stamps[i-1] for i in range(1,len(codes)) if codes[i]==codes[i-1]]
    print(route,'batch',len(stamps),'min/max gap ms',min(intervals),max(intervals),
          'under 3 ms',sum(i<3 for i in intervals),flush=True)
    require(len(intervals)==20 and min(intervals)>=gap,'bunched wheel detents')
    require(state(home)[2:]==(0,0),'held wheel')


def run(work,config):
    certificates(work)
    profiles=work/'profiles'
    profiles.mkdir(mode=0o700)
    options=source(profiles)+['--idle-wake']
    if config.wheel_gap_ms is not None:
        options+=['--wheel-gap-ms',str(config.wheel_gap_ms)]
    with service(work,source=options) as (sock,port),ssh_pair(work,sock):
        native=tls(work,port)
        sid=cli(native,'create','Navigation')['id']
        home=profiles/sid
        desktop_ready(home)
        local=xenv(home)
        with process([BUILD/'paint_cases'],env=dict(local,XB_TEST_FOCUS='1'),
                     stdin=sp.PIPE,stdout=sp.PIPE,bufsize=0) as app:
            require(line(app)==b'ready','fixture')
            print('direct',check(None,local,home,(0,0),None,config),flush=True)
            epoch=0
            if config.routes and not config.batch_only:
                with wine_display(work) as env:
                    for epoch,route in enumerate(config.routes,1):
                        row=trial(work,work,env,config,port,sid,epoch,route,config.rtt,6,1,
                                  'dirty',measure_fn=check)
                        print(route,row['verified'],'ordered pairs',flush=True)
            if config.batch or config.batch_only:
                for route in config.routes:
                    epoch+=1
                    endpoint=native if route=='tls' else portable(work,route=='jump')
                    batch(work,local,home,endpoint,sid,epoch,route,config.minimum)
                    wait_detach(native,sid)
        cli(native,'terminate',sid,'--epoch',str(epoch))


if __name__=='__main__':
    p=argparse.ArgumentParser()
    p.add_argument('--intervals',type=int,nargs='+',default=[16])
    p.add_argument('--repeats',type=int,choices=range(1,17),default=8)
    p.add_argument('--routes',choices=['tls','ssh','jump'],nargs='*',default=['tls','ssh','jump'])
    p.add_argument('--rtt',type=int,default=60)
    p.add_argument('--batch',action='store_true')
    p.add_argument('--batch-only',action='store_true')
    p.add_argument('--wheel-gap-ms',type=int,choices=range(9))
    p.add_argument('--minimum',type=int,choices=range(9),default=4)
    args=p.parse_args()
    require(0<=args.rtt<=200 and all(12<=v<=80 for v in args.intervals),'timing')
    with on_termination(),tempfile.TemporaryDirectory(dir=BUILD,prefix='nav-') as d:
        run(Path(d),args)
