#!/usr/bin/env python3
"""Live root resize, RandR notifications and cross-transport continuity."""
import argparse
import json
from pathlib import Path
import re
import subprocess as sp
import tempfile
import time

from capture import BUILD
from desktop import source, desktop_ready, windows, terminal, xenv, observe, state
from links import certificates, cli, service, ssh_pair, portable, tls, ssh, require


def check_geometry(home,expected):
    text=sp.check_output(['xrandr','--current'],env=xenv(home),text=True,timeout=5)
    w,h=expected.split('x')
    require(f'current {w} x {h},' in text and f'{expected}+0+0' in text,text[:300])
    modes=re.findall(r'^\s+(\d+x\d+)\s+',text,re.MULTILINE)
    require(modes==[expected],modes)
    return text


def main():
    p=argparse.ArgumentParser()
    p.add_argument('--iterations',type=int,default=64)
    p.add_argument('--strategy',choices=['default','layers','pixels','all'],default='default')
    args=p.parse_args()
    require(1<=args.iterations<=1024,'iteration count')
    flags=dict(default=[],layers=['--layers','--delta'],pixels=['--pixels'],
               all=['--pixmaps','--masks','--raster','--xeda','--delta'])[args.strategy]
    rows=[]
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='resize-') as folder:
        work=Path(folder)
        profiles=work/'profiles'
        profiles.mkdir(mode=0o700)
        certificates(work)
        with service(work,source=source(profiles)+['--max-size','4096x2160']+flags) as (path,port),ssh_pair(work,path):
            native=tls(work,port)
            cli(native,'create','Over','--size','5120x1440',error='desktop size unavailable')
            cli(native,'create','Tall','--size','1440x2560','--desktop-profile','xterm',
                error='desktop size unavailable')
            require(not cli(native,'list'),'created rejected session')
            exact=cli(native,'create','Exact','--size','4096x2160','--desktop-profile','xterm')
            require((exact['width'],exact['height'])==(4096,2160),exact)
            cli(native,'terminate',exact['id'],'--epoch',str(exact['epoch']))
            created=cli(native,'create','Resize','--size','1440x900')
            sid=created['id']
            home=profiles/sid
            status=(home/'.run/status').read_text()
            for ep in [native,ssh(work)]:
                details=cli(ep,'info',sid)
                require((details['max_width'],details['max_height'])==(4096,2160),details)
                require(details['display']==(home/'.run/display').read_text().strip(),details)
                require(Path(details['xauthority'])==home/'.run/Xauthority',details)
                for folder in ['Inbox','Outbox']:
                    require(Path(details[folder.lower()])==home/'X-Bridge'/folder,details)
            try:
                xid=terminal(desktop_ready(home))[0]
                check_geometry(home,'1440x900')
                stress=[f'{1024+i%401}x{717+i%71}' for i in range(args.iterations)]
                for route,ep,sizes in [
                    ('tls',native,['1920x1080','1365x767','3840x2160']),
                    ('ssh',ssh(work),['2560x1440','800x600','1920x1200']),
                    ('jump',portable(work,True),['1280x800','1440x900']),
                    ('stress',native,stress+['1280x800'])]:
                    r=cli(ep,'resize',sid,*sizes,timeout=180)
                    require(r['resets']==1+len(sizes) and r['accepted']==len(sizes),r)
                    target=sizes[-1]
                    check_geometry(home,target)
                    listed=cli(native,'list')[0]
                    require(f"{listed['width']}x{listed['height']}"==target,listed)
                    require(listed['epoch']==r['epoch'] and not listed['busy'],listed)
                    w,h=map(int,target.split('x'))
                    actions=f'1 move {w-1} {h-1}\n'
                    image=observe(work,native,sid,20,actions)
                    require(state(home)[:2]==(w-1,h-1),'pointer bounds')
                    require(status==(home/'.run/status').read_text(),'restarted desktop')
                    require(terminal(windows(home))[0]==xid,'lost terminal')
                    row=dict(route=route,epoch=r['epoch'],accepted=r['accepted'],
                             resets=r['resets'],end=target,reconnect=image['epoch'])
                    rows.append(row)
                    print(row,flush=True)
                cli(native,'resize',sid,'5120x1440',error='desktop size unavailable')
                cli(native,'resize',sid,'1440x2560',error='current 1280x800, maximum 4096x2160')
                check_geometry(home,'1280x800')
                require(terminal(windows(home))[0]==xid,'lost terminal after rejected resize')
                last=observe(work,ssh(work),sid,15)
                cli(native,'terminate',sid,'--epoch',str(last['epoch']))
            except BaseException:
                if (home/'.run/session.log').exists():
                    (BUILD/'resize-xfce.log').write_bytes((home/'.run/session.log').read_bytes()[-5000:])
                raise
    (BUILD/f'resize-{args.strategy}.json').write_text(json.dumps(rows,indent=2)+'\n')


if __name__=='__main__':
    main()
