#!/usr/bin/env python3
"""Opt-in TCP tests on one port of a throwaway, loopback-only network.

The caller must be an unprivileged user. Never use a host interface or add
routes. Only the TCP leg between the relay endpoints sees netem. Each endpoint
forwards an opaque stream. No desktop or sshd process runs in the namespace.
"""
import argparse
from contextlib import ExitStack,suppress
import threading
from capture import process
import functools
import json
import os
from pathlib import Path
import socket
import struct
import subprocess as sp
import sys
import time

from links import require
from rtt import Delayed


def options(p):
    p.add_argument('--netem',action='store_true',
                   help='use a private network namespace and Linux netem on a private TCP leg')
    p.add_argument('--jitter-ms',type=int,default=0,help='netem delay variation per direction')
    p.add_argument('--loss-ppm',type=int,default=0,help='netem random packet loss per million')
    p.add_argument('--netem-seed',type=int,default=1581)


def prepare(args):
    require(args.netem or not (args.jitter_ms or args.loss_ppm),'loss and jitter require netem')
    if args.netem:
        require(not (getattr(args,'mbps',0) or getattr(args,'switch_rtt',[]) or
                    getattr(args,'local_only',False)) and 0<=4*args.jitter_ms<=min(args.rtt)
                and 0<=args.loss_ppm<=50000 and 1<=args.netem_seed<2**31,'netem options')
        require(os.getuid()!=0,'run as an ordinary user')


def relay(args):
    return functools.partial(KernelLink,jitter_ms=args.jitter_ms,loss_ppm=args.loss_ppm,
                             seed=args.netem_seed)


def verify(config,row):
    for key in ('jitter_ms','loss_ppm'):
        require(int(row[key])==config[key],'wrong impairment')
    require(int(row['seed'])==config['netem_seed'] and int(row['net_mtu'])==1500 and
            int(row['tcp_samples'])>0 and 0<int(row['tcp_rtt_p50_us'])<=int(row['tcp_rtt_p90_us']) and
            int(row['net_packets'])>0 and int(row['net_bytes'])>0 and
            int(row['net_retrans'])>=0 and int(row['net_drops'])>=0 and
            (config['loss_ppm'] or not int(row['net_drops'])) and
            all(0<int(row[d+'_peak'])<128 for d in ('up','down')),'invalid kernel link sample')


def guard():
    uid=os.getuid()
    require(uid!=0 and os.geteuid()==uid,'run as an ordinary user')
    original=os.environ.get('XB_NETEM_ORIGINAL')
    require(original and original!=os.readlink('/proc/self/ns/net'),'new network namespace required')
    require(Path('/proc/self/uid_map').read_text().split()==[str(uid),str(uid),'1'],
            'isolated user mapping required')
    require(socket.if_nameindex()==[(1,'lo')],'expected only the private loopback device')


def action(*args):
    guard()
    return sp.check_output(list(map(str,args)),text=True,timeout=8)


def setup():
    guard()
    iface,=json.loads(action('ip','-j','link','show','lo'))
    require('UP' not in iface['flags'],'expected a new, inactive loopback interface')
    action('ip','link','set','dev','lo','mtu',1500,'up')
    action('ethtool','-K','lo','tso','off','gso','off','gro','off')
    features=action('ethtool','-k','lo')
    for name in ('tcp-segmentation-offload','generic-segmentation-offload','generic-receive-offload'):
        require(name+': off' in features,(name,features))
    iface,=json.loads(action('ip','-j','link','show','lo'))
    require(iface['mtu']==1500 and 'UP' in iface['flags'],'MTU not applied')


def retransmitted():
    # The namespace contains exactly one TCP connection.
    lines=[line.split() for line in Path('/proc/net/snmp').read_text().splitlines()
           if line.startswith('Tcp:')]
    keys,values=lines
    return int(values[keys.index('RetransSegs')])


def stats():
    data=json.loads(action('tc','-j','-s','qdisc','show','dev','lo'))
    net,=[r for r in data if r['kind']=='netem' and r['handle']=='20:']
    queue,=[r for r in data if r['kind']=='pfifo' and r['handle']=='21:']
    require(queue['drops']==0,'netem FIFO overflow')
    return net


