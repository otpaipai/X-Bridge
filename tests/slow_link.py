#!/usr/bin/env python3
"""Exercise XTEST input while the encrypted downlink is held at a private relay.

Both ends of each connection belong to the temporary test harness. The relay
passes opaque bytes. It never reads a key or changes any OS network settings.
"""
import argparse
from contextlib import contextmanager, suppress
import csv
import json
from pathlib import Path
import select
import socket
import subprocess as sp
import tempfile
import threading
import time

from capture import BUILD,on_termination,process,sha
from desktop import desktop_ready,state,source,terminal,windows,xenv
from files import wait_detach
from grab import line
from links import certificates,cli,service,ssh_pair,tls,portable,require,SERVER,BIN_DIR
from viewer import compare,send
from wine import WINE,BIN,wine_display,winpath


class Relay:
    """Exactly one local client and one local target. A gate affects downstream only."""
    def __init__(self,port):
        self.target=int(port)
        self.gate=threading.Event()
        self.gate.set()
        self.blocked=threading.Event()
        self.listener=socket.socket()
        self.listener.bind(('127.0.0.1',0))
        self.port=self.listener.getsockname()[1]
        self.listener.listen(1)
        self.listener.settimeout(.25)
        self.closing=threading.Event()
        self.connected_at=None
        self.sockets=[]
        self.down=0
        self.measure=False
        self.failed=None

    def __enter__(self):
        self.thread=threading.Thread(target=self.forward,daemon=True)
        self.thread.start()
        return self

    def __exit__(self,kind,*_):
        self.closing.set()
        self.gate.set()
        self.listener.close()
        for s in self.sockets:
            with suppress(OSError):
                s.shutdown(socket.SHUT_RDWR)
        self.thread.join(10)
        if kind is None:
            require(not self.thread.is_alive(),'relay did not exit')
            if self.failed:
                raise self.failed

    def forward(self):
        try:
            while not self.closing.is_set():
                try:
                    conn,_=self.listener.accept()
                    self.connected_at=time.monotonic()
                    break
                except TimeoutError:
                    continue
            else:
                return
            with conn, socket.create_connection(('127.0.0.1',self.target),8) as origin:
                self.sockets=[conn,origin]
                for s in self.sockets:
                    s.settimeout(20)
                    s.setsockopt(socket.IPPROTO_TCP,socket.TCP_NODELAY,1)
                up=threading.Thread(target=self.copy,args=(conn,origin,False),daemon=True)
                up.start()
                try:
                    self.copy(origin,conn,True)
                finally:
                    up.join(5)
        except Exception as e:
            if not self.closing.is_set():
                self.failed=e

    def copy(self,src,dst,downstream):
        try:
            while packet:=src.recv(32768):
                if downstream:
                    self.down+=len(packet)
                    if not self.gate.is_set() and self.down-self.start>=4096:
                        self.pause_at=time.monotonic()
                        self.blocked.set()
                        require(self.gate.wait(6),'downstream gate stalled')
                        self.resume_at=time.monotonic()
                dst.sendall(packet)
                if downstream and self.measure and self.down-self.start>=2_100_000:
                    self.sent_at=time.monotonic()
                    self.measure=False
        except (ConnectionResetError,BrokenPipeError):
            pass
        except Exception as e:
            self.failed=e
        finally:
            with suppress(OSError):
                dst.shutdown(socket.SHUT_WR)

    def block(self):
        self.blocked.clear()
        self.start=self.down
        self.measure=True
        self.gate.clear()


@contextmanager
def endpoint(work,route,port,relay=Relay):
    if route=='tls':
        with relay(port) as link:
            yield link,tls(work,link.port)
    else:
        jump=route=='jump'
        args=portable(work,jump)
        hops=json.loads(args[3].read_text())
        hop=next(h for h in hops if h['alias']==('jump' if jump else 'target'))
        with relay(hop['port']) as link:
            hop['port']=link.port
            args[3]=work/'relayed.json'
            args[3].write_text(json.dumps(hops))
            yield link,args


