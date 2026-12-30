#!/usr/bin/env python3
"""Controller-bound transfer, explicit Inbox/Outbox and concurrent input."""
import argparse
import csv
import filecmp
import hashlib
import json
import os
from pathlib import Path
import random
import shutil
import subprocess as sp
import tempfile
import time

from capture import BUILD
from desktop import desktop_ready, source, terminal, windows, state, TRAJECTORY
from links import CLIENT, certificates, cli, service, ssh_pair, portable, tls, ssh, require
from summarize import write_csv, percentile


def rejected(endpoint,*args):
    r=sp.run([CLIENT,*endpoint,*args],capture_output=True,timeout=20)
    require(r.returncode!=0,'unexpected transfer success')


def wait_detach(endpoint,sid):
    for _ in range(50):
        if not cli(endpoint,'info',sid)['busy']:
            return
        time.sleep(.03)
    raise RuntimeError('controller still busy')


def trial(work,route,endpoint,sid,home,action,path):
    _,x,y=terminal(windows(home))
    x+=147
    y-=15
    instructions=['0 move %d %d'%(x,y),'1 button 1 down']
    for i in range(80):
        dx,dy=TRAJECTORY[i%8]
        instructions.append(f'{i+3} move {x+dx} {y+dy}')
    instructions.append('85 button 1 up')
    (work/'move').write_text('\n'.join(instructions)+'\n')
    log=work/f'{route}-{action}.csv'
    destination=work/f'{route}-result'
    size=path.stat().st_size
    opts={'send':['--upload',path],'receive':['--download',path.name,'--destination',destination],
          'idle':[]}[action]
    r=cli(endpoint,'observe',sid,'--ticks','92','--interval-ms','18','--paced',
          '--inputs',work/'move','--timings',log,*opts,timeout=120)
    require(r['resets']==1 and (r['copies'] or r.get('scene_moves')) and state(home)[2:]==(0,0),r)
    with log.open() as f:
        ticks=[{k:int(v) for k,v in row.items()} for row in csv.DictReader(f)]
    require(len(ticks)==92,'timing data')
    active=ticks[3:83]
    overlap=[row for row in active if 0<row['file_bytes']<size]
    if action!='idle':
        require(r.get('file_bytes')==size,('transfer bytes',action,r.get('file_bytes'),size))
        if action=='send':
            destination=home/'X-Bridge/Inbox'/path.name
        require(filecmp.cmp(path,destination,shallow=False),'file differs')
        require(not (destination.stat().st_mode & 0o077), 'file permissions')
        require(any(row['copied'] or row.get('scene_moves') for row in overlap),
                ('no window movement during transfer',route,action,size,
                 r.get('file_elapsed_us'),len(overlap)))
    intervals=[row['applied_us']-row['start_us'] for row in active]
    result=dict(route=route,action=action,epoch=r['epoch'],file_bytes=r.get('file_bytes',0),
                file_us=r.get('file_elapsed_us',0),moves=len(active),in_progress=len(overlap),
                poll_p50_us=percentile(intervals,.5),poll_p90_us=percentile(intervals,.9),
                poll_p99_us=percentile(intervals,.99),copies=r['copies'],
                overlapping_copies=sum(row['copied']>0 for row in overlap),
                overlapping_scene_moves=sum(row.get('scene_moves',0) for row in overlap))
    print(result,flush=True)
    return result


