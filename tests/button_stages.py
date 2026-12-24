#!/usr/bin/env python3
"""Check the 640x420 click workload against optional capture and viewer records.
Pairs by frame number. Only use the local shared monotonic clock for X11 times.
"""
import argparse
from pathlib import Path
from statistics import median

import click_report
from rtt_report import numeric,read as table
from summarize import read,require,percentile,write_csv


def inspect(root):
    receipt=read(root/'summary.json')
    c=receipt['config']
    require(c['capture_stats'] and c['cycles'] and receipt['final_diff']==receipt['held']==0,
            'need a complete capture and click run')
    app=receipt['reference']
    require(app.get('processes_verified') and app['transport']==c['route'] and
            app['encoding']==c['peer'] and app['depth']==c['depth'],'service, route or mode')
    log=numeric(root/'capture.csv')
    frames={r['frame']:r for r in log if r['updated']}
    require(log and log[0]['flags']&1 and {r['epoch'] for r in log}=={1} and
            all(a['slot']+1==b['slot'] and a['frame']+b['updated']==b['frame'] and
                a['publish_us']<=a['readback_end_us']<=b['publish_us']
                for a,b in zip(log,log[1:])),'incomplete capture')
    decoded=[{k:int(v) for k,v in r.items() if k!='event'}
             for r in table(root/'present.csv') if r['event']=='frame']
    require(list(frames)==[r['frame'] for r in decoded]==list(range(1,len(frames)+1)),
            'unapplied or skipped frame')
    for row in decoded:
        require(row['begin_us']<=row['read_us']<=row['decoded_us']<=row['applied_us']<=row['end_us']
                and row['bytes']<=frames[row['frame']]['wire_bytes'],'viewer sequence')
    output=[]
    runs=receipt['results']['click']
    require(len(runs)==c['blocks'],'blocks')
    for i,run in enumerate(runs,1):
        require(run['epoch']==i,'reordered block')
        events=click_report.correlate(root/'click',run,c['cycles'])
        tx=numeric(root/f'click/{i:04d}.tx')
        rx=numeric(root/f'click/{i:04d}.rx')
        for event,a,p in zip(events,tx[1:],rx,strict=True):
            # Full grid damage can be merged with a panel update. No other
            # full grid draw can be emitted before the next received press.
            matches=[r for r in frames.values()
                     if a['submitted_us']<=r['publish_us']<=p['seen_us'] and r['dirty']>=640*420]
            require(len(matches)==1,('ambiguous grid',i,event['seq']))
            r=matches[0]
            v=decoded[r['frame']-1]
            require(r['readback_end_us']<=p['seen_us'] and
                    r['predicted']<=r['translated']<=r['copied'],'capture counters')
            output.append(dict(service_sha256=app['service'],viewer_sha256=app['viewer'],
                               mode=c['peer'],transport=c['route'],paint=c['paint'],
                               wake=int(c['wake']),pressure=run['click_pressure_pct'],
                               publish_delay_us=r['publish_us']-a['submitted_us'],
                               decode_us=v['decoded_us']-v['read_us'],
                               apply_us=v['applied_us']-v['decoded_us'],
                               **{k:r[k] for k in ('frame','dirty','copied','patched','translated',
                                   'predicted','wire_bytes','capture_us','plan_us','encode_us')},
                               **event))
    require(len(set(r['frame'] for r in output))==len(output),'ambiguous markers')
    return output


if __name__=='__main__':
    p=argparse.ArgumentParser()
    p.add_argument('folders',nargs='+',type=Path)
    p.add_argument('--out',type=Path)
    args=p.parse_args()
    results=[]
    print('mode n cpu_pressure% | medians in us and bytes | total P90 us')
    fields='input_us publish_delay_us capture_us plan_us encode_us decode_us apply_us wire_bytes'.split()
    print(*fields)
    for i,root in enumerate(args.folders,1):
        rows=inspect(root)
        def med(name):
            values=[r[name] for r in rows if r[name] is not None]
            return round(median(values),1) if values else '-'
        print(rows[0]['mode'],len(rows),med('pressure'),'|',*map(med,fields),'|',
              percentile([r['total_us'] for r in rows],.9))
        results.extend(dict(run=i,**row) for row in rows)
    if args.out:
        write_csv(args.out,results)
