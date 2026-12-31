#!/usr/bin/env python3
"""Verify both directions of the release matrix and live gateway upgrades on loopback."""
import argparse
from contextlib import ExitStack
import os
import secrets
import select
import tarfile
import json
from pathlib import Path
import re
import subprocess as sp
import tempfile
from unittest.mock import patch

from capture import BUILD,on_termination,process
from desktop import state
from v08_architecture_security import wait_ready_tls
import links
from links import certificates,portable,require,service,ssh,ssh_pair,tls
from packaged import verify
from summarize import write_csv


def identify(root):
    files=verify(root)
    require({'xb-client','xb-server','Xvfb','BUILD.txt'}<=files,'incomplete release')
    build=(root/'BUILD.txt').read_text().splitlines()
    source=build[-1].split()[-1]
    require(re.fullmatch('[0-9a-f]{64}',source),'invalid build digest')
    parts=build[0].split()
    require(len(parts) in (2,3) and parts[0]=='X-Bridge' and (len(parts)==2 or parts[2]=='preview'),
            'invalid package')
    version=parts[1]
    for program in ('xb-client','xb-server'):
        output=sp.check_output([root/program,'--version'],text=True,timeout=5)
        require(output.strip()==f'{program} {version}','version mismatch within package')
    return dict(root=root,version=version,source=source)


def request(client,ep,allow):
    # List is read-only. Empty output on the denial path also rules out a
    # successful list followed by an unrelated teardown error.
    r=sp.run([client['root']/'xb-client',*ep,'list'],text=True,capture_output=True,timeout=30)
    if allow:
        require(r.returncode==0 and json.loads(r.stdout.splitlines()[-1])==[],
                ('list failed',client['version'],r.stderr[-500:]))
        return 'accepted'
    require(r.returncode and not r.stdout.strip(),'mixed release accepted or returned data')
    for fragment,label in [('X-Bridge version mismatch','version'),
                           ('X-Bridge negotiation failed','negotiation'),
                           ('early eof','closed'),('unexpected end of file','closed'),
                           ('unexpected eof','closed')]:
        if fragment.lower() in r.stderr.lower():
            return label
    raise ValueError('unexpected error on the denial path')


def compatible(server,client):
    # The 0.6 and 0.7 releases require equality as responders. As initiators
    # they accept a matching echo from all capability-negotiated responders.
    s,c=(tuple(map(int,x['version'].split('.'))) for x in (server,client))
    if s==c:
        return True
    if s>=(0,8,0):
        return c>=(0,6,0)
    return s in ((0,6,0),(0,7,0)) and c>=(0,9,1)


def gateway(current,old):
    """Keep a desktop on the original daemon; check two new gateway connections."""
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='vg-') as folder, ExitStack() as stack:
        work=Path(folder)
        profiles=work/'profiles'
        sock=work/'b.sock'
        cluster=work/'cluster'
        profiles.mkdir(mode=0o700)
        cluster.mkdir(mode=0o700)
        channel='test'+secrets.token_hex(5)
        node=current['root']/'xb-server'
        old_server=old['root']/'xb-server'
        account=work/'accounts.json'
        account.write_text(json.dumps([dict(uid=os.getuid(),gid=os.getgid(),user='alice',
                                            home=str(work),groups=[],channel=channel)]))
        account.chmod(0o600)
        password=secrets.token_hex(18)+'\n'
        sp.run([node,'passwd','--file',work/'pw','--user','alice','--stdin'],
               input=password,text=True,check=True,capture_output=True,timeout=10)
        common=['--node-name','localtest','--cluster-dir',cluster]
        backend=stack.enter_context(process(
            [old_server,'serve','--socket',sock,'--owner-user','alice',*common,
             '--ingress-uid',str(os.getuid()),'--channel',channel,
             '--xvfb',old['root']/'Xvfb','--profiles',profiles,'--desktop','xterm'],
            stdout=sp.PIPE,stderr=sp.PIPE,text=True))
        require(select.select([backend.stdout],[],[],10)[0] and
                backend.stdout.readline().startswith('ready tls=off'),'backend startup')
        def local(program,*args):
            return json.loads(sp.check_output([program,*args,'--socket',sock,'--json'],
                                              text=True,timeout=20))
        sid=local(old_server,'create','preserved','--size','1280x800')['id']
        home=profiles/sid
        original=(home/'.run/status').read_bytes()
        require([item['id'] for item in local(node,'list')]==[sid],'new local list')
        gateway_proc=stack.enter_context(process(
            [node,'node','--listen','127.0.0.1:0','--auto-tls','--tls-dir',work/'tls',
             '--passwd-file',work/'pw','--password-auth','passwd','--accounts-file',account,*common],
            stdout=sp.PIPE,stderr=sp.PIPE,text=True))
        port=wait_ready_tls(gateway_proc)
        def remote(*args):
            result=sp.run([current['root']/'xb-client','--tls',f'127.0.0.1:{port}','--tofu',
                           '--user','alice','--password-stdin',*args],
                          input=password,text=True,capture_output=True,timeout=30)
            require(not result.returncode,(old['version'],args[0],result.stderr[-500:]))
            return json.loads(result.stdout.splitlines()[-1])
        for epoch,(x,y) in enumerate([(107,159),(411,335)],1):
            require([i['id'] for i in remote('list')]==[sid],'gateway list')
            (work/'input').write_text(f'1 move {x} {y}\n')
            view=remote('observe',sid,'--ticks','5','--inputs',work/'input')
            require(view['id']==sid and view['frames']>=1 and view['resets']>=1 and
                    view['epoch']==epoch,view)
            require(state(home)[:2]==(x,y),'pointer did not reach original desktop')
            require((home/'.run/status').read_bytes()==original,'desktop restarted')
            after=local(old_server,'list')
            require(len(after)==1 and after[0]['id']==sid and after[0]['epoch']==epoch and
                    not after[0]['busy'],after)
        print(old['version'],'gateway: same desktop, baseline, input and reconnect passed',flush=True)
        return dict(server=old['version'],server_source=old['source'],client=current['version'],
                    client_source=current['source'],route='gateway',before=1,denied=0,
                    after=1,reason='accepted')