def drained_stats(loss):
    # A lost segment can leave a retransmitted FIN in flight after close.
    # Wait only for a transient backlog. Never accept a non-empty qdisc,
    # missing traffic, FIFO overflow or unrequested drops.
    s=stats()
    for _ in range(20):
        if not s['backlog']:
            break
        time.sleep(.05)
        s=stats()
    require(s['packets']>0 and not s['backlog'] and (loss or not s['drops']),
            ('netem did not drain cleanly',s))
    return s


def channel(fd,one_way,jitter,loss,seed):
    # Only this short-lived helper has capabilities in the new network
    # namespace. It accepts no target address or interface name.
    guard()
    require(0<=2*jitter<=one_way/1000<=150 and
            0<=loss<=50000 and 1<=seed<2**31,'invalid netem settings')
    with socket.socket(fileno=fd) as control:
        require(control.family==socket.AF_UNIX,'expected private control socket')
        setup()
        opts=['limit',8192,'delay',str(one_way)+'us']
        if jitter:
            opts+=[str(jitter)+'ms']
        if loss:
            opts+=['loss','random',f'{loss/10000:.4f}%']
        action('tc','qdisc','add','dev','lo','root','handle','20:','netem',*opts,'seed',seed)
        action('tc','qdisc','add','dev','lo','parent','20:1','handle','21:','pfifo','limit',8192)
        start=retransmitted()
        require(stats()['packets']==0,'unexpected traffic in private network')
        with socket.socket() as listener:
            listener.bind(('127.0.0.1',0))
            listener.listen(1)
            with socket.create_connection(listener.getsockname(),8) as left, listener.accept()[0] as right:
                socket.send_fds(control,[b'OK'],[left.fileno(),right.fileno()])
        if control.recv(1)!=b'Q':
            return
        # Both endpoints are closed before the parent asks for counters.
        time.sleep(.12+2*(one_way/1e6+jitter/1000))
        s=drained_stats(loss)
        result=dict(net_packets=s['packets'],net_bytes=s['bytes'],net_drops=s['drops'],
                    net_retrans=retransmitted()-start,net_mtu=1500)
        control.sendall(json.dumps(result).encode())


