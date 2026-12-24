"""A private, full-duplex FIFO link for multiple encrypted loopback streams.
Serialization capacity is shared in each direction even for new TCP connections.
Neither the operating system network nor the contents of a packet are changed.
"""
import socket
import threading
import time

from links import require
from rtt import Delayed


class RatePlan:
    """Map monotonic seconds to the number of bytes that could be served.

    The time origin is the first measured phase. Warmup uses the initial
    rate. A chunk spanning a transition is charged at both rates.
    """
    def __init__(self,origin,seconds,rates):
        self.segments=[]
        total=0
        for i,rate in enumerate(rates):
            self.segments.append((origin+i*seconds,total,rate))
            total+=seconds*rate

    def capacity(self,at):
        for t,b,rate in reversed(self.segments):
            if at>=t:
                break
        return b+(at-t)*rate

    def instant(self,volume):
        for t,b,rate in reversed(self.segments):
            if volume>=b:
                break
        return t+(volume-b)/rate


class SharedLink(Delayed):
    read_size=4096

    def __init__(self,port,rtt_ms,mbps,kib):
        super().__init__(port,rtt_ms)
        self.rate=mbps*1_000_000/8
        self.queue_bytes=kib*1024
        self.plan=None
        self.tail=[0.,0.]
        self.streams={}
        self.served=[]
        self.lock=threading.Lock()

    def vary(self,origin_us,period_s,mbps):
        with self.lock:
            origin=origin_us/1e6
            require(origin>max(time.monotonic(),*self.tail) and self.plan is None,'late bandwidth plan')
            self.plan=RatePlan(origin,period_s,[self.rate]+[r*125000 for r in mbps])

    def schedule(self,downstream,length):
        # A connection reserves one chunk in arrival order, with no priority
        # for keyboard or display data. Stop reading that connection when the
        # shared serialization queue is full. The propagation stage is distinct.
        with self.lock:
            received=time.monotonic()
            begin=max(self.tail[downstream],received)
            if self.plan:
                finish=self.plan.capacity(begin)+length
                end=self.plan.instant(finish)
                release=self.plan.instant(finish-self.queue_bytes)
            else:
                end=begin+length/self.rate
                release=end-self.queue_bytes/self.rate
            self.tail[downstream]=end
        self.closing.wait(max(0,release-time.monotonic()))
        return received,end+self.delay

    def delivered(self,src,downstream,length,received,due):
        now=time.monotonic()
        with self.lock:
            self.served.append((self.streams[src],int(downstream),length,received,due,now))
        super().delivered(src,downstream,length,received,due)

    def forward(self):
        workers=[]
        try:
            while not self.closing.is_set():
                try:
                    client,_=self.listener.accept()
                except TimeoutError:
                    continue
                if self.connected_at is None:
                    self.connected_at=time.monotonic()
                self.sockets.append(client)
                require(len(workers)<8,'unexpected extra connections')
                origin=socket.create_connection(('127.0.0.1',self.target),5)
                self.sockets.append(origin)
                for s in (client,origin):
                    s.settimeout(30)
                    s.setsockopt(socket.IPPROTO_TCP,socket.TCP_NODELAY,1)
                    self.streams[s]=len(workers)//2
                for direction in (False,True):
                    src,dst=(origin,client) if direction else (client,origin)
                    worker=threading.Thread(target=self.copy,args=(src,dst,direction),daemon=True)
                    workers.append(worker)
                    worker.start()
        except Exception as e:
            if not self.closing.is_set():
                self.failed=e
        finally:
            for s in self.sockets:
                s.close()
            for worker in workers:
                worker.join(4)
                if worker.is_alive():
                    self.failed=RuntimeError('bandwidth relay worker did not stop')

    def stats(self):
        stats=super().stats()
        stats['connections']=len(self.streams)//2
        for i,direction in enumerate(('up','down')):
            data=sorted((due,now,arrival,n,stream) for stream,d,n,arrival,due,now in self.served if d==i)
            last=0
            peak=0
            for due,now,arrival,n,_ in data:
                if self.plan:
                    capacity=self.plan.capacity
                    finish=capacity(due-self.delay)
                    ready=finish>=capacity(max(last-self.delay,arrival))+n-.01
                    pending=finish-capacity(arrival)
                else:
                    ready=due+1e-7>=max(last,arrival+self.delay)+n/self.rate
                    pending=(due-arrival-self.delay)*self.rate
                require(ready and now+1e-7>=due,'invalid shared serialization schedule')
                last=due
                peak=max(peak,pending)
            stats[direction+'_queue_peak']=round(peak)
            stats[direction+'_aux']=sum(n for *_,n,stream in data if stream)
        return stats

