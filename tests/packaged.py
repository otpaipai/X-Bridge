#!/usr/bin/env python3
"""Verify the current release's archives and installed trees. Use versions.py for older releases."""
from pathlib import Path
import argparse
import gzip
import hashlib
import importlib.machinery
import importlib.util
import os
import re
import shutil
import struct
import subprocess as sp
import sys
import tarfile
import tempfile
import zipfile
from capture import ROOT, BUILD
from links import require


def load_module(name, path):
    loader=importlib.machinery.SourceFileLoader(name,str(path))
    spec=importlib.util.spec_from_loader(name,loader)
    mod=importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


def load_deb_module():
    return load_module('xbridge_deb',ROOT/'packaging/deb.py')


def verify_tree(target):
    """Check the exact manifest and local documentation links for each delivered tree."""
    listed=verify(target)
    actual={p.relative_to(target).as_posix() for p in target.rglob('*') if p.is_file()}
    require(actual==listed|{'SHA256SUMS'} and 'SHA256SUMS' not in listed,
            ('manifest membership',target,actual^(listed|{'SHA256SUMS'})))
    require(not any(n.endswith(('.key','.pem','.bgra','.cap','.xbr')) for n in actual),'unexpected data')
    terms=['LICENSE']
    if 'Xvfb' in actual:
        terms.append('xserver/NOTICE')
        require('notices/Xorg-COPYING.txt' in actual,'missing X.Org terms')
        if 'notices/libmd.txt' in actual:
            terms.append('notices/Zig.txt')
    for name in terms:
        source=ROOT/('packaging' if name=='notices/Zig.txt' else '')/name
        require((target/name).read_bytes()==source.read_bytes(),('license mismatch',target,name))
    notices=(target/'notices/cargo.txt').read_text()
    for marker in ('GPL-3.0-only','third_party/fiat/LICENSE','src/polyfill/once_cell/LICENSE-MIT',
                   'LICENSE-UNICODE','src/mpsc/queue.rs','Dmitry Vyukov'):
        require(marker in notices,('missing license notice',target,marker))
    for doc in (target/'docs').glob('*.md'):
        for link in re.findall(r'\[[^\]\n]+\]\(([^)\n]+)\)',doc.read_text()):
            if not link.startswith(('#','https://')):
                file=(doc.parent/link.split('#')[0]).resolve()
                require(file.is_relative_to(target) and file.is_file(),(doc,link))
    lines=(target/'BUILD.txt').read_text().splitlines()
    version=load_deb_module().VERSION
    require(lines and lines[0]==f'X-Bridge {version}',('BUILD version',target,lines[:1]))
    for man in (target/'man/man1').glob('*.1'):
        require(f'"X-Bridge {version}"' in man.read_text().splitlines()[0],
                ('manual version',man))
    require(re.fullmatch(r'source sha256 [0-9a-f]{64}',lines[-1]),'build identifier')
    epochs=[s for s in lines if s.startswith('SOURCE_DATE_EPOCH=')]
    require(len(epochs)==1 and re.fullmatch(r'SOURCE_DATE_EPOCH=[0-9]+',epochs[0]),('epoch',epochs))
    return (lines[-1],int(epochs[0].split('=')[1])),listed


def verify_windows_timestamps(target):
    # e_lfanew points at the PE signature followed by the COFF file header.
    # TimeDateStamp is four bytes into that header, independent of PE32/PE32+.
    for name in ('xb-client.exe','xb-replay.exe','xb-viewer.exe'):
        with (target/name).open('rb') as f:
            f.seek(0x3c)
            f.seek(struct.unpack('<I',f.read(4))[0])
            signature,timestamp=struct.unpack('<4s4xI',f.read(12))
            require(signature==b'PE\0\0' and timestamp==0,('unexpected PE header or timestamp',name,timestamp))


