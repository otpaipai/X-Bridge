#!/usr/bin/env python3
"""Terminate just the supervisor. Its own synthetic display must be reaped."""
import json
import select
import signal
import subprocess as sp
import sys
from pathlib import Path

from capture import BUILD,display,process


def main():
    if sys.argv[1:]==['child']:
        with (BUILD/'interrupt-display.log').open('w') as log, \
             display(BUILD/'xserver/probe/Xvfb',log) as (server,env):
            print(json.dumps([server.pid,env['DISPLAY'],env['HOME']]),flush=True)
            signal.pause()
        return
    with process([sys.executable,__file__,'child'],stdout=sp.PIPE,text=True) as parent:
        assert select.select([parent.stdout],[],[],10)[0]
        pid,name,tmp=json.loads(parent.stdout.readline())
        n=int(name[1:])
        assert 300<=n<3000 and Path(tmp).parent==BUILD
        paths=[Path(f'/proc/{pid}'),Path(f'/tmp/.X11-unix/X{n}'),Path(f'/tmp/.X{n}-lock'),Path(tmp)]
        assert all(p.exists() for p in paths)
        parent.terminate()
        assert parent.wait(timeout=8)==128+signal.SIGTERM
        assert all(not p.exists() for p in paths)
    print('interrupted private display cleanup passed')


if __name__=='__main__':
    main()
