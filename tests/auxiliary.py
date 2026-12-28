#!/usr/bin/env python3
"""Drop the owner mid-upload, cancel and reject stale transfers on a private session."""
from pathlib import Path
import hashlib
import socket
import struct
import tempfile
import time
import subprocess as sp

from capture import BUILD
from desktop import source
from links import CLIENT, service, certificates, require, cli, tls
from v09_commercial_readiness import FEATURES_V09, MAX_BODY, pack_hello

FEATURES=FEATURES_V09 | (1 << 18) | (1 << 19) | (1 << 20) | (1 << 21) | (1 << 22)  # DesktopInfo, pages, folder batches, resume, management
HEADER = struct.Struct('<4sHHIIQQ')
VERSION=sp.check_output([CLIENT,'--version'],timeout=5).split()[1]
HELLO=pack_hello(FEATURES,MAX_BODY,VERSION.decode("ascii"))


def send(conn, tag, epoch=0, frame=0, body=b''):
    conn.sendall(HEADER.pack(b'XBR1',1,tag,len(body),0,epoch,frame)+body)


def reply(conn, tag):
    header=conn.recv(HEADER.size,socket.MSG_WAITALL)
    require(len(header)==HEADER.size,'partial header')
    magic,version,kind,size,flags,epoch,frame=HEADER.unpack(header)
    require((magic,version,kind,flags)==(b'XBR1',1,tag,0) and size<=65536,(kind,size,tag))
    data=conn.recv(size,socket.MSG_WAITALL) if size else b''
    require(len(data)==size,'partial message')
    return epoch,frame,data


def connect(path):
    conn=socket.socket(socket.AF_UNIX)
    conn.settimeout(5)
    conn.connect(str(path))
    send(conn,16,body=HELLO)
    require(reply(conn,17)==(0,0,HELLO),'version')
    return conn


def primary(path,sid):
    conn=connect(path)
    send(conn,23,body=bytes.fromhex(sid))
    epoch,_,_=reply(conn,24)
    send(conn,35,epoch)
    e,_,ticket=reply(conn,36)
    require(epoch==e and len(ticket)==48 and ticket[:16]==bytes.fromhex(sid),'grant mismatch')
    return conn,epoch,ticket


def incompatible(path):
    previous=struct.pack('<IIB',127,36*1024*1024,5)+b'0.1.0'
    other=(b'0.2.0',255)
    adjacent=struct.pack('<IIB',other[1],36*1024*1024,len(other[0]))+other[0]
    for request in (previous,adjacent,struct.pack('<I',FEATURES^4096)+HELLO[4:],
                    struct.pack('<I',FEATURES^1024)+HELLO[4:],
                    struct.pack('<I',FEATURES^512)+HELLO[4:],
                    struct.pack('<I',FEATURES^256)+HELLO[4:],HELLO[:4]+bytes(4)+HELLO[8:]):
        with socket.socket(socket.AF_UNIX) as conn:
            conn.settimeout(5)
            conn.connect(str(path))
            send(conn,16,body=request)
            require(reply(conn,47)==(0,0,HELLO),'server did not identify its required build')
            require(conn.recv(1)==b'','connection not retired after version mismatch')
    print('version, capabilities and message limit mismatches refused',flush=True)


def bind(path,epoch,ticket,denied=False):
    stream=connect(path)
    send(stream,37,epoch,body=ticket+b'\x02')
    if denied:
        reply(stream,30)
        stream.close()
        return
    require(reply(stream,38)==(epoch,0,b'\x02'),'wrong bound channel')
    return stream


def wait(predicate,reason):
    for _ in range(200):
        if predicate():
            return
        time.sleep(.02)
    raise RuntimeError(reason)


