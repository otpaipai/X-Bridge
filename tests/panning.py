#!/usr/bin/env python3
"""Audit real offscreen scrolling driven by side buttons across controller changes."""
import csv
from itertools import groupby
from pathlib import Path
import tempfile
import time

from capture import BUILD, process
from desktop import xenv, windows, desktop_ready
from links import certificates, cli, require, service, ssh_pair, ssh, tls
from summarize import write_csv


def pan(work, sid, endpoint, epoch, mode, route, paced=False, hold=0, separate=False):
    motions = [9]*6 + [8]*6
    actions = ['1 move 489 333']
    for step, button in enumerate(motions):
        tick = 6 + step*5
        actions += [f'{tick} button {button} down', f'{tick} button {button} up']
    script = work/'buttons.txt'
    script.write_text('\n'.join(actions)+'\n')
    log = work/f'pan-{epoch}.csv'
    args = ['observe',sid,'--ticks','71','--interval-ms','24','--timings',log,'--inputs',script]
    if paced:
        args+=['--paced']
    if hold:
        args+=['--hold-ms',str(hold*1000)]
    if separate:
        args+=['--separate-input']
    for step in range(7):
        args += ['--marker',f'{220+316-32*step},{170+33},ef497d']
    result = cli(endpoint,*args,timeout=hold+40)
    require(result['epoch']==epoch and result['resets']==1,result)
    with log.open() as f:
        samples = [{k:int(v) for k,v in row.items()} for row in csv.DictReader(f)]
    path = [key for key,_ in groupby(row['marker'] for row in samples)]
    require(path==[1,2,3,4,5,6,7,6,5,4,3,2,1],(epoch,path))
    changes = [row for prev,row in zip(samples,samples[1:]) if row['marker']!=prev['marker']]
    restored = sum(row['restored'] for row in changes)
    expected = (6*608 + 5*640)*420 if mode=='pixmaps' else 0
    require(restored>=expected if expected else not restored,(restored,expected))
    # After a new epoch the first copy must be a cold miss even though the
    # server process and application still have the old canvas in memory.
    require(changes[0]['patched']>=640*420,changes[0])
    record = dict(mode=mode,route=route,epoch=epoch,ticks=len(samples),transitions=len(changes),
                  patched=sum(r['patched'] for r in changes),restored=restored,
                  bytes=sum(r['bytes'] for r in changes),resets=result['resets'])
    if hold:
        extra=result['hold']
        require(extra['polls']>0 and extra['elapsed_ms']>=hold*1000 and extra['resets']==0,extra)
        record.update({f'hold_{k}':v for k,v in extra.items()})
    print(record,flush=True)
    return record


def execute(work, mode):
    profiles = work/'home'
    profiles.mkdir(mode=0o700)
    certificates(work)
    args = ['--xvfb',BUILD/'xserver/probe/Xvfb','--profiles',profiles,
            '--width','1920','--height','1080','--audit','--'+mode]
    results=[]
    with service(work, source=args) as (sock,port), ssh_pair(work,sock):
        native=tls(work,port)
        sid=cli(native,'create','PAN')['id']
        home=profiles/sid
        desktop_ready(home)
        time.sleep(.6)
        with process([BUILD/'scene','panning'],env=xenv(home)) as app:
            for _ in range(100):
                if 'XBridge PAN' in windows(home):
                    break
                time.sleep(.05)
            routes=[('tls',native),('ssh',ssh(work)),('jump',ssh(work,True)),('tls',native)]
            for epoch,(route,endpoint) in enumerate(routes,1):
                results.append(pan(work,sid,endpoint,epoch,mode,route))
                require(app.poll() is None,'canvas process exited')
        cli(native,'terminate',sid,'--epoch','4')
    return results


if __name__=='__main__':
    records=[]
    for strategy in ['split','pixmaps']:
        with tempfile.TemporaryDirectory(dir=BUILD,prefix='pan-') as tmp:
            records.extend(execute(Path(tmp), strategy))
    (BUILD/'report').mkdir(exist_ok=True)
    write_csv(BUILD/'report/p4-live.csv',records)
