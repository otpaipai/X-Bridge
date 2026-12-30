#!/usr/bin/env python3
"""Check X11 reduced operations, clipping, endpoint choices and fallbacks."""
from summarize import BUILD, read, require, write_csv
from xbr2 import MICRO_HEADER


def main():
    root=BUILD/'traces/raster'
    modes=['pixels','split','raster']
    replay=[read(root/m/'replay.json') for m in modes]
    captures=read(root/'raster/frames.json')
    rows=[]
    for pixels,split,active,cap in zip(*replay,captures,strict=True):
        name,frame=active['label'],active['frame']
        for r in [pixels,split,active]:
            require((r['label'],r['frame'])==(name,frame),name)
            require(r['pixels']==active['pixels'] and not r['pixels']['different'] and
                    not r['pixels']['uncovered'],name)
        require(cap['label']==name and cap['bytes']==active['read'],name)
        ops=cap['ops']
        if name.startswith(('function-','clipped-function-')):
            require(active['read']==0 and ops['line']>0,name)
        rows.append(dict(frame=frame,label=name,changed=active['pixels']['changed'],
            pixels_read=pixels['read'],split_read=split['read'],raster_read=active['read'],
            split_wire=split['wire'],raster_wire=active['wire'],
            **{k:ops.get(k,0) for k in ['fill','line','logic','copy','patch']},
            line_pixels=cap['areas'].get('line',0),different=active['pixels']['different'],
            uncovered=active['pixels']['uncovered']))
    cases={r['label']:r for r in rows}
    require(len(rows)==len(cases)==53,'incorrect scenario count')
    require(cases['eight-octants']['line']==512,'lost line batch')
    require(cases['twice-xor']['changed']==0 and cases['twice-xor']['line']==8,
            'duplicate XOR was coalesced')
    # XBR2 micro-header, 20-byte frame prefix, 12-byte op header, eight u32s.
    line_wire = MICRO_HEADER.size + 20 + 12 + 8 * 4
    require(cases['clipped-edge']['line_pixels']==1372 and
            cases['clipped-edge']['raster_wire']==line_wire,'clipped slope')
    require(cases['closed-xor']['line']==4 and cases['rectangle']['line']==4,'closure')
    require(cases['polygon']['fill']>0 and cases['polygon']['raster_read']==0,'span capture')
    require(cases['disjoint-clip']['line']==2 and cases['partial-occlusion']['line']==3,'clip')
    require(cases['unknown-then-xor']['patch'] and cases['unknown-then-xor']['copy'],'invalid area')
    for name in ['dense-lines','mixed-clipping']:
        require(cases[name]['patch']>0 and cases[name]['line']==0,name)
    for name in ['invert-arcs','wide-double-dash']:
        require(cases[name]['patch'] and cases[name]['logic'],name)
    for name in ['suite','windows']:
        items=read(BUILD/'traces'/name/'raster/replay.json')
        require(len(items)==(35 if name=='suite' else 19)
                and all(not r['pixels']['different'] and not r['pixels']['uncovered'] for r in items),name)
    (BUILD/'report').mkdir(exist_ok=True)
    write_csv(BUILD/'report/p5-raster.csv',rows)
    print('P5 raster:',{k:sum(r[k] for r in rows) for k in rows[0] if k not in ('frame','label')})


if __name__=='__main__':
    main()
