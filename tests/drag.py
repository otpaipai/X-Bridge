#!/usr/bin/env python3
"""Real xfwm4 drags on an isolated desktop. No physical FPS claims."""
import argparse
import csv
import json
from pathlib import Path
import re
import resource
import shutil
import subprocess as sp
import tempfile
import time
import links
from capture import BUILD, process, sha
from desktop import TRAJECTORY, xenv, state, windows, desktop_ready
from links import certificates, cli, service, tls, require
from summarize import percentile, write_csv

QUANTUM=16
MARKER='ef497d'


def cpu(pid):
    return time.clock_gettime_ns(((~pid)<<3)|2)/1e6


def exited():
    r=resource.getrusage(resource.RUSAGE_CHILDREN)
    return (r.ru_stime+r.ru_utime)*1000


def high_water_kib(pid):
    data=Path(f'/proc/{pid}/status').read_text()
    return int(re.search(r'^VmHWM:\s+(\d+)',data,re.MULTILINE)[1])


def position(home,width):
    geometry=f'{840*width//1920}x{544*width//1920}'
    for _ in range(90):
        tree=windows(home)
        match=re.search(rf'(0x[0-9a-fA-F]+) "XBridge DRAG":.*?{geometry}\+(\d+)\+(\d+)\s+\+(\d+)\+(\d+)',tree)
        if match:
            # A newly mapped window on the root can also have y >= 20.
            # Wait for reparenting and check the decoration offsets.
            props=sp.run(['xprop','-id',match[1],'_NET_FRAME_EXTENTS','WM_STATE'],
                         env=xenv(home),text=True,capture_output=True,timeout=4)
            ext=re.search(r'_NET_FRAME_EXTENTS\(CARDINAL\) = (\d+), \d+, (\d+),',props.stdout)
            if (props.returncode==0 and ext and 'window state: Normal' in props.stdout and
                    int(ext[2])>=20 and match.groups()[1:3]==ext.groups()):
                return int(match[4]),int(match[5])
        time.sleep(.05)
    (BUILD/'drag-tree.log').write_text(tree)
    raise RuntimeError('test window was not managed by xfwm4')


def analyze(path,begin,count):
    with path.open() as f:
        rows=[{k:int(v) for k,v in row.items()} for row in csv.DictReader(f)]
    require(len(rows)==begin+count+10,'short measurement')
    require(rows[-1]['marker']==8,('final geometry',rows[-1]))
    active=rows[begin:begin+count]
    times=[]
    markers=[]
    applied=[]
    # Only an actual transition to a distinct marker counts. Match it to
    # a recent input, never infer a frame from the existence of a reply.
    for i in range(begin,begin+count+4):
        mark=rows[i]['marker']
        if not mark or mark==rows[i-1]['marker']:
            continue
        j=i-(i-begin-(mark-1))%len(TRAJECTORY)
        if begin<=j<begin+count and (not markers or j>markers[-1]):
            times.append(rows[i]['applied_us']-rows[j]['start_us'])
            markers.append(j)
            applied.append(rows[i]['applied_us'])
    require(times,'no recognized drag motion')
    interval=[r['applied_us']-r['start_us'] for r in active]
    elapsed=rows[begin+count]['start_us']-active[0]['start_us']
    gaps=[b-a for a,b in zip(applied,applied[1:])]
    require(gaps,'not enough visible transitions')
    total=lambda k:sum(r[k] for r in active)
    return dict(scheduled=count,recognized=len(times),unmatched=count-len(times),
        active_us=elapsed, visible_changes_s=round(len(times)*1e6/elapsed,3),
        changed=total('updated'),bytes=total('bytes'),copied=total('copied'),
        restored=total('restored'),patched=total('patched'),unknown=sum(not r['marker'] for r in active),
        poll_p50_us=percentile(interval,.50),poll_p90_us=percentile(interval,.90),
        poll_p99_us=percentile(interval,.99),marker_p50_us=percentile(times,.50),
        marker_p90_us=percentile(times,.90),marker_p99_us=percentile(times,.99),
        gap_p50_us=percentile(gaps,.50),gap_p90_us=percentile(gaps,.90),
        gap_p99_us=percentile(gaps,.99))


