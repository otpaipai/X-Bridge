#!/usr/bin/env python3
"""Drive native session controls with XTEST inside the disposable Wine desktop."""
import json
import re
import shutil
import subprocess as sp
import tempfile
import time
from pathlib import Path

from capture import BUILD, process
from desktop import source
from links import certificates, cli, service, tls, require
from viewer import send, screen
from wine import WINE, BIN, wine_display, winpath


def wait_for(check,limit=15):
    deadline=time.monotonic()+limit
    while time.monotonic()<deadline:
        value=check()
        if value:
            return value
        time.sleep(.12)
    raise TimeoutError(check.__name__)


def position(env):
    text=sp.run(['xwininfo','-root','-tree'],env=env,text=True,capture_output=True,timeout=4).stdout
    (BUILD/'launcher-tree.log').write_text(text)
    match=re.search(r'"X-Bridge": .*? 944x606[+\d]+\s+\+(\d+)\+(\d+)',text)
    if match:
        return tuple(map(int,match.groups()))


def run(work,env):
    profiles=work/'profiles'
    profiles.mkdir(mode=0o700)
    shutil.copyfile(work/'ca.crt',work/'ca.pem')
    shutil.copyfile(work/'client.crt',work/'client.pem')
    userdirs=[p for p in (work/'wineprefix/drive_c/users').iterdir() if p.name.lower() not in ['public','default']]
    require(len(userdirs)==1,userdirs)
    user=userdirs[0]
    local=user/'AppData/Local/X-Bridge'
    require(local.resolve().is_relative_to(work),'unexpected prefix redirection')
    local.mkdir(parents=True,exist_ok=True)
    config=local/'connection.json'
    identity=user/'.xbridge'
    identity.mkdir(mode=0o700)
    for name in ['ca.pem','client.pem','client.key']:
        shutil.copyfile(work/name,identity/name)
    env['XBRIDGE_LANG']='zh'
    # A parallel user service must not add unrelated sessions to this list.
    flags=['--cluster-dir',work/'nodes','--node-name','cad01','--owner-user','demo']
    with service(work,source=source(profiles)+flags) as (_,port):
        endpoint=tls(work,port)
        config.write_text(json.dumps({'ssh':False,'native':{'host':f'localhost:{port}'}}))
        with process([WINE,winpath(BIN/'xb-viewer.exe')],env=env) as window:
            try:
                x,y=wait_for(lambda:position(env))
                def click(dx,dy,count=1):
                    send(env,f'm {x+dx} {y+dy}\n'+('b 1 1\nb 1 0\n'*count))
                def attached():
                    rows=cli(endpoint,'list')
                    return rows[0] if len(rows)==1 and rows[0]['busy'] else None
                time.sleep(.4)
                (BUILD/'launcher-initial.bgra').write_bytes(screen(env))
                click(257,170)
                time.sleep(.25)
                (BUILD/'launcher-ssh.bgra').write_bytes(screen(env))
                click(115,170)
                time.sleep(.25)
                click(160,510)
                wait_for(lambda:'jump' in config.read_text())
                # End -> Portrait, Up -> Ultrawide, then select 3840 x 1440.
                click(670,548)
                time.sleep(.3)
                for code in (115,111,114,110,116,116,116):
                    send(env,f'k {code} 1\nk {code} 0\n')
                time.sleep(.3)
                (BUILD/'launcher-wide.bgra').write_bytes(screen(env))
                send(env,'k 36 1\nk 36 0\n')
                time.sleep(.3)
                click(835,548)
                first=wait_for(attached)
                require((first['width'],first['height'])==(3840,1440),first)
                require(first['epoch']==1 and first['live'],first)
                sid=first['id']
                print('created with Windows UI',first['name'],flush=True)
                def detach(epoch):
                    time.sleep(1)
                    send(env,'m 280 175\nb 1 1\nb 1 0\nk 64 1\nk 70 1\nk 70 0\nk 64 0\n')
                    wait_for(lambda:not cli(endpoint,'info',sid)['busy'])
                    wait_for(lambda:json.loads(config.read_text()).get('last')==sid)
                    time.sleep(.8)
                    require(window.poll() is None,'launcher closed with viewer')
                    require(cli(endpoint,'info',sid)['epoch']==epoch,'wrong desktop')
                detach(1)
                require(json.loads(config.read_text())['recent'][0]['desktop_size']=='3840x1440',
                        'selected preset not persisted')
                (BUILD/'launcher-list.bgra').write_bytes(screen(env))
                click(520,180,2)
                second=wait_for(attached)
                require(second['id']==sid and second['epoch']==2,second)
                detach(2)
                click(453,445)
                time.sleep(.4)
                (BUILD/'launcher-end.bgra').write_bytes(screen(env))
                # Dismiss the default-No confirmation. The session must survive.
                send(env,'k 9 1\nk 9 0\n')
                time.sleep(.4)
                require(cli(endpoint,'info',sid)['epoch']==2,'cancelled termination changed session')
                click(453,445)
                time.sleep(.4)
                send(env,'k 36 1\nk 36 0\n')
                time.sleep(.4)
                require(cli(endpoint,'info',sid)['epoch']==2,'default choice ended session')
                click(453,445)
                time.sleep(.4)
                # Select Yes with the left arrow, then accept the confirmation.
                send(env,'k 113 1\nk 113 0\nk 36 1\nk 36 0\n')
                wait_for(lambda:not cli(endpoint,'list'))
                time.sleep(.5)
                send(env,'k 64 1\nk 70 1\nk 70 0\nk 64 0\n')
                require(window.wait(timeout=6)==0,'launcher exit')
                print('launcher list, create, detach, double-click resume, cancel and terminate passed')
            except BaseException:
                (BUILD/'launcher-failure.bgra').write_bytes(screen(env))
                position(env)
                raise


def main():
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='launch-') as folder:
        work=Path(folder)
        certificates(work)
        with wine_display(work) as env:
            run(work,env)


if __name__=='__main__':
    main()