class KernelLink(Delayed):
    def __init__(self,port,rtt_ms,jitter_ms,loss_ppm,seed):
        super().__init__(port,0)
        self.one_way=rtt_ms*500
        self.jitter=jitter_ms
        self.loss=loss_ppm
        self.seed=seed
        self.rtts=[]
        self.next_sample=0.

    def __enter__(self):
        # XFCE, Wine and their image loaders stay in their ordinary test
        # environment. Transfer only two connected loopback sockets back.
        with ExitStack() as stack:
            stack.callback(self.listener.close)
            control,peer=socket.socketpair(socket.AF_UNIX,socket.SOCK_SEQPACKET)
            self.control=stack.enter_context(control)
            self.control.settimeout(20)
            with peer:
                args=['unshare','--user','--map-current-user','--keep-caps','--net','--',
                      sys.executable,'-Bu',str(Path(__file__).resolve()),'--private-channel',
                      *map(str,(peer.fileno(),self.one_way,self.jitter,self.loss,self.seed))]
                env=dict(os.environ,XB_NETEM_ORIGINAL=os.readlink('/proc/self/ns/net'))
                self.helper=stack.enter_context(process(args,env=env,pass_fds=[peer.fileno()]))
            ack,fds,flags,_=socket.recv_fds(control,64,2,socket.MSG_CMSG_CLOEXEC)
            self.pair=[stack.enter_context(socket.socket(fileno=f)) for f in fds]
            require(ack==b'OK' and len(fds)==2 and not flags&socket.MSG_CTRUNC,'missing TCP endpoints')
            for s in self.pair:
                s.settimeout(12)
                s.setsockopt(socket.IPPROTO_TCP,socket.TCP_NODELAY,1)
            super().__enter__()
            self.stack=stack.pop_all()
            return self

    def copy(self,src,dst,downstream):
        sender,receiver=self.pair[::-1] if downstream else self.pair

        def drain():
            try:
                while data:=receiver.recv(32768):
                    dst.sendall(data)
            except (ConnectionResetError,BrokenPipeError):
                pass
            except OSError as exc:
                if not self.closing.is_set():
                    self.failed=exc
            finally:
                with suppress(OSError):
                    dst.shutdown(socket.SHUT_WR)

        worker=threading.Thread(target=drain,daemon=True)
        worker.start()
        try:
            super().copy(src,sender,downstream)
        finally:
            worker.join(4)
            if worker.is_alive():
                self.failed=RuntimeError('private relay did not exit')

    def delivered(self,src,downstream,length,received,due):
        super().delivered(src,downstream,length,received,due)
        if downstream and received>=self.next_sample:
            # Linux UAPI struct tcp_info.tcpi_rtt at byte 68. Smoothed RTT
            # on the isolated TCP connection, not an app clock.
            state=self.pair[1].getsockopt(socket.IPPROTO_TCP,socket.TCP_INFO,104)
            us=struct.unpack_from('=I',state,68)[0]
            if us:
                self.rtts.append(us)
            self.next_sample=received+.05

    def __exit__(self,kind,value,tb):
        with self.stack:
            super().__exit__(kind,value,tb)
            if kind is None:
                for s in self.pair:
                    s.close()
                self.control.sendall(b'Q')
                message=self.control.recv(4096)
                # Collect a failing helper's own diagnostic before unwinding
                # the process context. EOF isn't a JSON document.
                require(self.helper.wait(timeout=10)==0,'private network did not stop')
                require(message,'missing private network counters')
                result=json.loads(message)
                rtts=sorted(self.rtts)
                require(rtts,'missing TCP timing')
                self.result=dict(seed=self.seed,jitter_ms=self.jitter,loss_ppm=self.loss,
                        tcp_samples=len(rtts),tcp_rtt_p50_us=rtts[len(rtts)//2],
                        tcp_rtt_p90_us=rtts[(9*len(rtts)-1)//10],**result)

    def stats(self):
        return dict(**super().stats(),**self.result)


def check():
    # Verify byte equality, packet loss and
    # retransmission with two sockets. This step never starts a desktop.
    with socket.socket() as target:
        target.bind(('127.0.0.1',0))
        target.listen(1)
        for loss in (0,10000):
            with KernelLink(target.getsockname()[1],20,3,loss,1581) as link:
                with socket.create_connection(('127.0.0.1',link.port),5) as client, target.accept()[0] as peer:
                    peer.settimeout(15)
                    client.settimeout(15)
                    data=bytes(range(256))*4096
                    peer.sendall(data)
                    with client.makefile('rb') as stream:
                        require(stream.read(len(data))==data,'TCP mismatch')
                    client.sendall(b'y')
                    require(peer.recv(1)==b'y','reverse direction')
            summary=link.stats()
            print(summary,flush=True)
            require(summary['net_packets']>700 and
                    (not loss or summary['net_drops']>0 and summary['net_retrans']>0),
                    'no effective loss or unexpected packet size')


def handshakes():
    # Exercise the exact ephemeral sshd configurations used by the viewer
    # trials before starting any desktop processes.
    from functools import partial
    from tempfile import TemporaryDirectory
    from capture import BUILD,on_termination
    from links import certificates,cli,service,ssh_pair
    from slow_link import endpoint
    relay=partial(KernelLink,rtt_ms=20,jitter_ms=3,loss_ppm=0,seed=1581)
    with on_termination(),TemporaryDirectory(prefix='netem-links-',dir=BUILD) as tmp:
        work=Path(tmp)
        certificates(work)
        with service(work) as (sock,port),ssh_pair(work,sock):
            for route in ('tls','ssh','jump'):
                with endpoint(work,route,port,relay=relay) as (link,ep):
                    require(cli(ep,'list')==[],'expected an empty catalog')
                print(route,link.stats(),flush=True)


if __name__=='__main__':
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--handshake',action='store_true')
    parser.add_argument('--private-channel',nargs=5,type=int,help=argparse.SUPPRESS)
    config=parser.parse_args()
    if config.private_channel:
        channel(*config.private_channel)
    else:
        check()
        if config.handshake:
            handshakes()
