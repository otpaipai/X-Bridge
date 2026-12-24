#!/usr/bin/env python3
"""Reconstruct each comparison from raw input and sampled marker pairs."""
import argparse
import json
from pathlib import Path
import re
from statistics import median

from click_report import correlate
from rtt_report import read
from summarize import require,percentile,write_csv
from visible_report import markers


def check_reference(peer,ref):
    require(peer in ('tiger','xpra','pixels','default','optimized','scroll'),'peer')
    for name in ('server','viewer'):
        require(re.fullmatch('[0-9a-f]{64}',ref[name]),name)
    if peer=='xpra':
        require(ref['encoding']=='eda' and ref['tile_cache'] is False and
                ref['transport']=='ssh' and re.fullmatch('[0-9a-f]{40}',ref['head']),'Xpra options')
        require(any(k.endswith('.encoding') and v=='eda' for k,v in ref['counters'].items())
                and any(k.endswith('.total_frames.eda') and v>0 for k,v in ref['counters'].items())
                and not any('.total_frames.tile' in k and v for k,v in ref['counters'].items()),
                'Xpra did not encode EDA updates without tiles')
    elif peer=='tiger':
        require(ref['encoding']=='Tight' and ref['jpeg'] is False and ref['transport']=='unix',
                'TigerVNC options')
    else:
        require(ref.get('processes_verified') and
                all(re.fullmatch('[0-9a-f]{64}',ref[k]) for k in ('service','cli')),
                'unverified service')
        require(peer==ref['encoding'] and ref['transport'] in ('tls','ssh','jump'),
                'X-Bridge options')


def analyze(path):
    summary=json.loads((path/'summary.json').read_text())
    c=summary['config']
    peer=c['peer']
    ref=summary['reference']
    check_reference(peer,ref)
    require(summary['held']==summary['final_diff']==0 and c['cycles'] and c['seconds'] and
            c['tick_us']==16000 and c['warm']==2 and not c['audit'] and
            ref['transport']==c['route'],'incomplete fixture')
    programs=summary['probes']
    require(set(programs)=={'button_clock','ticker','marker_probe','inspect_x11','Xvfb'} and
            all(re.fullmatch('[0-9a-f]{64}',v) for v in programs.values()),'programs')
    if peer not in ('xpra','tiger'):
        require(c['wake']==ref['wake'] and c['paint']==ref['paint'] and 1<=c['depth']==ref['depth']<=8,
                'wrong client')
        frames=[int(r['frame']) for r in read(path/'present.csv') if r['event']=='frame']
        require(frames and frames==list(range(1,len(frames)+1)),'frame sequence')
    else:
        require(not c['wake'] and c['paint'] is None and not c['depth'],'X-Bridge flags')
    tests=summary['results']
    require(len(tests['click'])==len(tests['ticker'])==c['blocks'],'blocks')
    data=[]
    for i,(click,tick) in enumerate(zip(tests['click'],tests['ticker'],strict=True),1):
        require(click['epoch']==click['pair']==tick['epoch']==i and
                click['route']==peer and click['depth']==c['depth'] and click['rtt_ms']==0,
                'sequence')
        events=correlate(path/'click',click,c['cycles'])
        row=markers(path/'ticker',c,{k:tick[k] for k in
                    ['epoch','client_ms','final_marker','final_diff','host_pressure_pct'] if k in tick})
        require(row==tick,'ticker summary disagrees with trace')
        clicks=dict(clicks=len(events),idle_clicks=sum(r['gap_ms']>=200 for r in events))
        for key in ('input','display','total','release_observed','last_check'):
            for p in (50,90,99):
                clicks[f'{key}_p{p}_us']=percentile([r[key+'_us'] for r in events],p/100)
        data.append(dict(peer=peer,route=c['route'],depth=c['depth'],paint=c['paint'] or '',
                         wake=int(c['wake']),click_pressure_pct=click.get('click_pressure_pct'),
                         **row,**clicks))
    return data,programs,(c['warm'],c['seconds'],c['tick_us'],c['cycles'],c['blocks'])


def main():
    p=argparse.ArgumentParser()
    p.add_argument('runs',type=Path,nargs='+')
    p.add_argument('--out',type=Path)
    args=p.parse_args()
    all_rows=[]
    previous=None
    print('peer transport depth paint wake blocks | source visible age90 gap99 probe99 | clicks input90 total50/90/99 ms')
    for run in args.runs:
        rows,programs,config=analyze(run)
        require(previous is None or previous==(programs,config),'different probes or workloads')
        previous=programs,config
        all_rows.extend(rows)
        def med(key):
            divisor=1000 if key.endswith('_us') else 1
            return round(median(r[key] for r in rows)/divisor,2)
        print(*[rows[0][k] for k in ('peer','route','depth','paint','wake')],len(rows),
              *map(med,['source_hz','visible_hz','age_p90_us','gap_p99_us','probe_p99_us']),
              sum(r['clicks'] for r in rows),
              *map(med,['input_p90_us','total_p50_us','total_p90_us','total_p99_us']))
    if args.out:
        write_csv(args.out,all_rows)


if __name__=='__main__':
    main()
