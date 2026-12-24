#!/usr/bin/env python3
"""Validate button timing, shared-link coverage, file overlap and final state."""
import argparse
import itertools
import json
from pathlib import Path

import click_report
from rtt_report import read
from summarize import percentile,require,write_csv


def analyze(folder):
    c=json.loads((folder/'options.json').read_text())
    rows=read(folder/'runs.csv')
    rates=c.get('file_mbps',[0])
    expect=sorted((i,route,a,v) for i,route,a in
                  itertools.product(range(1,c['blocks']+1),c['routes'],c['actions'])
                  for v in ([0] if a=='idle' else rates))
    require(sorted((int(r['pair']),r['route'],r['action'],int(r.get('file_mbps',0))) for r in rows)
            ==expect,'incomplete trials')
    events=[]
    for epoch,row in enumerate(rows,1):
        require(int(row['epoch'])==epoch and int(row['depth'])==c['depth'] and
                int(row['rtt_ms'])==c['rtt'] and row['paint']==c['paint'],'wrong configuration')
        action=row['action']
        active=action!='idle'
        rate=int(row.get('file_mbps',0))
        size=int(row['file_bytes'])
        require(int(row['matched'])==int(active) and int(row['held'])==0 and
                0<int(row['close_us'])<11_000_000,'integrity or detach')
        require(int(row['connections'])=={'idle':1,'upload':2,'download':3}[action],
                'unexpected number of connections')
        for direction in ['up','down']:
            require(0<int(row[direction+'_peak'])<128 and
                    int(row[direction+'_delay_us'])+1>=500*c['rtt'] and
                    0<int(row[direction+'_queue_peak'])<=1024*c['kib']+3*4096,
                    'relay accounting')
        if active:
            start,stop=int(row['start_bytes']),int(row['end_bytes'])
            require(0<start<stop<size==c['mbps']*125000*10*c['cycles'],'no full overlap')
            if rate:
                # Ignore an initial socket backlog and one partial sample.
                minimum=(size-start-2*65536)*8/rate
                require(int(row['remaining_us'])>=.96*minimum,'rate exceeded')
            require(int(row[('up' if action=='upload' else 'down')+'_aux'])>=size,
                    'file bypassed bottleneck')
        else:
            require(size==int(row['up_aux'])==int(row['down_aux'])==0,'traffic in idle control')
        for event in click_report.correlate(folder,row,c['cycles']):
            events.append(dict(event,action=action,mbps=c['mbps'],kib=c['kib'],file_mbps=rate,
                               shift=event['seq']%2))
    write_csv(folder/'events.csv',events)
    return events


def report(rows):
    print('route action file_mbps n | input90 release90 visible50/90/99 ms')
    key=lambda r:(r['route'],r['action'],int(r['file_mbps']))
    for label,items in itertools.groupby(sorted(rows,key=key),key):
        group=list(items)
        def p(field,q=.9):
            return round(percentile([int(r[field+'_us']) for r in group],q)/1000,2)
        print(*label,len(group),p('input'),p('release_observed'),p('total',.5),
              p('total'),p('total',.99))


if __name__=='__main__':
    parser=argparse.ArgumentParser()
    parser.add_argument('path',type=Path)
    args=parser.parse_args()
    report(analyze(args.path) if args.path.is_dir() else read(args.path))
