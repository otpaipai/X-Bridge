#!/usr/bin/env python3
"""Cross-check Xvfb publication times with the independent ticker.
All endpoints use the same host CLOCK_MONOTONIC in this loopback fixture.
"""
import argparse
from bisect import bisect_right
from collections import defaultdict
from pathlib import Path

import rtt_report
import visible_report
from summarize import percentile,read,require,write_csv


def check_meter(folder,summary,slots,conf):
    epoch=int(summary['epoch'])
    rx=rtt_report.numeric(folder/f'{epoch:04d}.csv')
    depth=int(summary['depth'])
    drain=depth if depth>1 else 0
    require(len(slots)==len(rx)+1+drain,(epoch,'baseline + measured replies + drain'))
    for r,s in zip(rx,slots[1:1+len(rx)],strict=True):
        require(s['updated']==r['changed'] and s['wire_bytes']==r['bytes'] and
                s['readback_end_us']<=r['applied_us'],(epoch,'mismatched response'))
    begin=rx[0]['applied_us']-rx[0]['elapsed_us']+conf['warm']*1000000
    return begin,begin+conf['seconds']*1000000


def calibration(tx,run,conf,begin,end):
    # The phase is relative to a warmup measurement, not a feedback loop.
    # Report any scheduling drift, even if the producer misses its deadline.
    offset=conf.get('align_us')
    result=dict(align_us='',target_us='',adjustment_verified=0,phase_samples=0,
                phase_500us=0,phase_p50_us='',phase_p99_us='',scheduled_on_target=0)
    if offset is None:
        return result
    target=int(run['target_us'])
    require(0<=target<16000 and conf['tick_us']==16000,'phase target')
    samples=[r for r in tx if begin<=r['submitted_us']<end]
    if 'adjustments' in tx[0]:
        expected=1 if 'paint' in conf else int(run['epoch'])
        start=next(r for r in tx if r['adjustments']==expected)
        require(start['submitted_us']<begin and start['due_us']%16000==target and
                all(r['adjustments']==expected and r['due_us']<=r['submitted_us'] for r in samples),
                (run['epoch'],'phase shift outside warmup or before deadline'))
        result['adjustment_verified']=1
        result['scheduled_on_target']=sum(r['due_us']%16000==target for r in samples)
    errors=[abs((r['submitted_us']-target+8000)%16000-8000) for r in samples]
    result.update(align_us=offset,target_us=target,phase_samples=len(samples),
                  phase_500us=sum(v<=500 for v in errors),phase_p50_us=percentile(errors,.5),
                  phase_p99_us=percentile(errors,.99))
    return result


def analyze(folder):
    conf=read(folder/'options.json')
    require(conf['capture_stats'],'need --capture-stats')
    visible='paint' in conf
    summary=(visible_report if visible else rtt_report).analyze(folder)
    common_tx=None if visible else rtt_report.numeric(folder/'ticker.csv')
    captures=defaultdict(list)
    for slot in rtt_report.numeric(folder/'capture.csv'):
        captures[slot['epoch']].append(slot)
    require(sorted(captures)==list(range(1,len(summary)+1)),'partial capture')
    results=[]
    for run in summary:
        epoch=int(run['epoch'])
        slots=captures[epoch]
        if visible:
            tx=rtt_report.numeric(folder/f'{epoch:04d}.tx')
            probes=rtt_report.numeric(folder/f'{epoch:04d}.rx')
            begin,end=probes[0]['before_us'],probes[-1]['seen_us']
            require(sum(s['updated'] for s in slots)==run['logged_frames'],(epoch,'client log'))
        else:
            tx=common_tx
            begin,end=check_meter(folder,run,slots,conf)
        submitted=[r['submitted_us'] for r in tx]
        require(submitted[0]<begin<end<submitted[-1],'producer trace')
        require(len({s['attachment'] for s in slots})==1 and slots[0]['flags'] & 1,
                (epoch,'invalid baseline'))
        waits=[]
        after=[]
        matched=[]
        idle=publications=0
        for i,(s,nxt) in enumerate(zip(slots,slots[1:])):
            now=s['publish_us']
            require(s['first_damage_us']<=now<=s['readback_end_us']<=nxt['publish_us'] and
                    s['slot']+1==nxt['slot'] and s['frame']+nxt['updated']==nxt['frame'],
                    (epoch,i,'capture sequence'))
            if not (begin<=now<end):
                continue
            publications+=1
            if s['first_damage_us']:
                waits.append(now-s['first_damage_us'])
            if not s['updated']:
                idle+=1
                arrival=nxt['first_damage_us']
                if not arrival:
                    continue
                require(now<=arrival<=nxt['publish_us'],'time inversion')
                after.append(arrival-now)
                j=bisect_right(submitted,arrival)-1
                if j>=0 and arrival<=tx[j]['synced_us']:
                    matched.append(arrival-now)
        rate=run['visible_hz'] if visible else run['distinct_hz']
        require(publications>idle and waits,(epoch,'no samples'))
        results.append(dict(client='wine' if visible else 'linux',epoch=epoch,route=run['route'],
            rtt_ms=run['rtt_ms'],depth=run['depth'],paint=run.get('paint',''),
            period_us=conf.get('tick_us',16000),wake=int(conf['idle_wake']),
            block=run['pair'],seconds=conf['seconds'],submissions=run.get('submitted',run.get('source')),
            source_hz=run['source_hz'],observed_hz=rate,age90_us=run['age_p90_us'],
            host_pressure_pct=run.get('host_pressure_pct',''),
            gap90_us=run['gap_p90_us'],gap99_us=run['gap_p99_us'],
            publications=publications,idle=idle,next_damage=len(after),within_2ms=sum(v<=2000 for v in after),
            within_4ms=sum(v<=4000 for v in after),ticker_4ms=sum(v<=4000 for v in matched),
            wait50_us=percentile(waits,.5),wait90_us=percentile(waits,.90),
            wait99_us=percentile(waits,.99),**calibration(tx,run,conf,begin,end)))
    return results


if __name__=='__main__':
    parser=argparse.ArgumentParser()
    parser.add_argument('folders',type=Path,nargs='+')
    parser.add_argument('--out',type=Path)
    parser.add_argument('--require-phase',action='store_true',
                        help='require the calibrated deadline throughout the measurement')
    args=parser.parse_args()
    all_rows=[]
    for folder in args.folders:
        rows=analyze(folder)
        if args.require_phase:
            require(all(r['adjustment_verified'] and
                        r['scheduled_on_target']==r['phase_samples']>0 for r in rows),
                    'missed scheduled phase')
        keys=['publications','idle','within_2ms','within_4ms','ticker_4ms']
        print(folder.name,rows[0]['client'],'wake',rows[0]['wake'],
              {k:sum(r[k] for r in rows) for k in keys},'min observed/s',
              min(r['observed_hz'] for r in rows))
        all_rows.extend(rows)
    if args.out:
        write_csv(args.out,all_rows)
