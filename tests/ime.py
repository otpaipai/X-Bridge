#!/usr/bin/env python3
"""Remote-only IME. Verify real GTK output after composing with physical keys."""
import json
from pathlib import Path
import subprocess as sp
import tempfile
import time

from capture import BUILD, process
from clipboard import provide, read_x
from desktop import desktop_ready, observe, source, state, windows
from lifecycle import session_env
from links import certificates, cli, require, service, ssh_pair, ssh, portable, tls

# evdev X11 Ctrl, Space, N I H A O and S
def sequence(enable):
    events=[]
    def press(t,*codes):
        for k in codes:
            events.append(f'{t} key {k} down')
        for k in reversed(codes):
            events.append(f'{t+1} key {k} up')
    if enable:
        press(2,37,65)
    for i,code in enumerate([57,31,43,38,32]):
        press(8+3*i,code)
    press(29,65)
    press(40,37,39)
    return '\n'.join(events)+'\n'


def im(env):
    r=sp.run(['fcitx5-remote'],env=env,capture_output=True,timeout=5)
    require(r.returncode==0,(r.returncode,r.stderr[-200:]))
    return r.stdout.strip()


def editor(home,path):
    for _ in range(90):
        if path.name in windows(home) and 'Mousepad' in windows(home):
            time.sleep(.5)
            return
        time.sleep(.1)
    raise RuntimeError('Mousepad did not open')


def main():
    rows=[]
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='ime-') as folder:
        work=Path(folder)
        profiles=work/'profiles'
        profiles.mkdir(mode=0o700)
        certificates(work)
        with service(work,source=source(profiles)+['--pinyin']) as (sock,port),ssh_pair(work,sock):
            native=tls(work,port)
            sid=cli(native,'create','IME')['id']
            home=profiles/sid
            desktop_ready(home)
            env=session_env(home)
            require(env.get('GTK_IM_MODULE')=='fcitx','missing IM environment')
            try:
                with provide(env,b'unchanged'):
                    for name,ep in [('tls',native),('ssh',ssh(work)),('jump',portable(work,True))]:
                        path=home/'Documents'/f'{name}.txt'
                        path.touch()
                        with process(['mousepad','--disable-server',path],env=env) as _:
                            editor(home,path)
                            mode=im(env)
                            require(mode in (b'1',b'2'),mode)
                            r=observe(work,ep,sid,55,sequence(mode==b'1'),interval=40)
                            value=path.read_text()
                            require(value.rstrip('\n')=='你好',(name,mode,im(env),repr(value)))
                            require(read_x(env)==b'unchanged','IME overwrote clipboard')
                            require(state(home)[2:]==(0,0),'held after composition')
                            rows.append(dict(route=name,epoch=r['epoch'],frames=r['frames'],
                                             committed='你好',clipboard_unchanged=True))
                            print(rows[-1],flush=True)
            except BaseException:
                (BUILD/'ime-xfce.log').write_bytes((home/'.run/session.log').read_bytes()[-4000:])
                (BUILD/'ime-tree.log').write_text(windows(home))
                raise
            cli(native,'terminate',sid,'--epoch',str(rows[-1]['epoch']))
    (BUILD/'ime.json').write_text(json.dumps(rows,indent=2,ensure_ascii=False)+'\n')


if __name__=='__main__':
    main()
