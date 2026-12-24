#!/usr/bin/env python3
"""Hold XGrabServer through release, with an independent short watchdog."""
import argparse
import json
from pathlib import Path
import select
import subprocess as sp
import tempfile
import time

from capture import BUILD,process
from desktop import source,desktop_ready,state,terminal,windows,xenv
from files import wait_detach
from links import CLIENT,certificates,cli,service,ssh_pair,tls,ssh,portable,require


def line(p,timeout=6):
    require(select.select([p.stdout],[],[],timeout)[0],'fixture timed out')
    return p.stdout.readline().strip()


def run(work,home,ep,sid,button,crash):
    with process([BUILD/'inspect_x11','grab'],env=xenv(home),stdout=sp.PIPE,bufsize=0) as owner:
        require(line(owner)==b'ready','fixture not ready')
        events=f'1 move 800 400\n1 key 50 down\n2 button {button} down\n'
        if not crash:
            events+=f'6 move 830 410\n9 button {button} up\n9 key 50 up\n'
        path=work/'events'
        path.write_text(events)
        cmd=[CLIENT,*ep,'observe',sid,'--ticks','350' if crash else '12','--interval-ms','35',
             '--inputs',path,'--paced']
        with process(cmd,stdout=sp.DEVNULL) as client:
            require(line(owner)==f'grabbed {button}'.encode(),'wrong button')
            start=time.monotonic()
            if crash:
                client.terminate()
            answer=line(owner,4)
            elapsed=round((time.monotonic()-start)*1000,2)
            require(answer in (b'released',b'watchdog'),answer)
            if not crash:
                require(client.wait(timeout=7)==0,'client could not detach')
            require(owner.wait(timeout=5)==0,'grabber failed')
    wait_detach(ep,sid)
    require(state(home)[2:]==(0,0),'input held after grab')
    return dict(button=button,disconnect=crash,result=answer.decode(),ms=elapsed)


def main():
    p=argparse.ArgumentParser()
    p.add_argument('--before',action='store_true')
    args=p.parse_args()
    rows=[]
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='grab-') as folder:
        work=Path(folder)
        profiles=work/'profiles'
        profiles.mkdir(mode=0o700)
        certificates(work)
        # The audit path itself requests XGrabServer. It must not be used
        # to measure how an independent grab affects live input.
        with service(work,source=source(profiles,audit=False)) as (sock,port),ssh_pair(work,sock):
            native=tls(work,port)
            sid=cli(native,'create','Grab test')['id']
            home=profiles/sid
            xid=terminal(desktop_ready(home))[0]
            for name,ep in [('tls',native),('ssh',ssh(work)),('jump',portable(work,True))]:
                for button in (1,8,9):
                    for crash in (False,True):
                        row=run(work,home,ep,sid,button,crash)
                        row['route']=name
                        print(row,flush=True)
                        rows.append(row)
                        require(terminal(windows(home))[0]==xid,'lost terminal')
                        require(row['result']==('watchdog' if args.before else 'released'),row)
            cli(native,'terminate',sid,'--epoch',str(len(rows)))
    out='grab-before.json' if args.before else 'grab.json'
    (BUILD/out).write_text(json.dumps(rows,indent=2)+'\n')


if __name__=='__main__':
    main()