def basic(work,home,sid,native,secure):
    inbox=home/'X-Bridge/Inbox'
    outbox=home/'X-Bridge/Outbox'
    # No implicit visibility of the rest of the desktop or of uploads.
    name='芯片 A ③.txt'
    p=work/name
    p.write_bytes('版图\n第二行 Ω'.encode())
    require(cli(native,'send',sid,p)['bytes']==p.stat().st_size,'send failed')
    require((inbox/name).read_bytes()==p.read_bytes(),'UTF-8 name')
    require(not cli(secure,'files',sid)['names'],'Inbox was listed')
    p.write_bytes(b'no overwrite')
    rejected(secure,'send',sid,p)
    require((inbox/name).read_bytes()!=p.read_bytes(),'overwritten')
    wait_detach(native,sid)
    (outbox/name).write_bytes(b'')
    (outbox/'symlink').symlink_to(p)
    os.link(p,outbox/'hardlink')
    (outbox/'directory').mkdir()
    os.mkfifo(outbox/'fifo')
    require(cli(native,'files',sid)['names']==[name],'ineligible file listed')
    for bad in ('../Documents','symlink','hardlink','fifo','directory'):
        rejected(native,'receive',sid,bad,'--out',work/'never')
        wait_detach(native,sid)
        require(not (work/'never').exists(),bad)
    require(cli(secure,'receive',sid,name,'--out',work/'empty')['bytes']==0,'empty download')
    rejected(native,'receive',sid,name,'--out',p)
    require(p.read_bytes()==b'no overwrite','local overwrite')
    wait_detach(native,sid)
    require(not list(work.glob('*.part')) and not list(inbox.glob('*.part')),'leftover partial file')


def checkpoints(parent):
    return list(parent.glob('.xbridge-*.resume'))


def interrupt(native,sid,parent,*args,minimum=96_000,staged=None):
    """Drop a real paced connection with a non-empty checkpoint on disk."""
    with sp.Popen([CLIENT,*native,'--file-mbps','4',*args],
                  stdout=sp.DEVNULL,stderr=sp.PIPE,text=True) as proc:
        try:
            until=time.monotonic()+12
            while time.monotonic()<until:
                if proc.poll() is not None:
                    raise RuntimeError(('transfer exited before interruption',proc.stderr.read()))
                found=checkpoints(parent)
                if len(found)==1 and found[0].stat().st_size>=minimum:
                    if staged:
                        require(bool(list(parent.glob(staged))),"first file was not staged")
                    break
                time.sleep(.025)
            else:
                raise RuntimeError('checkpoint did not advance')
        finally:
            proc.terminate()
            proc.wait(timeout=8)
    wait_detach(native,sid)
    checkpoint,=checkpoints(parent)
    return checkpoint


def resume_files(work,home,sid,native,secure,jump):
    inbox=home/'X-Bridge/Inbox'
    outbox=home/'X-Bridge/Outbox'
    audit=work/'transfers.jsonl'
    src=work/'resume 版图.bin'
    data=random.Random(45).randbytes(2*1024*1024+71)
    src.write_bytes(data)
    received=work/'resumed.bin'
    def verify(result,n,expected):
        require(result['bytes']==len(expected) and result['resumed_bytes']==n and
                result['transferred_bytes']==len(expected)-n,result)
    def check_audit(event):
        records=[json.loads(row) for row in audit.read_text().splitlines()]
        matching=[r['details'] for r in records if r['event']==event and
                  r['details']['filename']==src.name]
        require(len(matching)==1 and matching[0]['sha256']=='sha256:'+hashlib.sha256(data).hexdigest()
                and matching[0]['bytes']==len(data),('prefix missing in audit',matching))
    part=interrupt(native,sid,inbox,'send',sid,src)
    require(not (inbox/src.name).exists() and 0<part.stat().st_size<len(data),'partial upload leaked')
    n=part.stat().st_size
    verify(cli(secure,'send',sid,src),n,data)
    check_audit('file_upload')
    require(not part.exists() and (inbox/src.name).read_bytes()==data,'bad upload')
    (inbox/src.name).rename(outbox/src.name)
    download=('receive',sid,src.name,'--out',received)
    part=interrupt(native,sid,work,*download)
    n=part.stat().st_size
    require(n<len(data) and not received.exists(),'partial download leaked')
    # A second interruption must extend, not lose, the first checkpoint.
    part=interrupt(native,sid,work,*download,minimum=n+96_000)
    require(part.stat().st_size>n,'no additional progress')
    n=part.stat().st_size
    verify(cli(jump,*download),n,data)
    check_audit('file_download')
    require(not part.exists() and received.read_bytes()==data,'bad download')
    print('Resume: TLS interruption, SSH upload, twice interrupted jump download, full audit passed',flush=True)

    changed=b'X'+data[1:] if data[0]!=88 else b'Y'+data[1:]
    part=interrupt(native,sid,inbox,'send',sid,src)
    src.write_bytes(changed)
    verify(cli(native,'send',sid,src),0,changed)
    require((inbox/src.name).read_bytes()==changed and not part.exists(),'stale upload prefix')
    received.unlink()
    part=interrupt(native,sid,work,*download)
    with part.open('r+b') as f:
        f.write(changed[:1])
    verify(cli(native,*download),0,data)
    require(received.read_bytes()==data and not part.exists(),'corrupt local prefix')
    received.unlink()
    part=interrupt(native,sid,work,*download)
    (outbox/src.name).write_bytes(b'shorter')
    verify(cli(native,*download),0,b'shorter')
    require(received.read_bytes()==b'shorter' and not part.exists(),'leftover download suffix')
    (outbox/src.name).unlink()
    print('Resume: same-length source change, corrupt prefix and shortened source restarted cleanly',flush=True)


