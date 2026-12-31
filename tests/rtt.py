#!/usr/bin/env python3
"""One private desktop and one continuous X11 producer. Add propagation time
to encrypted bytes in both directions without bandwidth shaping or system changes.
"""
import argparse
import host_pressure
from contextlib import suppress
import csv
import functools
import json
import os
from pathlib import Path
import queue
import socket
from statistics import median
import struct
import subprocess as sp
import tempfile
import threading
import time

from capture import BUILD,ROOT,process,on_termination,sha
from desktop import desktop_ready,state,terminal,windows,xenv
from drag import cpu,exited,high_water_kib
from links import BIN_DIR,CLIENT,SERVER,certificates,cli,require,service,ssh_pair,tls
from slow_link import Relay,endpoint

METER=Path(os.environ.get('XBRIDGE_TEST_METER',ROOT/'target/release/examples/rtt'))
TICKER=Path(os.environ.get('XBRIDGE_TEST_TICKER',BUILD/'ticker'))


class Delayed(Relay):
    """Schedule individual chunks for delivery. Sleeping once per read/write
    in a single thread would unintentionally throttle the byte rate.
    """
    def __init__(self,port,rtt_ms):
        super().__init__(port)
        self.delay=rtt_ms/2000
        self.receipts=[[],[]]
        self.peak=[0,0]

    read_size=32768

    def schedule(self,downstream,length):
        now=time.monotonic()
        return now,now+self.delay

    def delivered(self,src,downstream,length,received,due):
        self.receipts[downstream].append((length,round((time.monotonic()-received)*1e6)))

    def copy(self,src,dst,downstream):
        chunks=queue.Queue(maxsize=128)
        stop=threading.Event()

        def receive():
            try:
                while not stop.is_set() and not self.closing.is_set():
                    data=src.recv(self.read_size)
                    received,due=self.schedule(downstream,len(data))
                    item=(received,due,data)
                    while not stop.is_set() and not self.closing.is_set():
                        try:
                            chunks.put(item,timeout=.4)
                            self.peak[downstream]=max(self.peak[downstream],chunks.qsize())
                            break
                        except queue.Full:
                            continue
                    if not data:
                        return
            except (ConnectionResetError,BrokenPipeError):
                pass
            except Exception as exc:
                if not self.closing.is_set():
                    self.failed=exc
            finally:
                stop.set()

        thread=threading.Thread(target=receive,daemon=True)
        thread.start()
        try:
            while not self.closing.is_set():
                try:
                    received,due,buf=chunks.get(timeout=.25)
                except queue.Empty:
                    if stop.is_set():
                        break
                    continue
                if self.closing.wait(max(0,due-time.monotonic())) or not buf:
                    break
                self.delivered(src,downstream,len(buf),received,due)
                dst.sendall(buf)
        except (ConnectionResetError,BrokenPipeError):
            pass
        except Exception as exc:
            if not self.closing.is_set():
                self.failed=exc
        finally:
            stop.set()
            with suppress(OSError):
                dst.shutdown(socket.SHUT_WR)
            with suppress(OSError):
                src.shutdown(socket.SHUT_RD)
            thread.join(3)
            if thread.is_alive():
                self.failed=RuntimeError('delayed reader did not exit')

    def stats(self):
        fields={}
        for i,direction in enumerate(('up','down')):
            receipts=self.receipts[i]
            waits=sorted(t for _,t in receipts)
            require(waits and self.peak[i]<128,('relay saturated',i,self.peak))
            fields.update({direction+'_bytes':sum(n for n,_ in receipts),
                           direction+'_peak':self.peak[i],
                           direction+'_delay_us':waits[len(waits)//2],
                           direction+'_p99_us':waits[(len(waits)*99-1)//100]})
        return fields


def align(ticker,path,position,epoch,offset):
    """Align the next submission once, during warmup, to the measured
    16 ms server phase. A spillover into the observation period fails."""
    # The SSH handshakes take place before the meter starts its warmup.
    deadline=time.monotonic()+25
    while time.monotonic()<deadline:
        with path.open() as f:
            header=f.readline().strip().split(',')
            f.seek(position)
            series=[int(r['publish_us']) for r in csv.DictReader(f,fieldnames=header)
                    if r.get('epoch')==str(epoch) and r.get('publish_us')]
        if series and time.monotonic_ns()//1000-series[0]>1700000:
            break
        if len(series)>=28:
            ref=series[-1]
            phase=int(median((t-ref+8000)%16000-8000 for t in series[-24:]))
            target=(ref+phase+offset)%16000
            ticker.stdin.write(struct.pack('=Q',target*1000))
            ticker.stdin.flush()
            return target
        time.sleep(.025)
    raise RuntimeError('late producer alignment')


def trial(work,out,config,port,sid,epoch,route,rtt,depth,pair,pids,ticker):
    record=dict(epoch=epoch,route=route,rtt_ms=rtt,depth=depth,pair=pair)
    factory=functools.partial(Delayed,rtt_ms=rtt)
    filename=out/f'{epoch:04d}.csv'
    with endpoint(work,route,port,relay=factory) as (link,ep),filename.open('x') as results:
        seconds=config.seconds+config.warm
        args=[METER,*ep,sid,'--seconds',str(seconds)]
        if depth>1:
            args+=['--window',str(depth)]
        started=time.monotonic()
        pressure=host_pressure.sample()
        before={name:cpu(pid) for name,pid in pids.items()}
        client=exited()
        position=(out/'capture.csv').stat().st_size if config.align_us is not None else 0
        with process(args,stdout=results) as proc:
            if config.align_us is not None:
                record['target_us']=align(ticker,out/'capture.csv',position,epoch,config.align_us)
            require(proc.wait(timeout=seconds+40)==0,('sampling failed',record))
        record['client_ms']=round(exited()-client,3)
        record['host_pressure_pct']=host_pressure.elapsed(pressure)
        record['wall_s']=round(time.monotonic()-started,3)
        for name,pid in pids.items():
            record[name+'_ms']=round(cpu(pid)-before[name],3)
            record[name+'_hwm_kib']=high_water_kib(pid)
    record.update(link.stats())
    return record


def run(work,out,config):
    certificates(work)
    profiles=work/'profiles'
    profiles.mkdir(mode=0o700)
    xvfb=BIN_DIR/'Xvfb' if (BIN_DIR/'Xvfb').is_file() else BUILD/'xserver/probe/Xvfb'
    programs=[CLIENT,SERVER,xvfb,TICKER,METER]
    (out/'sha256.txt').write_text(''.join(f'{sha(p)}  {p.name}\n' for p in programs))
    launch=['--xvfb',xvfb,'--profiles',profiles,'--profile','default']
    if config.audit:
        launch.append('--audit')
    if config.capture_stats:
        launch+=['--capture-stats',out/'capture.csv']
    if config.idle_wake:
        launch.append('--idle-wake')
    with service(work,source=launch,include_process=True) as (sock,port,daemon),ssh_pair(work,sock):
        native=tls(work,port)
        sid=cli(native,'create','Independent ticker')['id']
        home=profiles/sid
        xid=terminal(desktop_ready(home))[0]
        xserver=int((home/'.run/status').read_text().split()[1])
        epoch=0
        env=dict(xenv(home),XB_TEST_PERIOD_US=str(config.tick_us))
        if config.align_us is not None:
            env['XB_TEST_ALIGN']='1'
        with (out/'ticker.csv').open('x') as tx, (out/'runs.csv').open('x') as rx, \
                process([TICKER],env=env,stdout=tx,stdin=sp.PIPE) as ticker:
            for _ in range(100):
                if 'XBridge TICK' in windows(home):
                    break
                time.sleep(.04)
            time.sleep(.15)
            pids=dict(service=daemon.pid,xvfb=xserver,app=ticker.pid)
            for block in range(config.first_block-1,config.first_block-1+config.blocks):
                cases=[(route,rtt) for route in config.routes for rtt in config.rtt]
                for route,rtt in cases[block%len(cases):]+cases[:block%len(cases)]:
                    order=config.depths[::-1] if (block+cases.index((route,rtt)))%2 else config.depths
                    for depth in order:
                        epoch+=1
                        record=trial(work,out,config,port,sid,epoch,route,rtt,depth,block+1,pids,ticker)
                        info=cli(native,'info',sid)
                        require(info['epoch']==epoch and not info['busy'],'controller sequence')
                        require(ticker.poll() is None and state(home)[2:]==(0,0),'desktop state')
                        if epoch==1:
                            writer=csv.DictWriter(rx,fieldnames=record.keys())
                            writer.writeheader()
                        writer.writerow(record)
                        rx.flush()
                        print(record,flush=True)
            require(terminal(windows(home))[0]==xid,'different terminal')
        cli(native,'terminate',sid,'--epoch',str(epoch))
        require(not cli(native,'list'),'catalog not empty')


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument('--seconds',type=int,default=3)
    parser.add_argument('--warm',type=int,default=1)
    parser.add_argument('--routes',choices=['tls','ssh','jump'],nargs='+',default=['tls'])
    parser.add_argument('--rtt',type=int,nargs='+',default=[0,20,60])
    parser.add_argument('--depths',type=int,nargs='+',default=[1])
    parser.add_argument('--blocks',type=int,default=1)
    parser.add_argument('--first-block',type=int,default=1,
                        help='Start a new run at this paired block, retaining the rotation and order')
    parser.add_argument('--audit',action='store_true')
    parser.add_argument('--idle-wake',action='store_true')
    parser.add_argument('--capture-stats',action='store_true')
    parser.add_argument('--tick-us',type=int,default=16000,
                   help='producer period in microseconds. Use 16050 for a slow phase sweep')
    parser.add_argument('--align-us',type=int,
                        help='one producer phase adjustment during warmup, relative to publication')
    config=parser.parse_args()
    require(config.align_us is None or (config.capture_stats and config.tick_us==16000 and
            config.warm>=2 and min(config.depths)>1 and -8000<=config.align_us<8000),
            'alignment needs --capture-stats, --tick-us 16000, --warm >=2 and an open window')
    require(8000<=config.tick_us<=100000 and 1<=config.warm and 1<=config.seconds and config.seconds+config.warm<=120
            and 1<=config.blocks<=20 and 1<=config.first_block<=20 and all(0<=r<=300 for r in config.rtt)
            and all(1<=n<=8 for n in config.depths),'test options')
    for axis in [config.routes,config.rtt,config.depths]:
        require(len(axis)==len(set(axis)),'repeated axis value')
    out=Path(tempfile.mkdtemp(dir=BUILD,prefix='rtt-'))
    print('output',out,flush=True)
    (out/'options.json').write_text(json.dumps(vars(config),indent=2)+'\n')
    with on_termination(),tempfile.TemporaryDirectory(dir=BUILD,prefix='ticker-home-') as temp:
        run(Path(temp),out,config)
    print('complete',flush=True)


if __name__=='__main__':
    main()
