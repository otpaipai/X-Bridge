#!/usr/bin/env python3
"""Build preview bundles from explicit inputs, never from a whole build tree."""
import gzip
import hashlib
import io
import json
import os
import posixpath
import argparse
import re
from pathlib import Path
import subprocess as sp
import tarfile
import time
import tomllib
import zipfile

ROOT=Path(__file__).resolve().parents[1]
OUT=ROOT/'dist'
TARGET=ROOT/'build/package-target'
WIN='x86_64-pc-windows-gnu'
LINUX='x86_64-unknown-linux-gnu'
DEFAULT_VERSION='1.1.2'
COMPAT_BIN=ROOT/'build/compat/bin'
EL7_COMPAT_BIN=ROOT/'build/compat-el7/bin'
LINUX_COMPAT_SUFFIX='-linux-glibc2.28-x64'
LINUX_EL7_SUFFIX='-linux-rhel7.9-x64'
LINUX_LEGACY_SUFFIX='-ubuntu-26.04-x64'


def _resolve_version():
    raw=tomllib.loads((ROOT/'Cargo.toml').read_text())['workspace']['package']['version']
    parts=tuple(int(p) for p in raw.split('.')[:3] if p.isdigit())
    return DEFAULT_VERSION if parts<(0,9,0) else raw


VERSION=_resolve_version()
PREFIX=f'X-Bridge-{VERSION}-preview'
APACHE=Path('/usr/share/common-licenses/Apache-2.0')


def sha(data):
    return hashlib.sha256(data).hexdigest()


def command(*args):
    return sp.check_output(args,cwd=ROOT,text=True).strip()


def documentation(entries):
    """Keep links between bundled documents and remove source-only links."""
    docs=('docs/deployment.md','docs/protocol.md','docs/architecture.md')
    for path in docs:
        def link(m):
            label,target=m.groups()
            if target.startswith(('https://','#')):
                return m.group(0)
            target=target.replace('../packaging/systemd/','../systemd/')
            dest=posixpath.normpath(posixpath.join('docs',target.split('#')[0]))
            if dest in docs or dest in entries:
                return f'[{label}]({target})'
            return label
        body=(ROOT/path).read_text()
        if path=='docs/deployment.md':
            body=body.replace('示例假定当前路径为源码根目录。','以下 Linux 命令在解压后的 Linux 目录中执行。')
            body=body.replace('使用源码时先构建程序。','首先检查解压目录中的程序。')
            body=body.replace('make all\n','./check-runtime.sh\n')
            body=body.replace('target/release/','./').replace('$PWD/build/xserver/probe/Xvfb','$PWD/Xvfb')
            body=body.replace('首次试跑可直接执行 `make desktop`','在源码仓库内首次试跑可执行 `make desktop`')
            body=body.replace('[构建](../README.md) · [接入记录](benchmarks/p2.md) · [交互验证](benchmarks/p8.md)',
                              '[包内说明](../README.txt) · [架构](architecture.md)')
        entries[path]=re.sub(r'\[([^]\n]+)\]\(([^)\n]+)\)',link,body).encode()


def crate_notices(pkg):
    """Include nested license files and attributions missing from crate-level texts."""
    src=Path(pkg['manifest_path']).parent
    licenses=('copying','license','licence','unlicense')
    texts={}
    credits=set()
    for p in sorted(src.rglob('*')):
        if not p.is_file():
            continue
        if p.name.lower().startswith(licenses+('notice','copyright')):
            texts[p.relative_to(src).as_posix()]=p.read_text(encoding='utf-8').strip()
        elif p.suffix.lower() in {'.rs','.c','.h','.s','.pl'}:
            with p.open('rb') as f:
                header=f.read(8192).decode('utf-8',errors='replace')
            for line in header.split('\n')[:-1]:
                line=line.lstrip(' \t/*!#;')
                if re.match(r'(?i)copyright\s+(?!notice\b)',line):
                    credits.add(line)
    if not any(Path(name).name.lower().startswith(licenses) for name in texts):
        if 'Apache-2.0' not in (pkg['license'] or '').split(' OR '):
            raise ValueError('Missing license text for '+pkg['name'])
        texts[APACHE.name]=APACHE.read_text(encoding='utf-8').strip()

    # The queue carries a separate BSD-2-Clause notice only in its source.
    if pkg['name']=='futures-channel':
        queue='src/mpsc/queue.rs'
        header,sep,_=(src/queue).read_text(encoding='utf-8').partition('*/')
        if not sep or 'Dmitry Vyukov' not in header or 'Redistribution' not in header:
            raise ValueError('Review futures-channel queue attribution')
        texts[queue]=header+sep
    return texts,sorted(credits)