def batches(work,home,sid,native,secure,jump):
    inbox=home/'X-Bridge/Inbox'
    outbox=home/'X-Bridge/Outbox'
    source=work/'目录 Ω'
    (source/'sub'/'empty').mkdir(parents=True)
    (source/'sub'/'a.txt').write_bytes(b'folder data')
    (source/'zero').touch()
    extra=work/'report.bin'
    extra.write_bytes(bytes(range(256))*400)
    expected=(extra.stat().st_size+11,3,3)
    def counts(r):
        require((r['bytes'],r['files'],r['directories'])==expected,r)
    counts(cli(secure,'send',sid,source,extra))
    require((inbox/source.name/'sub'/'empty').is_dir(),'lost empty directory')
    rejected(native,'send',sid,source)
    wait_detach(native,sid)
    for p in (source,extra):
        (inbox/p.name).rename(outbox/p.name)
    top=cli(jump,'files',sid,'--directory','.')
    require(any(e['directory'] and e['name']==source.name for e in top['entries']),'directory not listed')
    sub=source.name+'/sub'
    listing=cli(native,'files',sid,'--directory',sub)
    require([e['name'] for e in listing['entries']]==['a.txt','empty'] and listing['complete'],listing)
    out=work/'batch-copy'
    out.mkdir()
    counts(cli(jump,'receive',sid,source.name,extra.name,'--into',out))
    require((out/extra.name).read_bytes()==extra.read_bytes() and (out/source.name/'zero').stat().st_size==0 and
            (out/source.name/'sub'/'empty').is_dir(),'batch mismatch')
    cli(secure,'receive',sid,'--from',sub,'a.txt','--into',out)
    require((out/'a.txt').read_bytes()==b'folder data','nested download')
    rejected(native,'receive',sid,source.name,'--into',out)
    wait_detach(native,sid)
    partial=work/'bad-folder'
    partial.mkdir()
    (partial/'copy').symlink_to(extra)
    rejected(native,'send',sid,partial)
    wait_detach(native,sid)
    def cleaned():
        for _ in range(100):
            if not list(inbox.glob('*.part')):
                return
            time.sleep(.02)
        raise RuntimeError('staging directory was not removed')
    cleaned()
    require(not (inbox/partial.name).exists(),'published partial folder')
    partial.rename(outbox/partial.name)
    rejected(native,'receive',sid,partial.name,'--into',out)
    wait_detach(native,sid)
    require(not (out/partial.name).exists() and not list(out.glob('*.part')),'incomplete download exposed')
    collision=work/'case'
    collision.mkdir()
    for fn in ['A','a']:
        (collision/fn).touch()
    rejected(native,'send',sid,collision)
    wait_detach(native,sid)
    cleaned()
    require(not (inbox/collision.name).exists(),'case collision published')
    dangling=work/'dangling'
    dangling.mkdir()
    (dangling/source.name).symlink_to('missing')
    rejected(native,'receive',sid,source.name,'--into',dangling)
    wait_detach(native,sid)
    require((dangling/source.name).is_symlink(),'dangling target replaced')
    # Interrupt a paced folder after a file was staged, before it was committed.
    interrupted=work/'interrupted'
    interrupted.mkdir()
    (interrupted/'a').write_bytes(b'already received')
    (interrupted/'b').write_bytes(b'0'*(2*1024*1024))
    part=interrupt(native,sid,inbox,'send',sid,interrupted,staged='.xb-*.part/a')
    cleaned()
    require(not (inbox/interrupted.name).exists(),'partial tree committed after disconnect')
    n=part.stat().st_size
    result=cli(secure,'send',sid,interrupted)
    require(result['resumed_bytes']==n and not part.exists(),'folder upload not resumed')
    (inbox/interrupted.name).rename(outbox/interrupted.name)
    fetch=('receive',sid,interrupted.name,'--into',out)
    part=interrupt(native,sid,out,*fetch)
    n=part.stat().st_size
    require(not (out/interrupted.name).exists(),'partial folder exposed')
    result=cli(jump,*fetch)
    require(result['resumed_bytes']==n and not part.exists(),'folder download not resumed')
    for item in ('a','b'):
        require((out/interrupted.name/item).read_bytes()==(interrupted/item).read_bytes(),'bad resumed tree')
    shutil.rmtree(outbox/interrupted.name)
    print('Resume: staged folders upload/download across reconnects passed',flush=True)
    for d in [source.name,partial.name]:
        shutil.rmtree(outbox/d)
    (outbox/extra.name).unlink()
    print('Batch folders: TLS, SSH and jump, unicode, empty, partial, collision and nested copy passed',flush=True)


