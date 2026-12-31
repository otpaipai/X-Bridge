#!/usr/bin/env python3
"""Match outer Wine marker observations to the X11 producer, not its ACKs."""
import argparse
import itertools
import json
from pathlib import Path
from statistics import median

from rtt_report import numeric,read
from summarize import percentile,require,write_csv


def markers(path,conf,row):
    base=path/('%04d'%int(row['epoch']))
    tx=numeric(base.with_suffix('.tx'))
    rx=numeric(base.with_suffix('.rx'))
    require(len(tx)==int(row['final_marker']) and int(row['final_diff'])==0,'final state')
    last=0
    for n,event in enumerate(tx,1):
        require(event['frame']==n and last<=event['submitted_us']<=event['synced_us'],(base,n))
        last=event['synced_us']
    ages=[]
    seen=[]
    probes=[]
    current=prev=0
    for sample in rx:
        n=sample['frame']
        now=sample['seen_us']
        require(0<n<=len(tx) and n>=current,(base,'wrong or reversed marker',n,current))
        origin=tx[n-1]['submitted_us']
        require(prev<=sample['before_us']<=now and origin<=now,(base,n,'clock'))
        if current:
            probes.append(now-prev)
            if current!=n:
                ages.append(now-origin)
                seen.append(now)
        prev,current=now,n
    gaps=[b-a for a,b in zip(seen,seen[1:])]
    require(len(gaps)>1,'too few visible transitions')
    start=rx[0]['before_us']
    end=rx[-1]['seen_us']
    length=end-start
    require(conf['seconds']*1e6<=length<(conf['seconds']+.5)*1e6 and
            tx[0]['submitted_us']<start<end<tx[-1]['submitted_us'],(base,'sample interval'))
    source=sum(start<=r['submitted_us']<end for r in tx)
    result=dict(**row,seconds=conf['seconds'],warm=conf['warm'],audit=int(conf['audit']),
                observed_us=length,probe_samples=len(rx),source=source,distinct=len(ages),
                source_hz=round(source*1e6/length,3),visible_hz=round(len(ages)*1e6/length,3))
    for label,values in [('age',ages),('gap',gaps),('probe',probes)]:
        for p in (50,90,99):
            result[f'{label}_p{p}_us']=percentile(values,p/100)
    return result


def measure(path,conf,row):
    result=markers(path,conf,row)
    base=path/('%04d'%int(row['epoch']))
    timing=read(base.with_suffix('.log'))
    frames=[int(r['frame']) for r in timing if r['event']=='frame']
    require(frames and frames==list(range(1,len(frames)+1)),(base,'log sequence'))
    painted=[r for r in timing if r['event']=='paint']
    require(painted and len(frames)>=result['distinct'],(base,'paint sequence'))
    draws=[int(r['end_us'])-int(r['begin_us']) for r in painted]
    pixels=[int(r.get('source_pixels',0)) for r in painted]
    if row['paint']=='dirty':
        require(0<median(pixels)<1280*800,(base,'full repaints instead of partial'))
    result.update(logged_frames=len(frames),logged_draws=len(draws),
                source_pixels_p50=median(pixels),
                clipped=sum(r['event']=='clipped' for r in timing))
    for p in (50,90,99):
        result[f'draw_p{p}_us']=percentile(draws,p/100)
    return result


def analyze(path):
    config=json.loads((path/'options.json').read_text())
    data=[]
    for epoch,row in enumerate(read(path/'runs.csv'),1):
        require(int(row['epoch'])==epoch,'missing trial')
        if config.get('netem'):
            from netem import verify
            verify(config,row)
        result=measure(path,config,row)
        if config.get('mbps'):
            require(int(row['connections'])==1 and int(row['up_aux'])==int(row['down_aux'])==0
                    and all(0<int(row[d+'_queue_peak'])<=config['queue_kib']*1024+8192
                            for d in ('up','down')),'invalid link accounting')
        result.update(wake=int(config.get('idle_wake',False)),mbps=config.get('mbps',0),
                      adaptive=int(config.get('adaptive',int(row['depth'])>=3)),
                      scroll=int(config.get('scroll',False)))
        data.append(result)
    expected=sorted(itertools.product(range(1,config['blocks']+1),config['routes'],
                    config['rtt'],config['depths'],config.get('paint',['full'])))
    observed=sorted((int(r['pair']),r['route'],int(r['rtt_ms']),int(r['depth']),r['paint']) for r in data)
    require(observed==expected,'incomplete grid')
    return data


def report(data):
    print('route rtt_ms depth paint n | source_hz visible_hz viewer_cpu_% | age50/90/99 gap90/99 probe99 draw50/90 ms')
    key=lambda r:(r['route'],int(r['rtt_ms']),int(r['depth']),r['paint'])
    for group,rows in itertools.groupby(sorted(data,key=key),key):
        rows=list(rows)
        for r in rows:
            require(int(r['final_diff'])==0 and int(r['distinct'])>0 and
                    abs(float(r['visible_hz'])-int(r['distinct'])*1e6/int(r['observed_us']))<=.00051,
                    (group,'marker totals'))
            if 'net_packets' in r:
                require(int(r['tcp_samples'])>0 and int(r['net_packets'])>0 and
                        0<int(r['tcp_rtt_p50_us'])<=int(r['tcp_rtt_p90_us']) and
                        (int(r['loss_ppm']) or not int(r['net_drops'])),(group,'kernel link'))
            elif 'up_phase_1_us' in r:
                require(all(0<int(r[d+'_peak'])<128 and
                            int(r[d+'_phase_1_us'])>=group[1]*500-1 for d in ['up','down']),
                        (group,'first phase'))
            else:
                require(all(0<int(r[d+'_peak'])<128 and int(r[d+'_delay_us'])>=group[1]*500-1
                            for d in ['up','down']),(group,'relay'))
        def m(k):
            return median(float(r[k]) for r in rows)
        cpu=median(float(r['client_ms'])*100000/int(r['observed_us']) for r in rows)
        fields=['age_p50_us','age_p90_us','age_p99_us','gap_p90_us','gap_p99_us',
                'probe_p99_us','draw_p50_us','draw_p90_us']
        values=[m('source_hz'),m('visible_hz'),cpu,*(m(f)/1000 for f in fields)]
        print(*group,len(rows),' '.join(f'{v:.2f}' for v in values))


if __name__=='__main__':
    parser=argparse.ArgumentParser()
    parser.add_argument('path',type=Path)
    args=parser.parse_args()
    if args.path.is_dir():
        data=analyze(args.path)
        write_csv(args.path/'summary.csv',data)
    else:
        data=read(args.path)
    report(data)
