#!/usr/bin/env python3
"""Exercise the actual Win32 recent menu, per-site pace and private preferences."""
from pathlib import Path
import json
import shutil
import tempfile
import time

from capture import BUILD, on_termination, process
from desktop import source
from launcher import position, wait_for
from links import certificates, cli, require, service, ssh_pair, tls
from viewer import screen, send
from wine import WINE, BIN, wine_display, winpath


def setup(work):
    users=work/'wineprefix/drive_c/users'
    dirs=[p for p in users.iterdir() if p.name.lower() not in ('public','default')]
    require(len(dirs)==1,dirs)
    user=dirs[0]
    state=user/'AppData/Local/X-Bridge'
    keys=user/'.xbridge'
    require(all(p.resolve().is_relative_to(work) for p in (state,keys)),'foreign prefix path')
    state.mkdir(parents=True,exist_ok=True)
    keys.mkdir(mode=0o700)
    for src,dest in [('ca.crt','ca.pem'),('client.crt','client.pem'),('client.key','client.key')]:
        shutil.copyfile(work/src,keys/dest)
    return state/'connection.json',keys


def run(work,env):
    config,keys=setup(work)
    env.pop('XBRIDGE_WINDOW',None)
    env.pop('XBRIDGE_FILE_MBPS',None)
    profiles=work/'profiles'
    profiles.mkdir(mode=0o700)
    with service(work,source=source(profiles)) as (path,port),ssh_pair(work,path):
        host=f'localhost:{port}'
        config.write_text(json.dumps({'ssh':False,'native':{'host':host},
            'openssh':{'host':'target','config':winpath(work/'portable-none.json'),'jump':'jump'},
            'unexpected':'do-not-keep'}))

        def data():
            return json.loads(config.read_text())

        def click(dx,dy):
            send(env,f'm {x+dx} {y+dy}\nb 1 1\nb 1 0\n')
            time.sleep(.18)

        def keys_down(*codes):
            send(env,''.join(f'k {k} 1\nk {k} 0\n' for k in codes))
            time.sleep(.18)

        def choose(index):
            keys_down(110,*([116]*index),36)  # Home, Down, Enter

        def save(name):
            (BUILD/f'profiles-{name}.bgra').write_bytes(screen(env))

        def close():
            send(env,'k 64 1\nk 70 1\nk 70 0\nk 64 0\n')
            require(window.wait(timeout=7)==0,'launcher exit')

        def check(site,depth,limit=None):
            sites=data().get('recent',[])
            return (len(sites)==2 and sites[0]['host']==site and sites[0]['window']==depth
                    and sites[0]['file_mbps']==limit)

        try:
            for lang in ['zh','en']:
                env['XBRIDGE_LANG']=lang
                with process([WINE,winpath(BIN/'xb-viewer.exe')],env=env) as window:
                    x,y=wait_for(lambda:position(env))
                    time.sleep(.4)
                    save(lang)
                    if lang=='zh':
                        click(168,512)
                        wait_for(lambda:check(host,1))
                        click(236,466)
                        save('menu-zh')
                        choose(3)
                        wait_for(lambda:check(host,6))
                        click(99,466)
                        save('rate-zh')
                        choose(4)   # inherited, 1, 2, 4, 6
                        wait_for(lambda:check(host,6,6))
                        save('limited-zh')
                        click(256,168)
                        click(148,510)
                        wait_for(lambda:check('target',1))
                        save('jump-zh')
                        click(260,114)
                        save('recent-zh')
                        choose(1)
                        require(check('target',1),'selection should not connect without consent')
                        save('restored-zh')
                        click(160,512)
                        wait_for(lambda:check(host,6,6))
                        require(data()['recent'][1]['jump']=='jump' and
                                data()['recent'][1]['file_mbps'] is None,'jump preference')
                        click(253,113)
                        choose(2)
                        save('confirm-zh')
                        keys_down(9)
                        require(check(host,6,6),'cancelled clear changed history')
                        click(253,113)
                        choose(2)
                        keys_down(36)
                        require(check(host,6,6),'default choice cleared preferences')
                        require('do-not-keep' not in config.read_text(),'serialized unknown field')
                    else:
                        click(157,510)
                        wait_for(lambda:check(host,6,6))
                        click(91,466)
                        save('rate-en')
                        keys_down(9)
                        require(check(host,6,6),'cancelled rate reset')
                        click(91,466)
                        choose(0)
                        wait_for(lambda:check(host,6))
                        click(254,115)
                        save('recent-en')
                        choose(2)
                        save('confirm-en')
                        keys_down(9)  # cancel clear
                        require(check(host,6),'cancelled clear changed history')
                        click(255,116)
                        choose(2)
                        keys_down(113,36)
                        wait_for(lambda:data()['recent']==[])
                        require((keys/'client.key').is_file() and (work/'identity').is_file(),
                                'cleared credentials')
                        require(not cli(tls(work,port),'list'),'unexpected desktop')
                    close()
            print('Launcher history: TLS and jump, per-site delivery and file rate, restart, cancel and clear passed')
        except BaseException:
            save('failure')
            print('configuration fields',list(data()),flush=True)
            raise


def main():
    with on_termination(),tempfile.TemporaryDirectory(dir=BUILD,prefix='history-') as temp:
        work=Path(temp)
        certificates(work)
        with wine_display(work) as env:
            run(work,env)


if __name__=='__main__':
    main()
