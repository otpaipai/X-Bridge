#!/usr/bin/env python3
"""P3 oracle, partial validity and scene-generation assertions."""
import struct
from capture import BUILD
from summarize import read, require, write_csv

BASE=BUILD/'traces/windows'
OUT=BUILD/'report'


def tree(index):
    data=(BASE/'layers'/f'{index:06}.cap').read_bytes()
    magic,length,count,redirected,stopped=struct.unpack_from('<5I',data,64)
    require(magic==0x31474258 and length and count and not redirected and not stopped,'tree header')
    pos=len(data)-length
    nodes=[]
    for num in range(count):
        xid,serial,parent,flags,x,y,w,h,border,clips=struct.unpack_from('<4I2i4I',data,pos)
        require((num==0 and not parent) or (0<parent<=num),'parent order')
        nodes.append(dict(xid=xid,serial=serial,parent=parent,flags=flags,x=x,y=y,
                          width=w,height=h,border=border,clips=clips))
        pos+=40+clips*16
    require(pos==len(data),'metadata size')
    return nodes


def main():
    modes=['probe','split','pixels','layers']
    results=[read(BASE/m/'replay.json') for m in modes]
    rows=[]
    for p,s,px,l in zip(*results,strict=True):
        name=s['label']
        for item in [p,s,px,l]:
            require(item['label']==name and item['frame']==s['frame'],name)
            require(item['pixels']['different']==item['pixels']['uncovered']==0,name)
            require(item['pixels']['changed']==px['pixels']['changed'],name)
        require(s['read']<=p['read']<=px['read'],name)
        require(s['read']==l['read'],name)
        nodes=tree(s['frame'])
        a=l['layers']
        require(a['restored']+a['stored']<=a['tested']<=l['read']//4,name)
        rows.append(dict(frame=s['frame'],label=name,changed=s['pixels']['changed'],
            nodes=len(nodes),moves=a['moves'],resize=a['resizes'],reparent=a['reparent'],
            z_order_or_membership=int(a['stack']),p2_read=p['read'],split_read=s['read'],
            pixels_read=px['read'],p2_wire=p['wire'],split_wire=s['wire'],layers_wire=l['wire'],
            split_moved=s['move'],tested=a['tested'],stored=a['stored'],restored=a['restored'],
            different=l['pixels']['different'],uncovered=l['pixels']['uncovered']))
    by_name={r['label']:r for r in rows}
    change=by_name['update-in-motion']
    require(change['split_moved']==840*544-31*39,change)
    require(change['split_read']==change['p2_read']-change['split_moved']*4,change)
    require(by_name['triple-reverse']['split_moved']>2*840*544,'reverse move lost reuse')
    require(by_name['resize-down']['resize']>=2,'nested resize missed')
    require(by_name['reparent-to-root']['reparent']==1,'reparent lost')
    require(by_name['lower']['z_order_or_membership']==1,'restack missed')
    require(any(n['flags']&2 for n in tree(by_name['shape-cut']['frame'])),'missing Shape')
    old=tree(by_name['window-xid-original']['frame'])[1]
    new=tree(by_name['window-xid-reused']['frame'])[1]
    require(old['xid']==new['xid'] and old['serial']!=new['serial'],'recycled XID was aliased')
    require(by_name['window-xid-gone']['restored']==266*212,'exposure not restored')
    require(len(rows)==19,'frame count')
    OUT.mkdir(parents=True,exist_ok=True)
    write_csv(OUT/'p3-windows.csv',rows)
    for mode in ['split','layers']:
        original=read(BUILD/'traces/suite'/mode/'replay.json')
        require(len(original)==35 and not any(r['pixels']['different'] or
                r['pixels']['uncovered'] for r in original),mode)
        if mode=='split':
            require(next(r['read'] for r in original if r['label']=='invalid-source-subset')==31*39*4,
                    'partition of a pixmap source was lost')
    totals={k:sum(r[k] for r in rows) for k in rows[0] if k not in ['frame','label','nodes']}
    print('P3 windows:',totals)


if __name__=='__main__':
    main()
