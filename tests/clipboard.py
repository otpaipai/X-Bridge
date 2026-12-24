#!/usr/bin/env python3
"""Explicit UTF-8 CLIPBOARD exchange on private desktops, including X11 INCR."""
import json
import select
import subprocess as sp
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

from capture import BUILD, process
from desktop import desktop_ready, source, xenv
from files import rejected, wait_detach
from links import certificates, cli, service, ssh_pair, portable, tls, ssh, require

LIMIT=1024*1024
COMMAND=['xclip','-selection','clipboard','-target','UTF8_STRING']


def read_x(env):
    return sp.check_output([*COMMAND,'-o'],env=env,timeout=6,stderr=sp.PIPE)


@contextmanager
def provide(env,data):
    with process([*COMMAND,'-i','-quiet'],env=env,stdin=sp.PIPE,stderr=sp.PIPE) as owner:
        owner.stdin.write(data)
        owner.stdin.close()
        for _ in range(40):
            try:
                if read_x(env)==data:
                    break
            except sp.CalledProcessError:
                pass
            time.sleep(.03)
        else:
            raise AssertionError("xclip failed to acquire private selection")
        yield


def get(work,ep,sid,label,expected):
    path=work/label
    r=cli(ep,'clipboard-get',sid,'--out',path)
    require(r['bytes']==len(expected) and path.read_bytes()==expected,label)
    require(not path.stat().st_mode & 0o077,'nonprivate text destination')
    return r['epoch']


def main():
    rows=[]
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='clip-') as folder:
        work=Path(folder)
        profiles=work/'profiles'
        profiles.mkdir(mode=0o700)
        certificates(work)
        with service(work,source=source(profiles)) as (sock,port),ssh_pair(work,sock):
            native=tls(work,port)
            sid=cli(native,'create','Text')['id']
            home=profiles/sid
            desktop_ready(home)
            env=xenv(home)
            src=work/'in'
            for name,ep in [('tls',native),('ssh',ssh(work)),('jump',portable(work,True))]:
                for i,data in enumerate(['芯片 Ω\r\n布局 🖱️\n'.encode(),b'',b'a'*(LIMIT-3)+'桥'.encode()]):
                    canonical=data.replace(b'\r\n',b'\n')
                    src.write_bytes(data)
                    s=cli(ep,'clipboard-set',sid,src)
                    require(s['bytes']==len(canonical) and read_x(env)==canonical,'set/live X selection')
                    # A detached controller leaves ownership with the session.
                    get(work,native,sid,f'{name}-{i}-retained',canonical)
                    independent=(b'X'+data[1:]) if i==2 else (b'X'+data if data else b'')
                    with provide(env,independent):
                        epoch=get(work,ep,sid,f'{name}-{i}',independent.replace(b'\r\n',b'\n'))
                    rows.append(dict(route=name,bytes=len(canonical),set_epoch=s['epoch'],get_epoch=epoch))
                    print(rows[-1],flush=True)
            src.write_bytes(b'unchanged')
            cli(native,'clipboard-set',sid,src)
            for bad in (b'\xff',b'A\0B',b'b'*(LIMIT+1)):
                src.write_bytes(bad)
                rejected(native,'clipboard-set',sid,src)
                require(read_x(env)==b'unchanged','invalid text replaced owner')
            rejected(native,'clipboard-get',sid,'--out',src)
            require(src.read_bytes()==bad,'existing file overwritten')
            for mode in ['latin','incr','bad','null','image','overflow','silent']:
                with process([BUILD/'clipboard_owner',mode],env=env,stdout=sp.PIPE,stderr=sp.PIPE) as p:
                    require(select.select([p.stdout],[],[],4)[0] and p.stdout.readline()==b'ready\n',mode)
                    if mode in ('latin','incr'):
                        get(work,native,sid,mode,'café'.encode() if mode=='latin' else b'a'*LIMIT)
                    else:
                        rejected(native,'clipboard-get',sid,'--out',work/mode)
                        require(not (work/mode).exists(),mode)
                        wait_detach(native,sid)
                    print('selection',mode,'ok',flush=True)
            src.write_bytes(b'after timeout')
            result=cli(native,'clipboard-set',sid,src)
            require(read_x(env)==src.read_bytes(),'owner did not recover')
            cli(native,'terminate',sid,'--epoch',str(result['epoch']))
    (BUILD/'clipboard.json').write_text(json.dumps(rows,indent=2)+'\n')


if __name__=='__main__':
    main()