def listing(work,home,sid,native,secure):
    outbox=home/'X-Bridge/Outbox'
    expected=['芯片 A ③.txt']
    for count in (127,128,129,131,256,257):
        while len(expected)<count:
            name=f'report-{len(expected):03d}.log'
            (outbox/name).write_text(name)
            expected.append(name)
        for ep in (native,secure):
            result=cli(ep,'files',sid)
            require(result.get('complete') is True and result['names']==sorted(expected),
                    ('incomplete or incorrectly sorted Outbox',count,result))
    dest=work/'last-page'
    cli(native,'receive',sid,expected[-1],'--out',dest)
    require(dest.read_text()==expected[-1], 'download from last page')
    print('Outbox 127/128/129/131/256/257, TLS + SSH: complete and sorted',flush=True)


def paced(work,home,sid,native):
    if sp.check_output([CLIENT,'--version']).split()[1]==b'0.2.0':
        return
    payload=work/'limited.dat'
    payload.write_bytes(random.Random(17).randbytes(125017))
    ep=[*native,'--file-mbps','2']
    rejected([*native,'--file-mbps','65536'],'send',sid,payload)
    for send in (True,False):
        if send:
            result=cli(ep,'send',sid,payload)
            (home/'X-Bridge/Inbox'/payload.name).rename(home/'X-Bridge/Outbox'/payload.name)
        else:
            result=cli(ep,'receive',sid,payload.name,'--out',work/'limited.received')
        require(result['bytes']==125017 and 485000<=result['elapsed_us']<5_000_000,'file pacing')
    require(filecmp.cmp(payload,work/'limited.received',shallow=False),'paced bytes')


