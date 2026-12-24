#!/usr/bin/env python3
"""Exercise the private wake endpoint without a desktop, network, or GUI viewer."""
from array import array
from contextlib import ExitStack
from pathlib import Path
import select
import socket
import struct
import subprocess as sp
import tempfile

from capture import BUILD, Slot, display, load, process, store
from grab import line
from links import require


def pair(stack,kind):
    a,b=socket.socketpair(socket.AF_UNIX,kind)
    stack.enter_context(a)
    stack.enter_context(b)
    return a,b


def check(optimized):
    with ExitStack() as stack:
        work=Path(stack.enter_context(tempfile.TemporaryDirectory(dir=BUILD,prefix='wake-slot-')))
        log=stack.enter_context((work/'server.log').open('wb'))
        slot=Slot(masks=optimized)
        stack.callback(slot.close)
        channel,child=pair(stack,socket.SOCK_SEQPACKET)
        channel.settimeout(4)
        hints,tx=pair(stack,socket.SOCK_DGRAM)
        tx.setblocking(False)
        hints.settimeout(1)
        descriptor=array('i',[tx.fileno()])
        require(channel.sendmsg([b'W'],[(socket.SOL_SOCKET,socket.SCM_RIGHTS,descriptor)])==1,
                'descriptor transfer')
        tx.close()
        try:
            server,env=stack.enter_context(display(BUILD/'xserver/probe/Xvfb',log,
                live=(slot,child),pixmaps=optimized,raster=optimized))
        except Exception:
            log.flush()
            print((work/'server.log').read_text()[-600:])
            raise
        child.close()

        def send(frame,control):
            channel.sendall(struct.pack('<II',frame,control))
            require(channel.recv(8)==struct.pack('<I',frame or control),'control reply')
            if frame:
                require(load(slot.addr,2)==frame,'publication')
                flags,=struct.unpack_from('<I',slot.mem,20)
                require(flags & 64 == 0,'private wake bit leaked into capture')
                return struct.unpack_from('<I',slot.mem,32)[0]

        def release():
            store(slot.addr,0,3)

        def quiet():
            require(not select.select([hints],[],[],.008)[0],'unexpected wake')

        send(0,1280 | (800<<16))
        require(send(1,8)>0,'no reset')
        release()
        draw=stack.enter_context(process([BUILD/'paint_cases'],env=env,stdin=sp.PIPE,
                                         stdout=sp.PIPE,bufsize=0))
        require(line(draw)==b'ready','fixture')
        quiet()
        require(send(2,64)>0,'not visible')
        release()
        require(send(3,64)==0,'idle')
        quiet()
        # Keep each publication held during a burst. Newly drawn pixels may
        # wake the next interval but may not alter the slot under the reader.
        bursts=[b'p',b'x',b'j',b'e',b'g',b'v',b'h',b'b',b'l',b'c',b't',b'r',b'a',b'm',b'plctbram'*16]
        fast={b'p':4,b'x':4,b'j':4,b'v':256}
        for i,ops in enumerate(bursts,4):
            previous=slot.snapshot()
            draw.stdin.write(ops)
            for _ in ops:
                require(line(draw)==b'drawn',ops)
            require(hints.recv(2)==b'D',ops)
            quiet()
            require(previous==slot.snapshot(),'hint mutated occupied slot')
            release()
            count=send(i,64 if i<3+len(bursts) else 0)
            require(count>0,('lost damage',i))
            read_bytes,=struct.unpack_from('<I',slot.mem,36)
            if optimized and ops in fast:
                require(count==fast[ops] and read_bytes==0,('point path',ops,count,read_bytes))
            elif ops in fast or ops in (b'g',b'e',b'h'):
                require(read_bytes>0,('missing fallback',ops,count,read_bytes))
        release()
        draw.stdin.write(b'b')
        require(line(draw)==b'drawn','disarm')
        quiet()
        require(send(4+len(bursts),64)>0,'lost unarmed changes')
        release()
        hints.close()
        draw.stdin.write(b'r')
        require(line(draw)==b'drawn','dropped hint')
        require(send(5+len(bursts),0)>0 and server.poll() is None,'dead wake channel broke publication')
        release()
    print('wake slot', 'optimized' if optimized else 'default',
          len(bursts),'bursts, immutable held slots, disarm and missing receiver passed')


if __name__=='__main__':
    for opt in (False,True):
        check(opt)