def notices(platform):
    meta=json.loads(command('cargo','metadata','--format-version','1','--locked','--offline',
                            '--filter-platform',platform))
    output=['X-Bridge third-party packages',
            'Includes build-time and optional workspace packages for this target.',
            'License declarations come from the locked Cargo manifests.',
            'Packages with no standalone license file here use the Apache-2.0 option.',
            'X-Bridge itself is available under AGPL-3.0-only or a separate written',
            'commercial agreement. See LICENSE and COMMERCIAL.md at the package root.',
            'Third-party materials retain their original terms.']
    texts={}
    for pkg in sorted(meta['packages'],key=lambda p:(p['name'],p['version'])):
        if not pkg['source']:
            continue
        title=pkg['name']+' '+pkg['version']
        files,credits=crate_notices(pkg)
        refs=[]
        for name,data in files.items():
            if data not in texts:
                texts[data]=len(texts)+1
            refs.append(f'{name} [{texts[data]}]')
        output.append(f"\n{title}  {pkg['license']}  {', '.join(refs)}")
        output.append(f"https://crates.io/crates/{pkg['name']}/{pkg['version']}")
        output.extend(credits)
    for text,n in texts.items():
        output.extend([f'\n===== [{n}] =====\n',text])
    return ('\n'.join(output)+'\n').encode()


def files(platform,bin_dir=None,win_dir=None,*,epoch,el7=False):
    """bin_dir selects the glibc 2.28 (or glibc 2.17 with el7=True) compat binaries."""
    windows=platform==WIN
    suffix='.exe' if windows else ''
    release=(Path(win_dir) if win_dir is not None else TARGET/platform/'release') if windows else TARGET/'release'
    if bin_dir is not None and not windows:
        release=Path(bin_dir)
    programs=['xb-client','xb-replay','xb-viewer'] if windows else ['xb-client','xb-replay','xb-server','xb-pam-auth']
    entries={p+suffix:(release/(p+suffix)).read_bytes() for p in programs}
    compat=bin_dir is not None and not windows
    if not windows:
        entries['Xvfb']=((release/'Xvfb') if compat else ROOT/'build/xserver/probe/Xvfb').read_bytes()
    for name,data in entries.items():
        if Path.home().as_posix().encode() in data:
            raise ValueError('Build paths leaked into '+name)
        if not data.startswith(b'MZ' if windows else b'\x7fELF'):
            raise ValueError('Unexpected binary '+name)
    sysroot=Path(command('rustc','--print','sysroot'))
    entries['notices/Rust-library.html']=(sysroot/'share/doc/rust/COPYRIGHT-library.html').read_bytes()
    entries['notices/cargo.txt']=notices(platform)
    entries['notices/Cargo.lock']=(ROOT/'Cargo.lock').read_bytes()
    for name in ('LICENSE','COMMERCIAL.md'):
        entries[name]=(ROOT/name).read_bytes()
    entries['README.txt']=(ROOT/'packaging'/('windows.txt' if windows else 'linux.txt')).read_bytes()
    if windows:
        for component in ('mingw-w64-common','gcc-mingw-w64-x86-64'):
            entries[f'notices/{component}.txt']=Path('/usr/share/doc',component,'copyright').read_bytes()
    else:
        entries['check-runtime.sh']=(ROOT/'packaging/check-runtime.sh').read_bytes()
        if compat:
            notices_dir=release.parent/'notices'
            entries['notices/Xorg-COPYING.txt']=(notices_dir/'Xorg.txt').read_bytes()
            # Xvfb statically links libmd's SHA-1 in the probe-compat build.
            entries['notices/libmd.txt']=(notices_dir/'libmd.txt').read_bytes()
            entries['notices/Zig.txt']=(ROOT/'packaging/notices/Zig.txt').read_bytes()
        else:
            entries['notices/Xorg-COPYING.txt']=(ROOT/'build/xserver/stock/src/COPYING').read_bytes()
        entries['notices/Xorg-Ubuntu.txt']=Path('/usr/share/doc/xorg-server-source/copyright').read_bytes()
        for name in ('NOTICE','hooks.patch','xb_abi_limits.h','xb_capture.c','xb_capture.h','build.sh'):
            entries['xserver/'+name]=(ROOT/'xserver'/name).read_bytes()
        systemd_dir='el7' if el7 else 'system'
        for name in ('xbridge-ingress.service','xbridge-session@.service'):
            entries['systemd/'+name]=(ROOT/'packaging/assets/systemd'/systemd_dir/name).read_bytes()
        for name in ('xb-server','xb-client','xb-restart-self','xb-replay'):
            raw=(ROOT/'packaging/assets/man'/f'{name}.1').read_text(encoding='utf-8')
            entries[f'man/man1/{name}.1']=raw.replace('@VERSION@',f'{VERSION}-preview').encode('utf-8')
    documentation(entries)
    sources=[ROOT/'Cargo.toml',ROOT/'Cargo.lock']
    for base in ['client','server','crates','xserver']:
        sources.extend(p for p in (ROOT/base).rglob('*') if p.is_file())
    fingerprint=sha(''.join(f'{sha(p.read_bytes())}  {p.relative_to(ROOT)}\n'
                            for p in sorted(sources)).encode())
    target=platform+(' glibc-2.17-rhel7.9' if (compat and el7) else (' glibc-2.28-compat' if compat else ''))
    entries['BUILD.txt']=(f'X-Bridge {VERSION} preview\n{target}\n'+command('rustc','--version')+
                          '\n'+command('cargo','--version')+f'\nSOURCE_DATE_EPOCH={epoch}\nsource sha256 '+fingerprint+'\n').encode()
    entries['SHA256SUMS']=''.join(f'{sha(entries[n])}  {n}\n' for n in sorted(entries)).encode()
    for name,data in entries.items():
        if name.endswith(('.key','.pem','.p12','.bgra','.cap','.xbr')) or 'Xauthority' in name:
            raise ValueError(name)
        if not name.endswith('.exe') and '/' in name and b'-----BEGIN PRIVATE KEY-----' in data:
            raise ValueError('Unexpected secret material in '+name)
    return entries