def verify_installation(root,linux):
    opt=root/'opt/xbridge'
    (_,epoch),installed=verify_tree(opt)
    copyright_file=(root/'usr/share/doc/xbridge/copyright').read_bytes()
    for name in ('LICENSE','notices/cargo.txt'):
        require((opt/name).read_bytes() in copyright_file,('missing installed notice',root,name))
    python_helpers={'xb-activate-daemon','xb-sssd-ad','xb-restart-self'}
    helpers={'xb-gateway','xb-user-serve','xb-session-serve','xb-node-serve'}|python_helpers
    portable={p.relative_to(linux).as_posix() for p in linux.rglob('*') if p.is_file()}-{'SHA256SUMS'}
    require(installed==portable|helpers,('installed files',root,installed^(portable|helpers)))
    for name in portable:
        require((opt/name).read_bytes()==(linux/name).read_bytes(),('differs from Linux archive',root,name))
    for name in helpers:
        source=ROOT/'packaging/assets/bin'/(name+'.py' if name in python_helpers else name)
        require((opt/name).read_bytes()==source.read_bytes() and os.access(opt/name,os.X_OK),
                ('installed helper',root,name))
    sp.run([opt/'xb-restart-self','--help'],check=True,stdout=sp.DEVNULL,timeout=5)
    sp.run([opt/'xb-sssd-ad','--help'],check=True,stdout=sp.DEVNULL,timeout=5)
    require(not (root/'etc/sssd').exists(), 'SSSD policy must not be installed by default')
    for role in ('user','node'):
        config=(root/f'etc/xbridge/{role}.env').read_text()
        wrapper=(opt/f'xb-{role}-serve').read_text()
        require('XBRIDGE_PASSWORD_AUTH=pam' in config.splitlines() and
                '--password-auth "${XBRIDGE_PASSWORD_AUTH:-pam}"' in wrapper and
                '--pam-check-devices' in wrapper, ('system PAM defaults',role))
    for name in ('xb-server','xb-client','xb-replay','xb-restart-self'):
        require(os.readlink(root/'usr/bin'/name)==f'/opt/xbridge/{name}',('command symlink',root,name))
    groff=shutil.which('groff')
    for cmd in ('xb-server','xb-client','xb-restart-self','xb-replay'):
        man_gz=root/'usr/share/man/man1'/f'{cmd}.1.gz'
        require(man_gz.is_file() and (man_gz.stat().st_mode & 0o777)==0o644,('man page mode',root,cmd))
        raw_gz=man_gz.read_bytes()
        require(raw_gz[4:8]==b'\0\0\0\0',('non-deterministic man gzip mtime',root,cmd))
        man_bytes=gzip.decompress(raw_gz)
        require(man_bytes==(opt/'man/man1'/f'{cmd}.1').read_bytes(),('man page mismatch',root,cmd))
        require(b'@VERSION@' not in man_bytes,('unsubstituted @VERSION@ in man page',cmd))
        if groff:
            chk=sp.run([groff,'-man','-Tutf8','-ww','-z'],input=man_bytes,capture_output=True,timeout=10)
            require(chk.returncode==0 and not chk.stderr,('groff warning',cmd,chk.stderr.decode('utf-8','replace')))
    units=root/'usr/lib/systemd/system'
    require(not (units/'xbridge-ingress.service').exists(),'static ingress example installed as a unit')
    require((units/'xbridge-session@.service').read_bytes()==(opt/'systemd/xbridge-session@.service').read_bytes(),
            'installed session template differs from the example')
    require((opt/'xb-server').stat().st_mtime==epoch,('installed timestamp',root,epoch))
    sp.run(['sha256sum','--quiet','-c','SHA256SUMS'],cwd=opt,check=True,timeout=15)
    print(f'{root.name}: verified {len(portable)+len(helpers)} installed files, links and epoch {epoch}',flush=True)
    return epoch


