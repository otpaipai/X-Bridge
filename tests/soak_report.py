#!/usr/bin/env python3
"""Independently audit the non-sensitive counters saved by soak.py."""
import argparse
from collections import Counter
import csv
import json
import math
from pathlib import Path
import re
from statistics import median

ROUTES=('tls','ssh','jump')
PROCESSES=('service','xvfb','app')


def require(condition,reason):
    if not condition:
        raise ValueError(reason)


def q90(values):
    return sorted(values)[math.ceil(len(values)*.90)-1]


def analyze(path,progress=False):
    config=json.loads((path/'options.json').read_text())
    every=config['resize_every']
    hold=config.get('hold',0)
    with (path/'samples.csv').open() as src:
        samples=list(csv.DictReader(src))
    require(samples,'no complete cycle')
    entries=(path/'sha256.txt').read_text().splitlines()
    require(len(entries)==4 and all(re.fullmatch('[0-9a-f]{64}  '+name,e)
           for e,name in zip(entries,['xb-client','xb-server','Xvfb','scene'])),'incomplete program IDs')
    n=len(samples)
    last=0
    for i,row in enumerate(samples,1):
        expected=i+(i//every if every else 0)
        require(int(row['cycle'])==i and int(row['epoch'])==expected and
                row['route']==ROUTES[(i-1)%len(ROUTES)],('route or epoch',i))
        require(row['mode']=='pixmaps' and int(row['ticks'])==71 and int(row['transitions'])==12
                and int(row['resets'])==1 and int(row['patched'])>=640*420 and
                int(row['restored'])>=(6*608+5*640)*420,('panning',i))
        t=float(row['elapsed_s'])
        dt=float(row['cycle_s'])
        require(dt>0 and t>last and dt<=t-last+.005,('timing',i))
        if hold:
            polls=int(row['hold_polls'])
            frames=int(row['hold_frames'])
            require(0<=frames<=polls and polls>0 and int(row['hold_bytes'])>=32*polls
                    and int(row['hold_elapsed_ms'])>=hold*1000 and int(row['hold_resets'])==0,
                    ('hold',i))
        for proc in PROCESSES:
            require(int(row[proc+'_VmHWM'])>=int(row[proc+'_VmRSS'])>0
                    and int(row[proc+'_fds'])>=3 and int(row[proc+'_Threads'])>0,('counters',i,proc))
        last=t
    totals=dict(cycles=n,epochs=int(samples[-1]['epoch']),elapsed_s=last,transitions=n*12)
    if not progress:
        require(not n%3 and last>=config['seconds'],'unfinished rounds')
        require(json.loads((path/'complete.json').read_text())==totals,'missing completion receipt')
    totals.update(complete=not progress,resize_changes=(totals['epochs']-n)*2,
                  active_polls=71*n,routes=dict(Counter(r['route'] for r in samples)))
    if hold:
        totals.update({k:sum(int(r[k]) for r in samples)
                       for k in ('hold_polls','hold_frames','hold_bytes','hold_resets')})
    durations={}
    for route in ROUTES:
        values=[float(r['cycle_s']) for r in samples if r['route']==route]
        if values:
            durations[route]=dict(median_s=median(values),p90_s=q90(values),max_s=max(values))
    counters={}
    for proc in PROCESSES:
        values=lambda k:[int(r[proc+'_'+k]) for r in samples]
        rss=values('VmRSS')
        def extent(k):
            xs=values(k)
            return [min(xs),max(xs),xs[-1]]
        window=max(1,n//10)
        counters[proc]=dict(rss_kib_min_max_last=extent('VmRSS'),hwm_kib_max=max(values('VmHWM')),
            fds_min_max_last=extent('fds'),threads_min_max_last=extent('Threads'),
            initial_rss_kib=rss[0],first_tenth_median_kib=median(rss[:window]),
            final_tenth_median_kib=median(rss[-window:]),
            quarter_medians_kib=[median(part) for i in range(4)
                if (part:=rss[(i*n)//4:((i+1)*n)//4])])
    return dict(totals=totals,cycle_seconds=durations,counters=counters)


if __name__=='__main__':
    parser=argparse.ArgumentParser()
    parser.add_argument('path',type=Path)
    parser.add_argument('--progress',action='store_true',help='Allow partial rounds, never certify a running test')
    args=parser.parse_args()
    print(json.dumps(analyze(args.path,args.progress),indent=2))
