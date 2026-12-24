#!/usr/bin/env python3
"""Correlate the Linux test producer and receiver on CLOCK_MONOTONIC.
The interval ends before the last drain. Count distinct changes only.
"""
import argparse
from bisect import bisect_left
import csv
import itertools
import json
from pathlib import Path
from statistics import median

from summarize import percentile,require,write_csv


def read(path):
    with path.open() as f:
        return list(csv.DictReader(f))


def numeric(path):
    return [{k:int(v) for k,v in r.items()} for r in read(path)]


def measure(path,config,tx,submitted,run):
    epoch=int(run['epoch'])
    rows=numeric(path/f'{epoch:04d}.csv')
    require(len(rows)>2,(epoch,'no replies'))
    first=rows[0]['applied_us']-rows[0]['elapsed_us']
    start=first+config['warm']*1_000_000
    stop=start+config['seconds']*1_000_000
    require(rows[-1]['applied_us']>=stop,(epoch,'truncated'))
    sent=bisect_left(submitted,stop)-bisect_left(submitted,start)
    changes=[]
    samples=[]
    last=0
    prev=first
    for i,row in enumerate(rows):
        now=row['applied_us']
        n=row['frame']
        require(prev<=row['begin_us']<=now and now==row['elapsed_us']+first and
                row['changed'] in (0,1) and row['bytes']>=32,(epoch,i,'timing'))
        require(0<n<=len(tx) and n>=last and (i==0 or n==last or row['changed']),(epoch,i,'sequence'))
        require(submitted[n-1]<=now,(epoch,i,'negative age'))
        if start<=now<stop:
            if last and n!=last:
                changes.append(row)
            samples.append(row)
        prev,last=now,n
    require(len(changes)>1 and sent>0,(epoch,'no transition'))
    ages=[r['applied_us']-submitted[r['frame']-1] for r in changes]
    gaps=[b['applied_us']-a['applied_us'] for a,b in zip(changes,changes[1:])]
    require(all(g>0 for g in gaps),(epoch,'time order'))
    total=sum(r['bytes'] for r in samples)
    row=dict(**run,audit=int(config['audit']),warm=config['warm'],seconds=config['seconds'],
             submitted=sent,replies=len(samples),distinct=len(changes),
             source_hz=round(sent/config['seconds'],3),
             distinct_hz=round(len(changes)/config['seconds'],3),
             payload_bytes=total,bytes_per_change=round(total/len(changes),2))
    for label,values in [('age',ages),('gap',gaps)]:
        for p in (50,90,99):
            row[f'{label}_p{p}_us']=percentile(values,p/100)
    return row


def analyze(path,replace_from=None):
    config=json.loads((path/'options.json').read_text())
    start=config.get('first_block',1)
    stop=start+config['blocks']
    if replace_from is not None:
        require(start<replace_from<stop,'replacement must begin at a block boundary')
        stop=replace_from
    tx=numeric(path/'ticker.csv')
    submitted=[]
    last=0
    for n,r in enumerate(tx,1):
        require(n==r['frame'] and last<=r['submitted_us']<=r['synced_us'],('producer',n))
        submitted.append(r['submitted_us'])
        last=r['synced_us']
    data=[]
    for expected,run in enumerate(read(path/'runs.csv'),1):
        require(int(run['epoch'])==expected,(expected,'epoch'))
        if replace_from is not None and int(run['pair'])>=replace_from:
            continue
        data.append(measure(path,config,tx,submitted,run))
    wanted=sorted(itertools.product(range(start,stop),config['routes'],
                                    config['rtt'],config['depths']))
    require(sorted((int(r['pair']),r['route'],int(r['rtt_ms']),int(r['depth'])) for r in data)==wanted,
            'missing or repeated trial')
    return data


def restart(original,replacement):
    # Keep the original session epochs, including the restart at epoch 1.
    # No partial block or cherry-picked individual trial enters either side.
    a,b=[json.loads((p/'options.json').read_text()) for p in (original,replacement)]
    end=a.pop('first_block',1)+a.pop('blocks')
    first=b.pop('first_block',1)
    require(first+b.pop('blocks')==end and a==b,'different run plan')
    require((original/'sha256.txt').read_bytes()==(replacement/'sha256.txt').read_bytes(),
            'binary mismatch')
    data=[]
    for label,rows in [('initial',analyze(original,first)),('restarted',analyze(replacement))]:
        data.extend(dict(run=label,**row) for row in rows)
    return data


def report(data):
    print('route rtt_ms depth n | added_ms producer_hz applied_hz age-P50/P90/P99-ms gap-P90/P99-ms bytes/change')
    key=lambda r:(r['route'], int(r['rtt_ms']),int(r['depth']))
    for group,rows in itertools.groupby(sorted(data,key=key),key):
        rows=list(rows)
        for r in rows:
            require(int(r['distinct'])<=int(r['replies']) and int(r['distinct'])>1
                    and abs(float(r['distinct_hz'])-int(r['distinct'])/int(r['seconds']))<.0006,
                    (group,'counts'))
            require(all(0<int(r[d+'_peak'])<128 and int(r[d+'_delay_us'])>=group[1]*500-1
                        for d in ['up','down']),(group,'relay'))
        def value(k):
            return median(float(r[k]) for r in rows)
        fields=['age_p50_us','age_p90_us','age_p99_us','gap_p90_us','gap_p99_us']
        values=[(value('up_delay_us')+value('down_delay_us'))/1000,value('source_hz'),value('distinct_hz'),
                *(value(k)/1000 for k in fields),value('bytes_per_change')]
        print(*group,len(rows),' '.join(f'{v:.2f}' for v in values))


if __name__=='__main__':
    parser=argparse.ArgumentParser()
    parser.add_argument('path',type=Path)
    parser.add_argument('--restart',type=Path,help='replace a whole suffix of blocks after interruption')
    args=parser.parse_args()
    if args.path.is_dir():
        result=restart(args.path,args.restart) if args.restart else analyze(args.path)
        write_csv(args.path/('combined.csv' if args.restart else 'summary.csv'),result)
    else:
        require(not args.restart,'a restart requires raw data')
        result=read(args.path)
    report(result)