def manage(work,home,sid,native,secure,jump):
    for area,options in [('Outbox',[]),('Inbox',['--inbox'])]:
        root=home/'X-Bridge'/area
        base=root/'review'
        dest=base/'archive'
        dest.mkdir(parents=True)
        (base/'old.txt').write_bytes(b'alpha')
        (base/'used.txt').write_bytes(b'keep')
        listing=cli(native,'files',sid,'--directory','review',*options)
        require([e['name'] for e in listing['entries']]==['archive','old.txt','used.txt'],area)
        def refuse(action,*args):
            rejected(native,action,sid,*args,*options)
            wait_detach(native,sid)
        refuse('rename','review/old.txt','used.txt')
        refuse('rename','review/old.txt','../outside')
        refuse('move','review','review/archive')
        refuse('delete','review/old.txt')
        refuse('delete','review','--yes')
        require((base/'used.txt').read_bytes()==b'keep','name collision')
        cli(secure,'rename',sid,'review/old.txt','新 文件.txt',*options)
        cli(jump,'move',sid,'review/新 文件.txt','review/archive',*options)
        require((dest/'新 文件.txt').read_bytes()==b'alpha','wrong move')
        cli(native,'rename',sid,'review/archive','saved',*options)
        cli(native,'move',sid,'review/saved','.',*options)
        require((root/'saved/新 文件.txt').read_bytes()==b'alpha','folder not moved')
        cli(native,'delete',sid,'saved/新 文件.txt','--yes',*options)
        cli(native,'delete',sid,'saved','--yes',*options)
        hidden=base/'.hidden'
        hidden.touch()
        refuse('delete','review','--recursive','--yes')
        require((base/'used.txt').read_bytes()==b'keep' and hidden.exists(),'partial recursive delete')
        hidden.unlink()
        (base/'inner').mkdir()
        (base/'inner/ok').write_text('item')
        cli(secure,'delete',sid,'review','--recursive','--yes',*options)
        require(not base.exists() and not (root/'saved').exists(),'delete incomplete')
    audit=[json.loads(row) for row in (work/'transfers.jsonl').read_text().splitlines()]
    for area in ('Inbox','Outbox'):
        for event,name,target in [('file_move','review/新 文件.txt','review/archive/新 文件.txt'),
                                  ('file_rename','review/archive','review/saved'),('file_delete','review',None)]:
            require(any(row['event']==event and row['details'].get('area')==area
                        and row['details']['filename']==name and row['details']['destination']==target
                        and row['outcome']=='ok' for row in audit),('missing edit audit',area,event))
    print('Remote edits: Inbox + Outbox, TLS/SSH/jump, collision, confirmation, directory preflight and audit passed',flush=True)


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument('--mib',default=64,type=int,
                        help='size in MiB, must be large enough to overlap real window movement')
    parser.add_argument('--out',type=Path,default=BUILD/'files.csv')
    args=parser.parse_args()
    require(1<=args.mib<=512,'test size')
    rows=[]
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='files-') as folder:
        work=Path(folder)
        profiles=work/'profiles'
        profiles.mkdir(mode=0o700)
        certificates(work)
        with service(work,source=source(profiles)+['--audit-log',work/'transfers.jsonl']) as (sock,port), ssh_pair(work,sock):
            native=tls(work,port)
            sid=cli(native,'create','Transfers')['id']
            home=profiles/sid
            desktop_ready(home)
            manage(work,home,sid,native,ssh(work),portable(work,True))
            batches(work,home,sid,native,ssh(work),portable(work,True))
            resume_files(work,home,sid,native,ssh(work),portable(work,True))
            basic(work,home,sid,native,ssh(work))
            listing(work,home,sid,native,ssh(work))
            paced(work,home,sid,native)
            rng=random.Random(123)
            for name,ep in [('tls',native),('ssh',ssh(work)),('jump',portable(work,True))]:
                path=work/f'{name} 文件.bin'
                with path.open('wb') as f:
                    for _ in range(args.mib):
                        f.write(rng.randbytes(1024*1024))
                    f.write(rng.randbytes(113))
                rows.append(trial(work,name,ep,sid,home,'idle',path))
                rows.append(trial(work,name,ep,sid,home,'send',path))
                (home/'X-Bridge/Inbox'/path.name).rename(home/'X-Bridge/Outbox'/path.name)
                rows.append(trial(work,name,ep,sid,home,'receive',path))
            cli(native,'terminate',sid,'--epoch',str(rows[-1]['epoch']))
    write_csv(args.out,rows)


if __name__=='__main__':
    main()
