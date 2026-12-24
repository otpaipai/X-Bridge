#!/usr/bin/env python3
"""Compare idle traffic and first-change latency with and without X11 wake.
Uses one private display at a time and a local, protocol-aware observer.
The timing stops on complete packet receipt. No decoder or monitor is timed.
"""
import argparse
import csv
import json
from pathlib import Path
import select
from statistics import median
import subprocess as sp
import tempfile
import time

from auxiliary import HEADER, primary
from capture import BUILD, on_termination, process, sha
from cursor import cursor
from desktop import desktop_ready, source, state, terminal, windows, xenv
from drag import cpu
from duplex import batch, baseline, SHIFT, UP
from files import wait_detach
from grab import line
from links import BIN_DIR, CLIENT, SERVER, certificates, cli, require, service, tls
from window import ack, consume, detach, grant

DEPTH=6
TICK=16


class Observer:
    def __init__(self,conn,epoch):
        self.conn=conn
        self.epoch=epoch
        self.frame=baseline(conn,epoch)
        self.serial=0
        self.stats=dict(down_bytes=0,up_bytes=0,frames=0,idle=0)
        grant(conn,epoch,self.frame,DEPTH,TICK)

    def advance(self,renew=True,cursors=None):
        n=consume(self.conn,self.epoch,self.frame,stats=self.stats,cursors=cursors)
        changed=n!=self.frame
        self.frame=n
        self.serial+=1
        self.stats['frames' if changed else 'idle']+=1
        ack(self.conn,self.epoch,n,self.serial,renew=renew)
        self.stats['up_bytes']+=HEADER.size+10
        return changed

    def until(self,deadline):
        while (now:=time.monotonic())<deadline:
            if select.select([self.conn],[],[],deadline-now)[0]:
                self.advance()

    def quiet(self,wake):
        start=time.monotonic()
        quiet=0
        while time.monotonic()-start<4:
            then=time.monotonic()
            quiet=0 if self.advance() else quiet+1
            if quiet>=5 and (not wake or time.monotonic()-then>.080):
                return
        raise AssertionError('could not reach a quiet window')

    def drain(self):
        self.advance(renew=False)
        start=time.monotonic()
        for _ in range(DEPTH-1):
            self.advance(renew=False)
        detach(self.conn,self.epoch,self.frame)
        return round((time.monotonic()-start)*1000,3)


def sample(o,pids,seconds):
    before=o.stats.copy()
    start_cpu={k:cpu(pid) for k,pid in pids.items()}
    start=time.monotonic()
    o.until(start+seconds)
    duration=time.monotonic()-start
    record={k:round(cpu(pid)-start_cpu[k],3) for k,pid in pids.items()}
    record.update({k:v-before[k] for k,v in o.stats.items()})
    record['seconds']=round(duration,6)
    record['replies_s']=round((record['frames']+record['idle'])/duration,3)
    return record


def responsiveness(o,wake,draw,home,stats=None):
    actions=[]
    for i,op in enumerate(b'pblctram'):
        o.quiet(wake)
        delay=[2,19,39,61,84,110,8,32][i]
        o.until(time.monotonic()+delay/1000)
        start=time.monotonic()
        draw.stdin.write(bytes([op]))
        require(line(draw)==b'drawn','draw failure')
        sync=time.monotonic()
        while not o.advance():
            require(time.monotonic()-start<1,'missed damage')
        end=time.monotonic()
        actions.append(dict(op=chr(op),offset_ms=delay,
            sync_ms=round(1000*(sync-start),3),updated_ms=round(1000*(end-start),3)))
        if stats:
            with stats.open() as f:
                matches=[r for r in csv.DictReader(f) if int(r['epoch'])==o.epoch and
                         int(r['frame'])==o.frame and int(r['updated'])]
            require(len(matches)==1,'missing publication')
            row={k:int(v) for k,v in matches[0].items()}
            delay_us=row['publish_us']-row['first_damage_us'] if row['first_damage_us'] else None
            actions[-1]['producer']=dict(wait_us=delay_us,**{k:row[k] for k in (
                'flags','capture_us','plan_us','encode_us','dirty','read_bytes','wire_bytes',
                'patched','max_damage_area','max_damage_opcode','draw_ops')})
    inputs=[]
    for i,event in enumerate([SHIFT,UP],1):
        o.quiet(wake)
        o.until(time.monotonic()+.037)
        start=time.monotonic()
        batch(o.conn,o.epoch,i,event)
        o.advance()
        inputs.append(round(1000*(time.monotonic()-start),3))
        require(state(home)[2]==int(i==1),'modifier state')
    return actions,inputs


