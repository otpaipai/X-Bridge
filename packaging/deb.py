#!/usr/bin/env python3
"""Build a self-contained Debian/Ubuntu (.deb) package for Ubuntu 26.04 amd64.

Reuses the verified Linux preview archive produced by packaging/build.sh so that
installed binaries and BUILD.txt (source sha256) match the paired Windows client.
All scripts, systemd units, config files, and DEBIAN maintainer scripts live as
standalone files under packaging/assets/.
"""
from pathlib import Path
import argparse
import gzip
import hashlib
import math
import os
import shutil
import subprocess as sp
import sys
import tarfile
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
ASSETS = ROOT / 'packaging/assets'
OUT = ROOT / 'dist'
DEFAULT_VERSION = '1.3.0'
DEFAULT_DEB_VERSION = f'{DEFAULT_VERSION}~preview-1'

# Runtime dependencies for the glibc 2.28 universal build (Debian 10+/Ubuntu 20.04+).
# libssl is added only when the shipped Xvfb really links libcrypto (see xvfb_needed()).
# python3 runs xb-activate-daemon. The full XFCE desktop is only Recommended so that
# headless nodes can use another desktop, xstartup or the bundled light-eda profile.
DEPENDS_BASE = (
    'libc6 (>= 2.28)', 'libpam0g', 'passwd', 'adduser', 'openssh-client',
    'x11-xkb-utils', 'x11-xserver-utils', 'xauth', 'xkb-data', 'xfonts-base',
    'dbus-user-session | dbus-x11', 'libxfont2', 'libgl1', 'libglx-mesa0',
    'libgl1-mesa-dri', 'libpixman-1-0', 'libxau6', 'libxdmcp6', 'libfreetype6',
    'libfontenc1', 'libzstd1', 'libbz2-1.0', 'libpng16-16t64 | libpng16-16',
    'libbrotli1', 'python3',
)
LIBSSL_DEPENDS = 'libssl3t64 | libssl3'
DEPENDS = ', '.join(DEPENDS_BASE)
RECOMMENDS = (
    'xfce4-session', 'xfwm4', 'xfce4-panel', 'xfce4-terminal', 'thunar', 'xfdesktop4',
    'xterm', 'fcitx5', 'fcitx5-chinese-addons', 'fonts-noto-cjk',
    'openssl', 'openssh-server', 'numactl',
)
COMPAT_TAR_SUFFIX = '-linux-glibc2.28-x64'
EL7_TAR_SUFFIX = '-linux-rhel7.9-x64'
LEGACY_TAR_SUFFIX = '-ubuntu-26.04-x64'


def xvfb_needed(path: Path) -> list[str]:
    """Return the DT_NEEDED sonames of an ELF file (empty when readelf is missing)."""
    try:
        out = sp.check_output(['readelf', '-d', str(path)], text=True, stderr=sp.DEVNULL)
    except (OSError, sp.CalledProcessError):
        return []
    return [line.split('[', 1)[1].split(']', 1)[0] for line in out.splitlines()
            if '(NEEDED)' in line and '[' in line]


def depends_for(xvfb: Path | None) -> str:
    deps = list(DEPENDS_BASE)
    if xvfb is not None and any(n.startswith('libcrypto.so.3') for n in xvfb_needed(xvfb)):
        deps.insert(1, LIBSSL_DEPENDS)
    return ', '.join(deps)


def _resolve_version() -> str:
    raw = tomllib.loads((ROOT / 'Cargo.toml').read_text())['workspace']['package']['version']
    parts = tuple(int(p) for p in raw.split('.')[:3] if p.isdigit())
    return DEFAULT_VERSION if parts < (0, 9, 0) else raw


def asset_filename_for(deb_version: str) -> str:
    """Use `.preview` in the filename to match GitHub Releases verbatim.

    The Debian `Version:` field inside DEBIAN/control keeps `~preview` so dpkg
    sorts preview builds strictly before the final release.
    """
    return f"xbridge_{deb_version.replace('~', '.')}_amd64.deb"


def source_date_epoch(override: int | None = None, recorded: str | None = None) -> int:
    """A standalone repack inherits its tarball's epoch unless explicitly overridden."""
    value = str(override) if override is not None else os.environ.get('SOURCE_DATE_EPOCH', '').strip()
    if not value:
        value = recorded
    if value is None:
        # An extracted source tree may itself be inside an unrelated checkout.
        value = (sp.check_output(['git', 'log', '-1', '--format=%ct'], cwd=ROOT, text=True).strip()
                 if (ROOT / '.git').exists() else '0')
    # Both the RPM build time and the newc payload use unsigned 32-bit seconds.
    if not value.isascii() or not value.isdecimal() or int(value) > 0xffffffff:
        raise ValueError(f'invalid SOURCE_DATE_EPOCH: {value!r}')
    return int(value)


