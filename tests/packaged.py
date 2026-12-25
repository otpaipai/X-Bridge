#!/usr/bin/env python3
"""Exercise the two locally built archives, without using target/ executables."""
from pathlib import Path
import argparse
import hashlib
import os
import re
import subprocess as sp
import sys
import tarfile
import tempfile
import zipfile
from capture import ROOT, BUILD
from links import require


def verify(directory):
    entries=(directory/'SHA256SUMS').read_text().splitlines()
    names=set()
    for entry in entries:
        digest,filename=entry.split('  ',1)
        file=(directory/filename).resolve()
        require(file.is_relative_to(directory) and file.is_file(),filename)
        with file.open('rb') as f:
            require(hashlib.file_digest(f,'sha256').hexdigest()==digest,filename)
        names.add(filename)
    return names


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument('--dist',type=Path,default=ROOT/'dist')
    parser.add_argument('--full',action='store_true')
    args=parser.parse_args()
    dist=args.dist.resolve()
    names=verify(dist)
    require(len(names)==2,'expected paired release')
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='archives-') as folder:
        work=Path(folder)
        env=os.environ.copy()
        builds=set()
        for name in names:
            archive=dist/name
            if name.endswith('.zip'):
                with zipfile.ZipFile(archive) as z:
                    for n in z.namelist():
                        require((work/n).resolve().is_relative_to(work),n)
                    z.extractall(work)
                target=work/name.removesuffix('.zip')
                env['XBRIDGE_TEST_WINDOWS']=str(target)
            elif name.endswith('.tar.gz'):
                with tarfile.open(archive) as a:
                    a.extractall(work,filter='data')
                target=work/name.removesuffix('.tar.gz')
                env['XBRIDGE_TEST_LINUX']=str(target)
                for program in ['xb-server','xb-client']:
                    sp.run([target/program,'--version'],check=True,timeout=3,cwd=work)
                sp.run([target/'check-runtime.sh'],check=True,timeout=12,cwd=work)
            else:
                raise ValueError(name)
            listed=verify(target)
            actual={str(p.relative_to(target)) for p in target.rglob('*') if p.is_file()}
            require(actual==listed|{'SHA256SUMS'},'unexpected archive member')
            require(not any(n.endswith(('.key','.pem','.bgra','.cap','.xbr')) for n in actual),'unexpected data')
            last=(target/'BUILD.txt').read_text().splitlines()[-1]
            require(re.fullmatch(r'source sha256 [0-9a-f]{64}',last),'build identifier')
            builds.add(last)
            for doc in (target/'docs').glob('*.md'):
                for link in re.findall(r'\[[^]\n]+\]\(([^)\n]+)\)',doc.read_text()):
                    if not link.startswith(('#','https://')):
                        file=(doc.parent/link.split('#')[0]).resolve()
                        require(file.is_relative_to(target) and file.is_file(),(doc,link))
        require(len(builds)==1,'different source builds')
        require(all(x in env for x in ['XBRIDGE_TEST_LINUX','XBRIDGE_TEST_WINDOWS']),'missing package')
        cases=[('launcher.py',180)]
        if args.full:
            cases.extend([('auxiliary.py',100),('duplex.py',100),('exchange_viewer.py',280),
                          ('slow_link.py',350)])
            if any(name.startswith(('X-Bridge-0.3.','X-Bridge-0.4.','X-Bridge-0.5.','X-Bridge-0.6.')) for name in names):
                cases.extend([('provision.py',100),('window.py',130),('paint_viewer.py',160),
                              ('launcher_profiles.py',140),('wake.py',150),
                              ('files.py',180),('scroll.py',200),('navigation.py',180),
                              ('drag_visible.py',200)])
            if any(name.startswith(('X-Bridge-0.5.','X-Bridge-0.6.')) for name in names):
                cases.extend([('cluster_auth_shadow.py',150),('launcher_auth.py',200)])
        for name,deadline in cases:
            test=[sys.executable, ROOT/'tests'/name]
            if name=='slow_link.py':
                test+=['--rounds','2','--buffered','--defer-check-ms','250']
            if name=='window.py':
                print('package verification window.py (fixed)',flush=True)
                sp.run(test,check=True,env=env,cwd=work,timeout=deadline)
                test+=['--idle-wake','--adaptive']
            if name=='wake.py':
                test+=['--cursor-only','--out',str(work/'wake.json')]
            if name=='files.py':
                # A 4 MiB loopback transfer can finish before the first
                # movement at tick 3. Exercise the full integration payload.
                test+=['--mib','64','--out',str(work/'files.csv')]
            if name=='navigation.py':
                test+=['--batch','--repeats','2']
            if name=='drag_visible.py':
                test+=['--graphics','split','--idle-wake','--adaptive','--period-ms','8',
                       '--warm','1','--seconds','4']
                # Earlier previews of 0.3.0 have no merge option.
                server=Path(env['XBRIDGE_TEST_LINUX'])/'xb-server'
                if '--merge-moves' in sp.check_output([server,'serve','--help'],text=True,timeout=5):
                    test+=['--merge-moves','--require-merge','--body']
            if name=='provision.py':
                test+=['--live']
            print('package verification',name,flush=True)
            sp.run(test,check=True,env=env,cwd=work,timeout=deadline)
        print('packaged Linux server, Xvfb, Windows GUI and checksum checks passed')


if __name__=='__main__':
    main()