def verify_deb_package(dist,work,linux_archive,extracted_linux):
    # Bundled systemd template must not isolate /tmp (breaks multi-user /tmp/.X11-unix & SSH DISPLAY=:N)
    bundled_session=(extracted_linux/'systemd/xbridge-session@.service').read_text()
    require('PrivateTmp=yes' not in bundled_session,'bundled xbridge-session@.service must not set PrivateTmp=yes')

    deb_mod=load_deb_module()
    expected_version=deb_mod.VERSION
    require(deb_mod.DEB_VERSION==f'{expected_version}-1',
            f'expected {expected_version}-1 deb version, got {deb_mod.DEB_VERSION}')
    require(deb_mod.DEB_NAME==f'xbridge_{expected_version}-1_amd64.deb',
            f'expected GitHub-safe deb filename, got {deb_mod.DEB_NAME}')

    tar_version=linux_archive.name.removeprefix('X-Bridge-')
    for suffix in ('-linux-glibc2.28-x64.tar.gz','-ubuntu-26.04-x64.tar.gz'):
        tar_version=tar_version.removesuffix(suffix)
    require(tar_version==expected_version,
            f'expected {expected_version} Linux archive matching Cargo.toml, got {linux_archive.name}')
    candidate_deb=dist/deb_mod.asset_filename_for(f'{tar_version}-1')
    require(candidate_deb.is_file(),f'missing {candidate_deb} in {dist} (refusing to reuse stale package)')

    deb_root=work/'deb-root'
    deb_ctrl=work/'deb-control'
    deb_root.mkdir(parents=True,exist_ok=True)
    deb_ctrl.mkdir(parents=True,exist_ok=True)
    sp.run(['dpkg-deb','-x',str(candidate_deb),str(deb_root)],check=True,timeout=30)
    sp.run(['dpkg-deb','-e',str(candidate_deb),str(deb_ctrl)],check=True,timeout=15)

    verify_installation(deb_root,extracted_linux)

    # P0-4: No PrivateTmp=yes on xbridge-session@.service or user xbridge.service; kept on xbridge-node.service
    deb_session=(deb_root/'usr/lib/systemd/system/xbridge-session@.service').read_text()
    deb_user=(deb_root/'usr/lib/systemd/user/xbridge.service').read_text()
    deb_node=(deb_root/'usr/lib/systemd/system/xbridge-node.service').read_text()
    deb_pam=(deb_root/'usr/lib/systemd/system/xbridge-pam.service').read_text()
    require('PrivateTmp=yes' not in deb_session,'deb xbridge-session@.service must not set PrivateTmp=yes')
    require('PrivateTmp=yes' not in deb_user,'deb user xbridge.service must not set PrivateTmp=yes')
    require('PrivateTmp=yes' in deb_node,'deb xbridge-node.service should retain PrivateTmp=yes')
    require('-/run/faillock' in deb_node,'deb xbridge-node.service missing -/run/faillock in ReadWritePaths')

    # P1-3: True PAM privilege separation via xbridge-pam.service
    require('SupplementaryGroups=shadow' not in deb_node,
            'xbridge-node.service must not hold SupplementaryGroups=shadow')
    require('XB_PAM_SOCKET=/run/xbridge-pam/pam.sock' in deb_node,
            'xbridge-node.service must set XB_PAM_SOCKET=/run/xbridge-pam/pam.sock')
    require('xb-pam-auth --daemon-socket /run/xbridge-pam/pam.sock --allowed-uid xbridge-node' in deb_pam,
            'xbridge-pam.service missing expected ExecStart flags')
    require('RuntimeDirectory=xbridge-pam' in deb_pam,'xbridge-pam.service missing RuntimeDirectory=xbridge-pam')
    require('NoNewPrivileges=yes' in deb_pam,'xbridge-pam.service missing NoNewPrivileges=yes')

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
    require('xbridge-pam.service' in postinst,'postinst must enable/start/restart xbridge-pam.service')
    require('xbridge-pam.service' in prerm,'prerm must stop xbridge-pam.service on remove')
    require('deconfigure' in prerm and 'upgrade' not in prerm,
            'prerm must only stop services on remove/deconfigure, never on upgrade')

    for script in ('postinst','prerm','postrm'):
        sp.run(['sh','-n',str(deb_ctrl/script)],check=True,timeout=5)
    for helper in ('xb-gateway','xb-user-serve','xb-session-serve','xb-node-serve'):
        sp.run(['bash','-n',str(deb_root/'opt/xbridge'/helper)],check=True,timeout=5)
    sp.run([sys.executable,'-B','-m','py_compile',str(deb_root/'opt/xbridge/xb-activate-daemon')],check=True,timeout=5)

    # P0-1, P1-2, P0-4 & #02: xb-gateway mismatch guard & Python 3.6-compatible xb-activate-daemon
    gateway_txt=(deb_root/'opt/xbridge/xb-gateway').read_text()
    require('version mismatch' in gateway_txt and 'refusing to spawn a duplicate daemon' in gateway_txt,
            'xb-gateway must abort instead of spawning duplicate daemon on version mismatch')

    activate_path=deb_root/'opt/xbridge/xb-activate-daemon'
    activate_txt=activate_path.read_text()
    require('ThreadPoolExecutor(max_workers=8)' in activate_txt,
            'xb-activate-daemon must use ThreadPoolExecutor(max_workers=8)')
    require('0o2750' in activate_txt,'xb-activate-daemon must chmod 0o2750 user auth dir')
    require('from typing import Optional, Tuple' in activate_txt and 'isascii()' not in activate_txt,
            'xb-activate-daemon must remain Python 3.6 compatible')
    require('capture_output=' not in activate_txt and 'text=True' not in activate_txt,
            'xb-activate-daemon must not use Python 3.7+ subprocess kwargs')
    activate_mod=load_module('xb_activate_daemon',activate_path)
    uid_ok,err_ok=activate_mod.validate_target_uid('100005')
    require(uid_ok==100005 and err_ok==b'','xb-activate-daemon must allow enterprise UID 100005')
    for bad_uid in ('0','999','65534','4294967295','²','١٠٠٠','abc',''):
        bad_res,_=activate_mod.validate_target_uid(bad_uid)
        require(bad_res is None,f'xb-activate-daemon must reject UID {bad_uid!r}')

    # #03: Verify node.env DLP examples source cleanly under bash strict mode
    node_env_txt=(deb_root/'etc/xbridge/node.env').read_text()
    env_examples=[
        ln.lstrip('#').strip()
        for ln in node_env_txt.splitlines()
        if re.match(r'^#\s+XBRIDGE_(NODE|SESSION)_EXTRA_ARGS=',ln)
    ]
    require(len(env_examples)==2,f'expected 2 DLP examples in node.env, got {env_examples!r}')
    for snippet,var_name,expected in (
        (env_examples[0],'XBRIDGE_NODE_EXTRA_ARGS',
         ['--clipboard-policy','c2s-only','--file-policy','upload-only','--audit-log','/var/lib/xbridge-node/audit.jsonl']),
        (env_examples[1],'XBRIDGE_SESSION_EXTRA_ARGS',
         ['--clipboard-policy','c2s-only','--file-policy','upload-only']),
    ):
        probe=(f'set -euo pipefail\n{snippet}\nEXTRA=()\n'
               f'read -r -a EXTRA <<<"${{{var_name}}}"\nprintf "%s\\n" "${{EXTRA[@]}}"\n')
        got=sp.run(['bash','-c',probe],stdout=sp.PIPE,stderr=sp.PIPE,universal_newlines=True,check=True).stdout.splitlines()
        require(got==expected,(var_name,got,expected))

    # Verify internal DEBIAN/control Version matches release `<ver>-1`.
    deb_meta_ver=sp.check_output(['dpkg-deb','-f',str(candidate_deb),'Version'],text=True,timeout=15).strip()
    require(deb_meta_ver==f'{tar_version}-1',
            f'expected control Version {tar_version}-1, got {deb_meta_ver}')
    # P0-6 & P1-14: Complete headless Xvfb & Mesa llvmpipe runtime dependencies
    control_txt=(deb_ctrl/'control').read_text()
    depends_line=next((ln for ln in control_txt.splitlines() if ln.startswith('Depends:')),'')
    for required_pkg in ('libxfont2','libgl1','libglx-mesa0','libgl1-mesa-dri',
                         'libpixman-1-0','libxau6','libxdmcp6',
                         'libfreetype6','libfontenc1','libzstd1','libbz2-1.0',
                         'libpng16-16t64','libbrotli1','libpam0g','passwd','adduser',
                         'openssh-client','x11-xkb-utils','x11-xserver-utils','xauth',
                         'xkb-data','xfonts-base'):
        require(re.search(rf'\b{re.escape(required_pkg)}\b',depends_line) is not None,
                f'missing {required_pkg} in DEBIAN/control Depends')
    require('libc6 (>= 2.28)' in depends_line,'DEBIAN/control must depend on libc6 (>= 2.28)')
    for desktop_pkg in ('xfce4-session','xfwm4','xfce4-panel','xfdesktop4','thunar'):
        require(re.search(rf'\b{re.escape(desktop_pkg)}\b',depends_line) is None,
                f'{desktop_pkg} must be a Recommends, not a hard Depends')
    recommends_line=next((ln for ln in control_txt.splitlines() if ln.startswith('Recommends:')),'')
    for recommended in ('xfce4-session','xfwm4','xfce4-panel','xfce4-terminal','thunar',
                        'xfdesktop4','xterm','fcitx5','fcitx5-chinese-addons','fonts-noto-cjk'):
        require(re.search(rf'\b{re.escape(recommended)}\b',recommends_line) is not None,
                f'missing {recommended} in DEBIAN/control Recommends')
    xvfb_needed=deb_mod.xvfb_needed(deb_root/'opt/xbridge/Xvfb')
    uses_libcrypto=any(n.startswith('libcrypto.so.3') for n in xvfb_needed)
    require(('libssl3t64 | libssl3' in depends_line)==uses_libcrypto,
            'libssl may be a dependency only when Xvfb links libcrypto.so.3')
    if deb_mod.COMPAT_TAR.name==linux_archive.name or linux_archive.name.endswith('glibc2.28-x64.tar.gz'):
        require(not any(n.startswith(('libmd.so','libcrypto.so')) for n in xvfb_needed),
                f'compat Xvfb must not need libmd/libcrypto: {xvfb_needed}')

    verify_rpm_package(dist,work,linux_archive,extracted_linux)

    # P1-15 & P1-16: PAM pam_nologin.so and non-colliding user.env default port
    for pam_file in ('xbridge','xbridge-session'):
        pam_txt=(deb_root/'etc/pam.d'/pam_file).read_text()
        require('account required pam_nologin.so' in pam_txt,f'missing pam_nologin.so in /etc/pam.d/{pam_file}')
    user_env=(deb_root/'etc/xbridge/user.env').read_text()
    require('XBRIDGE_LISTEN=127.0.0.1:14501' in user_env,'user.env should default to 127.0.0.1:14501')


