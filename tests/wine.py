#!/usr/bin/env python3
"""Run the Windows binaries under Wine in a disposable local X display."""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import subprocess as sp
import shutil
import tempfile
from capture import display, BUILD, ROOT
from links import service, certificates, require, SUITE, tls, cli

BIN=Path(os.environ.get('XBRIDGE_TEST_WINDOWS',ROOT/'target/x86_64-pc-windows-gnu/release'))
WINE='wine64'
WINESERVER='/usr/lib/x86_64-linux-gnu/wine/wineserver'


def winpath(path):
    return 'Z:'+str(path.resolve()).replace('/','\\')


@contextmanager
def wine_display(work,log_path=None,*,screen_size=None):
    with (log_path or BUILD/'wine-x11.log').open('w') as log, \
         display(BUILD/'xserver/stock/Xvfb',log,screen_size=screen_size) as (_,env):
        env.update(WINEPREFIX=str(work/'wineprefix'),WINEDEBUG='-all',
                   WINEDLLOVERRIDES='mscoree,mshtml=',
                   WINESERVER=WINESERVER, TMPDIR=str(work))
        if 'XBRIDGE_TEST_WINDOW' in os.environ:
            env['XBRIDGE_WINDOW']=os.environ['XBRIDGE_TEST_WINDOW']
        if 'XBRIDGE_TEST_PAINT' in os.environ:
            env['XBRIDGE_PAINT']=os.environ['XBRIDGE_TEST_PAINT']
        if 'XBRIDGE_TEST_RENDER' in os.environ:
            env['XBRIDGE_RENDER']=os.environ['XBRIDGE_TEST_RENDER']
        try:
            sp.run([WINE,'wineboot','--init'],env=env,check=True,timeout=50)
            yield env
        finally:
            sp.run([WINESERVER,'-k'],env=env,timeout=10)
            sp.run([WINESERVER,'-w'],env=env,timeout=20)


def native(env,args,capture=False):
    cmd=[WINE]+[winpath(a) if isinstance(a,Path) else a for a in args]
    r=sp.run(cmd,env=env,stdout=sp.PIPE,stderr=sp.PIPE,timeout=55)
    require(not r.returncode,(args[0].name,r.returncode,r.stderr[-500:],r.stdout[-200:]))
    if r.stderr:
        print(r.stderr.decode(errors='replace').strip()[-400:],flush=True)
    if capture:
        return json.loads(r.stdout.splitlines()[-1])


def main():
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='wine-') as folder:
        work=Path(folder)
        certificates(work)
        with wine_display(work) as env:
            data=work/'offline'
            shutil.copytree(SUITE/'probe',data/'probe')
            (data/'stock').symlink_to(SUITE/'stock')
            native(env,[BIN/'xb-replay.exe',data,'probe'])
            with service(work) as (_,port):
                endpoint=tls(work,port)
                cmd=[BIN/'xb-client.exe',*endpoint]
                first=native(env,[*cmd,'create','Wine Test'],True)
                sid=first['id']
                require(cli(endpoint,'list')[0]['id']==sid,'session missing')
                result=native(env,[*cmd,'attach',sid,'--verify',SUITE/'stock'],True)
                require(result['applied']==35 and result['verified'],result)
                native(env,[*cmd,'terminate',sid,'--epoch','1'],True)
                require(cli(endpoint,'list')==[],'unexpected sessions')
                result.pop('id')
                (BUILD/'wine.json').write_text(json.dumps(result,indent=2)+'\n')
                print('Windows GNU client TLS replay under Wine',result)


if __name__=='__main__':
    main()
