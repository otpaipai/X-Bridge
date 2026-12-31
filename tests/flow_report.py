#!/usr/bin/env python3
"""Relate server admission to independently observed visible marker changes.

For constant-size test displays. A row in capture.csv describes the
window just before that capture. Its outstanding replies must be an exact
suffix of the preceding packets since ACKs are ordered.
"""
import argparse
from collections import defaultdict
import json
from pathlib import Path
from statistics import median

from rtt_report import numeric
from summarize import percentile,require,write_csv
from switch_report import phases
from visible_report import analyze,report


def verify(slots,run):
    depth=int(run['depth'])
    # Window feedback is automatic at depth >= 3. The separate CLI flag
    # still controls drag sampling, not whether receipts are measured.
    adaptive=depth>=3
    require(slots and slots[0]['flags']&1 and slots[0]['frame']==1 and
            len({s['attachment'] for s in slots})==1,'baseline')
    require(sum(s['updated'] for s in slots)==run['logged_frames'],'frame accounting')
    offset=0
    previous=None
    for i,s in enumerate(slots):
        if i:
            prev=slots[i-1]
            require(s['slot']==prev['slot']+1 and s['frame']==prev['frame']+s['updated']
                    and s['publish_us']>=prev['readback_end_us'],'slot order')
        if 'move_groups' in s:
            require(0<=s['move_groups']<=s['copy_calls'] and
                    s['move_groups']<=s['from_move'],'invalid group count')
            shift=s['phase_shift_us']
            if 0 < shift <= 750:
                # XBR3 VSync slewing only runs on the 8 ms adaptive drag
                # clock with a recent acknowledgement and an armed wake.
                require(i and s['credits'] and run.get('wake') and run.get('adaptive')
                        and slots[i-1]['credits'], ('unexpected vsync correction', i))
            elif shift:
                # All fixtures in this report use a 16 ms target period.
                require(shift==4000 and i>=4 and s['credits'] and run.get('wake'),
                        ('unexpected phase correction',i))
                # History still advances during cooldown. The last burst
                # need not be the most recent update when the hold expires.
                recent=[]
                for event in reversed(slots[max(0,i-9):i]):
                    if not event['updated'] or event['flags']&1 or not event['credits']:
                        break
                    recent.append(event['move_groups'])
                require(sum(a>=2 and b==0 for a,b in zip(recent,recent[1:]))>=2,
                        ('isolated movement burst',i))
        keys=['credits','window_limit','pending','pending_bytes','receipt_us','min_receipt_us',
              'deferred','admission_wait_us']
        require(all(s[k]>=0 for k in keys),'negative metric')
        if not s['credits']:
            require(not any(s[k] for k in keys),'poll included window state')
            offset=i+1
            previous=None
            continue
        credits,limit,pending=s['credits'],s['window_limit'],s['pending']
        require(0<limit<=credits<=depth and pending<limit and i-offset>=pending,
                ('bad admission',i))
        suffix=slots[i-pending:i]
        size=s['pending_bytes']
        require(size==sum(v['wire_bytes'] for v in suffix),('pending byte suffix',i))
        require(not any(v['flags']&1 for v in suffix),('overlap with reset',i))
        if size>=512*1024:
            # Above the normal limit ONLY a single frame may still be
            # outstanding. A capture may end up waiting again at enqueue.
            require(adaptive and depth==credits==limit and
                    (size==512*1024 or pending==1) and size<16*1024*1024,
                    ('unexpected large-frame overlap',i,size,pending))
        require(s['deferred']<=15 and (s['deferred'] or not s['admission_wait_us']),'deferrals')
        require(s['min_receipt_us']<=s['receipt_us']<2000000,'invalid elapsed time')
        if not adaptive:
            require(credits==limit and not(s['deferred']&2 or s['receipt_us']),'unexpected control')
        if previous is not None:
            require(credits<=previous['credits'],'renewed drain')
        previous=s


def collect(path):
    conf=json.loads((path/'options.json').read_text())
    require(conf['capture_stats'] and (conf['switch_mbps'] or conf.get('switch_rtt')),'need capture stats and rate switches')
    runs=analyze(path)
    report(runs)
    by_epoch=defaultdict(list)
    for row in numeric(path/'capture.csv'):
        by_epoch[row['epoch']].append(row)
    require(sorted(by_epoch)==list(range(1,len(runs)+1)),'missing or excess epoch')
    for run in runs:
        slots=by_epoch[int(run['epoch'])]
        verify(slots,run)
        start=int(run['switch_origin_us'])
        length=conf['seconds']*1000000//(len(conf['switch_mbps'] or conf['switch_rtt'])+1)
        for p in phases(path,conf,run):
            begin=start+(p['phase']-1)*length
            a,b=(begin,begin+1000000) if p['stage']=='transition' else (begin+1000000,begin+length)
            group=[s for s in slots if a<=s['publish_us']<b]
            require(group and all(s['credits']==int(run['depth']) for s in group),'window closed')
            require(p['depth']<=2 or max(s['receipt_us'] for s in group)>0,
                    'missing receipt timing')
            caps=[s['window_limit'] for s in group]
            p.update(slots=len(group),cap_min=min(caps),cap_median=median(caps),cap_max=max(caps),
                     pending_max=max(s['pending'] for s in group),
                     bytes_max=max(s['pending_bytes'] for s in group),
                     blocked=sum(bool(s['deferred']) for s in group),
                     by_feedback=sum(bool(s['deferred']&2) for s in group),
                     by_credit=sum(bool(s['deferred']&1) for s in group),
                     by_bytes=sum(bool(s['deferred']&4) for s in group),
                     by_baseline=sum(bool(s['deferred']&8) for s in group),
                     wait_p90_us=percentile([s['admission_wait_us'] for s in group],.9),
                     receipt_p90_us=percentile([s['receipt_us'] for s in group],.9),
                     minimum_us=min(s['min_receipt_us'] for s in group))
            yield p


if __name__=='__main__':
    parser=argparse.ArgumentParser()
    parser.add_argument('paths',type=Path,nargs='+')
    parser.add_argument('--out',type=Path)
    args=parser.parse_args()
    rows=[dict(run=i,**r) for i,path in enumerate(args.paths,1) for r in collect(path)]
    if args.out:
        write_csv(args.out,rows)
    print('verified',len(rows),'phases and transitions')
