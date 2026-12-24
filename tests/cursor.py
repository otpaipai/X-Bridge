#!/usr/bin/env python3
"""Compare the shape delivered with the active session, never the main display."""
from pathlib import Path
import select
import subprocess as sp
import tempfile
import time
import json
from capture import BUILD, process
from links import certificates, service, cli, require, tls, ssh_pair, ssh
from desktop import desktop_ready, observe, xenv, source


def cursor(env):
    return tuple(map(int,sp.check_output([BUILD/'inspect_x11','cursor'],env=env,timeout=3).split()))


def main():
    results=[]
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='cursor-') as folder:
        work=Path(folder)
        certificates(work)
        profiles=work/'profiles'
        profiles.mkdir(mode=0o700)
        with service(work,source=source(profiles)) as (sock,port), ssh_pair(work,sock):
            native=tls(work,port)
            sid=cli(native,'create','cursor')['id']
            home=profiles/sid
            desktop_ready(home)
            with process([BUILD/'inspect_x11','buttons'],env=xenv(home),stdout=sp.PIPE,bufsize=0) as sink:
                require(select.select([sink.stdout],[],[],3)[0] and sink.stdout.readline()==b'ready\n','cursor fixture')
                for i,endpoint in enumerate([native,ssh(work),ssh(work,True)],start=1):
                    actions='1 move 600 100\n5 move 820 404\n' if i!=2 else ''
                    r=observe(work,endpoint,sid,13,actions,interval=40)
                    shape=cursor(xenv(home))
                    require(shape==(23,17,20,6,39),shape)
                    require(r['cursor']==list(shape[:4]) and r['epoch']==i,r)
                    require(r['cursor_changes']>=(1 if i==2 else 2) and r['cursor_changes']<13,r)
                    results.append({k:r[k] for k in ('epoch','cursor','cursor_changes','cursor_bytes')})
            for _ in range(30):
                if cursor(xenv(home))[:4]!=(23,17,20,6):
                    break
                time.sleep(.02)
            result=observe(work,native,sid,5)
            require(result['cursor']!=[23,17,20,6],result)
            cli(native,'terminate',sid,'--epoch','4')
    (BUILD/'cursor.json').write_text(json.dumps(results,indent=2)+'\n')


if __name__=='__main__':
    main()
