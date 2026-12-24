#!/usr/bin/env python3
"""Check cross-run invariants, emit a portable per-frame CSV and timing summary."""
import argparse
import csv
import json
import math
from pathlib import Path
from statistics import mean

ROOT = Path(__file__).resolve().parents[1]
BUILD = ROOT / 'build'


def read(path):
    return json.loads(path.read_text())


def require(condition, context):
    if not condition:
        raise ValueError(context)


def write_csv(path, rows):
    with path.open('w', newline='') as f:
        writer = csv.DictWriter(f, fieldnames=rows[0].keys(), lineterminator='\n')
        writer.writeheader()
        writer.writerows(rows)


def suite(out):
    base = BUILD/'traces/suite'
    stock = read(base/'stock/frames.json')
    captures = read(base/'probe/frames.json')
    pixel_caps = read(base/'pixels/frames.json')
    replays = read(base/'probe/replay.json')
    pixels = read(base/'pixels/replay.json')
    rows = []
    for ref, cap, pix, r, p in zip(stock, captures, pixel_caps, replays, pixels, strict=True):
        label = cap['label']
        for record in [ref, cap, pix, r, p]:
            require(record['frame'] == cap['frame'] and record['label'] == label, label)
        require(ref['sha256'] == cap['sha256'] == pix['sha256'], label)
        require(cap['dirty'] == pix['dirty'] and pix['bytes'] == 4*cap['dirty'], label)
        require(cap['accepted']+cap['rejected'] == cap['examined'], label)
        require(cap['bytes'] == 4*cap['areas'].get('patch', 0) <= pix['bytes'], label)
        for result in [r, p]:
            require(result['pixels']['different'] == result['pixels']['uncovered'] == 0, label)
        require(r['pixels']['changed'] == p['pixels']['changed'], label)
        if label.startswith(('clear-', 'covered-')):
            require(r['move']*4 + cap['bytes'] == pix['bytes'], label)
        if label.startswith('clear-'):
            require(r['move'] == 840*544, label)
        if label == 'clear-1':
            require(r['read'] == 20*544*4, label)
        if label == 'invalid-source-subset':
            require(r['read'] == 100*100*4 and cap['areas']['copy'] == 80*80, label)
        if label in ['xor-dashed-line', 'render-over', 'shm-put']:
            require(r['read'] == p['read'] > 0, label)
        rows.append(dict(frame=cap['frame'], label=label, changed=r['pixels']['changed'],
                         dirty=cap['dirty'], moved=r['move'], read=cap['bytes'], pixel_read=pix['bytes'],
                         wire=r['wire'], pixel_wire=p['wire'], applied_ops=r['ops'],
                         accepted=cap['accepted'], rejected=cap['rejected'],
                         accepted_area=cap['accepted_area'], rejected_area=cap['rejected_area'],
                         **{key:cap['ops'].get(key, 0) for key in ['create','drop','fill','copy','move','patch']},
                         diff=r['pixels']['different'], uncovered=r['pixels']['uncovered'],
                         stock_sha256=ref['sha256']))
    require(len(rows) == 35, 'wrong frame count')
    write_csv(out/'p0-frames.csv', rows)
    for label in ['clear-', 'covered-', 'all']:
        group = [r for r in rows if label == 'all' or r['label'].startswith(label)]
        totals = {k: sum(r[k] for r in group) for k in rows[0] if k not in ('label','frame','stock_sha256')}
        print(label, totals, 'read saved %.3f%%' % (100*(1-totals['read']/totals['pixel_read'])))
    faults = read(BUILD/'traces/faults/probe/replay.json')
    require([r['label'] for r in faults if 'rejected' in r] == ['missing','stale'], 'rejections')
    require([r['frame'] for r in faults if r.get('lost')] == [8], 'loss')
    require(all(r['pixels']['different'] == 0 for r in faults if 'pixels' in r), 'recovery')


def percentile(values, q):
    return sorted(values)[math.ceil(len(values) * q) - 1]


def stats(values):
    return dict(mean=round(mean(values),3), **{f'p{q}': round(percentile(values,q/100),3) for q in (50,90,99)})


def timing(out):
    rows = []
    groups = {}
    for path in sorted((BUILD/'timings').glob('run-*/perf/*/frames.json')):
        mode = path.parent.name
        records = read(path)
        require(len(records) == 4807, path)
        for label in ['clear-', 'covered-']:
            measured = [r for r in records if r['label'].startswith(label)][600:]
            require(len(measured) == 1800, path)
            require(all(r.get('flags',0) & 1 == 0 and r.get('losses',0)==0 for r in measured), path)
            cpu = [r['cpu_ns']/1e3 for r in measured]
            barrier = [r['barrier_ns']/1e3 for r in measured]
            rows.append(dict(run=path.parents[2].name, mode=mode, group=label[:-1], count=len(cpu),
                             **{f'cpu_us_{k}': v for k,v in stats(cpu).items()},
                             **{f'barrier_us_{k}': v for k,v in stats(barrier).items()},
                             binary=(path.parent/'binary.sha256').read_text().strip()))
            g = groups.setdefault((mode,label), [[],[]])
            g[0].extend(cpu)
            g[1].extend(barrier)
    require(len(groups) == 6 and all(len(g[0]) == 9000 for g in groups.values()), 'need five complete runs')
    write_csv(out/'p0-timing.csv',rows)
    for key,(cpu,barrier) in groups.items():
        print(key,'cpu µs',stats(cpu),'request + XSync µs',stats(barrier))


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--timing', action='store_true')
    parser.add_argument('--out', type=Path, default=BUILD/'report')
    args = parser.parse_args()
    args.out.mkdir(parents=True,exist_ok=True)
    suite(args.out)
    if args.timing:
        timing(args.out)