def exercise(env,home,link,noise,sink,x,y,b,stall_ms,defer_check_ms):
    send(env,f'm {x+805} {y+423}\nk 50 1\nb {b} 1\n')
    require(line(sink)==f'P{b}'.encode(),'press')
    require(state(home)[2]==1,'shift was not held')
    link.block()
    try:
        noise.stdin.write(b'n')
        noise.stdin.flush()
        require(line(noise)==b'ready' and link.blocked.wait(4),'downlink did not stop')
        t=time.monotonic()
        send(env,f'B {b} 0\nK 50 0\n')
        before=bool(select.select([sink.stdout],[],[],max(0,t+stall_ms/1000-time.monotonic()))[0])
        if before:
            require(line(sink)==f'R{b}'.encode(),'wrong release')
            stamp=time.monotonic()
            time.sleep(max(0,t+stall_ms/1000-stamp))
        modifier=state(home)[2]
    finally:
        resumed=time.monotonic()
        link.gate.set()
    if not before:
        require(line(sink)==f'R{b}'.encode(),'missing release')
        stamp=time.monotonic()
    if defer_check_ms:
        time.sleep(max(0,resumed+defer_check_ms/1000-time.monotonic()))
    stats={}
    require(compare(env,home,stats)==(x,y),'did not restore the full remote desktop')
    restored=time.monotonic()
    require(state(home)[2:]==(0,0),'held shift or primary button after recovery')
    require(not link.measure and link.down-link.start>=2_100_000,'did not carry a large image')
    return dict(button=b,release_ms=round(1000*(stamp-t),3),before_resume=int(before),
                shift_held=int(modifier),blocked_ms=round(1000*(resumed-t),3),
                comparison_ms=round(1000*(restored-resumed),3),
                pause_ms=round(1000*(link.resume_at-link.pause_at),3),
                relay_ms=round(1000*(link.sent_at-link.resume_at),3),**stats,
                downstream_bytes=link.down-link.start)