def run_case(work,profiles,output,round_no,mode,covered,quick,audit,width,paced):
    height=width*9//16
    trajectory=[(dx*width//1920,dy*width//1920) for dx,dy in TRAJECTORY]
    src=['--xvfb',work/'Xvfb','--profiles',profiles,
         '--width',str(width),'--height',str(height)]
    if mode!='probe':
        src+=['--'+mode]
    if audit:
        src+=['--audit']
    with service(work,source=src,include_process=True) as (_,port,daemon):
        endpoint=tls(work,port)
        sid=cli(endpoint,'create','drag')['id']
        home=profiles/sid
        desktop_ready(home)
        time.sleep(.65)
        app='covered' if covered else 'managed'
        with process([work/'scene',app],env=xenv(home)):
            time.sleep(.35)
            x,y=position(home,width)
            px,py=x+155,y-14
            warm,cycles=(3,8) if quick else (40,235)
            begin=8+warm*8
            count=cycles*8
            stop=begin+count
            actions=[f'1 move {px} {py}','3 button 1 down']
            for tick in range(8,stop):
                dx,dy=trajectory[(tick-8)%8]
                actions.append(f'{tick} move {px+dx} {py+dy}')
            actions+= [f'{stop+3} button 1 up']
            (work/'motion').write_text('\n'.join(actions)+'\n')
            filename=f'{round_no:02}-{mode}-{app}.csv'
            path=output/filename
            args=['observe',sid,'--ticks',str(stop+10),'--interval-ms',str(QUANTUM),
                  '--timings',path,'--inputs',work/'motion']
            if paced:
                args+=['--paced']
            for dx,dy in trajectory:
                args+=['--marker',f'{x+20+dx},{y+26+dy},{MARKER}']
            _,pid,_=(home/'.run/status').read_text().split()
            pid=int(pid)
            c0,c1,c2=cpu(pid),cpu(daemon.pid),exited()
            start=time.monotonic_ns()
            ram_file=work/'peak-kib'
            wrapped=['/usr/bin/time','-f','%M','-o',ram_file,links.CLIENT]
            trial=sp.run([*wrapped,*endpoint,*args],capture_output=True,text=True,timeout=240)
            require(trial.returncode==0,(trial.stderr,trial.stdout[-256:]))
            result=json.loads(trial.stdout.splitlines()[-1])
            wall=(time.monotonic_ns()-start)/1e6
            metrics=dict(round=round_no,mode=mode,covered=int(covered),width=width,height=height,
                         xserver_ms=round(cpu(pid)-c0,2),daemon_ms=round(cpu(daemon.pid)-c1,2),
                         client_ms=round(exited()-c2,2),wall_ms=round(wall,2),
                         xserver_kib=high_water_kib(pid),daemon_kib=high_water_kib(daemon.pid),
                         client_kib=int(ram_file.read_text().strip()))
            require(state(home)[2:]==(0,0),'held input after drag')
            final=position(home,width)
            require(final==(x,y),('did not return to original position',final,(x,y)))
            metrics.update(analyze(path,begin,count))
            require(result['resets']==1,result)
            require((metrics['copied']==0)==(mode=='pixels'),metrics)
            require((metrics['restored']>0)==(mode=='layers'),('underlay',metrics))
            print(metrics,flush=True)
        cli(endpoint,'terminate',sid,'--epoch','1')
    return metrics


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument('--quick',action='store_true')
    parser.add_argument('--audit',action='store_true')
    parser.add_argument('--paced',action='store_true',help='Avoid catch-up bursts after a missed interval')
    parser.add_argument('--rounds',type=int,default=1)
    parser.add_argument('--width',type=int,choices=[1920,2560,3840],default=1920)
    parser.add_argument('--binaries', type=Path, help='Use the same prebuilt fixture for several display sizes')
    parser.add_argument('--modes',nargs='+',choices=['probe','split','pixels','layers'],default=['probe','split','pixels'])
    parser.add_argument('--layout',choices=['both','clear','covered'],default='both')
    args=parser.parse_args()
    require(1<=args.rounds<=20,'bad round count')
    output=Path(tempfile.mkdtemp(dir=BUILD,prefix='drag-'))
    (output/'config.json').write_text(json.dumps(vars(args),indent=2,default=str)+'\n')
    print('results',output,flush=True)
    result=[]
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='fixture-') as folder:
        work=Path(folder)
        # Preserve one consistent build for the entire alternating series.
        binaries=[links.SERVER,links.CLIENT,BUILD/'xserver/probe/Xvfb',BUILD/'scene']
        if args.binaries:
            binaries=[args.binaries/p.name for p in binaries]
        for binary in binaries:
            shutil.copy(binary,work/binary.name)
        links.SERVER,links.CLIENT=work/'xb-server',work/'xb-client'
        (output/'sha256.txt').write_text(''.join(
            f'{sha(work/p.name)}  {p.name}\n' for p in binaries))
        certificates(work)
        profiles=work/'profiles'
        profiles.mkdir(mode=0o700)
        for r in range(args.rounds):
            modes=args.modes[:]
            shift=r%len(modes)
            modes=modes[shift:]+modes[:shift]
            for covered in [r%2,1-r%2]:
                if args.layout!='both' and covered!=int(args.layout=='covered'):
                    continue
                for mode in modes:
                    result.append(run_case(work,profiles,output,r+1,mode,covered,args.quick,args.audit,args.width,args.paced))
                    write_csv(output/'summary.csv',result)
                modes.reverse()


if __name__=='__main__':
    main()