VERSION = _resolve_version()
DEB_VERSION = f'{VERSION}~preview-1'
DEB_NAME = asset_filename_for(DEB_VERSION)
LINUX_TAR = OUT / f'X-Bridge-{VERSION}-preview{LEGACY_TAR_SUFFIX}.tar.gz'
COMPAT_TAR = OUT / f'X-Bridge-{VERSION}-preview{COMPAT_TAR_SUFFIX}.tar.gz'
EL7_TAR = OUT / f'X-Bridge-{VERSION}-preview{EL7_TAR_SUFFIX}.tar.gz'


def copy_asset(src: Path, dest: Path, mode: int) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(src, dest)
    dest.chmod(mode)


def write_text(path: Path, content: str, mode: int = 0o644) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding='utf-8')
    path.chmod(mode)


def _clamp_timestamps(root: Path, epoch: int) -> None:
    for path in sorted(root.rglob('*')):
        os.utime(path, (epoch, epoch), follow_symlinks=False)
    os.utime(root, (epoch, epoch), follow_symlinks=False)


def populate_stage(stage: Path, tar_path: Path, flavor: str = 'deb', epoch: int | None = None) -> int:
    """Lay out the shared installed tree and return the effective package epoch."""
    tar_stem = tar_path.name.removesuffix('.tar.gz')
    prefix = f'{tar_stem}/'
    opt = stage / 'opt/xbridge'
    opt.mkdir(parents=True, exist_ok=True, mode=0o755)

    with tarfile.open(tar_path, 'r:gz') as tar:
        for member in tar.getmembers():
            if not member.name.startswith(prefix):
                continue
            rel = member.name[len(prefix):]
            # Keep the portable templates as documentation under /opt. Only
            # the explicit units below are installed in systemd's search path.
            if not rel or rel == 'SHA256SUMS':
                continue
            dest = opt / rel
            dest.parent.mkdir(parents=True, exist_ok=True)
            data = tar.extractfile(member)
            if data is not None:
                dest.write_bytes(data.read())
                dest.chmod(member.mode & 0o777)

    # Standalone helper scripts from packaging/assets/bin/
    for script_name in ('xb-gateway', 'xb-user-serve', 'xb-session-serve', 'xb-node-serve'):
        copy_asset(ASSETS / 'bin' / script_name, opt / script_name, 0o755)
    for tool in ('xb-activate-daemon', 'xb-sssd-ad', 'xb-restart-self'):
        copy_asset(ASSETS / 'bin' / (tool + '.py'), opt / tool, 0o755)

    # Keep the source digest on the final line for older readers. Standalone
    # builds may override the epoch or consume a pre-0.9.2 Linux archive.
    info = opt / 'BUILD.txt'
    lines = info.read_text().splitlines()
    epochs = [line.removeprefix('SOURCE_DATE_EPOCH=') for line in lines
              if line.startswith('SOURCE_DATE_EPOCH=')]
    if len(epochs) > 1 or not lines or not lines[-1].startswith('source sha256 '):
        raise ValueError('invalid Linux archive BUILD.txt')
    epoch = source_date_epoch(epoch, epochs[0] if epochs else None)
    if epochs != [str(epoch)]:
        lines = [line for line in lines if not line.startswith('SOURCE_DATE_EPOCH=')]
        lines.insert(-1, f'SOURCE_DATE_EPOCH={epoch}')
        write_text(info, '\n'.join(lines) + '\n')

    # The portable manifest cannot cover the extra installed helpers.
    manifest = ''.join(
        f'{hashlib.sha256(p.read_bytes()).hexdigest()}  {p.relative_to(opt).as_posix()}\n'
        for p in sorted(opt.rglob('*')) if p.is_file()
    )
    write_text(opt / 'SHA256SUMS', manifest)

    usr_bin = stage / 'usr/bin'
    usr_bin.mkdir(parents=True, exist_ok=True, mode=0o755)
    for prog in ('xb-server', 'xb-client', 'xb-replay', 'xb-restart-self'):
        (usr_bin / prog).symlink_to(f'/opt/xbridge/{prog}')

    man_dir = stage / 'usr/share/man/man1'
    man_dir.mkdir(parents=True, exist_ok=True, mode=0o755)
    for cmd in ('xb-server', 'xb-client', 'xb-restart-self', 'xb-replay'):
        man_src = opt / f'man/man1/{cmd}.1'
        if man_src.is_file():
            man_gz = man_dir / f'{cmd}.1.gz'
            man_gz.write_bytes(gzip.compress(man_src.read_bytes(), compresslevel=9, mtime=0))
            man_gz.chmod(0o644)

    # Standalone configuration files from packaging/assets/config/. RHEL-family PAM
    # stacks use system-auth/password-auth, Debian-family ones common-*.
    pam_suffix = '.rpm' if flavor in ('rpm', 'rpm-el7') else ''
    configs = [
        (f'pam.d/xbridge{pam_suffix}', 'etc/pam.d/xbridge'),
        (f'pam.d/xbridge-session{pam_suffix}', 'etc/pam.d/xbridge-session'),
        ('xbridge/user.env', 'etc/xbridge/user.env'),
        ('xbridge/node.env', 'etc/xbridge/node.env'),
        ('xbridge/xstartup.example', 'etc/xbridge/xstartup.example'),
        ('xbridge/profiles.d/light-eda.conf.example', 'etc/xbridge/profiles.d/light-eda.conf.example'),
        ('xbridge/pre-session.d/00-site-env.sh.example', 'etc/xbridge/pre-session.d/00-site-env.sh.example'),
    ]
    if flavor == 'deb':
        # Install the sshd drop-in via postinst so apt remove cleans up the
        # unmodified default without leaving a dangling Subsystem entry, while
        # preserving customized files and allowing clean reinstall.
        configs.insert(2, ('sshd_config.d/xbridge.conf', 'usr/share/xbridge/sshd_config.d/xbridge.conf'))
        configs.insert(3, ('ufw/xbridge', 'etc/ufw/applications.d/xbridge'))
    else:
        configs.insert(2, ('sshd_config.d/xbridge.conf', 'etc/ssh/sshd_config.d/xbridge.conf'))
    for src_rel, dst_rel in configs:
        copy_asset(ASSETS / 'config' / src_rel, stage / dst_rel, 0o644)

    # Standalone systemd units from packaging/assets/systemd/
    if flavor == 'rpm-el7':
        units = (
            ('system/xbridge-activate.socket', 'usr/lib/systemd/system/xbridge-activate.socket'),
            ('system/xbridge-activate.service', 'usr/lib/systemd/system/xbridge-activate.service'),
            ('el7/xbridge-pam.service', 'usr/lib/systemd/system/xbridge-pam.service'),
            ('el7/xbridge-node.service', 'usr/lib/systemd/system/xbridge-node.service'),
            ('el7/xbridge-session@.service', 'usr/lib/systemd/system/xbridge-session@.service'),
        )
    else:
        units = (
            ('user/xbridge.service', 'usr/lib/systemd/user/xbridge.service'),
            ('system/xbridge-activate.socket', 'usr/lib/systemd/system/xbridge-activate.socket'),
            ('system/xbridge-activate.service', 'usr/lib/systemd/system/xbridge-activate.service'),
            ('system/xbridge-pam.service', 'usr/lib/systemd/system/xbridge-pam.service'),
            ('system/xbridge-node.service', 'usr/lib/systemd/system/xbridge-node.service'),
            ('system/xbridge-session@.service', 'usr/lib/systemd/system/xbridge-session@.service'),
        )
    for src_rel, dst_rel in units:
        copy_asset(ASSETS / 'systemd' / src_rel, stage / dst_rel, 0o644)

    doc_dir = stage / 'usr/share/doc/xbridge'
    doc_dir.mkdir(parents=True, exist_ok=True, mode=0o755)
    # Use the archive's own notices. Do not apply today's grant to an older build.
    parts = [opt / 'notices/cargo.txt']
    if (opt / 'LICENSE').is_file():
        parts[:0] = [p for p in (opt / 'COMMERCIAL.md', opt / 'LICENSE') if p.is_file()]
    write_text(doc_dir / 'copyright',
               'Package notices and upstream terms are in /opt/xbridge/notices/ and '
               '/opt/xbridge/xserver/.\n\n' +
               '\n\n'.join(p.read_text(encoding='utf-8') for p in parts))
    return epoch