def linux_suffix(compat,el7=False):
    if compat and el7:
        return LINUX_EL7_SUFFIX
    return LINUX_COMPAT_SUFFIX if compat else LINUX_LEGACY_SUFFIX


def zip_date_time(epoch):
    # DOS/ZIP timestamps start at 1980-01-01 00:00:00; derive UTC deterministically from SOURCE_DATE_EPOCH.
    t=time.gmtime(max(int(epoch),315532800))
    return (t.tm_year,t.tm_mon,t.tm_mday,t.tm_hour,t.tm_min,t.tm_sec)


def bundle(platform,bin_dir=None,out_dir=None,win_dir=None,*,epoch,el7=False):
    windows=platform==WIN
    target_out=Path(out_dir) if out_dir is not None else OUT
    target_out.mkdir(parents=True,exist_ok=True)
    folder=PREFIX+('-windows-x64' if windows else linux_suffix(bin_dir is not None,el7=el7))
    path=target_out/(folder+('.zip' if windows else '.tar.gz'))
    content={folder+'/'+name:data for name,data in files(platform,bin_dir,win_dir,epoch=epoch,el7=el7).items()}
    if windows:
        zdt=zip_date_time(epoch)
        with zipfile.ZipFile(path,'w',compression=zipfile.ZIP_DEFLATED,compresslevel=8) as z:
            for name,data in sorted(content.items()):
                info=zipfile.ZipInfo(name,date_time=zdt)
                info.compress_type=zipfile.ZIP_DEFLATED
                z.writestr(info,data)
        with zipfile.ZipFile(path) as z:
            if z.testzip() or {n:z.read(n) for n in z.namelist()}!=content:
                raise ValueError('bad zip')
    else:
        with path.open('wb') as out,gzip.GzipFile(fileobj=out,filename='',mode='wb',mtime=0) as gz:
            with tarfile.open(fileobj=gz,mode='w') as archive:
                for name,data in sorted(content.items()):
                    info=tarfile.TarInfo(name)
                    info.size=len(data)
                    info.mode=0o755 if Path(name).name in {'xb-server','xb-pam-auth','xb-client','xb-replay','Xvfb','build.sh','check-runtime.sh'} else 0o644
                    archive.addfile(info,io.BytesIO(data))
        with tarfile.open(path) as archive:
            if {m.name:archive.extractfile(m).read() for m in archive}!=content:
                raise ValueError('bad tar')
    print(path.name,path.stat().st_size,sha(path.read_bytes()))
    return path


if __name__=='__main__':
    from deb import source_date_epoch

    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--compat',action='store_true',
                        help='pack the glibc 2.28 binaries from build/compat/bin (packaging/build_compat.sh)')
    parser.add_argument('--el7',action='store_true',
                        help='pack the RHEL 7.9 glibc 2.17 binaries from build/compat-el7/bin (packaging/build_compat.sh --el7)')
    parser.add_argument('--bin-dir',type=Path,help='directory with Xvfb, xb-server, xb-client, xb-pam-auth, xb-replay (implies --compat)')
    parser.add_argument('--win-dir',type=Path,help='directory with xb-client.exe, xb-replay.exe, xb-viewer.exe')
    parser.add_argument('--out-dir',type=Path,help='output directory (default dist/)')
    parser.add_argument('--linux-only',action='store_true',help='skip the Windows archive')
    args=parser.parse_args()
    bin_dir=args.bin_dir or (EL7_COMPAT_BIN if args.el7 else (COMPAT_BIN if args.compat else None))
    target_out=args.out_dir or OUT
    os.umask(0o022)
    target_out.mkdir(parents=True,exist_ok=True)
    epoch=source_date_epoch()
    paths=[]
    if not args.linux_only:
        paths.append(bundle(WIN,out_dir=target_out,win_dir=args.win_dir,epoch=epoch))
    paths.append(bundle(LINUX,bin_dir,out_dir=target_out,epoch=epoch,el7=args.el7))
    # A Linux-only run must not replace the paired-release checksum list.
    (target_out/('SHA256SUMS.linux' if args.linux_only else 'SHA256SUMS')).write_text(''.join(f'{sha(p.read_bytes())}  {p.name}\n' for p in paths))
