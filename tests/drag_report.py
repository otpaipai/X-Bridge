#!/usr/bin/env python3
"""Audit and summarize the repeated XFCE drag experiment. No pixel throughput inference."""
from argparse import ArgumentParser
import csv
import json
from pathlib import Path
from statistics import median
from drag import analyze
from summarize import require, write_csv, BUILD

def summarize(rows):
    groups = {}
    for row in rows:
        groups.setdefault((row['mode'],int(row['covered'])),[]).append(row)
    records=[]
    for (mode,covered),group in groups.items():
        require(sorted(int(r['round']) for r in group)==list(range(1,6)),'incomplete group')
        require(all(int(r['scheduled'])==1880 and int(r['active_us'])>=30_000_000 for r in group),
                'not the full experiment')
        metrics={k:median(float(r[k]) for r in group) for k in rows[0]
                 if k not in ('mode','covered','round')}
        skipped=sum(int(r['unmatched']) for r in group)
        record=dict(mode=mode,covered=covered,unmatched_total=skipped,**metrics)
        records.append(record)
        fields=['visible_changes_s','bytes','marker_p50_us','marker_p90_us','marker_p99_us',
                'gap_p90_us','gap_p99_us','xserver_ms','daemon_ms','client_ms',
                'copied','restored','patched']
        print(f'{mode:<7} {covered}  {skipped:3}  '+' '.join(f'{metrics[k]:.0f}' if metrics[k]>10000
                                                       else str(metrics[k]) for k in fields))
    return records


def main():
    p=ArgumentParser()
    p.add_argument('path',type=Path,help='tests/drag.py output directory or exported csv')
    p.add_argument('--out',type=Path,default=BUILD/'report/p3-drag.csv')
    args=p.parse_args()
    root=args.path
    print('mode covered unmatched/9400 | changes/s bytes latency P50/90/99 gap P90/99 (us) | CPU ms X, service, client | copy restore patch')
    if root.is_file():
        with root.open() as f:
            summarize(list(csv.DictReader(f)))
        return
    cfg=json.loads((root/'config.json').read_text())
    require(not cfg['quick'] and not cfg['audit'] and cfg['layout']=='both','audit or short run')
    with (root/'summary.csv').open() as f:
        rows=list(csv.DictReader(f))
    require(len(rows)==10*len(cfg['modes']),'incomplete sample')
    for r in rows:
        app='covered' if int(r['covered']) else 'managed'
        raw=root/f"{int(r['round']):02}-{r['mode']}-{app}.csv"
        check=analyze(raw,328,1880)
        for key,value in check.items():
            if key in r:
                require(float(r[key])==value,(raw,key,r[key],value))
        r.update(check)
    args.out.parent.mkdir(exist_ok=True,parents=True)
    write_csv(args.out,rows)
    summarize(rows)


if __name__=='__main__':
    main()