def pointer_only(o,wake,draw,home):
    # Change only the cursor object. Neither the pointer nor the underlying
    # pixels move, and no Input message is sent to wake the capture code.
    observed=[]
    previous=cursor(xenv(home))
    for i,offset in enumerate([2,19,39,61,84,110,8,32]):
        o.quiet(wake)
        o.until(time.monotonic()+offset/1000)
        shapes=[]
        start=time.monotonic()
        draw.stdin.write(str(i%2).encode())
        require(line(draw)==b'drawn','pointer fixture')
        while not shapes:
            require(time.monotonic()-start<1,'missing cursor')
            o.advance(cursors=shapes)
        elapsed=round(1000*(time.monotonic()-start),3)
        current=cursor(xenv(home))
        expected=[(9,11,4,5,99),(13,15,5,6,195)][i%2]
        require(current!=previous and current==expected and
                shapes==[(expected[:4],b'\xff'*(4*expected[4]))],
                ('cursor mismatch',current,expected))
        observed.append(elapsed)
        previous=current
    print('cursor_only_ms',observed,flush=True)
    return observed


def pointer_repeats(o,draw,home):
    # The last change in pointer_only was to cursor 1. Wait for complete
    # responses across each transition to distinguish filtering from batching.
    count=0
    for cmd in b'21212121':
        draw.stdin.write(bytes([cmd]))
        require(line(draw)==b'drawn','repeat cursor fixture')
        shapes=[]
        for _ in range(2):
            o.advance(cursors=shapes)
        require(all(shape==(13,15,5,6) and pixels==b'\xff'*(4*195)
                    for shape,pixels in shapes),'unexpected duplicate shape')
        count+=len(shapes)
    for cmd,xhot,color in [(b'3',5,0),(b'4',6,0),(b'1',5,255)]:
        draw.stdin.write(cmd)
        require(line(draw)==b'drawn','cursor appearance')
        shapes=[]
        deadline=time.monotonic()+1
        while not shapes:
            require(time.monotonic()<deadline,'missing cursor appearance')
            o.advance(cursors=shapes)
        shape=(13,15,xhot,6)
        require(cursor(xenv(home))==(*shape,195) and
                shapes==[(shape,bytes([color,color,color,255])*195)],
                ('cursor ARGB or hotspot mismatch',cmd))
    print('redundant cursor packets',count,'of 8, color and hotspot checked',flush=True)
    return count


def trial(work,label,args,block,audit):
    wake=label!='fixed'
    profiles=work/'profiles'
    profiles.mkdir(mode=0o700)
    certificates(work)
    config=source(profiles,audit=audit)
    path=work/'capture.csv' if args.capture_stats else None
    if path:
        config+=['--capture-stats',path]
    if wake:
        config+=['--idle-wake']
    if label=='optimized':
        config+=['--masks','--raster','--xeda','--pixmaps','--delta']
    elif label=='pixels':
        config+=['--pixels']
    with service(work,source=config,include_process=True) as (socket,port,server):
        endpoint=tls(work,port)
        sid=cli(endpoint,'create','Wake')['id']
        home=profiles/sid
        xid=terminal(desktop_ready(home))[0]
        pids={'service_ms':server.pid,'xvfb_ms':int((home/'.run/status').read_text().split()[1])}
        fixture=xenv(home)
        if args.cursor_only:
            fixture=dict(fixture,XB_TEST_CURSORS='1')
        with process([BUILD/'paint_cases'],env=fixture,stdin=sp.PIPE,
                     stdout=sp.PIPE,bufsize=0) as draw:
            require(line(draw)==b'ready','fixture not visible')
            conn,epoch,_=primary(socket,sid)
            with conn:
                o=Observer(conn,epoch)
                o.until(time.monotonic()+args.warm)
                o.quiet(wake)
                record=sample(o,pids,args.seconds)
                record.update(mode=label,block=block,audit=audit)
                actions,inputs=responsiveness(o,wake,draw,home,path)
                record.update(draws=actions,input_ms=inputs)
                if args.cursor_only:
                    record['cursor_ms']=pointer_only(o,wake,draw,home)
                    record['cursor_repeats']=pointer_repeats(o,draw,home)
                if audit and label=='optimized':
                    # These cases have a separate slot accounting test. Here the
                    # server checks the result of every request against X11.
                    for case in b'xjegvh':
                        o.quiet(wake)
                        draw.stdin.write(bytes([case]))
                        require(line(draw)==b'drawn','point fixture')
                        deadline=time.monotonic()+1
                        while not o.advance():
                            require(time.monotonic()<deadline,('lost point update',case))
                o.quiet(wake)
                record['drain_ms']=o.drain()
            wait_detach(endpoint,sid)
            result=cli(endpoint,'observe',sid,'--window','6','--ticks','12')
            require(result['resets']==1 and result['epoch']==2,'reattach after wake')
            wait_detach(endpoint,sid)
        require(terminal(windows(home))[0]==xid and state(home)[2:]==(0,0),'desktop state')
        cli(endpoint,'terminate',sid,'--epoch','2')
    print(label,block,'idle/s',record['replies_s'],'changes',record['frames'],
        'draw ms',[row['updated_ms'] for row in actions],'input ms',inputs,
        'drain ms',record['drain_ms'],flush=True)
    return record


