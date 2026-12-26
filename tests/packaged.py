#!/usr/bin/env python3
"""Exercise the two locally built archives, without using target/ executables."""
from pathlib import Path
import argparse
import hashlib
import importlib.util
import os
import re
import subprocess as sp
import sys
import tarfile
import tempfile
import zipfile
from capture import ROOT, BUILD
from links import require


def load_deb_module():
    spec=importlib.util.spec_from_file_location('xbridge_deb',ROOT/'packaging/deb.py')
    mod=importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def verify_deb_package(dist,work,linux_archive,extracted_linux):
    # Bundled systemd template must not isolate /tmp (breaks multi-user /tmp/.X11-unix & SSH DISPLAY=:N)
    bundled_session=(extracted_linux/'systemd/xbridge-session@.service').read_text()
    require('PrivateTmp=yes' not in bundled_session,'bundled xbridge-session@.service must not set PrivateTmp=yes')

    deb_mod=load_deb_module()
    require(deb_mod.DEFAULT_DEB_VERSION=='0.7.0~preview-1','expected 0.7.0~preview-1 default deb version')

    tar_version=linux_archive.name.removeprefix('X-Bridge-').removesuffix('-preview-ubuntu-26.04-x64.tar.gz')
    candidate_deb=dist/f'xbridge_{tar_version}~preview-1_amd64.deb'
    if not candidate_deb.is_file():
        candidate_deb=deb_mod.build_deb(
            rebuild_tar=False,
            linux_tar=linux_archive,
            out_dir=work/'built-deb',
            deb_version=f'{tar_version}~preview-1',
        )

    deb_root=work/'deb-root'
    deb_ctrl=work/'deb-control'
    deb_root.mkdir(parents=True,exist_ok=True)
    deb_ctrl.mkdir(parents=True,exist_ok=True)
    sp.run(['dpkg-deb','-x',str(candidate_deb),str(deb_root)],check=True,timeout=30)
    sp.run(['dpkg-deb','-e',str(candidate_deb),str(deb_ctrl)],check=True,timeout=15)

    # P0-4: No PrivateTmp=yes on xbridge-session@.service or user xbridge.service; kept on xbridge-node.service
    deb_session=(deb_root/'usr/lib/systemd/system/xbridge-session@.service').read_text()
    deb_user=(deb_root/'usr/lib/systemd/user/xbridge.service').read_text()
    deb_node=(deb_root/'usr/lib/systemd/system/xbridge-node.service').read_text()
    require('PrivateTmp=yes' not in deb_session,'deb xbridge-session@.service must not set PrivateTmp=yes')
    require('PrivateTmp=yes' not in deb_user,'deb user xbridge.service must not set PrivateTmp=yes')
    require('PrivateTmp=yes' in deb_node,'deb xbridge-node.service should retain PrivateTmp=yes')
    require('-/run/faillock' in deb_node,'deb xbridge-node.service missing -/run/faillock in ReadWritePaths')

    # P0-5 & P1-16: postinst must not mutate /etc/xbridge/node.env via sed -i or restart active xbridge-session@*
    postinst=(deb_ctrl/'postinst').read_text()
    prerm=(deb_ctrl/'prerm').read_text()
    require('sed -i' not in postinst and '/etc/xbridge/node.env' not in postinst,
            'postinst must not mutate conffile /etc/xbridge/node.env')
    for line in postinst.splitlines():
        stripped=line.strip()
        if not stripped.startswith('#'):
            require(not ('restart' in stripped and 'xbridge-session@' in stripped),
                    f'postinst must not restart running xbridge-session@ units: {stripped}')
    require('preserved running user session daemon(s)' in postinst,
            'postinst missing zero-downtime upgrade preservation notice')
    require('deconfigure' in prerm and 'upgrade' not in prerm,
            'prerm must only stop services on remove/deconfigure, never on upgrade')

    for script in ('postinst','prerm','postrm'):
        sp.run(['sh','-n',str(deb_ctrl/script)],check=True,timeout=5)
    for helper in ('xb-gateway','xb-user-serve','xb-session-serve','xb-node-serve'):
        sp.run(['bash','-n',str(deb_root/'opt/xbridge'/helper)],check=True,timeout=5)

    # P0-6: Complete headless Xvfb & Mesa llvmpipe runtime dependencies
    control_txt=(deb_ctrl/'control').read_text()
    depends_line=next((ln for ln in control_txt.splitlines() if ln.startswith('Depends:')),'')
    for required_pkg in ('libxfont2','libgl1','libglx-mesa0','libgl1-mesa-dri',
                         'libpixman-1-0','libxau6','libxdmcp6','libssl3t64'):
        require(re.search(rf'\b{re.escape(required_pkg)}\b',depends_line) is not None,
                f'missing {required_pkg} in DEBIAN/control Depends')

    # P1-15 & P1-16: PAM pam_nologin.so and non-colliding user.env default port
    for pam_file in ('xbridge','xbridge-session'):
        pam_txt=(deb_root/'etc/pam.d'/pam_file).read_text()
        require('account required pam_nologin.so' in pam_txt,f'missing pam_nologin.so in /etc/pam.d/{pam_file}')
    user_env=(deb_root/'etc/xbridge/user.env').read_text()
    require('XBRIDGE_LISTEN=127.0.0.1:14501' in user_env,'user.env should default to 127.0.0.1:14501')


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
        linux_archive=None
        linux_target=None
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
                linux_archive=archive
                linux_target=target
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
        verify_deb_package(dist,work,linux_archive,linux_target)
        cases=[('launcher.py',180)]
        if args.full:
            cases.extend([('auxiliary.py',100),('duplex.py',100),('exchange_viewer.py',280),
                          ('slow_link.py',350)])
            if any(name.startswith(('X-Bridge-0.3.','X-Bridge-0.4.','X-Bridge-0.5.','X-Bridge-0.6.','X-Bridge-0.7.')) for name in names):
                cases.extend([('provision.py',100),('window.py',130),('paint_viewer.py',160),
                              ('launcher_profiles.py',140),('wake.py',150),
                              ('files.py',180),('scroll.py',200),('navigation.py',180),
                              ('drag_visible.py',200)])
            if any(name.startswith(('X-Bridge-0.5.','X-Bridge-0.6.','X-Bridge-0.7.')) for name in names):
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
