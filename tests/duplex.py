#!/usr/bin/env python3
"""Hold a frame body in a local socket and check XTEST independent of frame ACKs.
This is a protocol fixture. Its ACKs are synthetic, not pixel or FPS evidence.
"""
import array
import fcntl
import json
from pathlib import Path
import select
import socket
import struct
import subprocess as sp
import tempfile
import termios
import time

from auxiliary import primary,send,reply,wait
from capture import BUILD,process,on_termination
from desktop import source,desktop_ready,state,terminal,windows,xenv
from grab import line
from links import certificates,cli,require,service,tls
from xbr2 import MAX_BODY,RAW_OR_LZ4_FLAGS,drain_chunked,read_chunk_header,recv_exact


def exact(conn,count):
    try:
        return recv_exact(conn,count)
    except EOFError:
        raise RuntimeError('truncated')


def frame_header(conn,epoch,base):
    for i in range(2):
        lane,tag,chunk_len,flags,e,n,has_more,hdr_len=read_chunk_header(conn,MAX_BODY)
        require(e==epoch,'header')
        if i==0 and tag==34:
            require(n==base and not flags and chunk_len<=65544,'cursor')
            cursor_body,_=drain_chunked(conn,lane,tag,chunk_len,flags,e,n,has_more,hdr_len,65544)
            require(cursor_body<=65544,'cursor')
            continue
        require(tag in (1,5) and n>base and flags in RAW_OR_LZ4_FLAGS and (chunk_len>0 or has_more),(tag,n,flags,chunk_len,has_more))
        return n,(lane,tag,chunk_len,flags,e,n,has_more,hdr_len)
    raise AssertionError('missing frame')


def drain_frame(conn,info):
    lane,tag,chunk_len,flags,e,n,has_more,hdr_len=info
    total=wire=0
    while True:
        size,used=drain_chunked(conn,lane,tag,chunk_len,flags,e,n,has_more,hdr_len,MAX_BODY)
        total+=size
        wire+=used
        if tag==1:
            return total,wire
        lane,tag,chunk_len,flags,epoch,frame,has_more,hdr_len=read_chunk_header(conn,MAX_BODY)
        require((epoch,frame)==(e,n) and tag in (1,5) and flags in RAW_OR_LZ4_FLAGS
                and lane=='bulk' and chunk_len>0,(tag,epoch,frame,flags,lane))


def baseline(conn,epoch,base=0,*,ack_delay=0):
    send(conn,32,epoch,base)
    n,info=frame_header(conn,epoch,base)
    drain_frame(conn,info)
    if ack_delay:
        time.sleep(ack_delay)
    send(conn,2,epoch,n)
    return n


def button(b,down):
    return bytes([2,b,int(down)])


def batch(conn,epoch,serial,events,revision=0):
    send(conn,46,epoch,serial,struct.pack('<Q',revision)+events)


def available(conn):
    amount=array.array('i',[0])
    fcntl.ioctl(conn,termios.FIONREAD,amount,True)
    return amount[0]


MOVE=struct.pack('<BHH',1,805,423)
SHIFT=bytes([3,50,1])
UP=bytes([3,50,0])


def pressure(conn,epoch,home,sink,noise,b,crash):
    base=baseline(conn,epoch)
    batch(conn,epoch,1,MOVE+SHIFT+button(b,True))
    require(line(sink)==f'P{b}'.encode(),'missing press')
    require(state(home)[2]==1,'missing shift')
    noise.stdin.write(b'n')
    noise.stdin.flush()
    require(line(noise)==b'ready','noise failed')
    send(conn,32,epoch,base)
    n,info=frame_header(conn,epoch,base)
    chunk_len,has_more=info[2],info[6]
    time.sleep(.075)
    pending=available(conn)
    require(pending>0 and (info[1]==5 or has_more or pending<chunk_len),(pending,chunk_len,has_more))
    start=time.monotonic()
    if crash:
        conn.close()
    else:
        batch(conn,epoch,2,button(b,False)+UP)
    require(line(sink,2)==f'R{b}'.encode(),'release delayed by frame')
    wait(lambda:state(home)[2:]==(0,0),'held shift')
    elapsed=round(1000*(time.monotonic()-start),3)
    size=None
    if not crash:
        before_drain=available(conn)
        size,_=drain_frame(conn,info)
        require(size>1_000_000 and pending<size and before_drain<size,(pending,before_drain,size))
        send(conn,2,epoch,n)
        send(conn,25,epoch,n)
        require(reply(conn,26)==(epoch,n,b''),'detach')
    return dict(button=b,disconnect=crash,ms=elapsed,body=size,buffered=pending)


