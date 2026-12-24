#!/usr/bin/env python3
"""Check every route/button/round, then report timings by stream policy."""
import argparse
import csv
import itertools
import math
from pathlib import Path
from statistics import median


def summarize(path,rounds,stall_ms,routes=('tls','ssh','jump')):
    with path.open() as source:
        rows=list(csv.DictReader(source))
    buttons=(1,8,9)
    modes=('inline','duplex')
    wanted=set(itertools.product(routes,modes,range(1,rounds+1),buttons))
    seen=set()
    for r in rows:
        trial=(r['route'],r['mode'],int(r['round']),int(r['button']))
        if trial not in wanted or trial in seen:
            raise ValueError(trial)
        seen.add(trial)
        duration=float(r['blocked_ms'])
        delay=float(r['release_ms'])
        before=int(r['before_resume'])
        if not (duration>=stall_ms-.01 and delay>0 and (duration>delay)==bool(before)
                and int(r['downstream_bytes'])>1_000_000 and float(r['comparison_ms'])>0
                and before==(r['mode']=='duplex') and int(r['shift_held'])==1-before):
            raise ValueError(r)
    if seen!=wanted:
        raise ValueError(f'missing {len(wanted-seen)} samples')
    print('route policy count before | release ms median P90 max | check ms median max')
    for route,mode in itertools.product(routes,modes):
        group=[r for r in rows if (r['route'],r['mode'])==(route,mode)]
        delay=sorted(float(r['release_ms']) for r in group)
        recovery=[float(r['comparison_ms']) for r in group]
        print(route,mode,len(group),sum(int(r['before_resume']) for r in group),
              median(delay),delay[math.ceil(.9*len(delay))-1],max(delay),
              median(recovery),max(recovery))


if __name__=='__main__':
    parser=argparse.ArgumentParser()
    parser.add_argument('path',type=Path)
    parser.add_argument('--rounds',type=int,default=5)
    parser.add_argument('--stall-ms',type=int,default=400)
    parser.add_argument('--routes',choices=['tls','ssh','jump'],nargs='+',default=['tls','ssh','jump'])
    args=parser.parse_args()
    summarize(args.path,args.rounds,args.stall_ms,args.routes)
