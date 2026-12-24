#!/usr/bin/env python3
"""Separate the first second after each rate switch from the steady interval.
The synthetic X11 producer, relay and outer Wine marker share a monotonic clock.
"""
import argparse
import json
from pathlib import Path
from statistics import median

from rtt_report import numeric
from summarize import percentile,require,write_csv
from visible_report import analyze,report


def phases(path,conf,trial):
    epoch=int(trial['epoch'])
    tx=numeric(path/f'{epoch:04d}.tx')
    rx=numeric(path/f'{epoch:04d}.rx')
    seen=[(r['seen_us'],r['seen_us']-tx[r['frame']-1]['submitted_us'])
          for prev,r in zip(rx,rx[1:]) if prev['frame']!=r['frame']]
    origin=int(trial['switch_origin_us'])
    rtt=[int(trial['rtt_ms']),*conf.get('switch_rtt',[])]
    rates=[conf.get('mbps',0),*conf.get('switch_mbps',[])]
    n=max(len(rates),len(rtt))
    require(len(rates)==1 or len(rtt)==1 or len(rates)==len(rtt),'unequal phase counts')
    varied_rtt=len(rtt)>1
    if len(rates)==1:
        rates*=n
    if not varied_rtt:
        rtt*=n
    require(n>=2 and 0<=rx[0]['before_us']-origin<100000 and
            conf['seconds']%n==0 and conf['seconds']>=4*n and
            rx[-1]['seen_us']>=origin+1000000*conf['seconds'],'missing sampling coverage')
    span=1000000*conf['seconds']//n
    for i,rate in enumerate(rates):
        start=origin+i*span
        if varied_rtt:
            require(all(int(trial[f'{direction}_phase_{i+1}_us'])+1>=rtt[i]*500
                        for direction in ['up','down']),'delay receipt')
        window=rx[0]['seen_us'] if not i else start
        for stage,a,b in [('transition',window,start+1000000),('steady',start+1000000,start+span)]:
            changes=[(ts,age) for ts,age in seen if a<=ts<b]
            ages=[age for ts,age in changes]
            source=sum(a<=r['submitted_us']<b for r in tx)
            # Include empty periods at the edges even in case a change stalls.
            instants=[a,*[ts for ts,age in changes],b]
            require(source>0 and len(ages)>=2 and min(ages)>=0,'too few delivered markers')
            yield dict(epoch=epoch,route=trial['route'],rtt_ms=rtt[i],
                       depth=int(trial['depth']),pair=int(trial['pair']),paint=trial['paint'],
                       scroll=trial['scroll'],adaptive=trial['adaptive'],wake=trial['wake'],
                       phase=i+1,mbps=rate,stage=stage,observed_us=b-a,source=source,
                       distinct=len(ages),source_hz=round(source*1e6/(b-a),3),
                       visible_hz=round(len(ages)*1e6/(b-a),3),age_p50_us=median(ages),
                       age_p90_us=percentile(ages,.9),age_p99_us=percentile(ages,.99),
                       max_gap_us=max(y-x for x,y in zip(instants,instants[1:])),
                       final_diff=int(trial['final_diff']))


def collect(path):
    conf=json.loads((path/'options.json').read_text())
    data=analyze(path)
    report(data)
    for trial in data:
        sections=list(phases(path,conf,trial))
        for r in sections:
            if r['stage']=='steady':
                print('phase',r['phase'],r['route'],r['rtt_ms'],r['mbps'],'Mbps',
                      r['visible_hz'],'Hz',r['age_p90_us']/1000,'ms P90')
            yield r


if __name__=='__main__':
    p=argparse.ArgumentParser()
    p.add_argument('paths',type=Path,nargs='+')
    p.add_argument('--out',type=Path)
    args=p.parse_args()
    rows=[dict(run=i,**row) for i,path in enumerate(args.paths,1) for row in collect(path)]
    if args.out:
        write_csv(args.out,rows)
