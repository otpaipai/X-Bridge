#!/usr/bin/env python3
"""Validate the isolated Linux TCP path against server, client and viewer traces."""
import argparse
from collections import defaultdict
from pathlib import Path
from statistics import median

from capture import sha
from flow_report import verify
from rtt_report import numeric
from summarize import percentile,read,require,write_csv
from visible_report import analyze


def collect(path):
    cfg=read(path/'options.json')
    require(cfg.get('netem') and cfg['capture_stats'] and cfg['tick_us']==16000 and
            not cfg['switch_rtt'] and not cfg['mbps'],'expected constant-rate netem observation')
    traces=defaultdict(list)
    for slot in numeric(path/'capture.csv'):
        traces[slot['epoch']].append(slot)
    runs=analyze(path)
    require(sorted(traces)==list(range(1,len(runs)+1)),'epoch mismatch')
    for run in runs:
        epoch=int(run['epoch'])
        slots=traces[epoch]
        verify(slots,run)
        probes=numeric(path/f'{epoch:04d}.rx')
        start,end=probes[0],probes[-1]
        active=[s for s in slots if start['seen_us']<=s['publish_us']<end['seen_us']]
        require(active and min(s['credits'] for s in active)>0,'window mode required')
        limits=[r['window_limit'] for r in active]
        run.update(min_limit=min(limits),median_limit=median(limits),max_limit=max(limits),
                   in_flight_max=max(s['pending'] for s in active),
                   pending_bytes_max=max(s['pending_bytes'] for s in active),
                   slots=len(active),changes=sum(s['updated'] for s in active),
                   blocked=sum(bool(s['deferred']) for s in active),
                   credit=sum(bool(s['deferred']&1) for s in active),
                   feedback=sum(bool(s['deferred']&2) for s in active),
                   byte_limit=sum(bool(s['deferred']&4) for s in active),
                   wait90_us=percentile([s['admission_wait_us'] for s in active],.90),
                   receipt90_us=percentile([s['receipt_us'] for s in active],.90))
        # The userspace relay delay fields measure its own dispatch queue,
        # excluding the time in the qdisc. Keep them separate from TCP RTT.
        for prefix in ('up','down'):
            for name in ('delay_us','p99_us'):
                field=prefix+'_'+name
                run['relay_'+field]=run.pop(field)
        yield run


def combine(paths):
    rows=[]
    programs=None
    for n,path in enumerate(paths,1):
        identity=sha(path/'sha256.txt')
        if programs is None:
            programs=identity
        require(programs==identity,'do not combine different executables')
        rows.extend(dict(run=n,**r) for r in collect(path))
    return rows


if __name__=='__main__':
    p=argparse.ArgumentParser()
    p.add_argument('paths',type=Path,nargs='+')
    p.add_argument('--out',type=Path)
    args=p.parse_args()
    data=combine(args.paths)
    if args.out:
        write_csv(args.out,data)
    print('run route RTT jitter ppm | TCP ms drops retrans | source Hz outer Hz age90 gap99 ms | limit')
    for r in data:
        print(*(r[k] for k in ('run','route','rtt_ms','jitter_ms','loss_ppm')),
              int(r['tcp_rtt_p50_us'])/1000,r['net_drops'],r['net_retrans'],
              r['source_hz'],r['visible_hz'],r['age_p90_us']/1000,r['gap_p99_us']/1000,r['median_limit'])
