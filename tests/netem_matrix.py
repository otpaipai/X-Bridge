#!/usr/bin/env python3
"""Kernel-link trials for loss, jitter and their interaction."""
import argparse
import json
from pathlib import Path
import tempfile
from types import SimpleNamespace

from capture import BUILD,on_termination,sha
import netem
from netem_report import collect
from rtt_viewer import run
from summarize import read,require,write_csv
from wine import wine_display


def scenarios(repeats,seconds,warm,*,legacy_pairs=False):
    profiles=[('delay',0,0),('jitter',6,0),('loss',0,5000),('both',6,5000)]
    legs=['tls','ssh','jump']
    for index in range(repeats):
        routes=legs[index%3:]+legs[:index%3]
        order=profiles[index%4:]+profiles[:index%4]
        for label,jitter,loss in order:
            cfg=dict(netem=True,jitter_ms=jitter,loss_ppm=loss,netem_seed=1581+7919*index,
                     routes=routes,rtt=[60],depths=[8],paint=['dirty'],idle_wake=True,
                     mbps=0,queue_kib=64,switch_rtt=[],switch_mbps=[],capture_stats=True,
                     tick_us=16000,align_us=None,audit=False,blocks=1,scroll=False,
                     adaptive=True,warm=warm,seconds=seconds)
            if legacy_pairs:
                # Archived matrices alternated fixed and adaptive modes.
                first=bool((index+profiles.index((label,jitter,loss)))%2)
                for adaptive in (first,not first):
                    yield index+1,label,dict(cfg,adaptive=adaptive)
            else:
                yield index+1,label,cfg


def matrix(root,*,execute=False):
    settings=read(root/'matrix.json')
    scheme=settings.pop('scheme','paired')
    require(scheme=='xbr3' or (scheme=='paired' and not execute),'unexpected trial scheme')
    legacy=scheme=='paired'
    require(set(settings)=={'repeats','seconds','warm'} and
            1<=settings['repeats']<=10 and 4<=settings['seconds']<=90 and
            1<=settings['warm']<=10,'settings')
    rows=[]
    digest=None
    for n,(block,label,opts) in enumerate(scenarios(**settings,legacy_pairs=legacy),1):
        path=root/f'{n:03}'
        if execute:
            path.mkdir(mode=0o700)
            print('trial',n,block,label,'adaptive',flush=True)
            (path/'options.json').write_text(json.dumps(opts,indent=2)+'\n')
            cfg=SimpleNamespace(**opts)
            netem.prepare(cfg)
            with tempfile.TemporaryDirectory(dir=BUILD,prefix='netem-home-') as work:
                home=Path(work)
                with wine_display(home) as env:
                    run(home,path,env,cfg)
        require(read(path/'options.json')==opts,'trial settings changed')
        current=sha(path/'sha256.txt')
        if digest is None:
            digest=current
        require(digest==current,'inconsistent executables')
        trial=list(collect(path))
        require([r['route'] for r in trial]==opts['routes'] and
                int(trial[-1]['epoch'])==3 and
                (not opts['loss_ppm'] or all(int(r['net_drops'])>0 for r in trial)),
                'missing trial or intended loss')
        rows.extend(dict(run=n,block=block,profile=label,**r) for r in trial)
        if execute:
            write_csv(root/'progress.csv',rows)
            print('verified',n,'connections',len(rows),flush=True)
    require(len(rows)==(24 if legacy else 12)*settings['repeats'],'incomplete matrix')
    return rows


if __name__=='__main__':
    parser=argparse.ArgumentParser()
    parser.add_argument('--repeats',type=int,default=1,choices=range(1,11))
    parser.add_argument('--seconds',type=int,default=8)
    parser.add_argument('--warm',type=int,default=2)
    parser.add_argument('--verify',type=Path,help='recheck a previous output with its recorded settings')
    parser.add_argument('--out',type=Path,help='additional CSV destination for verified results')
    args=parser.parse_args()
    if args.verify:
        records=matrix(args.verify)
    else:
        root=Path(tempfile.mkdtemp(prefix='netem-grid-',dir=BUILD))
        print('output',root,flush=True)
        opts=dict(scheme='xbr3',repeats=args.repeats,seconds=args.seconds,warm=args.warm)
        (root/'matrix.json').write_text(json.dumps(opts,indent=2)+'\n')
        with on_termination():
            records=matrix(root,execute=True)
        write_csv(root/'summary.csv',records)
    if args.out:
        write_csv(args.out,records)
    print('verified connections',len(records),flush=True)
