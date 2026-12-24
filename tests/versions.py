#!/usr/bin/env python3
"""Check two different, already unpacked Linux releases on private endpoints."""
import argparse
import json
from pathlib import Path
import re
import subprocess as sp
import tempfile
from unittest.mock import patch

from capture import BUILD,on_termination
import links
from links import certificates,portable,require,service,ssh_pair,tls
from packaged import verify
from summarize import write_csv


def identify(root):
    files=verify(root)
    require({'xb-client','xb-server','Xvfb','BUILD.txt'}<=files,'incomplete release')
    build=(root/'BUILD.txt').read_text().splitlines()
    source=build[-1].split()[-1]
    require(re.fullmatch('[0-9a-f]{64}',source),'invalid build digest')
    name,version,kind=build[0].split()
    require((name,kind)==('X-Bridge','preview'),'invalid package')
    for program in ('xb-client','xb-server'):
        output=sp.check_output([root/program,'--version'],text=True,timeout=5)
        require(output.strip()==f'{program} {version}','version mismatch within package')
    return dict(root=root,version=version,source=source)


def request(client,ep,allow):
    # List is read-only. Empty output on the denial path also rules out a
    # successful list followed by an unrelated teardown error.
    r=sp.run([client['root']/'xb-client',*ep,'list'],text=True,capture_output=True,timeout=30)
    if allow:
        require(r.returncode==0 and json.loads(r.stdout.splitlines()[-1])==[],'matching list failed')
        return 'accepted'
    require(r.returncode and not r.stdout.strip(),'mixed release accepted or returned data')
    for fragment,label in [('X-Bridge version mismatch','version'),
                           ('X-Bridge negotiation failed','negotiation'),
                           ('early eof','closed'),('unexpected end of file','closed'),
                           ('unexpected eof','closed')]:
        if fragment.lower() in r.stderr.lower():
            return label
    raise ValueError('unexpected error on the denial path')


def exercise(server,other):
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='versions-') as folder, \
         patch.object(links,'SERVER',server['root']/'xb-server'):
        work=Path(folder)
        certificates(work)
        profiles=work/'profiles'
        profiles.mkdir(mode=0o700)
        source=['--xvfb',server['root']/'Xvfb','--profiles',profiles]
        with service(work,source=source) as (sock,port),ssh_pair(work,sock):
            initial={p.relative_to(profiles) for p in profiles.rglob('*')}
            for name,ep in [('tls',tls(work,port)),('ssh',portable(work)),('jump',portable(work,True))]:
                request(server,ep,True)
                note=request(other,ep,False)
                request(server,ep,True)
                print(server['version'],other['version'],name,note,flush=True)
                yield dict(server=server['version'],server_source=server['source'],
                           client=other['version'],client_source=other['source'],route=name,
                           before=1,denied=1,after=1,reason=note)
            require({p.relative_to(profiles) for p in profiles.rglob('*')}==initial,
                    'list created desktop state')


if __name__=='__main__':
    parser=argparse.ArgumentParser()
    parser.add_argument('linux',nargs=2,type=Path,help='two verified, unpacked preview directories')
    parser.add_argument('--out',type=Path)
    args=parser.parse_args()
    with on_termination():
        left,right=[identify(p.resolve(strict=True)) for p in args.linux]
        require(left['version']!=right['version'],'provide different versions')
        rows=[*exercise(left,right),*exercise(right,left)]
        if args.out:
            write_csv(args.out,rows)
