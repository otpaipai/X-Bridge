#!/usr/bin/env python3
"""Check matching two-detent trials. These measure coalescing, not replay success."""
import argparse
from collections import Counter
import csv
from itertools import product
from pathlib import Path

from summarize import read, require, write_csv


def inspect(path):
    info=read(path/'check.json')
    require(info['complete'] and info['inputs_unchanged'] and info['manager_closed'] and
            not info['lingering_x11'],'incomplete site cleanup')
    require(info['editors_closed'] and info['exit_after'] and info['sources_closed']>=0 and
            info['readonly'] and info['hierarchy']==31 and info['display']==['VeryHigh',0,1],
            'layout display')
    settings=info['fixture']
    require(settings.get('processes_verified'),'unverified service')
    require(settings['transport']==info['route'] and settings['wake'] and settings['depth']==6
            and settings['paint']=='dirty' and settings['encoding']=='default','pair setup')
    delays=info['delays']
    require(0<len(delays)==len(set(delays)) and all(0<=v<=50 for v in delays) and
            1<=info['blocks']<=12,'invalid delays or blocks')
    expected=list(product(['X11',info['route']],range(1,info['blocks']+1),'ioabr',range(len(delays))))
    data=[]
    with (path/'pairs.csv').open() as f:
        for row,(route,block,code,i) in zip(csv.DictReader(f),expected,strict=True):
            delay=delays[i if block%2 else -1-i]
            require(row['path']==route and int(row['block'])==block and row['code']==code and
                    int(row['delay'])==delay,'missing, reordered or duplicated pair')
            interval=int(row['source_ms'])
            seen=int(row['performed'])
            require(0<=interval<7000 and seen in (0,1,2),'pair response')
            require(row['outer_ms']=='' if route=='X11' else 0<=int(row['outer_ms'])<7000,
                    'outer input trace')
            data.append(dict(route=route,block=block,code=code,nominal_ms=delay,
                             outer_ms=row['outer_ms'],received_ms=interval,performed=seen))
    return info,data


def analyze(paths):
    before=None
    result=[]
    for path in paths:
        info,data=inspect(path)
        settings=dict(info['fixture'])
        gap=settings.pop('wheel_gap_ms')
        identity=[settings,info['layout_script'],info['probe'],info['blocks'],info['delays']]
        require(before is None or before==identity,'unmatched executables, settings or trials')
        before=identity
        mode='default' if gap is None else str(gap)
        require(not any(r['gap_ms']==mode for r in result),'duplicate setting')
        for route,codes in product(['X11',info['route']],['io','ab','r']):
            sample=[r for r in data if r['route']==route and r['code'] in codes]
            intervals=[r['received_ms'] for r in sample]
            counts=Counter(r['performed'] for r in sample)
            print(mode,route,codes,len(sample),'both / one / neither',counts[2],counts[1],counts[0],
                  'X11 gap ms',min(intervals),max(intervals))
        result.extend(dict(gap_ms=mode,**r) for r in data)
    return result


if __name__=='__main__':
    p=argparse.ArgumentParser()
    p.add_argument('runs',nargs='+',type=Path)
    p.add_argument('--out',type=Path)
    args=p.parse_args()
    results=analyze(args.runs)
    if args.out:
        write_csv(args.out,results)