def report(records,check_cursor=False):
    for mode in sorted({r['mode'] for r in records}):
        rows=[r for r in records if r['mode']==mode]
        hz=median(r['replies_s'] for r in rows)
        total=median((r['down_bytes']+r['up_bytes'])/r['seconds'] for r in rows)
        draws=[d['updated_ms'] for r in rows for d in r['draws']]
        response=[v for r in rows for v in r['input_ms']]
        print(f'{mode} n={len(rows)} replies/s={hz:.2f} B/s={total:.1f} '
              f'draw median/max ms={median(draws):.2f}/{max(draws):.2f} '
              f'input median/max ms={median(response):.2f}/{max(response):.2f}')
        require(0<hz<(18 if mode!='fixed' else 100) and (mode!='fixed' or hz>45),
                'unexpected idle rate')
        require(max(draws)<100 and max(response)<100,'slow first reply')
        require(max(r['drain_ms'] for r in rows)<400,'slow drain')
        if check_cursor or any('cursor_ms' in r for r in rows):
            require(all(len(r.get('cursor_ms',[]))==8 for r in rows),'incomplete cursor trials')
            changes=[v for r in rows for v in r['cursor_ms']]
            print(f'{mode} cursor changes={len(changes)} '
                  f'median/max ms={median(changes):.2f}/{max(changes):.2f}')
            if check_cursor:
                require(min(changes)>0 and max(changes)<100,'slow cursor reply')
                require(all(r.get('cursor_repeats')==0 for r in rows),'duplicate cursors')


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument('--seconds',type=int,default=5,choices=range(2,121))
    parser.add_argument('--warm',type=float,default=1)
    parser.add_argument('--blocks',type=int,default=1,choices=range(1,21))
    parser.add_argument('--modes',nargs='+',choices=['fixed','wake','optimized','pixels'],
                        default=['fixed','wake'])
    parser.add_argument('--audit',action='store_true')
    parser.add_argument('--capture-stats',action='store_true')
    parser.add_argument('--cursor-only',action='store_true',
                        help='also measure changes of the pointer without damage or input')
    parser.add_argument('--report',type=Path)
    parser.add_argument('--out',type=Path)
    args=parser.parse_args()
    if args.report:
        report(json.loads(args.report.read_text())['trials'],args.cursor_only)
        return
    xvfb=BIN_DIR/'Xvfb' if (BIN_DIR/'Xvfb').is_file() else BUILD/'xserver/probe/Xvfb'
    data=dict(sha256={p.name:sha(p) for p in [xvfb,CLIENT,SERVER,BUILD/'paint_cases']},
              period_ms=TICK,depth=DEPTH,warm=args.warm,capture_stats=args.capture_stats,trials=[])
    output=args.out or BUILD/('wake-audit.json' if args.audit else 'wake.json')
    with on_termination():
        for b in range(args.blocks):
            for label in args.modes[::(-1 if b%2 else 1)]:
                with tempfile.TemporaryDirectory(dir=BUILD,prefix='wake-') as folder:
                    data['trials'].append(trial(Path(folder),label,args,b+1,args.audit))
                    output.write_text(json.dumps(data,indent=2)+'\n')
    report(data['trials'],args.cursor_only)


if __name__=='__main__':
    main()
