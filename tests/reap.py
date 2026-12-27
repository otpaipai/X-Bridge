#!/usr/bin/env python3
"""Make the desktop group outlive its leader. The synthetic helper is our own
direct child, so even the historical failure case can be cleaned up safely.
"""
import argparse
import json
import os
from pathlib import Path
import select
import signal
import subprocess as sp
import sys
import tempfile
import time

from capture import BUILD,on_termination,sha
from desktop import display_cleanup,source,xenv,desktop_ready
from lifecycle import child_home,status,logout,stop_display
from links import CLIENT,SERVER,certificates,cli,require,service,tls

HELPER="""import signal
signal.signal(signal.SIGTERM,signal.SIG_IGN)
print('ready',flush=True)
while True:
    signal.pause()
"""


def trial(ep,profiles,action,historical=False):
    sid=cli(ep,'create','Helper lifetime')['id']
    home=profiles/sid
    desktop_ready(home)
    display,xserver,leader=status(home)
    child_home(leader,home)
    require(os.getsid(leader)==os.getsid(0) and os.getpgid(leader)==leader,
            'not the temporary desktop group')
    p=sp.Popen([sys.executable,'-I','-c',HELPER],cwd=home,env=xenv(home),
               process_group=leader,stdout=sp.PIPE)
    try:
        require(select.select([p.stdout],[],[],5)[0] and p.stdout.readline()==b'ready\n','helper')
        require(os.getpgid(p.pid)==leader,'wrong group')
        start=time.monotonic()
        with display_cleanup(display):
            if action=='terminate':
                cli(ep,'terminate',sid,'--epoch','0')
            elif action=='logout':
                logout(home)
            else:
                stop_display(home)
            while time.monotonic()-start<(5 if historical else 20):
                if not cli(ep,'list') and not (home/'.run/status').exists():
                    break
                time.sleep(.1)
            retained=bool(cli(ep,'list'))
            if retained and historical:
                # The older fixture could not automatically retire a desktop
                # that stopped itself. Explicitly retire our own test session.
                cli(ep,'terminate',sid,'--epoch','0')
            require(not cli(ep,'list') and not (home/'.run/status').exists(),'entry retained')
            require(not Path('/proc',str(leader)).exists() and not Path('/proc',str(xserver)).exists(),
                    'leader retained')
        try:
            status_code=p.wait(timeout=.8)
        except sp.TimeoutExpired:
            status_code=None
        require(status_code in (None,-signal.SIGKILL),('unexpected exit',status_code))
        return dict(action=action,required_explicit_cleanup=retained,
                    leader_gone=True,helper_gone=status_code is not None,
                    elapsed_s=round(time.monotonic()-start,3))
    finally:
        if p.poll() is None:
            p.kill()
        p.wait(timeout=3)
        p.stdout.close()


def main():
    p=argparse.ArgumentParser()
    p.add_argument('--before',action='store_true',help='Use a frozen build with the historical group cleanup')
    args=p.parse_args()
    results=[]
    with on_termination(),tempfile.TemporaryDirectory(dir=BUILD,prefix='helper-') as tmp:
        work=Path(tmp)
        certificates(work)
        profiles=work/'profiles'
        profiles.mkdir(mode=0o700)
        with service(work,source=source(profiles,audit=False)) as (_,port):
            for action in ['terminate','logout','server-exit']:
                row=trial(tls(work,port),profiles,action,args.before)
                print(row,flush=True)
                results.append(row)
    path=BUILD/('retire-before.json' if args.before else 'retire.json')
    path.write_text(json.dumps(dict(sha256={p.name:sha(p) for p in [CLIENT,SERVER]},
                                    trials=results),indent=2)+'\n')
    if args.before:
        require(any(not row['helper_gone'] for row in results),'no historical failure')
    else:
        require(all(row['helper_gone'] for row in results),'helper not stopped')


if __name__=='__main__':
    main()