def run(work,env,args,out):
    profiles=work/'profiles'
    profiles.mkdir(mode=0o700)
    launch=source(profiles,audit=False,isolated=True)
    if args.idle_wake:
        launch.append('--idle-wake')
    with service(work,source=launch) as (path,port),ssh_pair(work,path):
        direct=tls(work,port)
        sid=cli(direct,'create','Input under load')['id']
        home=profiles/sid
        xid=terminal(desktop_ready(home))[0]
        def fixture(name):
            return process([BUILD/'inspect_x11',name],env=xenv(home),
                           stdin=sp.PIPE,stdout=sp.PIPE,bufsize=0)
        with fixture('noise-buffered' if args.buffered else 'noise') as noise, fixture('buttons') as sink, \
                (out/'samples.csv').open('w',newline='') as output:
            require(line(noise)==line(sink)==b'ready','missing X11 fixture')
            writer=None
            epoch=0
            for i,route in enumerate([route for route in args.routes for _ in range(args.blocks)]):
                block=i%args.blocks
                modes=['inline','duplex']
                if bool(i%2)!=args.reverse:
                    modes.reverse()
                for mode in modes:
                    epoch+=1
                    with endpoint(work,route,port) as (link,ep):
                        command=[BIN/'xb-viewer.exe',*ep,'--open',sid,
                                 '--presentation-log',out/f'{epoch:03d}-{route}-{mode}.csv']
                        cmd=[WINE]+[winpath(v) if isinstance(v,Path) else v for v in command]
                        depth=args.window if mode=='duplex' else 1
                        local=dict(env,XBRIDGE_INPUT=mode,XBRIDGE_WINDOW=str(depth))
                        started=time.monotonic()
                        with process(cmd,env=local,stdout=sp.DEVNULL) as viewer:
                            # Cold Wine startup precedes TCP. Require authenticated
                            # attachment before doing any pixel comparisons.
                            while time.monotonic()-started<45:
                                if link.failed:
                                    raise link.failed
                                require(viewer.poll() is None,('viewer exited',viewer.returncode))
                                if cli(direct,'info',sid)['busy']:
                                    break
                                time.sleep(.15)
                            else:
                                raise RuntimeError(('attachment timeout',route,mode,link.connected_at is not None,link.down))
                            active=time.monotonic()
                            require(link.connected_at is not None,'viewer bypassed fixture relay')
                            print('attached',route,mode,'startup to TCP',round(link.connected_at-started,3),
                                  'to lease',round(active-started,3),flush=True)
                            x,y=compare(env,home)
                            print('first complete comparison',round(time.monotonic()-started,3),flush=True)
                            for r in range(1,args.rounds+1):
                                for b in [1,8,9]:
                                    record=exercise(local,home,link,noise,sink,x,y,b,args.stall_ms,args.defer_check_ms)
                                    record.update(mode=mode,route=route,round=block*args.rounds+r,
                                                  epoch=epoch,depth=depth)
                                    if writer is None:
                                        writer=csv.DictWriter(output,fieldnames=record.keys())
                                        writer.writeheader()
                                    writer.writerow(record)
                                    output.flush()
                                    print(record,flush=True)
                                    require(record['before_resume']==(mode=='duplex'),record)
                                    require(record['shift_held']==(mode=='inline'),record)
                            send(env,'k 64 1\nk 70 1\nk 70 0\nk 64 0\n')
                            require(viewer.wait(timeout=10)==0,'viewer failed to detach')
                    wait_detach(direct,sid)
                    require(cli(direct,'info',sid)['epoch']==epoch and
                            terminal(windows(home))[0]==xid,'lost original desktop')
        cli(direct,'terminate',sid,'--epoch',str(epoch))
        require(not cli(direct,'list'),'stale session')


def main():
    p=argparse.ArgumentParser()
    p.add_argument('--rounds',type=int,default=5)
    p.add_argument('--blocks',type=int,default=1,help='Paired blocks with alternating order')
    p.add_argument('--routes',choices=['tls','ssh','jump'],nargs='+',default=['tls','ssh','jump'])
    p.add_argument('--stall-ms',type=int,default=400)
    p.add_argument('--window',type=int,choices=range(1,9),default=1,
                   help='Outstanding responses in the independent input arm only')
    p.add_argument('--idle-wake',action='store_true')
    p.add_argument('--buffered',action='store_true',help='Copy a prepared Pixmap in one operation')
    p.add_argument('--reverse',action='store_true',help='Reverse the input policy order on all routes')
    p.add_argument('--defer-check-ms',type=int,default=0,help='Do not begin checking pixels before this delay after resuming')
    args=p.parse_args()
    require(1<=args.blocks<=16 and len(set(args.routes))==len(args.routes),'invalid paired blocks')
    require(1<=args.rounds<=50 and 150<=args.stall_ms<=2000 and 0<=args.defer_check_ms<=2000,'arguments')
    out=Path(tempfile.mkdtemp(prefix='downlink-',dir=BUILD))
    print('output',out,flush=True)
    xvfb=BIN_DIR/'Xvfb'
    if not xvfb.is_file():
        xvfb=BUILD/'xserver/probe/Xvfb'
    (out/'sha256.txt').write_text(''.join(f'{sha(p)}  {p.name}\n' for p in
        (SERVER,xvfb,BIN/'xb-viewer.exe',BUILD/'inspect_x11',BUILD/'wine_input')))
    (out/'options.json').write_text(json.dumps(vars(args),indent=2)+'\n')
    with on_termination(), tempfile.TemporaryDirectory(dir=BUILD,prefix='slow-') as folder:
        work=Path(folder)
        certificates(work)
        with wine_display(work) as env:
            run(work,env,args,out)
    print('complete',flush=True)


if __name__=='__main__':
    main()