def verify_rpm_package(dist,work,linux_archive,extracted_linux):
    """Validate the dist/ .rpm and verify deterministic rebuild (never silently reuse stale output)."""
    rpm_mod=load_module('xbridge_rpm',ROOT/'packaging/rpm.py')
    candidate=dist/rpm_mod.RPM_NAME
    require(candidate.is_file(),f'missing {candidate} in {dist} (refusing to reuse stale package)')
    root=work/'rpm-root'
    epoch=rpm_mod.verify_rpm(candidate,extract_to=root)
    require(verify_installation(root,extracted_linux)==epoch,'RPM build time differs from BUILD.txt')
    for name in ('xbridge','xbridge-session'):
        text=(root/'etc/pam.d'/name).read_text()
        rules=[' '.join(line.split()) for line in text.splitlines() if line and not line.startswith('#')]
        expected=['account required pam_nologin.so', 'account include password-auth']
        expected=(['auth substack password-auth'] + expected if name=='xbridge'
                  else expected + ['session include system-auth'])
        require(rules==expected, f'unexpected remote PAM rules in {name}: {rules}')
    rebuilt=rpm_mod.build_rpm(linux_tar=linux_archive,out_dir=work/'rebuilt-rpm',epoch=epoch)
    require(candidate.read_bytes()==rebuilt.read_bytes(),'.rpm differs from its deterministic rebuild')
    require(rpm_mod.RPM_NAME=='xbridge-'+rpm_mod.deb.VERSION+'-1.el8.x86_64.rpm','unexpected .rpm name')
    require(rpm_mod.VERSION==rpm_mod.deb.VERSION,'unexpected internal .rpm VERSION')
    data=candidate.read_bytes()
    require(data[:4]==bytes.fromhex('edabeedb'),'.rpm lead magic')
    _,_,end=rpm_mod.parse_header(data,96,rpm_mod.REGION_SIG)
    tags,_,_=rpm_mod.parse_header(data,end+(-end % 8),rpm_mod.REGION_IMMUTABLE)
    require(tags[rpm_mod.TAG['RELEASE']]==rpm_mod.RELEASE,'unexpected RPM release in header')
    require('GPL-3.0-only' in tags[rpm_mod.TAG['LICENSE']].split(' AND '),'missing RPM public license')
    system_rpm=shutil.which('rpm')
    if system_rpm:
        sp.run([system_rpm,'--nosignature','-qpl',str(candidate)],check=True,capture_output=True,timeout=30)
        sp.run([system_rpm,'-K','--nosignature',str(candidate)],check=True,capture_output=True,timeout=30)


