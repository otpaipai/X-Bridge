#!/usr/bin/env python3
"""Opt-in repeated input diagnostic on a private Virtuoso test desktop.
Record X11 intervals and actual command counts. Do not count a partial pair
as a passing layout replay. No application image or coordinates in the data.
"""
import argparse
from contextlib import ExitStack
import itertools
import json
from pathlib import Path
import re
import subprocess as sp
import tempfile
import time

import eda
from capture import BUILD,on_termination,process,sha
from desktop import state,xenv
from eda_motion import check_delivery
from grab import line
from links import require
from peers import bridge
from summarize import write_csv

CODES={'i':'in','o':'out','a':'in','b':'out','r':'right'}


def pairs(home,app,env,pos,config,direct):
    local=xenv(home)
    fixture=dict(env,XB_EDA_DISPLAY=local['DISPLAY'],XB_EDA_GUARD=local['XB_TEST_DISPLAY'],
                 XB_EDA_AUTHORITY=local['XAUTHORITY'],XB_EDA_ACTIVE='1')
    rows=[]
    with process([eda.PROBE,*map(str,pos)],env=fixture,stdin=sp.PIPE,
                 stdout=sp.PIPE,bufsize=0) as probe:
        require(line(probe)==b'ready','probe')
        time.sleep(.75)
        if direct:
            print('starting hierarchy',app.level,flush=True)
            for op,label in [(b'c','collapse'),(b'e','expand')]:
                probe.stdin.write(op)
                app.responses([label])
                probe.stdin.write(b'.')
                checked=line(probe,15).split()
                require(len(checked)==8 and checked[0]==op and
                        (op==b'c' or (int(checked[-2])>=256 and int(checked[1])>0)),
                        ('hierarchy transition',label,checked))
        for i in range(config.blocks):
            for code in CODES:
                for delay in (config.delays if i%2==0 else reversed(config.delays)):
                    probe.stdin.write(f'!{code} {delay}\n'.encode())
                    seen=0
                    while True:
                        msg=app.receive(7)
                        require(msg.startswith('VIEW '),'missing application barrier')
                        label=app.views[-1][0]
                        eda.validate(app.views[-2],app.views[-1],app.views[0])
                        if label=='fit':
                            break
                        require(label==CODES[code] and seen<2,'unexpected command')
                        seen+=1
                    probe.stdin.write(b'.')
                    counts,stamps=check_delivery(probe,direct,code*2)
                    require(counts['received']==4 and state(home)[2:]==(0,0),'pair delivery')
                    item=dict(path='X11' if direct else config.route,block=i+1,code=code,
                              delay=delay,performed=seen,
                              source_ms=stamps['received'][2],
                              outer_ms=stamps.get('injected',[None]*3)[2])
                    rows.append(item)
            print(rows[-1]['path'],i+1,'complete pairs',
                  sum(v['performed']==2 for v in rows),'/',len(rows),flush=True)
        probe.stdin.close()
        require(probe.wait(timeout=4)==0,'pair probe failed')
    return rows


def summarize(rows):
    def group(row):
        return row['path'],('wheel' if row['code'] in 'io' else 'keys'),row['source_ms']==0
    print('path device shared_ms n | complete partial skipped')
    for key,records in itertools.groupby(sorted(rows,key=group),group):
        seq=[r['performed'] for r in records]
        print(*key,len(seq),seq.count(2),seq.count(1),seq.count(0))


def main():
    p=argparse.ArgumentParser()
    for name in ('host','site','lib','cell','tech','layer'):
        p.add_argument('--'+name,required=True)
    p.add_argument('--manager',action='store_true')
    p.add_argument('--route',choices=['tls','ssh','jump'],default='tls')
    p.add_argument('--blocks',type=int,choices=range(1,13),default=5)
    p.add_argument('--wheel-gap-ms',type=int,choices=range(9))
    p.add_argument('--delays',nargs='+',type=int,default=[0,1,4])
    p.set_defaults(peer='default',audit=False,wake=True,depth=6,paint='dirty')
    config=p.parse_args()
    require(len(set(config.delays))==len(config.delays) and
            all(0<=d<=50 for d in config.delays),'pair delays 0..50 ms')
    require(re.fullmatch('[a-zA-Z0-9][a-zA-Z0-9_.-]*',config.host),'invalid SSH alias')
    out=Path(tempfile.mkdtemp(dir=BUILD,prefix='eda-pairs-'))
    print('output',out,flush=True)
    with on_termination(),tempfile.TemporaryDirectory(dir=BUILD,prefix='eda-home-') as d:
        with ExitStack() as forwarding,bridge(Path(d),Path(d),config) as (home,outer,pos,viewer,ref):
            with eda.application(config,home,forwarding) as app:
                rows=pairs(home,app,xenv(home),(0,0),config,True)
                eda.match_screen(outer,home,pos)
                rows.extend(pairs(home,app,outer,pos,config,False))
                eda.match_screen(outer,home,pos)
                require(viewer.poll() is None and app.level==31,'lost display')
                write_csv(out/'pairs.csv',rows)
                summarize(rows)
            require(app.exit_ok,'site shutdown')
    info=dict(complete=True,inputs_unchanged=True,fixture=ref,blocks=config.blocks,
              route=config.route,delays=config.delays,lingering_x11=app.lingering,probe=sha(eda.PROBE),
              layout_script=sha(eda.CODE/'layout.il'),manager_closed=app.manager_closed,
              manager=app.manager,manager_selected=app.manager_selected,exit_ms=app.exit_ms,
              hierarchy=app.level,display=app.display,readonly=app.readonly,
              editors_closed=app.editors_closed,sources_closed=app.sources_closed,exit_after=app.exit_after)
    (out/'check.json').write_text(json.dumps(info,indent=2)+'\n')


if __name__=='__main__':
    main()