def ensure_linux_tar(tar_path: Path, rebuild: bool, compat: bool, bin_dir: Path | None, el7: bool = False) -> None:
    if rebuild or not tar_path.is_file():
        if el7 or compat or bin_dir is not None:
            cmd = [sys.executable, str(ROOT / 'packaging/bundle.py'), '--linux-only']
            if el7:
                cmd += ['--el7']
            if bin_dir is not None:
                cmd += ['--bin-dir', str(bin_dir)]
            elif not el7:
                cmd += ['--compat']
            sp.run(cmd, cwd=ROOT, check=True)
        else:
            sp.run(['bash', str(ROOT / 'packaging/build.sh')], cwd=ROOT, check=True)
    if not tar_path.is_file():
        raise FileNotFoundError(f'Missing Linux bundle {tar_path}')


def build_deb(
    rebuild_tar: bool = False,
    linux_tar: Path | None = None,
    out_dir: Path | None = None,
    deb_version: str | None = None,
    source_date_epoch: int | None = None,
    compat: bool = True,
    bin_dir: Path | None = None,
) -> Path:
    compat = compat or bin_dir is not None
    tar_path = linux_tar or (COMPAT_TAR if compat else LINUX_TAR)
    target_out = out_dir or OUT
    pkg_version = deb_version or DEB_VERSION
    pkg_name = asset_filename_for(pkg_version)
    if linux_tar is None:
        ensure_linux_tar(tar_path, rebuild_tar, compat, bin_dir)
    elif not tar_path.is_file():
        raise FileNotFoundError(f'Missing Linux bundle {tar_path}')

    with tempfile.TemporaryDirectory(prefix='xbridge-deb-') as tmp:
        stage = Path(tmp) / 'pkg'
        stage.mkdir(mode=0o755)
        epoch = populate_stage(stage, tar_path, 'deb', source_date_epoch)
        depends = depends_for(stage / 'opt/xbridge/Xvfb')

        # Compute Installed-Size in KiB and md5sums
        total_bytes = 0
        md5_lines = []
        for p in sorted(stage.rglob('*')):
            if p.is_symlink():
                continue
            if p.is_file():
                raw = p.read_bytes()
                total_bytes += len(raw)
                rel = p.relative_to(stage).as_posix()
                digest = hashlib.md5(raw).hexdigest()
                md5_lines.append(f'{digest}  {rel}\n')
        installed_kib = max(1, math.ceil(total_bytes / 1024))

        debian = stage / 'DEBIAN'
        debian.mkdir(mode=0o755)
        control = f"""Package: xbridge
Version: {pkg_version}
Section: x11
Priority: optional
Architecture: amd64
Installed-Size: {installed_kib}
Maintainer: X-Bridge Developers <noreply@xbridge.local>
Depends: {depends}
Recommends: {', '.join(RECOMMENDS)}
Description: Lossless X11 remote desktop server and client for EDA and HPC
 X-Bridge provides a persistent, lossless X11 remote desktop optimized for
 CAD/EDA and multi-node HPC environments. Includes the custom capture Xvfb,
 xb-server (with automatic TLS bootstrap, Linux PAM / NIS / LDAP login via
 isolated xbridge-pam.service, on-demand per-user session activation,
 hot-reloaded device certificate pairing, and Mode 1 admin shadow co-viewing),
 and CLI verification tools. Binaries require glibc 2.28 or newer; the full
 XFCE desktop is recommended, not required.
"""
        write_text(debian / 'control', control, 0o644)
        copy_asset(ASSETS / 'debian/conffiles', debian / 'conffiles', 0o644)
        write_text(debian / 'md5sums', ''.join(md5_lines), 0o644)
        for script_name in ('postinst', 'prerm', 'postrm'):
            copy_asset(ASSETS / 'debian' / script_name, debian / script_name, 0o755)

        # Normalize directory modes and clamp timestamps for reproducible builds
        for d in stage.rglob('*'):
            if d.is_dir():
                d.chmod(0o755)
        _clamp_timestamps(stage, epoch)

        target_out.mkdir(parents=True, exist_ok=True)
        out_deb = target_out / pkg_name
        build_env = os.environ.copy()
        build_env['SOURCE_DATE_EPOCH'] = str(epoch)
        build_env['TZ'] = 'UTC'
        build_env['LC_ALL'] = 'C'
        sp.run(
            ['dpkg-deb', '--root-owner-group', '-Zxz', '--build', str(stage), str(out_deb)],
            check=True,
            env=build_env,
        )
        digest = hashlib.sha256(out_deb.read_bytes()).hexdigest()
        print(f'{out_deb} ({out_deb.stat().st_size} bytes) sha256={digest}')
        return out_deb


if __name__ == '__main__':
    os.umask(0o022)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--rebuild', action='store_true', help='rebuild the Linux archive first')
    parser.add_argument('--compat', action='store_true',
                        help='package the glibc 2.28 binaries from build/compat/bin (default)')
    parser.add_argument('--native', action='store_true',
                        help='package the native host-glibc Linux bundle instead of glibc 2.28 compat')
    parser.add_argument('--bin-dir', type=Path, help='package binaries from this directory (implies --compat)')
    parser.add_argument('--linux-tar', type=Path, help='use an explicit Linux bundle archive')
    parser.add_argument('--out-dir', type=Path, help='output directory (default dist/)')
    args = parser.parse_args()
    if args.native and (args.compat or args.bin_dir is not None):
        parser.error('--native cannot be combined with --compat or --bin-dir')
    use_compat = not args.native
    build_deb(
        rebuild_tar=args.rebuild,
        linux_tar=args.linux_tar,
        out_dir=args.out_dir,
        compat=use_compat,
        bin_dir=args.bin_dir,
    )