EL7_ALLOWED_NEEDED={
    'libc.so.6','libm.so.6','libpthread.so.0','libdl.so.2','ld-linux-x86-64.so.2',
    'libpixman-1.so.0','libxkbfile.so.1','libXfont2.so.2','libxshmfence.so.1',
    'libXau.so.6','libXdmcp.so.6','libdrm.so.2','libGL.so.1',
}


def verify_el7_binaries(target):
    deb_mod=load_deb_module()
    for name in ('Xvfb','xb-server','xb-client','xb-pam-auth','xb-replay'):
        path=target/name
        out=sp.check_output(['readelf','--version-info',str(path)],text=True,timeout=30)
        versions=re.findall(r'Name: GLIBC_([0-9.]+)',out)
        require(versions,f'{name}: no GLIBC version info')
        newest=max(versions,key=lambda v:tuple(int(x) for x in v.split('.')))
        require(tuple(int(x) for x in newest.split('.'))<=(2,17),f'EL7 {name} needs GLIBC_{newest}')
        needed=set(deb_mod.xvfb_needed(path))
        extra=needed-EL7_ALLOWED_NEEDED
        require(not extra,f'EL7 {name} has non-EL7.9 NEEDED libraries: {sorted(extra)}')


def verify_el7_rpm_package(dist,work,el7_archive,extracted_el7):
    """Validate the dedicated RHEL 7.9 .el7_9.x86_64.rpm and verify deterministic rebuild."""
    rpm_mod=load_module('xbridge_rpm',ROOT/'packaging/rpm.py')
    candidate=dist/rpm_mod.RPM_NAME_EL7
    require(candidate.is_file(),f'missing {candidate} in {dist} (refusing to reuse stale package)')
    root=work/'rpm-el7-root'
    epoch=rpm_mod.verify_rpm(candidate,extract_to=root)
    require(verify_installation(root,extracted_el7)==epoch,'EL7 RPM build time differs from BUILD.txt')
    require(not (root/'usr/lib/systemd/user/xbridge.service').exists(),
            'EL7 RPM must not ship systemd --user unit')
    for unit_name in ('xbridge-node.service','xbridge-pam.service','xbridge-session@.service'):
        text=(root/'usr/lib/systemd/system'/unit_name).read_text(encoding='utf-8')
        for bad in ('StateDirectory','ProtectSystem=strict','ReadWritePaths'):
            require(bad not in text,f'EL7 {unit_name} must not contain {bad}')
    for name in ('xbridge','xbridge-session'):
        text=(root/'etc/pam.d'/name).read_text()
        rules=[' '.join(line.split()) for line in text.splitlines() if line and not line.startswith('#')]
        expected=['account required pam_nologin.so', 'account include password-auth']
        expected=(['auth substack password-auth'] + expected if name=='xbridge'
                  else expected + ['session include system-auth'])
        require(rules==expected, f'unexpected remote PAM rules in EL7 {name}: {rules}')
    rebuilt=rpm_mod.build_rpm(linux_tar=el7_archive,out_dir=work/'rebuilt-rpm-el7',epoch=epoch,el7=True)
    require(candidate.read_bytes()==rebuilt.read_bytes(),'.el7_9.rpm differs from its deterministic rebuild')
    require(rpm_mod.RPM_NAME_EL7=='xbridge-'+rpm_mod.deb.VERSION+'-1.el7_9.x86_64.rpm',
            'unexpected .el7_9.rpm name')
    data=candidate.read_bytes()
    _,_,end=rpm_mod.parse_header(data,96,rpm_mod.REGION_SIG)
    tags,_raw,_=rpm_mod.parse_header(data,end+(-end % 8),rpm_mod.REGION_IMMUTABLE)
    require(tags[rpm_mod.TAG['RELEASE']]==rpm_mod.RELEASE_EL7,'unexpected EL7 RPM release in header')
    require(rpm_mod.TAG['RECOMMENDNAME'] not in tags,'EL7 RPM must omit Recommends')
    system_rpm=shutil.which('rpm')
    if system_rpm:
        sp.run([system_rpm,'--nosignature','-qpl',str(candidate)],check=True,capture_output=True,timeout=30)
        sp.run([system_rpm,'-K','--nosignature',str(candidate)],check=True,capture_output=True,timeout=30)


