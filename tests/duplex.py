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

from auxiliary import HEADER,primary,send,reply,wait
from capture import BUILD,process,on_termination
from desktop import source,desktop_ready,state,terminal,windows,xenv
from grab import line
from links import certificates,cli,require,service,tls


def exact(conn,count):
    result=bytearray()
    while len(result)<count:
        block=conn.recv(count-len(result))
        require(block,'truncated')
        result.extend(block)
    return result


def frame_header(conn,epoch,base):
    for i in range(2):
        magic,ver,tag,size,flags,e,n=HEADER.unpack(exact(conn,HEADER.size))
        require((magic,ver,e)==(b'XBR1',1,epoch) and size<=36*1024**2,'header')
        if i==0 and tag==34:
            require(n==base and size<=65544 and not flags,'cursor')
            exact(conn,size)
            continue
        require(tag==1 and n>base and flags<=1 and size>0,(tag,n,flags))
        return n,size
    raise AssertionError('missing frame')


def baseline(conn,epoch,base=0):
    send(conn,32,epoch,base)
    n,size=frame_header(conn,epoch,base)
    exact(conn,size)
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
    n,size=frame_header(conn,epoch,base)
    time.sleep(.075)
    pending=available(conn)
    require(0<pending<size and size>1_000_000,(pending,size))
    start=time.monotonic()
    if crash:
        conn.close()
    else:
        batch(conn,epoch,2,button(b,False)+UP)
    require(line(sink,2)==f'R{b}'.encode(),'release delayed by frame')
    wait(lambda:state(home)[2:]==(0,0),'held shift')
    elapsed=round(1000*(time.monotonic()-start),3)
    if not crash:
        require(available(conn)<size,'frame unexpectedly drained')
        exact(conn,size)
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
        with service(work,source=source(profiles)) as (path,port):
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
