#!/usr/bin/env python3
"""Automatic X Composite, lateral and vertical motion, overlay and zoom fallback."""
import argparse
import os
import csv
from itertools import groupby
from pathlib import Path
import subprocess as sp
import tempfile
import time

from capture import BUILD,on_termination,process
import capture_stats
from desktop import desktop_ready,source,state,xenv
from files import wait_detach
from grab import line
from links import certificates,cli,portable,require,service,ssh_pair,tls

ACTIONS=[9,4,8,5,8,5,9,4,1,1]
AREA=640*420


def attach(work,home,log,sid,endpoint,epoch,mode,route):
    script=work/'run'
    timings=work/f'times-{epoch}.csv'
    commands=['1 move 493 397']
    for i,b in enumerate(ACTIONS):
        n=7+i*6
        commands+=[f'{n} button {b} down',f'{n} button {b} up']
    script.write_text('\n'.join(commands)+'\n')
    args=['observe',sid,'--ticks','73','--interval-ms','22','--inputs',script,
          '--timings',timings,'--separate-input','--paced']
    for i in range(10):
        args+=['--marker',f'{270+12+15*i},180,ef497d']
    res=cli(endpoint,*args)
    require(res['epoch']==epoch and res['resets']==1,res)
    with timings.open() as f:
        samples=[{k:int(v) for k,v in row.items()} for row in csv.DictReader(f)]
    path=[key for key,_ in groupby(s['marker'] for s in samples)]
    require(path==[*range(1,11),1],('marker order',path))
    captures=capture_stats.read(log,epoch,samples)
    require(captures[0]['translated']==0,'motion on reset')
    windows=[captures[7+i*6:7+(i+1)*6] for i in range(10)]
    pan=capture_stats.totals(sum(windows[:8],[]))
    zoom=capture_stats.totals(sum(windows[8:],[]))
    native = os.getenv('XB_LAYERS', '1') == '1'
    if native:
        require(pan['composite_auto']==0 and pan['read_bytes']==0,
                ('unexpected root readback during layer pan',pan))
    else:
        require(pan['composite_auto']>=8*AREA and pan['read_bytes']>=8*AREA*4,'automatic Composite')
    require(not pan['restored'] and not zoom['translated'],'unexpected cache or zoom match')
    require(state(home)[2:]==(0,0),'held input')
    if mode=='scroll':
        require(pan['translated']>6*AREA and pan['patched']<2*AREA,('insufficient exact reuse',pan))
        require(all(sum(r['translated'] for r in rows)>AREA*.75 for rows in windows[:8]),
                ('missing direction',[sum(r['translated'] for r in rows) for rows in windows[:8]]))
    else:
        require(not pan['translated'] and pan['patched']>=8*AREA,'baseline')
    print('xbl1' if native else 'root',mode,route,'pan',*(f'{k}={pan[k]}' for k in
          ('composite_auto','translated','copied','patched','plan_us','encode_us')),
          'bytes',pan['wire_bytes'],
          'zoom pixels',zoom['patched'],flush=True)


def trial(work,mode,audit):
    certificates(work)
    profiles=work/'home'
    profiles.mkdir(mode=0o700)
    log=work/'counts.csv'
    args=source(profiles,audit=audit)+['--capture-stats',log,'--'+mode]
    with service(work,source=args) as (sock,port),ssh_pair(work,sock):
        native=tls(work,port)
        sid=cli(native,'create','Composite')['id']
        home=profiles/sid
        desktop_ready(home)
        with process([BUILD/'scroll'],env=xenv(home),stdout=sp.PIPE,bufsize=0) as app:
            require(line(app)==b'ready','ARGB fixture')
            time.sleep(.5)
            for epoch,route in enumerate(('tls','ssh','jump'),1):
                endpoint=native if route=='tls' else portable(work,route=='jump')
                attach(work,home,log,sid,endpoint,epoch,mode,route)
                wait_detach(native,sid)
                require(app.poll() is None,'fixture exited')
        cli(native,'terminate',sid,'--epoch','3')


if __name__=='__main__':
    p=argparse.ArgumentParser()
    p.add_argument('--timing',action='store_true',help='omit the independent server audit')
    options=p.parse_args()
    with on_termination():
        for mode in ('delta','scroll'):
            with tempfile.TemporaryDirectory(dir=BUILD,prefix='scroll-') as folder:
                trial(Path(folder),mode,not options.timing)
