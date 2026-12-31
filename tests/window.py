#!/usr/bin/env python3
"""Real server, isolated display, synthetic window receipts. The Rust client
and the independent --audit replay check pixel semantics in separate tests.
"""
import argparse
import json
from pathlib import Path
import select
import struct
import subprocess as sp
import tempfile
import time

from auxiliary import primary,send,reply,wait
from capture import BUILD,process,on_termination,sha
from desktop import source,desktop_ready,state,terminal,windows,xenv
from duplex import frame_header,drain_frame,baseline,batch,button,MOVE,SHIFT,UP,available
from grab import line
from links import CLIENT,SERVER,certificates,cli,require,service,tls
from xbr2 import MAX_BODY,RAW_OR_LZ4_FLAGS,pack_receipt,recv_packet


def grant(conn,epoch,base,depth=4,tick=16):
    send(conn,64,epoch,base,bytes([depth,tick]))


def ack(conn,epoch,frame,serial,ok=True,renew=False,server_send_us=0,client_recv_us=0,client_apply_us=0,validate=True):
    return send(conn,65,epoch,frame,pack_receipt(serial,ok,renew,server_send_us,client_recv_us,client_apply_us,validate=validate))


def consume(conn,epoch,previous,stats=None,cursors=None):
    first=True
    sliced=False
    while True:
        tag,flags,e,n,body,wire_bytes=recv_packet(conn,MAX_BODY)
        require(e==epoch and len(body)<=MAX_BODY,'header')
        if stats is not None:
            stats['down_bytes']+=wire_bytes
        if first and tag==34:
            first=False
            require(n==previous and len(body)<=65544 and not flags,'cursor')
            if cursors is not None:
                shape=struct.unpack_from('<4H',body)
                require(len(body)==8+4*shape[0]*shape[1],'invalid cursor length')
                cursors.append((shape,body[8:]))
            continue
        first=False
        if tag==5:
            require(n==previous+1 and flags in RAW_OR_LZ4_FLAGS and body,(tag,n,flags))
            sliced=True
            continue
        if tag==33:
            require(not sliced and not body and flags==0 and n==previous,'wrong idle')
        else:
            require(tag==1 and n==previous+1 and flags in RAW_OR_LZ4_FLAGS and len(body)>0,(tag,n,flags))
        return n


def no_reply(conn):
    require(not select.select([conn],[],[],.18)[0],'unexpected additional reply')


def detach(conn,epoch,base):
    send(conn,25,epoch,base)
    require(reply(conn,26)==(epoch,base,b''),'detach')


def blocked(conn,epoch,home,sink,noise):
    # Model a slow path explicitly. A loopback baseline can legitimately
    # enable the fast LAN two-frame overlap at this depth.
    base=baseline(conn,epoch,ack_delay=.05)
    batch(conn,epoch,1,MOVE+SHIFT+button(8,True))
    require(line(sink)==b'P8' and state(home)[2]==1,'press')
    noise.stdin.write(b'n')
    noise.stdin.flush()
    require(line(noise)==b'ready','noise failed')
    grant(conn,epoch,base)
    n,info=frame_header(conn,epoch,base)
    chunk_len,has_more=info[2],info[6]
    time.sleep(.07)
    waiting=available(conn)
    require(waiting>0 and (info[1]==5 or has_more or waiting<chunk_len),(waiting,chunk_len,has_more))
    start=time.monotonic()
    batch(conn,epoch,2,button(8,False)+UP)
    require(line(sink,2)==b'R8','delayed release')
    wait(lambda:state(home)[2:]==(0,0),'held shift')
    elapsed=round(1000*(time.monotonic()-start),3)
    before_drain=available(conn)
    size,_=drain_frame(conn,info)
    require(size>1_000_000 and waiting<size and before_drain<size,(waiting,before_drain,size))
    no_reply(conn)  # Large image must occupy the window alone.
    ack(conn,epoch,n,1,False)
    for k in range(2,5):
        require(consume(conn,epoch,n)==n,'expected idle to drain unused credit')
        ack(conn,epoch,n,k,False)
    reset=baseline(conn,epoch)
    require(reset>n,'no reset')
    detach(conn,epoch,reset)
    return dict(body=size,readable=waiting,release_ms=elapsed,invalidated=n,reset=reset)


def sequence(conn,epoch):
    first=baseline(conn,epoch)
    grant(conn,epoch,first)
    complete=[]
    base=first
    for _ in range(4):
        base=consume(conn,epoch,base)
        complete.append(base)
    no_reply(conn)
    require(first<complete[0]<complete[-1],('producer not advancing',first,complete))
    ack(conn,epoch,complete[0],1,True,True)
    complete.append(consume(conn,epoch,base))
    no_reply(conn)
    for i,n in enumerate(complete[1:],2):
        ack(conn,epoch,n,i,False)
    reset=baseline(conn,epoch)
    require(reset>complete[-1],'reset reused an unconfirmed frame')
    size=struct.pack('<II',1200,760)
    send(conn,39,epoch,reset,size)
    require(reply(conn,45)==(epoch,reset,size),'resize')
    base=baseline(conn,epoch,reset)
    grant(conn,epoch,base,2)
    for serial in (6,7):
        base=consume(conn,epoch,base)
        ack(conn,epoch,base,serial)
    detach(conn,epoch,base)
    return dict(stamps=complete,reset=reset,after_resize=base)


