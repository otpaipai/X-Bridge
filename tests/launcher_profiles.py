#!/usr/bin/env python3
"""Exercise the Win32 recent menu, collapsible Advanced presets, submenus and private preferences."""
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
    flags=['--cluster-dir',work/'nodes']
    with service(work,source=source(profiles)+flags) as (path,port),ssh_pair(work,path):
        host=f'localhost:{port}'
        config.write_text(json.dumps({'ssh':False,'native':{'host':host},
            'openssh':{'host':'target','config':winpath(work/'portable-none.json'),'jump':'jump'},
            'unexpected':'do-not-keep'}))

        def data():
            return json.loads(config.read_text())

        def click(dx,dy):
            send(env,f'm {x+dx} {y+dy}\nb 1 1\nb 1 0\n')
            time.sleep(.2)

        def keys_down(*codes):
            send(env,''.join(f'k {k} 1\nk {k} 0\n' for k in codes))
            time.sleep(.2)

        def choose(index):
            keys_down(110,*([116]*index),36)  # Home, Down*index, Enter

        def choose_submenu(top_index, sub_index):
            # Home, Down*top_index, Right arrow (open submenu), Down*sub_index, Enter
            keys_down(110,*([116]*top_index),114,*([116]*sub_index),36)

        def save(name):
            (BUILD/f'profiles-{name}.bgra').write_bytes(screen(env))

        def close():
            send(env,'k 64 1\nk 70 1\nk 70 0\nk 64 0\n')
            require(window.wait(timeout=7)==0,'launcher exit')

        def check(site,depth,limit=None,paint_full=False):
            sites=data().get('recent',[])
            return (len(sites)==2 and sites[0]['host']==site and sites[0]['window']==depth
                    and sites[0]['file_mbps']==limit
                    and sites[0].get('paint_full',False)==paint_full)

        try:
            for lang in ['zh','en']:
                env['XBRIDGE_LANG']=lang
                with process([WINE,winpath(BIN/'xb-viewer.exe')],env=env) as window:
                    x,y=wait_for(lambda:position(env))
                    time.sleep(.4)
                    save(f'{lang}-collapsed')
                    if lang=='zh':
                        # Optimal preset out of the box: window=6, file_mbps=None, paint_full=False
                        click(168,512)
                        wait_for(lambda:check(host,6,None,False))

                        # The primary selector and the advanced submenu share one preference.
                        for index, prefix in [(2,'quic://'),(1,'tcp://'),(0,'')]:
                            click(179,461)
                            choose(index)
                            wait_for(lambda:check(prefix+host,6,None,False))
                        # Expand Advanced settings drawer (x=30..328, y=400..436 -> center 179,418)
                        click(179,418)
                        save('zh-expanded')

                        # Open hierarchical Preset menu (x=30..328, y=438..474 -> center 179,456)
                        # Select index 1: WAN / constrained link (4 frames + 6 Mbps file cap)
                        click(179,456)
                        save('menu-zh')
                        choose(1)
                        wait_for(lambda:check(host,4,6,False))

                        # Test 2nd-level Custom Frame Pipeline submenu (top index 4 -> sub index 3 = 6 frames)
                        click(179,456)
                        choose_submenu(4,3)
                        wait_for(lambda:check(host,6,6,False))
                        save('limited-zh')

                        # Keep the authenticated site when changing its carrier.
                        for index, prefix in [(1, 'tcp://'), (2, 'quic://'), (0, '')]:
                            click(179,456)
                            choose_submenu(7,index)
                            wait_for(lambda:check(prefix+host,6,6,False))

                        # Collapse Advanced drawer (x=30..328, y=274..302 -> center 179,288)
                        click(179,288)
                        save('zh-customized-collapsed')

                        # Switch to SSH tab & load sessions (default window=6 preserved with jump='jump')
                        click(256,168)
                        click(148,510)
                        wait_for(lambda:check('target',6,None,False))
                        save('jump-zh')

                        # Recent connections menu
                        click(260,114)
                        save('recent-zh')
                        choose(1)
                        require(check('target',6,None,False),'selection should not connect without consent')
                        save('restored-zh')
                        click(160,512)
                        wait_for(lambda:check(host,6,6,False))
                        require(data()['recent'][1]['jump']=='jump' and
                                data()['recent'][1]['file_mbps'] is None,'jump preference')
                        click(253,113)
                        choose(2)
                        save('confirm-zh')
                        keys_down(9)
                        require(check(host,6,6,False),'cancelled clear changed history')
                        click(253,113)
                        choose(2)
                        keys_down(36)
                        require(check(host,6,6,False),'default choice cleared preferences')
                        require('do-not-keep' not in config.read_text(),'serialized unknown field')
                    else:
                        # English UI: verify persisted (6, 6, False), expand Advanced, reset via Balanced preset
                        click(157,510)
                        wait_for(lambda:check(host,6,6,False))
                        click(179,418)
                        save('en-expanded')
                        click(179,456)
                        save('rate-en')
                        keys_down(9)
                        require(check(host,6,6,False),'cancelled preset change')
                        click(179,456)
                        choose(0)  # Balanced preset resets rate limit back to None
                        wait_for(lambda:check(host,6,None,False))
                        click(254,115)
                        save('recent-en')
                        choose(2)
                        save('confirm-en')
                        keys_down(9)  # cancel clear
                        require(check(host,6,None,False),'cancelled clear changed history')
                        click(255,116)
                        choose(2)
                        keys_down(113,36)
                        wait_for(lambda:data()['recent']==[])
                        require((keys/'client.key').is_file() and (work/'identity').is_file(),
                                'cleared credentials')
                        require(not cli(tls(work,port),'list'),'unexpected desktop')
                    close()
            print('Launcher history: TLS and jump, collapsible advanced presets, submenus, restart, cancel and clear passed')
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
