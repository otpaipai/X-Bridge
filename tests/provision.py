#!/usr/bin/env python3
"""Test the optional per-device TLS bootstrap entirely in a private fixture."""
import argparse
import os
from pathlib import Path
import select
import stat
import subprocess as sp
import tempfile

from capture import BUILD, process
from desktop import source, observe
from files import wait_detach
from links import SERVER, SUITE, cli, command, require, verified


def generate(path, *options, ok=False):
    result=sp.run([SERVER,'init-tls','--output',path,*options],
                  capture_output=True,timeout=10,text=True)
    require((result.returncode==0)==ok, ('init-tls', options, result.stderr))
    require('PRIVATE KEY' not in result.stderr+result.stdout,'secret in command output')


def check(work):
    keys=work/'首次配置'
    for options in [[], ['--host','*.example'], ['--host','bad\nDNS:localhost'],
                    ['--host','127.0.0.1:14500'], ['--host','localhost','--clients','0'],
                    ['--host','localhost','--days','366'], ['--host','localhost']*17]:
        generate(keys,*options)
        require(not keys.exists(),'created invalid fixture')
    normal=['--host','127.0.0.1','--host','::1','--host','desktop.test','--days','1']
    generate('invalid-relative',*normal)
    public=work/'wrong-mode'
    public.mkdir()
    public.chmod(0o755)
    generate(public/'keys',*normal)
    require(not list(public.iterdir()),'used public parent')
    alias=work/'alias'
    alias.symlink_to(work)
    generate(alias/'keys',*normal)
    generate(alias,*normal)
    dangling=work/'broken'
    dangling.symlink_to(work/'absent')
    generate(dangling,*normal)
    require(dangling.is_symlink() and not (work/'absent').exists(),'followed link')
    generate(keys,*normal,'--clients','3',ok=True)
    require(not list(work.glob('.xb-certs-*')),'orphaned staging area')
    server=keys/'server'
    devices=['client','client-2','client-3']
    require({p.name for p in keys.iterdir()}=={'server',*devices},'unexpected output')
    require({p.name for p in server.iterdir()}=={'server.key','server.pem','ca.pem',
            *(f'{device}.pem' for device in devices)},'unexpected server content')
    for p in [keys,*keys.rglob('*')]:
        mode=stat.S_IMODE(p.stat().st_mode)
        require(not p.is_symlink() and p.stat().st_uid==os.getuid(),p)
        if p.is_dir():
            require(mode==0o700,p)
        elif p.suffix=='.key':
            require(mode==0o600,p)
        else:
            require(p.suffix=='.pem' and b'PRIVATE KEY' not in p.read_bytes(),p)
    ca=server/'ca.pem'
    details=sp.check_output(['openssl','x509','-in',ca,'-noout','-text'],text=True,timeout=5)
    for label in ['X509v3 Basic Constraints: critical','X509v3 Key Usage: critical',
                  'CA:TRUE, pathlen:0','Certificate Sign, CRL Sign']:
        require(details.count(label)==1,('unexpected CA extension',label))
    for option,name in [('-verify_ip','127.0.0.1'),('-verify_ip','::1'),
                        ('-verify_hostname','desktop.test')]:
        command('openssl','verify','-purpose','sslserver',option,name,
                '-CAfile',ca,server/'server.pem')
    for device in devices:
        bundle=keys/device
        require({p.name for p in bundle.iterdir()}=={'ca.pem','client.key','client.pem'},device)
        require((bundle/'ca.pem').read_bytes()==ca.read_bytes(),'wrong root')
        require((bundle/'client.pem').read_bytes()==(server/f'{device}.pem').read_bytes(),'wrong pin')
        command('openssl','verify','-purpose','sslclient','-CAfile',ca,bundle/'client.pem')
    require(len({(keys/d/'client.pem').read_bytes() for d in devices})==3,'device reuse')
    before=ca.read_bytes()
    generate(keys,*normal)
    require(before==ca.read_bytes(),'replaced an existing credential')
    return keys


def exercise(work,keys,live):
    server=keys/'server'
    profiles=work/'profiles'
    profiles.mkdir(mode=0o700)
    args=[SERVER,'serve','--socket',work/'service.sock','--listen','127.0.0.1:0',
          '--cert',server/'server.pem','--ca',server/'ca.pem','--key',server/'server.key',
          '--allow-client',server/'client.pem','--allow-client',server/'client-2.pem']
    args+=source(profiles) if live else ['--trace',SUITE/'probe']
    with process(args,stdout=sp.PIPE,text=True) as proc:
        require(select.select([proc.stdout],[],[],10)[0],'service timeout')
        status=proc.stdout.readline().strip()
        require(status.startswith('ready tls=127.0.0.1:'),status)
        port=int(status.rsplit(':',1)[1])

        def device(d,host='127.0.0.1'):
            root=keys/d
            return ['--tls',f'{host}:{port}','--ca',root/'ca.pem',
                    '--cert',root/'client.pem','--key',root/'client.key']

        first=device('client')
        second=device('client-2')
        cli(device('client','localhost'),'list',error='not valid for name')
        cli(device('client-3'),'list',error='negotiation failed')
        require(cli(first,'list')==[],'unexpected initial session')
        sid=cli(first,'create','TLS 首次配置')['id']
        for epoch,endpoint in enumerate([first,second],1):
            items=cli(endpoint,'list')
            require(len(items)==1 and items[0]['id']==sid,'catalogue mismatch')
            if live:
                observe(work,endpoint,sid,8)
            else:
                verified(endpoint,sid,epoch)
            wait_detach(endpoint,sid)
            require(cli(endpoint,'info',sid)['epoch']==epoch,'wrong session epoch')
        cli(first,'terminate',sid,'--epoch','2')
        require(cli(second,'list')==[],'ended session still visible')


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument('--live',action='store_true')
    args=parser.parse_args()
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='provision-') as temp:
        work=Path(temp)
        exercise(work,check(work),args.live)
    print('TLS bootstrap, SAN checks, no overwrite, two devices and unmapped device rejection passed')


if __name__=='__main__':
    main()