class DelaySteps(Delayed):
    """Step the propagation delay within one reliable ordered stream."""
    def __init__(self,port,rtt_ms):
        super().__init__(port,rtt_ms)
        self.plan=None
        self.last=[0.,0.]
        self.audit=[[],[]]

    def vary(self,origin_us,period_s,steps):
        require(self.plan is None and origin_us/1e6>time.monotonic(),'late delay plan')
        self.plan=(origin_us/1e6,period_s,[self.delay]+[v/2000 for v in steps])

    def step(self,at):
        if self.plan is None:
            return -1,self.delay
        start,length,values=self.plan
        index=int((at-start)//length)
        return index,values[min(max(index,0),len(values)-1)]

    def schedule(self,downstream,length):
        arrived=time.monotonic()
        _,delay=self.step(arrived)
        due=max(self.last[downstream],arrived+delay)
        self.last[downstream]=due
        return arrived,due

    def delivered(self,src,downstream,length,received,due):
        self.audit[downstream].append((received,due,time.monotonic()))
        super().delivered(src,downstream,length,received,due)

    def stats(self):
        stats=super().stats()
        for direction,label in enumerate(('up','down')):
            prev=0
            observations={}
            for arrived,due,actual in self.audit[direction]:
                phase,delay=self.step(arrived)
                require(due>=prev and actual>=due-1e-7 and due>=arrived+delay-1e-7,'delay or FIFO')
                observations.setdefault(phase,[]).append(round((actual-arrived)*1e6))
                prev=due
            for phase,delay in enumerate(self.plan[2]):
                waits=sorted(observations[phase])
                require(waits and min(waits)>=delay*1000000-1,'unmeasured propagation delay')
                stats[f'{label}_phase_{phase+1}_us']=waits[len(waits)//2]
        return stats

class PathSteps(SharedLink):
    """One FIFO stream, with independently verified serialization and travel."""
    def __init__(self,port,rtt_ms,mbps,kib,rtt_steps):
        super().__init__(port,0,mbps,kib)
        self.delays=[rtt_ms/2000]+[t/2000 for t in rtt_steps]
        self.phases=None
        self.previous=[0.,0.]
        self.reserved=[[],[]]
        self.samples=[[],[]]

    def vary(self,origin_us,period_s,mbps):
        require(len(mbps)+1==len(self.delays),'rate and RTT phase counts differ')
        super().vary(origin_us,period_s,mbps)
        self.phases=(origin_us/1e6,period_s)

    def schedule(self,downstream,length):
        arrived,end=super().schedule(downstream,length)
        phase=-1
        if self.phases:
            origin,period=self.phases
            phase=int((arrived-origin)//period)
        delay=self.delays[min(max(phase,0),len(self.delays)-1)]
        # A shorter return path must not let new chunks overtake earlier
        # ones. Serialization of the next chunk need not wait for travel.
        due=max(self.previous[downstream],end+delay)
        self.previous[downstream]=due
        self.reserved[downstream].append((arrived,end,due,phase,length))
        return arrived,due

    def delivered(self,src,downstream,length,received,due):
        actual=time.monotonic()
        samples=self.samples[downstream]
        arrived,end,expected,phase,n=self.reserved[downstream][len(samples)]
        require((arrived,expected,n)==(received,due,length) and actual>=due-1e-7,
                'unexpected delivery order or time')
        samples.append((phase,arrived,end,due,actual))
        # SharedLink checks the serialization stage without the propagation
        # delay. The additional per-phase data below include both stages.
        super().delivered(src,downstream,length,received,end)

    def stats(self):
        stats=super().stats()
        require(self.phases and stats['connections']==1,'expected a single scheduled connection')
        origin,period=self.phases
        for direction,label in enumerate(('up','down')):
            waits=[[] for _ in self.delays]
            last=0.
            for phase,arrived,end,due,actual in self.samples[direction]:
                expected=int((arrived-origin)//period)
                delay=self.delays[min(max(expected,0),len(self.delays)-1)]
                require((phase==expected or phase<0 and expected<0) and
                        abs(max(last,end+delay)-due)<1e-7 and actual+1e-7>=due,
                        'invalid combined link timing')
                last=due
                if 0<=phase<len(waits):
                    waits[phase].append(round((actual-arrived)*1e6))
            for i,values in enumerate(waits):
                require(values and min(values)+1>=self.delays[i]*1e6,'missing delay observation')
                stats[f'{label}_phase_{i+1}_us']=sorted(values)[len(values)//2]
        return stats
