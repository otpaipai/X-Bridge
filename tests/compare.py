#!/usr/bin/env python3
"""Summarize the exact same lossless frames across four optional wire paths."""
from statistics import median
from summarize import BUILD, read, require, write_csv

SCENARIOS = [
    ('images','flat',18), ('suite','flat',35), ('windows','flat',19),
    ('text','flat',18), ('text','masks',18), ('raster','raster',53),
    ('resources','pixmaps',31),
]
STRATEGIES = ('lz4','delta','xeda','both')
TIMES = ('filter_ns','encode_ns','decode_ns','apply_ns')
COUNTS = ('read','bytes','ops','inspected','omitted','fragments','unchanged','idle')


def main():
    summaries, frames, raw = [], [], []
    for scenario, mode, count in SCENARIOS:
        source = BUILD/'traces'/scenario/mode
        stats = read(source/'compare.json')
        refs = read(source/'frames.json')
        require(len(stats)==count*5*len(STRATEGIES) and len(refs)==count,scenario)
        for ref in refs:
            index = ref['frame']
            record = dict(scene=scenario, mode=mode, frame=index, label=ref['label'], read=ref['bytes'])
            for strategy in STRATEGIES:
                rows = [r for r in stats if r['frame']==index and r['strategy']==strategy]
                require(sorted(r['round'] for r in rows)==[1,2,3,4,5], record)
                require(all(r['label']==ref['label'] and r['read']==ref['bytes'] for r in rows), record)
                for key in COUNTS:
                    require(len({r[key] for r in rows})==1,(record,key))
                record[strategy] = rows[0]['bytes']
                if strategy=='delta':
                    record['omitted'] = rows[0]['omitted']
                    record['fragments'] = rows[0]['fragments']
            frames.append(record)
        for strategy in STRATEGIES:
            groups = []
            for rep in range(1,6):
                rows=[r for r in stats if r['strategy']==strategy and r['round']==rep]
                totals = {key:sum(r[key] for r in rows) for key in TIMES+COUNTS}
                totals['server_ns'] = totals['filter_ns']+totals['encode_ns']
                totals['client_ns'] = totals['decode_ns']+totals['apply_ns']
                raw.append(dict(scene=scenario,mode=mode,strategy=strategy,rep=rep,**totals))
                groups.append(totals)
            totals = {k:median(g[k] for g in groups) for k in groups[0]}
            summaries.append(dict(scene=scenario,mode=mode,strategy=strategy,frames=count,**totals))
            print(scenario,mode,strategy,totals['bytes'],
                  'server/client ms',round(totals['server_ns']/1e6,2),round(totals['client_ns']/1e6,2))
    samples = {r['label']:r for r in frames if r['scene']=='images'}
    for name in ['same-again','noise-repeated']:
        r = samples[name]
        require(r['delta']==r['both']==32 and r['omitted']*4==r['read'], name)
    for name in ['last-pixel','small-edit']:
        r = samples[name]
        require(r['fragments']==1 and r['omitted']*4>r['read']*.99 and r['delta']<r['lz4'],name)
    for name in ['restore-after-copy','fragmented','noise']:
        r = samples[name]
        require(r['delta']==r['lz4'] and r['both']==r['xeda'],name)
    # scene.c emits 703x431 opaque RGB noise. XEDA v3 keeps the noise
    # literal but elides alpha, with a 4-byte length, header and tile tags.
    noise = samples['noise']
    w, h = 703, 431
    tags = ((w+63)//64)*((h+63)//64)
    require(noise['read']==w*h*4 and noise['lz4']==noise['read']+72, 'literal BGRA fallback')
    require(noise['xeda']==noise['lz4']-w*h+4+14+tags, 'literal XEDA RGB tiles')
    for colors in [1,2,3,4,5,16,17,256]:
        r = samples[f'palette-{colors:03}']
        require(r['xeda'] < r['lz4'], r)
    out = BUILD/'report'
    out.mkdir(exist_ok=True)
    write_csv(out/'p7-frames.csv',frames)
    write_csv(out/'p7-runs.csv',raw)
    write_csv(out/'p7-compare.csv',summaries)


if __name__=='__main__':
    main()