def rejected(conn,epoch,case):
    if case=='before-baseline':
        grant(conn,epoch,0)
    else:
        base=baseline(conn,epoch)
        if case in ('small','large','period','stale-base'):
            depth,period,stamp={'small':(1,16,base),'large':(9,16,base),'period':(2,7,base),
                               'stale-base':(2,16,base+1)}[case]
            grant(conn,epoch,stamp,depth,period)
        else:
            grant(conn,epoch,base,2)
            a=consume(conn,epoch,base)
            b=consume(conn,epoch,a)
            if case=='stale-epoch':
                ack(conn,epoch-1,a,1)
            elif case=='wrong-stamp':
                ack(conn,epoch,b+1,1)
            elif case=='gap':
                ack(conn,epoch,a,2)
            elif case=='duplicate':
                ack(conn,epoch,a,1)
                ack(conn,epoch,a,1)
            elif case=='restart-serial':
                ack(conn,epoch,a,1)
                ack(conn,epoch,b,2)
                grant(conn,epoch,b,2)
                a=consume(conn,epoch,b)
                consume(conn,epoch,a)
                ack(conn,epoch,a,1)
            elif case=='resume-drain':
                ack(conn,epoch,a,1)
                ack(conn,epoch,b,2,True,True)
            elif case=='renew-reject':
                ack(conn,epoch,a,1,False,True,validate=False)
            elif case=='detach':
                send(conn,25,epoch,base)
            elif case=='resize':
                send(conn,39,epoch,base,struct.pack('<II',1200,760))
            else:
                raise ValueError(case)
    require(conn.recv(1)==b'',('invalid packet accepted',case))


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument('--idle-wake',action='store_true')
    parser.add_argument('--adaptive',action='store_true')
    args=parser.parse_args()
    data={'sha256':{p.name:sha(p) for p in (CLIENT,SERVER,BUILD/'ticker',BUILD/'inspect_x11')}}
    with on_termination(),tempfile.TemporaryDirectory(dir=BUILD,prefix='window-home-') as folder:
        work=Path(folder)
        profiles=work/'profiles'
        profiles.mkdir(mode=0o700)
        certificates(work)
        launch=source(profiles)
        if args.idle_wake:
            launch.append('--idle-wake')
        if args.adaptive:
            launch.append('--adaptive-window')
        data.update(idle_wake=args.idle_wake,adaptive=args.adaptive)
        with service(work,source=launch) as (path,port):
            ep=tls(work,port)
            sid=cli(ep,'create','Window')['id']
            home=profiles/sid
            xid=terminal(desktop_ready(home))[0]
            def check(fn,*args):
                conn,epoch,_=primary(path,sid)
                with conn:
                    result=fn(conn,epoch,*args)
                wait(lambda:not cli(ep,'info',sid)['busy'],'lease not released')
                return result
            def fixture(name):
                return process([BUILD/'inspect_x11',name],env=xenv(home),
                               stdin=sp.PIPE,stdout=sp.PIPE,bufsize=0)
            with fixture('noise') as noise,fixture('buttons') as sink:
                require(line(noise)==line(sink)==b'ready','fixtures')
                data['blocked']=check(blocked,home,sink,noise)
            print(data['blocked'],flush=True)
            with process([BUILD/'ticker'],env=xenv(home),stdout=sp.DEVNULL):
                time.sleep(.2)
                data['chain']=check(sequence)
                print(data['chain'],flush=True)
            cases=['before-baseline','small','large','period','stale-base','stale-epoch','wrong-stamp',
                   'gap','duplicate','restart-serial','resume-drain','renew-reject','detach','resize']
            for case in cases:
                check(rejected,case)
                print('rejected',case,flush=True)
            data['rejected']=cases
            require(terminal(windows(home))[0]==xid and state(home)[2:]==(0,0),'desktop state')
            recovered=cli(ep,'observe',sid,'--ticks','10','--window','8')
            require(recovered['resets']==1 and recovered['idle']+recovered['frames']==10,'recovery')
            cli(ep,'terminate',sid,'--epoch',str(recovered['epoch']))
            require(not cli(ep,'list'),'stale session')
    name='window'+('-wake' if args.idle_wake else '')+('-adaptive' if args.adaptive else '')
    (BUILD/(name+'.json')).write_text(json.dumps(data,indent=2)+'\n')


if __name__=='__main__':
    main()
