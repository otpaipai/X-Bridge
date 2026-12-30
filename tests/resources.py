#!/usr/bin/env python3
"""Assert anonymous handle lifetime and visible-only contents in the P4 slot."""
import json
import struct
from capture import BUILD, HEADER, OP
from summarize import write_csv
from links import require

ROOT = BUILD/'traces/resources'
VIEW = 640*420


def records(index):
    packet = (ROOT/'pixmaps'/f'{index:06}.cap').read_bytes()
    count, size = struct.unpack_from('<2I',packet,32)
    end = HEADER+count*OP
    require(len(packet)==end+size,'incorrect payload length')
    ops = list(struct.iter_unpack('<12I',packet[HEADER:end]))
    # The marker is only present on an unshown part of the backing store.
    if size:
        require(all(p & 0xffffff != 0xb67aed for p in memoryview(packet)[end:].cast('I')),
                ('invisible color in payload',index))
    return ops


def main():
    modes = ['pixels','split','pixmaps']
    inputs = [json.loads((ROOT/m/'replay.json').read_text()) for m in modes]
    by_label = {}
    output = []
    live = {}
    highest = peak = 0
    for pixels, split, active in zip(*inputs,strict=True):
        name, frame = active['label'], active['frame']
        for item in [pixels,split,active]:
            require(item['label']==name and item['frame']==frame and
                    item['pixels']==active['pixels'] and item['pixels']['different']==0 and
                    item['pixels']['uncovered']==0, (name,item))
        if active['flags']&1:
            live.clear()
            require(frame==1 or (name=='reset-pixmaps' and active['flags']==9),name)
        ops=records(frame)
        kinds = [op[0] for op in ops]
        reuse = saved = cross = 0
        for kind,dst,dgen,src,sgen,x,y,w,h,sx,sy,value in ops:
            if kind==1:
                require(0<dst<=128 and dst not in live and highest<dgen,(name,dst,dgen))
                live[dst]=(dgen,4*w*h)
                highest=dgen
            if dst:
                require(dst in live and dgen==live[dst][0] and kind in (1,2,4,7),
                        ('unexpected hidden command',frame,kind,dst,dgen))
            if src:
                require(src in live and sgen==live[src][0] and kind==4,(name,src,sgen))
                if dst:
                    cross+=w*h
                else:
                    reuse+=w*h
            if kind==2:
                del live[dst]
            if kind==7:
                require(dst and not src and sgen==1 and 6 in kinds,('save',frame))
                saved+=w*h
            peak=max(peak,sum(bytes_ for _,bytes_ in live.values()))
        output.append(dict(frame=frame,label=name,changed=active['pixels']['changed'],
                        pixels_read=pixels['read'],split_read=split['read'],pixmaps_read=active['read'],
                        split_wire=split['wire'],pixmaps_wire=active['wire'],
                        saved=saved,reused=reuse,cross=cross,created=kinds.count(1),drops=kinds.count(2),
                        live_bytes=sum(s for _,s in live.values()),
                        different=active['pixels']['different'],uncovered=active['pixels']['uncovered']))
        by_label[name]=output[-1]
    require(len(output)==31 and not live and peak==225*1024*1024,('resource budget',peak,live))
    expected = {
        'offscreen-only':(0,0,0),
        'first-view':(VIEW,VIEW,0),
        'pan-right':(32*420,32*420,608*420),
        'pan-reverse':(0,0,VIEW),
        'partial-update':(29*17,29*17,VIEW-29*17),
        'source-mutated-before-publish':(45*91,0,VIEW-45*91),
        'reread-source':(45*91,45*91,VIEW-45*91),
        'root-overwritten':(147*69-12*12,0,VIEW-147*69),
        'repair-overwrite':(147*69,147*69,VIEW-147*69),
        'copy-plane':(VIEW,0,0),
        'cross-buffer':(0,0,VIEW),
        'learn-after-reset':(VIEW,VIEW,0),
        'use-after-reset':(0,0,VIEW),
        'over-budget':(190*147,0,0),
        'evict-b':(113*93,113*93,113*93),
        'return-b':(113*93,113*93,113*93),
        'shm-initial':(224*144,0,0),
        'shm-no-notification':(224*144,0,0),
    }
    for name, check in expected.items():
        row=by_label[name]
        require((row['pixmaps_read']//4,row['saved'],row['reused'])==check,(name,check,row))
    require(by_label['cross-buffer']['cross']==VIEW,'cross-buffer copy lost')
    for name in ['xid-recreated','evict-b','return-b']:
        row=by_label[name]
        require(row['created']==row['drops']==1,(name,row))
    require(by_label['shm-no-notification']['changed']==224*144,'direct SHM write missed')
    out=BUILD/'report'
    out.mkdir(exist_ok=True)
    write_csv(out/'p4-resources.csv',output)
    print('P4 resource checks passed, peak',peak,'bytes')
    for key in ['pixels_read','split_read','pixmaps_read','split_wire','pixmaps_wire','saved','reused','cross']:
        print(key,sum(r[key] for r in output))


if __name__=='__main__':
    main()
