#!/usr/bin/env python3
"""Pair each deliberate high-entropy update with the first matching Win32 paint.
Only interval lengths are compared between clocks, never absolute timestamps.
"""
import argparse
import csv
from itertools import groupby
import json
from pathlib import Path
from statistics import median

from slow_report import summarize


def read(path):
    with path.open() as f:
        return list(csv.DictReader(f))


def check(ok,message):
    if not ok:
        raise ValueError(message)


def merge(group,source):
    frames=[]
    paints=[]
    for row in read(source):
        kind=row.pop('event')
        item={k:int(v) for k,v in row.items()}
        check(item['end_us']>=item['begin_us'],'clock went backwards')
        if kind=='frame':
            chain=[item[k] for k in ['begin_us','read_us','decoded_us','applied_us','end_us']]
            check(sorted(chain)==chain,'out of order client')
            frames.append(item)
        elif kind=='paint':
            paints.append(item)
        elif kind!='clipped':
            raise ValueError(kind)
    # XPutImage may span multiple X requests and multiple frames. Each
    # rotation has one known long read. Require the complete noise image
    # between two gates, then match the last part with an actual GDI call.
    threshold=min(float(g['pause_ms']) for g in group)*1000-1000
    starts=[i for i,f in enumerate(frames) if i>0 and f['read_us']-f['begin_us']>=threshold]
    check(len(starts)==len(group) and frames[0]['frame']==1 and frames[0]['bytes']>=2_100_000,
          (source,len(group),starts))
    samples=[]
    for event,i,j in zip(group,starts,starts[1:]+[len(frames)],strict=True):
        total=0
        parts=[]
        for part in frames[i:j]:
            parts.append(part)
            total+=part['bytes']
            if total>=2_130_000:
                break
        check(2_130_000<=total<=2_220_000,(source,i,j,total))
        frm=parts[-1]
        f=frm['frame']
        painted=next((p for p in paints if p['frame']>=f and p['end_us']>=frm['applied_us']),None)
        check(painted is not None,(source,f,'no GDI receipt'))
        # Caption/window exposure can produce another WM_PAINT, and the
        # viewer deliberately coalesces wake-ups. Keep the actual frame.
        def elapsed(start,end):
            return sum(p[end]-p[start] for p in parts)/1000
        pause=float(event['pause_ms'])
        extra=elapsed('begin_us','read_us')-pause
        check(extra>=-1,(source,f,extra))
        samples.append(dict(**event,frame=f,frame_bytes=total,parts=len(parts),paint_frame=painted['frame'],
             poll_less_pause_ms=round(extra,3),
             decode_ms=elapsed('read_us','decoded_us'),
             apply_ms=elapsed('decoded_us','applied_us'),
             ack_ms=elapsed('applied_us','end_us'),
             draw_ms=(painted['end_us']-painted['begin_us'])/1000,
             read_to_paint_ms=(painted['end_us']-frm['read_us'])/1000,
             total_less_pause_ms=round((painted['end_us']-parts[0]['begin_us'])/1000-pause,3)))
    return samples


def report(path):
    rows=read(path)
    print('route mode n exact split | relay poll-excl-pause decode apply ack draw read-to-paint total-less-pause comparison attempts check')
    key=lambda row:(row['route'],row['mode'])
    for (route,mode),group in groupby(sorted(rows,key=key),key):
        data=list(group)
        print(route,mode,len(data),sum(r['frame']==r['paint_frame'] for r in data),
              sum(int(r['parts'])>1 for r in data),
              ' '.join(f'{median(float(r[k]) for r in data):.3f}' for k in
                ['relay_ms','poll_less_pause_ms','decode_ms','apply_ms','ack_ms','draw_ms',
                 'read_to_paint_ms','total_less_pause_ms','comparison_ms','attempts','check_ms']))


def paired_report(path,blocks,rounds,routes):
    """Check crossovers and compare one median per connection."""
    check(blocks>1 and rounds%blocks==0,'each block needs the same number of rounds')
    rows=read(path)
    metrics=('relay_ms','poll_less_pause_ms','read_to_paint_ms','total_less_pause_ms')
    print('route pair order | duplex minus inline medians (ms):',' '.join(metrics))
    for route in routes:
        deltas=[]
        prev=None
        for block in range(blocks):
            selected=[r for r in rows if r['route']==route and
                      (int(r['round'])-1)//(rounds//blocks)==block]
            trials={m:[r for r in selected if r['mode']==m] for m in ('duplex','inline')}
            epochs={m:{int(r['epoch']) for r in g} for m,g in trials.items()}
            check(all(len(e)==1 for e in epochs.values()),epochs)
            d,i=(next(iter(epochs[m])) for m in ('duplex','inline'))
            check(abs(d-i)==1 and (prev is None or prev!=(d<i)),epochs)
            prev=d<i
            differences=[median(float(r[k]) for r in trials['duplex'])-
                         median(float(r[k]) for r in trials['inline']) for k in metrics]
            deltas.append(differences)
            print(route,block+1,'DI' if prev else 'ID',*(f'{n:+.3f}' for n in differences))
        for metric,values in zip(metrics,zip(*deltas),strict=True):
            print(route,metric,f'{median(values):+.3f}',sum(n<0 for n in values),'lower of',blocks)


def main():
    p=argparse.ArgumentParser()
    p.add_argument('path',type=Path)
    p.add_argument('--out',type=Path)
    p.add_argument('--rounds',type=int,default=5)
    p.add_argument('--blocks',type=int,default=1,help='paired blocks per route within --rounds')
    p.add_argument('--routes',choices=['tls','ssh','jump'],nargs='+',default=['tls','ssh','jump'])
    args=p.parse_args()
    path=args.path
    if path.is_dir():
        conf=json.loads((path/'options.json').read_text())
        rows=read(path/'samples.csv')
        combined=[]
        for (epoch,route,mode),group in groupby(rows,lambda row:(int(row['epoch']),row['route'],row['mode'])):
            check(route in ('tls','ssh','jump') and mode in ('inline','duplex'),'name')
            prefix=f'{epoch:03d}-' if 'blocks' in conf else ''
            combined.extend(merge(list(group),path/f'{prefix}{route}-{mode}.csv'))
        path=args.out or path/'combined.csv'
        with path.open('w',newline='') as f:
            writer=csv.DictWriter(f,fieldnames=combined[0].keys())
            writer.writeheader()
            writer.writerows(combined)
        args.blocks=conf.get('blocks',1)
        args.rounds=conf['rounds']*args.blocks
        args.routes=conf.get('routes',['tls','ssh','jump'])
        summarize(path,args.rounds,conf['stall_ms'],args.routes)
    else:
        summarize(path,args.rounds,400,args.routes)
    report(path)
    if args.blocks>1:
        paired_report(path,args.blocks,args.rounds,args.routes)


if __name__=='__main__':
    main()
