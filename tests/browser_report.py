#!/usr/bin/env python3
"""Cross-check physical wheel events, a scrolling content ruler and capture slots."""
import argparse
import hashlib
from pathlib import Path

from flow_report import verify as verify_slots
from rtt_report import numeric
from summarize import read,require,write_csv,percentile


def trace(path,origin,direction):
    rows=numeric(path)
    require(rows and rows[0]['before_us']<origin and rows[-1]['seen_us']>origin,'observation')
    positions=[rows[0]['position']]
    changes=[]
    gaps=[]
    prev=0
    for r in rows:
        a,b,p=r['before_us'],r['seen_us'],r['position']
        require(prev<=a<=b and 0<=p<14400,'ruler sample')
        if prev:
            gaps.append(b-prev)
        if p!=positions[-1]:
            require(b>origin,'premature scroll')
            positions.append(p)
            changes.append(b)
        prev=b
    require(len(changes)>=2 and (positions[-1]-positions[0])*direction>1000,'scroll extent')
    require(prev-changes[-1]>150000,'ruler still moving')
    delta=[b-a for a,b in zip(changes,changes[1:])]
    return dict(first_us=changes[0]-origin,last_us=changes[-1]-origin,
                start=positions[0],end=positions[-1],changes=len(changes),
                reverse=sum((b-a)*direction<0 for a,b in zip(positions,positions[1:])),
                gap90_us=percentile(delta,.9),sample_p99_us=percentile(gaps,.99),
                sample_max_us=max(gaps)),prev


def collect(root):
    report=read(root/'report.json')
    opt=report['options']
    require(opt['motion'] and opt['win32'],'missing viewer')
    capture=root/'capture.csv'
    require(hashlib.sha256(capture.read_bytes()).hexdigest()==report['capture_sha256'],
            'different capture counters')
    slots=numeric(capture)
    routes=['tls'] if opt['tls_only'] else ['tls','ssh','jump']
    require(sorted(set(s['epoch'] for s in slots))==list(range(1,len(routes)+1)),'epochs')
    require(len(report['samples'])==1+4*len(routes),'navigation count')
    last_slot=None
    for epoch,route in enumerate(routes,1):
        stream=[s for s in slots if s['epoch']==epoch]
        if last_slot is not None:
            require(last_slot+1==stream[0]['slot'],'missing slots across reconnect')
        last_slot=stream[-1]['slot']
        verify_slots(stream,dict(depth=6,wake=True,adaptive=opt['adaptive'],logged_frames=stream[-1]['frame']))
        local=[r for r in report['samples'] if r['epoch']==epoch]
        expected=[(8,1,'first'),(9,1,'second'),(5,1,'scrolled'),(4,3,'second')]
        if epoch==1:
            expected.insert(0,(1,1,'second'))
        require([(r['button'],r['count'],r['page']) for r in local]==expected and
                all(r['pixel_diff']==0 and r['route']==route for r in local),'navigation')
        events=read(root/f'{epoch}.json')
        require([(r['interval_ms'],r['code']) for r in events]==
                [(ms,k) for ms in [32,16] for k in 'oi'],'burst sequence')
        previous_end=0
        for row in events:
            require(row['name']==f"{epoch}-{row['interval_ms']}-{row['code']}",'trace identity')
            n=row['count']
            require(row['route']==route and row['epoch']==epoch and row['final_diff']==0 and n==48,
                    'event metadata')
            times=row['sent_us']
            require(len(times)==n and 0<=times[0]<times[-1]<=row['barrier_us'] and
                    all(a<b for a,b in zip(times,times[1:])),'schedule')
            for k in ['injected','received']:
                clock=row['physical_ms'][k]
                require(len(clock)==row['physical'][k]==2*n and clock[0]==0 and
                        all(a<=b for a,b in zip(clock,clock[1:])),'wheel sequence')
            origin=row['begin_us']
            require(previous_end<origin,'overlapping bursts')
            rec=dict(route=route,epoch=epoch,graphics=opt['graphics'],audit=int(opt['audit']),
                     adaptive=int(opt['adaptive']),interval_ms=row['interval_ms'],
                     direction='down' if row['code']=='o' else 'up',detents=n,
                     elapsed_us=times[-1]-times[0],arrival_ms=row['physical_ms']['received'][-1],
                     final_diff=0)
            for label in ['source','outer']:
                info,end=trace(root/(row['name']+'-'+label+'.csv'),origin,1 if row['code']=='o' else -1)
                require(end-origin>row['barrier_us'],'ruler ended early')
                rec.update({label+'_'+k:v for k,v in info.items()})
            require(all(rec['source_'+k]==rec['outer_'+k] for k in ('start','end')),'ruler endpoints')
            previous_end=end
            ticks=[s for s in stream if origin<=s['publish_us']<end]
            require(len(ticks)>2 and all(s['credits']==6 for s in ticks),'capture timing')
            rec.update(slots=len(ticks),cap_min=min(s['window_limit'] for s in ticks),
                       cap_max=max(s['window_limit'] for s in ticks),
                       bytes_max=max(s['pending_bytes'] for s in ticks))
            for key in ['updated','translated','patched','wire_bytes','plan_us','encode_us']:
                rec[key]=sum(s[key] for s in ticks)
            yield rec


def report(root):
    rows=list(collect(root))
    write_csv(root/'summary.csv',rows)
    print('route ms direction detents | changes source outer | first ms | wire B')
    for r in rows:
        print(*[r[k] for k in ('route','interval_ms','direction','detents','source_changes',
              'outer_changes')],r['outer_first_us']/1000,r['wire_bytes'])


if __name__=='__main__':
    p=argparse.ArgumentParser()
    p.add_argument('path',type=Path)
    report(p.parse_args().path)