def run(path,ep,sid,inbox):
    original=None
    for mode in ('disconnect','cancel','offset','collision','truncated'):
        owner,epoch,ticket=primary(path,sid)
        if original:
            bind(path,*original,denied=True)
        original=(epoch,ticket)
        name=mode.encode()
        with owner, bind(path,epoch,ticket) as stream:
            bind(path,epoch,ticket,denied=True)
            send(stream,50,epoch,65537,bytes([len(name)])+name)
            require(reply(stream,52)==(epoch,65537,b''),'bad upload size')
            send(stream,53,epoch,0,b'a'*65536)
            wait(lambda:any(f.stat().st_size==65536 for f in inbox.glob('*.part')),'not staged')
            if mode=='disconnect':
                owner.close()
                wait(lambda:not list(inbox.glob('*.part')),'held after main disconnect')
            elif mode=='truncated':
                stream.close()
            else:
                if mode=='cancel':
                    send(stream,56,epoch)
                elif mode=='offset':
                    send(stream,53,epoch,65535,b'b')
                else:
                    (inbox/mode).write_bytes(b'keep')
                    send(stream,53,epoch,65536,b'b')
                    send(stream,54,epoch,65537)
                reply(stream,57)
            wait(lambda:not list(inbox.glob('*.part')),'partial upload leaked')
        wait(lambda:not cli(ep,'info',sid)['busy'],'owner not released')
        if mode=='collision':
            require((inbox/mode).read_bytes()==b'keep','overwritten destination')
        else:
            require(not (inbox/mode).exists(),mode)
        print('verified',mode,'epoch',epoch,flush=True)
    # Only the negotiated opener retains a prefix. The next session must
    # prove it matches and cannot skip an unverified gap. Exercise the last
    # packet case with no payload remaining as well.
    data=b'a'*65536
    name=b'restart.bin'
    target=inbox/name.decode()
    for step,offset in enumerate([0,len(data),len(data),len(data)+1]):
        owner,epoch,ticket=primary(path,sid)
        with owner, bind(path,epoch,ticket) as stream:
            send(stream,66,epoch,len(data)+1,bytes([len(name)])+name)
            require(reply(stream,69)==(epoch,len(data)+1,b''),'resume header')
            require(reply(stream,70)==(epoch,offset,b''),'wrong initial offset')
            if offset:
                send(stream,71,epoch,offset,hashlib.sha256((data+b'b')[:offset]).digest())
                require(reply(stream,70)==(epoch,offset,b''),'resume not confirmed')
            if step==0:
                send(stream,53,epoch,0,data)
                send(stream,56,epoch)
                reply(stream,57)
            elif step==1:
                send(stream,53,epoch,offset-1,b'b')
                reply(stream,57)
            elif step==2:
                send(stream,53,epoch,offset,b'b')
                send(stream,56,epoch)
                reply(stream,57)
            else:
                send(stream,54,epoch,offset)
                require(reply(stream,55)==(epoch,offset,b''),'expected final receipt')
        wait(lambda:not cli(ep,'info',sid)['busy'],'resume owner not released')
        if step!=3:
            require(not target.exists(),'partial upload published early')
    require(target.read_bytes()==data+b'b' and not list(inbox.glob('*.resume')),'bad final file')
    print('Verified resume offset, cancellation and final confirmation without retransmission',flush=True)
    owner,epoch,ticket=primary(path,sid)
    with owner,bind(path,epoch,ticket) as stream:
        folder=inbox/'managed'
        folder.mkdir()
        entry=folder/'note'
        entry.write_bytes(b'1234')
        send(stream,72,epoch,0,b'\x01\x07managed')
        _,end,page=reply(stream,73)
        require(end==1 and page[:6]==b'\x01\x04note' and len(page)==30,'unexpected inventory')
        old=page[-16:]
        entry.rename(folder/'previous')
        entry.write_bytes(b'5678')
        send(stream,74,epoch,2,b'\x04note'+old)
        reply(stream,57)
        require(entry.read_bytes()==b'5678','replaced file was deleted')
    wait(lambda:not cli(ep,'info',sid)['busy'],'management owner not released')
    print('Verified same-length replacement rejected after listing',flush=True)
    cli(ep,'terminate',sid,'--epoch',str(epoch))


def main():
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='interrupt-') as folder:
        work=Path(folder)
        profiles=work/'profiles'
        profiles.mkdir(mode=0o700)
        certificates(work)
        with service(work,source=source(profiles)) as (path,port):
            ep=tls(work,port)
            incompatible(path)
            require(not cli(ep,'list'),'unexpected session')
            sid=cli(ep,'create','interrupt')['id']
            run(path,ep,sid,profiles/sid/'X-Bridge/Inbox')


if __name__=='__main__':
    main()
