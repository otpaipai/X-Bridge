#!/usr/bin/env python3
"""Verify one matching synthetic press, release, numbered response and visible
marker per action. All clocks belong to the same Linux kernel.
"""
import argparse
import itertools
import json
from pathlib import Path
from statistics import median

from rtt_report import numeric,read
from summarize import percentile,require,write_csv


def correlate(out,run,cycles):
    epoch=int(run['epoch'])
    base=out/f'{epoch:04d}'
    local=epoch==0
    app,probe=[numeric(base.with_suffix(ext)) for ext in ['.tx','.rx']]
    count=18*cycles
    require(len(app)==count+1 and len(probe)==count==int(run['events']),'lost event')
    require(app[0]['seq']==0 and app[0]['button']==0,'missing initial marker')
    require(local or int(run['final_diff'])==0,'final pixels')
    prev=app[0]['synced_us']
    result=[]
    for i,(a,p) in enumerate(zip(app[1:],probe,strict=True),1):
        b=[1,8,9][(i-1)%3]
        gap=[7,48,205,22,103,312][((i-1)//3)%6]
        require(a['seq']==p['seq']==i and a['button']==p['button']==b and
                p['gap_ms']==gap and p['samples']>=1,('input',epoch,i))
        sent=p['sent_us']
        seen=p['seen_us']
        require(prev+gap*1000<=sent<=p['flushed_us']<=seen and sent<=p['previous_us']<=seen,
                ('outer clock',epoch,i))
        require(sent<=a['received_us']<=a['submitted_us']<=seen and
                a['submitted_us']<=a['synced_us']<=a['released_us'],('remote clock',epoch,i))
        # A different client's XSync may return after the marker has been read.
        result.append(dict(epoch=epoch,route=run['route'],rtt_ms=run['rtt_ms'],depth=run['depth'],
            pair=run['pair'],seq=i,button=b,gap_ms=gap,
            input_us=a['received_us']-sent,prepare_us=a['submitted_us']-a['received_us'],
            display_us=seen-a['submitted_us'],total_us=seen-sent,
            last_check_us=seen-p['previous_us'],samples=p['samples'],
            release_observed_us=a['released_us']-sent))
        prev=seen
    return result


def analyze(out):
    config=json.loads((out/'options.json').read_text())
    local=dict(epoch=0,route='local',rtt_ms=0,depth=0,pair=0,**json.loads((out/'local.json').read_text()))
    rows=correlate(out,local,config['cycles'])
    if not config['local_only']:
        runs=read(out/'runs.csv')
        plan=sorted(itertools.product(range(1,1+config['blocks']),config['routes'],config['rtt'],config['depths']))
        require(sorted((int(r['pair']),r['route'],int(r['rtt_ms']),int(r['depth'])) for r in runs)==plan,
                'missing or repeated runs')
        for i,r in enumerate(runs,1):
            require(int(r['epoch'])==i and r['paint']==config['paint'],'sequence')
            if config.get('netem'):
                from netem import verify
                verify(config,r)
            else:
                require(all(int(r[d+'_delay_us'])+1>=int(r['rtt_ms'])*500 and
                            0<int(r[d+'_peak'])<128 for d in ['up','down']),'delay relay')
            rows.extend(correlate(out,r,config['cycles']))
    write_csv(out/'events.csv',rows)
    return rows


def report(rows):
    print('route rtt depth n | input90 display90 total50/90/99 quiet90 probe99 ms')
    key=lambda r:(r['route'],int(r['rtt_ms']),int(r['depth']))
    for label,events in itertools.groupby(sorted(rows,key=key),key=key):
        group=list(events)
        for r in group:
            require(int(r['input_us'])+int(r['prepare_us'])+int(r['display_us'])==int(r['total_us'])
                    and 0<=int(r['last_check_us'])<=int(r['total_us']),'incorrect derivation')
        def p(field,q,events=group):
            return percentile([int(r[field+'_us']) for r in events],q)/1000
        quiet=[r for r in group if int(r['gap_ms'])>=200]
        require(len(quiet)*3==len(group) and
                all(sum(int(r['button'])==b for r in group)*3==len(group) for b in (1,8,9)),'balance')
        values=[p('input',.9),p('display',.9),median(int(r['total_us']) for r in group)/1000,
                p('total',.9),p('total',.99),p('total',.9,quiet),p('last_check',.99)]
        print(*label,len(group),' '.join(f'{v:.2f}' for v in values))


if __name__=='__main__':
    parser=argparse.ArgumentParser()
    parser.add_argument('path',type=Path)
    path=parser.parse_args().path
    report(analyze(path) if path.is_dir() else read(path))