def fault(conn,epoch,home,sink,mode):
    serial=1
    if mode!='no-baseline':
        base=baseline(conn,epoch)
    if mode in ('resize','previous-size','return-size'):
        for revision,(w,h) in enumerate([(1200,760),(1280,800)],1):
            size=struct.pack('<II',w,h)
            send(conn,39,epoch,base,size)
            require(reply(conn,45)==(epoch,base,size),'resize')
            if mode=='resize':
                break
            base=baseline(conn,epoch,base)
            if mode=='previous-size':
                break
    if mode=='duplicate':
        batch(conn,epoch,1,MOVE+SHIFT+button(8,True))
        require(line(sink)==b'P8','missing press')
    key=epoch-1 if mode=='old-epoch' else epoch
    serial=2 if mode=='gap' else 1
    data=MOVE+button(9,True)
    if mode=='partial':
        data+=b'\x03'
    if mode=='out-of-range':
        data+=struct.pack('<BHH',1,1280,1)
    batch(conn,key,serial,data,1 if mode=='resize' else 0)
    require(conn.recv(1)==b'','invalid stream accepted')
    if mode=='duplicate':
        require(line(sink)==b'R8','missing implicit release')
    require(not select.select([sink.stdout],[],[],.08)[0],('invalid input reached X11',mode))
    require(state(home)[2:]==(0,0),'held after invalid packet')


def main():
    results=[]
    with on_termination(), tempfile.TemporaryDirectory(dir=BUILD,prefix='duplex-') as folder:
        work=Path(folder)
        profiles=work/'profiles'
        profiles.mkdir(mode=0o700)
        certificates(work)
        with service(work,source=source(profiles)+['--compression','lz4']) as (path,port):
            ep=tls(work,port)
            sid=cli(ep,'create','Duplex')['id']
            home=profiles/sid
            xid=terminal(desktop_ready(home))[0]
            def fixture(name):
                return process([BUILD/'inspect_x11',name],env=xenv(home),
                               stdin=sp.PIPE,stdout=sp.PIPE,bufsize=0)
            with fixture('noise') as noise, fixture('buttons') as sink:
                require(line(noise)==line(sink)==b'ready','fixtures')
                for b in [1,8,9]:
                    for crash in [False,True]:
                        conn,epoch,_=primary(path,sid)
                        with conn:
                            row=pressure(conn,epoch,home,sink,noise,b,crash)
                        print(row,flush=True)
                        results.append(row)
                        wait(lambda:not cli(ep,'info',sid)['busy'],'lease not released')
                for mode in ('no-baseline','gap','partial','duplicate','old-epoch',
                             'out-of-range','return-size','resize','previous-size'):
                    if cli(ep,'info',sid)['width']!=1280:
                        cli(ep,'resize',sid,'1280x800')
                    conn,epoch,_=primary(path,sid)
                    with conn:
                        fault(conn,epoch,home,sink,mode)
                    wait(lambda:not cli(ep,'info',sid)['busy'],'fault lease not released')
                    print('rejected',mode,flush=True)
            require(terminal(windows(home))[0]==xid,'lost xterm')
            result=cli(ep,'observe',sid,'--ticks','4')
            require(result['resets']==1,'missing recovery')
            cli(ep,'terminate',sid,'--epoch',str(result['epoch']))
    (BUILD/'duplex.json').write_text(json.dumps(results,indent=2)+'\n')


if __name__=='__main__':
    main()