def verify(directory):
    entries=(directory/'SHA256SUMS').read_text().splitlines()
    names=set()
    for entry in entries:
        digest,filename=entry.split('  ',1)
        file=(directory/filename).resolve()
        require(file.is_relative_to(directory) and file.is_file(),filename)
        with file.open('rb') as f:
            require(hashlib.file_digest(f,'sha256').hexdigest()==digest,filename)
        require(filename not in names,('duplicate checksum entry',filename))
        names.add(filename)
    return names


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument('--dist',type=Path,default=ROOT/'dist')
    parser.add_argument('--full',action='store_true')
    parser.add_argument('--native',action='store_true',
                        help='test the two native development archives with disposable system packages')
    args=parser.parse_args()
    dist=args.dist.resolve()
    names=verify(dist)
    deb=load_deb_module()
    rpm=load_module('xbridge_rpm',ROOT/'packaging/rpm.py')
    expected={(deb.LINUX_TAR if args.native else deb.COMPAT_TAR).name,
              f'X-Bridge-{deb.VERSION}-windows-x64.zip'}
    if not args.native:
        expected.add(deb.EL7_TAR.name)
    packages=set() if args.native else {deb.DEB_NAME,rpm.RPM_NAME,rpm.RPM_NAME_EL7}
    require(names==expected|packages,('unexpected release manifest',names,expected|packages))
    names=expected
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='archives-') as folder:
        work=Path(folder)
        env=os.environ.copy()
        builds=set()
        linux_archive=None
        linux_target=None
        el7_archive=None
        el7_target=None
        for name in sorted(names):
            archive=dist/name
            if name.endswith('.zip'):
                with zipfile.ZipFile(archive) as z:
                    for n in z.namelist():
                        require((work/n).resolve().is_relative_to(work),n)
                    z.extractall(work)
                target=work/name.removesuffix('.zip')
                verify_windows_timestamps(target)
                env['XBRIDGE_TEST_WINDOWS']=str(target)
            elif name.endswith('.tar.gz'):
                with tarfile.open(archive) as a:
                    a.extractall(work,filter='data')
                target=work/name.removesuffix('.tar.gz')
                if name==deb.EL7_TAR.name:
                    el7_archive=archive
                    el7_target=target
                    verify_el7_binaries(target)
                else:
                    linux_archive=archive
                    linux_target=target
                    env['XBRIDGE_TEST_LINUX']=str(target)
                for program in ['xb-server','xb-client']:
                    version=sp.check_output([target/program,'--version'],text=True,timeout=3,cwd=work)
                    require(version.strip()==f'{program} {deb.VERSION}',('binary version mismatch',version))
                sp.run([target/'check-runtime.sh'],check=True,timeout=12,cwd=work)
            else:
                raise ValueError(name)
            build,_=verify_tree(target)
            builds.add(build)
        require(len(builds)==1,'different source builds')
        require(all(x in env for x in ['XBRIDGE_TEST_LINUX','XBRIDGE_TEST_WINDOWS']),'missing package')
        if args.native:
            # A native build is a development pair. Build both system test
            # fixtures from that exact tarball, never from existing dist/ files.
            dist=work/'native-packages'
            _,epoch=next(iter(builds))
            deb.build_deb(linux_tar=linux_archive,out_dir=dist,compat=False,source_date_epoch=epoch)
            rpm.build_rpm(linux_tar=linux_archive,out_dir=dist,compat=False,epoch=epoch)
        verify_deb_package(dist,work,linux_archive,linux_target)
        if not args.native:
            verify_el7_rpm_package(dist,work,el7_archive,el7_target)
        cases=[('launcher.py',180)]
        if args.full:
            cases.extend([('auxiliary.py',100),('duplex.py',100),('exchange_viewer.py',280),
                          ('slow_link.py',350),('provision.py',100),('window.py',130),
                          ('paint_viewer.py',160),('launcher_profiles.py',140),('wake.py',150),
                          ('files.py',180),('scroll.py',200),('navigation.py',180),
                          ('drag_visible.py',200),('cluster_auth_shadow.py',150),('launcher_auth.py',200)])
        for name,deadline in cases:
            test=[sys.executable, ROOT/'tests'/name]
            if name=='slow_link.py':
                test+=['--rounds','2','--buffered','--defer-check-ms','250']
            if name=='window.py':
                print('package verification window.py (fixed)',flush=True)
                sp.run(test,check=True,env=env,cwd=work,timeout=deadline)
                test+=['--idle-wake']
            if name=='wake.py':
                test+=['--cursor-only','--out',str(work/'wake.json')]
            if name=='files.py':
                # A 4 MiB loopback transfer can finish before the first
                # movement at tick 3. Exercise the full integration payload.
                test+=['--mib','64','--out',str(work/'files.csv')]
            if name=='navigation.py':
                test+=['--batch','--repeats','2']
            if name=='drag_visible.py':
                test+=['--graphics','split','--idle-wake','--period-ms','8',
                       '--warm','1','--seconds','4']
                # Earlier previews of 0.3.0 have no merge option.
                server=Path(env['XBRIDGE_TEST_LINUX'])/'xb-server'
                if '--merge-moves' in sp.check_output([server,'serve','--help'],text=True,timeout=5):
                    test+=['--merge-moves','--require-merge','--body']
            if name=='provision.py':
                test+=['--live']
            print('package verification',name,flush=True)
            sp.run(test,check=True,env=env,cwd=work,timeout=deadline)
        if el7_target is not None:
            el7_env=dict(env,XBRIDGE_TEST_LINUX=str(el7_target))
            print('package verification launcher.py (rhel7.9 glibc 2.17)',flush=True)
            sp.run([sys.executable,ROOT/'tests/launcher.py'],check=True,env=el7_env,cwd=work,timeout=180)
        print('packaged Linux server, Xvfb, Windows GUI and checksum checks passed')


if __name__=='__main__':
    main()