def history(dist,current):
    if current:
        current=identify(current.resolve(strict=True))
    else:
        version=sp.check_output([links.CLIENT,'--version'],text=True,timeout=5).split()[1]
        require(sp.check_output([links.SERVER,'--version'],text=True,timeout=5).split()[1]==version,
                'workspace binary mismatch')
        current=dict(root=links.BIN_DIR,version=version,source='workspace',
                     xvfb=BUILD/'xserver/probe/Xvfb')
    for minor in range(6,10):
        version=f'0.{minor}.0'
        archives=list(dist.glob(f'X-Bridge-{version}-preview-*-x64.tar.gz'))
        require(len(archives)==1,('need exactly one local Linux archive',version))
        with tempfile.TemporaryDirectory(dir=BUILD,prefix='ver-') as folder:
            with tarfile.open(archives[0]) as archive:
                archive.extractall(folder,filter='data')
            old=identify(Path(folder)/archives[0].name.removesuffix('.tar.gz'))
            require(old['version']==version,'incorrect historical version')
            yield from exercise(old,current)
            yield from exercise(current,old)
            yield gateway(current,old)


def exercise(server,other):
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='versions-') as folder, \
         patch.object(links,'SERVER',server['root']/'xb-server'):
        work=Path(folder)
        certificates(work)
        profiles=work/'profiles'
        profiles.mkdir(mode=0o700)
        source=['--xvfb',server.get('xvfb',server['root']/'Xvfb'),'--profiles',profiles]
        with service(work,source=source) as (sock,port),ssh_pair(work,sock):
            initial={p.relative_to(profiles) for p in profiles.rglob('*')}
            for name,ep in [('tls',tls(work,port)),('openssh',ssh(work)),
                            ('ssh',portable(work)),('jump',portable(work,True))]:
                request(server,ep,True)
                allow=compatible(server,other)
                note=request(other,ep,allow)
                request(server,ep,True)
                print(server['version'],other['version'],name,note,flush=True)
                yield dict(server=server['version'],server_source=server['source'],
                           client=other['version'],client_source=other['source'],route=name,
                           before=1,denied=int(not allow),after=1,reason=note)
            require({p.relative_to(profiles) for p in profiles.rglob('*')}==initial,
                    'list created desktop state')


if __name__=='__main__':
    parser=argparse.ArgumentParser()
    parser.add_argument('--history',type=Path,help='directory of trusted 0.6.0 to 0.9.0 Linux tarballs')
    parser.add_argument('--current',type=Path,help='unpacked new Linux release (default: workspace)')
    parser.add_argument('linux',nargs='*',type=Path,help='two verified, unpacked preview directories')
    parser.add_argument('--out',type=Path)
    args=parser.parse_args()
    with on_termination():
        if args.history and not args.linux:
            rows=list(history(args.history,args.current))
        elif len(args.linux)==2 and not args.history and not args.current:
            left,right=[identify(p.resolve(strict=True)) for p in args.linux]
            require(left['version']!=right['version'],'provide different versions')
            rows=[*exercise(left,right),*exercise(right,left)]
        else:
            parser.error('provide two directories or --history DIST [--current DIR]')
        if args.out:
            write_csv(args.out,rows)
