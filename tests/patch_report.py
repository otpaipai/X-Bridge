#!/usr/bin/env python3
"""Paired CPU-only patch benchmark. Each sample decodes, replays and checks
the full desktop. The sum of these stages is not a latency measurement.
"""
import argparse
import itertools
import json
import os
from pathlib import Path
from statistics import median
import subprocess as sp
import tempfile

from capture import BUILD,sha
from rtt_report import read
from summarize import require,write_csv

CASES=('solid','text','move','lines','detail','zoom','colors','noise')
METHODS=('lz4','xeda','delta','scroll')
TIMES=('plan_us','encode_us','decode_us','apply_us')


def pressure():
    try:
        return float(Path('/proc/pressure/cpu').read_text().split()[1].split('=')[1])
    except (OSError,IndexError,ValueError):
        return None


def run(args):
    path=Path(tempfile.mkdtemp(dir=BUILD,prefix='patch-ab-'))
    print('output',path,flush=True)
    binaries=[args.before.resolve(),args.after.resolve()]
    original=[sha(p) for p in binaries]
    if args.cpu is not None:
        require(args.cpu in os.sched_getaffinity(0),'CPU affinity')
        os.sched_setaffinity(0,{args.cpu})
    config=dict(reps=args.reps,blocks=args.blocks,cpu=args.cpu,sha256=original,
                compare_scroll=args.compare_scroll,pressure=[])
    for i in range(args.blocks):
        for k in ([1,0] if i%2 else [0,1]):
            config['pressure'].append(pressure())
            with (path/f'{i+1:02d}-{k}.csv').open('x') as stream:
                sp.run([binaries[k],str(args.reps)],stdin=sp.DEVNULL,stdout=stream,
                       timeout=240,check=True)
            print(i+1,k,flush=True)
    require([sha(p) for p in binaries]==original,'executables changed during experiment')
    (path/'options.json').write_text(json.dumps(config,indent=2)+'\n')
    return path


def analyze(path):
    c=json.loads((path/'options.json').read_text())
    by_key={}
    sizes={}
    samples=sorted(itertools.product(CASES,METHODS,range(1,1+c['reps'])))
    for i in range(1,c['blocks']+1):
        for k in (0,1):
            data=read(path/f'{i:02d}-{k}.csv')
            require(sorted((r['case'],r['method'],int(r['sample'])) for r in data)==samples,
                    'missing or duplicate sample')
            for r in data:
                key=(r['case'],r['method'],k)
                size=tuple(int(r[col]) for col in ['bytes','reused','predicted'])
                require(size==sizes.setdefault(key,size) and size[0]>0 and
                        0<=size[2]<=size[1]<=1069*471,'non-deterministic packet')
                times=[int(r[col]) for col in TIMES]
                require(min(times)>=0 and sum(times)>0,'clock')
                by_key.setdefault((*key,i),[]).append([*times,sum(times)])
    rows=[]
    for case,method in itertools.product(CASES,METHODS):
        row=dict(case=case,method=method,blocks=c['blocks'],samples=c['reps']*c['blocks'])
        pairs=[]
        for k,label in enumerate(['before','after']):
            key=case,method,k
            size=sizes[key]
            if not c['compare_scroll'] or method!='scroll':
                require(size==sizes[case,method,0],('packet changed',key))
            for col,value in zip(['bytes','reused','predicted'],size,strict=True):
                row[label+'_'+col]=value
            blocks=[[median(values) for values in zip(*by_key[*key,i],strict=True)]
                    for i in range(1,c['blocks']+1)]
            for col,values in zip((*TIMES,'total_us'),zip(*blocks,strict=True),strict=True):
                row[label+'_'+col]=median(values)
            pairs.append([b[-1] for b in blocks])
        row['change_pct']=round(median(100*(b/a-1) for a,b in zip(*pairs,strict=True)),2)
        row['faster_blocks']=sum(b<a for a,b in zip(*pairs,strict=True))
        rows.append(row)
    return rows


if __name__=='__main__':
    parser=argparse.ArgumentParser()
    parser.add_argument('path',type=Path,nargs='?')
    parser.add_argument('--before',type=Path)
    parser.add_argument('--after',type=Path)
    parser.add_argument('--reps',type=int,choices=range(1,1001),default=16,metavar='N')
    parser.add_argument('--blocks',type=int,choices=range(2,21,2),default=4)
    parser.add_argument('--cpu',type=int)
    parser.add_argument('--compare-scroll',action='store_true',help='allow changed Scroll output')
    parser.add_argument('--out',type=Path)
    args=parser.parse_args()
    if args.path:
        require(not args.before and not args.after,'analyze or collect')
        path=args.path
    else:
        require(args.before and args.after,'two executables required')
        path=run(args)
    rows=analyze(path)
    write_csv(args.out or path/'summary.csv',rows)
    print('case method | bytes before/after | total us before/after | paired % faster blocks')
    for r in rows:
        print(*[r[k] for k in ['case','method','before_bytes','after_bytes','before_total_us',
                               'after_total_us','change_pct','faster_blocks']])
