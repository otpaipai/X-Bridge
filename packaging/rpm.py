#!/usr/bin/env python3
"""Build and verify a deterministic RHEL 8/9 (Rocky, Alma, SLES) .rpm in pure Python.

The package is assembled without rpmbuild: an SVR4 newc cpio payload (gzip), a
signature header (SHA1/SHA256/MD5/SIZE/PAYLOADSIZE) and a main header with an
immutable region. The installed tree is shared with packaging/deb.py. Output is
reproducible from SOURCE_DATE_EPOCH, so dist/xbridge-<ver>.el8.x86_64.rpm only
changes when its inputs change.

    python3 packaging/rpm.py                       # build from build/compat/bin (default)
    python3 packaging/rpm.py --verify dist/xbridge-1.1.0.preview-1.el8.x86_64.rpm
"""
from pathlib import Path
import argparse
import gzip
import hashlib
import importlib.util
import os
import shutil
import stat
import struct
import subprocess as sp
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
ASSETS = ROOT / 'packaging/assets'
OUT = ROOT / 'dist'

_spec = importlib.util.spec_from_file_location('xbridge_deb_pkg', ROOT / 'packaging/deb.py')
deb = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(deb)

NAME = 'xbridge'
VERSION = f'{deb.VERSION}~preview'
RELEASE = '1.el8'
EVR = f'{VERSION}-{RELEASE}'
RELEASE_EL7 = '1.el7_9'
EVR_EL7 = f'{VERSION}-{RELEASE_EL7}'
ARCH = 'x86_64'
# Keep `~preview` inside RPM header VERSION/EVR for proper sorting while using
# `.preview` in the filename so GitHub Release downloads match SHA256SUMS verbatim.
RPM_NAME = f"{NAME}-{EVR.replace('~', '.')}.{ARCH}.rpm"
RPM_NAME_EL7 = f"{NAME}-{EVR_EL7.replace('~', '.')}.{ARCH}.rpm"
SUMMARY = 'Lossless X11 remote desktop server and client for EDA and HPC'
DESCRIPTION = (
    'X-Bridge provides a persistent, lossless X11 remote desktop optimized for CAD/EDA and\n'
    'multi-node HPC environments. It ships the custom capture Xvfb, xb-server (automatic TLS\n'
    'bootstrap, Linux PAM / NIS / LDAP login through the isolated xbridge-pam.service,\n'
    'on-demand per-user session activation, device certificate pairing and administrator\n'
    'shadow co-viewing) and command line tools. Binaries require glibc 2.28 or newer.\n'
    'The XFCE desktop is recommended, not required.'
)
DESCRIPTION_EL7 = (
    'X-Bridge (RHEL / CentOS 7.9 edition) provides a persistent, lossless X11 remote desktop\n'
    'optimized for CAD/EDA and multi-node HPC environments. It ships the custom capture Xvfb,\n'
    'xb-server (automatic TLS bootstrap, Linux PAM / NIS / LDAP login through the isolated\n'
    'xbridge-pam.service, on-demand per-user session activation, device certificate pairing and\n'
    'administrator shadow co-viewing) and command line tools. Binaries target glibc 2.17 and\n'
    'systemd 219 on RHEL / CentOS 7.9.'
)
# Public distribution only. A separate commercial agreement is not an RPM grant.
LICENSE = ('AGPL-3.0-only AND Adobe-Display-PostScript AND Apache-2.0 AND BSD-2-Clause '
           'AND BSD-3-Clause AND HPND-sell-variant AND ISC AND MIT AND SGI-B-2.0 '
           'AND Unicode-3.0 AND X11')

# Header constants.
LEAD_MAGIC = 0xEDABEEDB
HEADER_MAGIC = b'\x8e\xad\xe8\x01\x00\x00\x00\x00'
T_INT16, T_INT32, T_INT64, T_STRING, T_BIN, T_STRARRAY, T_I18N = 3, 4, 5, 6, 7, 8, 9
ALIGN = {T_INT16: 2, T_INT32: 4, T_INT64: 8}
REGION_SIG, REGION_IMMUTABLE = 62, 63

# Signature tags.
SIGTAG_SHA1, SIGTAG_SHA256, SIGTAG_SIZE, SIGTAG_MD5, SIGTAG_PAYLOADSIZE = 269, 273, 1000, 1004, 1007
# Main header tags.
TAG = dict(
    I18NTABLE=100, NAME=1000, VERSION=1001, RELEASE=1002, SUMMARY=1004, DESCRIPTION=1005,
    BUILDTIME=1006, BUILDHOST=1007, SIZE=1009, VENDOR=1011, LICENSE=1014, PACKAGER=1015, GROUP=1016,
    OS=1021, ARCH=1022, PREIN=1023, POSTIN=1024, PREUN=1025, POSTUN=1026, FILESIZES=1028,
    FILEMODES=1030, FILERDEVS=1033, FILEMTIMES=1034, FILEDIGESTS=1035, FILELINKTOS=1036,
    FILEFLAGS=1037, FILEUSERNAME=1039, FILEGROUPNAME=1040, SOURCERPM=1044, FILEVERIFYFLAGS=1045,
    PROVIDENAME=1047, REQUIREFLAGS=1048, REQUIRENAME=1049, REQUIREVERSION=1050, RPMVERSION=1064,
    POSTINPROG=1086, PREUNPROG=1087, POSTUNPROG=1088, FILEDEVICES=1095, FILEINODES=1096,
    FILELANGS=1097, PROVIDEFLAGS=1112, PROVIDEVERSION=1113, DIRINDEXES=1116, BASENAMES=1117,
    DIRNAMES=1118, PAYLOADFORMAT=1124, PAYLOADCOMPRESSOR=1125, PAYLOADFLAGS=1126,
    FILEDIGESTALGO=5011, RECOMMENDNAME=5046, RECOMMENDVERSION=5047, RECOMMENDFLAGS=5048,
    PAYLOADDIGEST=5092, PAYLOADDIGESTALGO=5093,
)
SHA256_ALGO = 8
RPMFILE_CONFIG, RPMFILE_DOC, RPMFILE_NOREPLACE = 1, 2, 16
CONFIG_FLAGS = RPMFILE_CONFIG | RPMFILE_NOREPLACE  # 17
SENSE_LESS, SENSE_GREATER, SENSE_EQUAL = 2, 4, 8
SENSE_GE = SENSE_GREATER | SENSE_EQUAL
SENSE_INTERP = 1 << 8
SENSE_PRE, SENSE_POST, SENSE_PREUN, SENSE_POSTUN = 1 << 9, 1 << 10, 1 << 11, 1 << 12
SENSE_RPMLIB = 1 << 24
RPMLIB_LE = SENSE_RPMLIB | SENSE_LESS | SENSE_EQUAL
OWNED_DIR_PREFIXES = ('opt/xbridge', 'etc/xbridge', 'usr/share/doc/xbridge')

# (name, flags, version). Capabilities, not package names, where distributions disagree
# (libbrotlidec is provided by `brotli` on EL8/EL9 and by libbrotli1 on SLES).
REQUIRES = [
    ('rpmlib(CompressedFileNames)', RPMLIB_LE, '3.0.4-1'),
    ('rpmlib(FileDigests)', RPMLIB_LE, '4.6.0-1'),
    ('rpmlib(PayloadFilesHavePrefix)', RPMLIB_LE, '4.0-1'),
    ('rpmlib(TildeInVersions)', RPMLIB_LE, '4.10.0-1'),
    ('/bin/sh', SENSE_INTERP | SENSE_POST | SENSE_PREUN | SENSE_POSTUN, ''),
    ('/bin/bash', 0, ''),
    ('/usr/bin/python3', 0, ''),
    ('/usr/bin/dbus-run-session', 0, ''),
    ('glibc', SENSE_GE, '2.28'),
    ('pam', 0, ''),
    ('shadow-utils', SENSE_PRE | SENSE_POST, ''),
    ('systemd', SENSE_POST | SENSE_PREUN | SENSE_POSTUN, ''),
    ('/usr/bin/setpriv', SENSE_PREUN, ''),
    ('openssh-clients', 0, ''),
    ('xorg-x11-xauth', 0, ''),
    ('xorg-x11-xkb-utils', 0, ''),
    ('xorg-x11-server-utils', 0, ''),
    ('xkeyboard-config', 0, ''),
    ('libXfont2', 0, ''),
    ('mesa-libGL', 0, ''),
    ('mesa-dri-drivers', 0, ''),
    ('pixman', 0, ''),
    ('libXau', 0, ''),
    ('libXdmcp', 0, ''),
    ('freetype', 0, ''),
    ('libfontenc', 0, ''),
    ('libzstd', 0, ''),
    ('bzip2-libs', 0, ''),
    ('libpng', 0, ''),
    ('libbrotlidec.so.1()(64bit)', 0, ''),
]
RECOMMENDS = ['xfce4-session', 'xfwm4', 'xfce4-panel', 'xfce4-terminal', 'xterm']
PROVIDES = [(NAME, SENSE_EQUAL, EVR), (f'{NAME}({ARCH.replace("_", "-")})', SENSE_EQUAL, EVR)]
# Dedicated RHEL / CentOS 7.9 (rpm 4.11.3, glibc 2.17, systemd 219) dependencies.
# Omit weak dependencies (Recommends) and EL8-only libraries (libzstd, libbrotlidec, setpriv).
REQUIRES_EL7 = [
    ('rpmlib(CompressedFileNames)', RPMLIB_LE, '3.0.4-1'),
    ('rpmlib(FileDigests)', RPMLIB_LE, '4.6.0-1'),
    ('rpmlib(PayloadFilesHavePrefix)', RPMLIB_LE, '4.0-1'),
    ('rpmlib(TildeInVersions)', RPMLIB_LE, '4.10.0-1'),
    ('/bin/sh', SENSE_INTERP | SENSE_POST | SENSE_PREUN | SENSE_POSTUN, ''),
    ('/bin/bash', 0, ''),
    ('/usr/bin/python3', 0, ''),
    ('/usr/bin/dbus-run-session', 0, ''),
    ('glibc', SENSE_GE, '2.17'),
    ('pam', 0, ''),
    ('shadow-utils', SENSE_PRE | SENSE_POST, ''),
    ('systemd', SENSE_POST | SENSE_PREUN | SENSE_POSTUN, ''),
    ('openssh-clients', 0, ''),
    ('xorg-x11-xauth', 0, ''),
    ('xorg-x11-xkb-utils', 0, ''),
    ('xorg-x11-server-utils', 0, ''),
    ('xkeyboard-config', 0, ''),
    ('libXfont2', 0, ''),
    ('libxkbfile', 0, ''),
    ('libxshmfence', 0, ''),
    ('libdrm', 0, ''),
    ('mesa-libGL', 0, ''),
    ('mesa-dri-drivers', 0, ''),
    ('pixman', 0, ''),
    ('libXau', 0, ''),
    ('libXdmcp', 0, ''),
    ('freetype', 0, ''),
    ('libfontenc', 0, ''),
    ('bzip2-libs', 0, ''),
    ('libpng', 0, ''),
]
PROVIDES_EL7 = [(NAME, SENSE_EQUAL, EVR_EL7), (f'{NAME}({ARCH.replace("_", "-")})', SENSE_EQUAL, EVR_EL7)]


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


# ---------------------------------------------------------------- header writer

class Header:
    """RPM header builder. Entries are sorted by tag; data is aligned per type."""

    def __init__(self):
        self.entries = {}

    def add(self, tag: int, typ: int, value) -> None:
        if typ in (T_STRARRAY, T_INT16, T_INT32, T_INT64) and not value:
            return  # rpm rejects empty arrays
        self.entries[tag] = (typ, value)

    @staticmethod
    def _encode(typ: int, value) -> tuple[bytes, int]:
        if typ in (T_STRING, T_I18N):
            return value.encode() + b'\0', 1
        if typ == T_STRARRAY:
            return b''.join(v.encode() + b'\0' for v in value), len(value)
        if typ == T_BIN:
            return bytes(value), len(value)
        fmt = {T_INT16: 'H', T_INT32: 'I', T_INT64: 'Q'}[typ]
        return struct.pack('>' + fmt * len(value), *value), len(value)

    def build(self, region_tag: int) -> bytes:
        store = bytearray()
        index = []
        for tag in sorted(self.entries):
            typ, value = self.entries[tag]
            raw, count = self._encode(typ, value)
            align = ALIGN.get(typ, 1)
            store.extend(b'\0' * (-len(store) % align))
            index.append((tag, typ, len(store), count))
            store.extend(raw)
        nentries = len(index) + 1  # the region tag counts as part of its own region
        trailer_offset = len(store)
        store.extend(struct.pack('>IIiI', region_tag, T_BIN, -nentries * 16, 16))
        index.insert(0, (region_tag, T_BIN, trailer_offset, 16))
        out = bytearray(HEADER_MAGIC + struct.pack('>II', len(index), len(store)))
        for tag, typ, offset, count in index:
            out.extend(struct.pack('>IIII', tag, typ, offset, count))
        return bytes(out + store)


# ---------------------------------------------------------------- payload

def cpio_newc(entries) -> bytes:
    """entries: list of dicts with name, mode, mtime, data. Inodes are unique and sequential."""
    out = bytearray()

    def pad(n=4):
        out.extend(b'\0' * (-len(out) % n))

    for ino, e in enumerate(entries, 1):
        name = ('./' + e['name']).encode() + b'\0'
        data = e['data']
        nlink = 2 if stat.S_ISDIR(e['mode']) else 1
        out.extend(b'070701' + b''.join(
            b'%08X' % v for v in (ino, e['mode'], 0, 0, nlink, e['mtime'], len(data), 1, 0, 0, 0, len(name), 0)))
        out.extend(name)
        pad()
        out.extend(data)
        pad()
    name = b'TRAILER!!!\0'
    out.extend(b'070701' + b''.join(
        b'%08X' % v for v in (0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, len(name), 0)))
    out.extend(name)
    pad()
    return bytes(out)


def collect_files(stage: Path, epoch: int) -> list[dict]:
    files = []
    for path in sorted(stage.rglob('*'), key=lambda p: '/' + p.relative_to(stage).as_posix()):
        rel = path.relative_to(stage).as_posix()
        if path.is_dir() and not path.is_symlink():
            if not any(rel == p or rel.startswith(p + '/') for p in OWNED_DIR_PREFIXES):
                continue
            files.append(dict(name=rel, mode=stat.S_IFDIR | 0o755, data=b'', link='', digest=''))
        elif path.is_symlink():
            target = os.readlink(path)
            files.append(dict(name=rel, mode=stat.S_IFLNK | 0o777, data=target.encode(),
                              link=target, digest=''))
        else:
            data = path.read_bytes()
            files.append(dict(name=rel, mode=stat.S_IFREG | (path.stat().st_mode & 0o7777),
                              data=data, link='', digest=sha256(data)))
    for f in files:
        f['mtime'] = epoch
        f['path'] = '/' + f['name']
        if f['path'].startswith('/etc/') and stat.S_ISREG(f['mode']):
            f['flags'] = CONFIG_FLAGS
        elif f['path'].startswith(('/usr/share/doc/', '/usr/share/man/')) and stat.S_ISREG(f['mode']):
            f['flags'] = RPMFILE_DOC
        else:
            f['flags'] = 0
    files.sort(key=lambda f: f['path'])
    return files


def file_tags(h: Header, files: list[dict]) -> None:
    dirnames, dirindex, basenames = [], [], []
    for f in files:
        directory, base = f['path'].rsplit('/', 1)
        directory += '/'
        if directory not in dirnames:
            dirnames.append(directory)
        dirindex.append(dirnames.index(directory))
        basenames.append(base)
    n = len(files)
    h.add(TAG['BASENAMES'], T_STRARRAY, basenames)
    h.add(TAG['DIRNAMES'], T_STRARRAY, dirnames)
    h.add(TAG['DIRINDEXES'], T_INT32, dirindex)
    h.add(TAG['FILESIZES'], T_INT32, [0 if stat.S_ISDIR(f['mode']) else len(f['data']) for f in files])
    h.add(TAG['FILEMODES'], T_INT16, [f['mode'] for f in files])
    h.add(TAG['FILERDEVS'], T_INT16, [0] * n)
    h.add(TAG['FILEMTIMES'], T_INT32, [f['mtime'] for f in files])
    h.add(TAG['FILEDIGESTS'], T_STRARRAY, [f['digest'] for f in files])
    h.add(TAG['FILELINKTOS'], T_STRARRAY, [f['link'] for f in files])
    h.add(TAG['FILEFLAGS'], T_INT32, [f['flags'] for f in files])
    h.add(TAG['FILEUSERNAME'], T_STRARRAY, ['root'] * n)
    h.add(TAG['FILEGROUPNAME'], T_STRARRAY, ['root'] * n)
    h.add(TAG['FILEVERIFYFLAGS'], T_INT32, [0xFFFFFFFF] * n)
    h.add(TAG['FILEDEVICES'], T_INT32, [1] * n)
    h.add(TAG['FILEINODES'], T_INT32, list(range(1, n + 1)))
    h.add(TAG['FILELANGS'], T_STRARRAY, [''] * n)
    h.add(TAG['FILEDIGESTALGO'], T_INT32, [SHA256_ALGO])


def build_rpm_bytes(stage: Path, epoch: int, *, el7: bool = False) -> bytes:
    files = collect_files(stage, epoch)
    cpio = cpio_newc(files)
    payload = gzip.compress(cpio, compresslevel=9, mtime=0)

    release = RELEASE_EL7 if el7 else RELEASE
    evr = EVR_EL7 if el7 else EVR
    description = DESCRIPTION_EL7 if el7 else DESCRIPTION
    provides = PROVIDES_EL7 if el7 else PROVIDES
    requires = REQUIRES_EL7 if el7 else REQUIRES
    rpmversion = '4.11.3' if el7 else '4.14.3'
    scripts = (
        {'POSTIN': 'postin.el7.sh', 'PREUN': 'preun.el7.sh', 'POSTUN': 'postun.sh'}
        if el7
        else {'POSTIN': 'postin.sh', 'PREUN': 'preun.sh', 'POSTUN': 'postun.sh'}
    )

    h = Header()
    h.add(TAG['I18NTABLE'], T_STRARRAY, ['C'])
    h.add(TAG['NAME'], T_STRING, NAME)
    h.add(TAG['VERSION'], T_STRING, VERSION)
    h.add(TAG['RELEASE'], T_STRING, release)
    h.add(TAG['SUMMARY'], T_I18N, SUMMARY)
    h.add(TAG['DESCRIPTION'], T_I18N, description)
    h.add(TAG['BUILDTIME'], T_INT32, [epoch])
    h.add(TAG['BUILDHOST'], T_STRING, 'xbridge-build')
    h.add(TAG['SIZE'], T_INT32, [sum(len(f['data']) for f in files if stat.S_ISREG(f['mode']))])
    h.add(TAG['VENDOR'], T_STRING, 'X-Bridge Developers')
    terms = stage / 'opt/xbridge/LICENSE'
    current_terms = terms.is_file() and terms.read_bytes() == (ROOT / 'LICENSE').read_bytes()
    h.add(TAG['LICENSE'], T_STRING, LICENSE if current_terms else 'LicenseRef-XBridge-Legacy')
    h.add(TAG['PACKAGER'], T_STRING, 'X-Bridge Developers <noreply@xbridge.local>')
    h.add(TAG['GROUP'], T_I18N, 'Applications/System')
    h.add(TAG['OS'], T_STRING, 'linux')
    h.add(TAG['ARCH'], T_STRING, ARCH)
    for tag, filename in scripts.items():
        h.add(TAG[tag], T_STRING, (ASSETS / 'rpm' / filename).read_text())
        h.add(TAG[tag + 'PROG'], T_STRING, '/bin/sh')
    h.add(TAG['SOURCERPM'], T_STRING, f'{NAME}-{evr}.src.rpm')
    h.add(TAG['RPMVERSION'], T_STRING, rpmversion)
    h.add(TAG['PAYLOADFORMAT'], T_STRING, 'cpio')
    h.add(TAG['PAYLOADCOMPRESSOR'], T_STRING, 'gzip')
    h.add(TAG['PAYLOADFLAGS'], T_STRING, '9')
    h.add(TAG['PAYLOADDIGEST'], T_STRARRAY, [sha256(payload)])
    h.add(TAG['PAYLOADDIGESTALGO'], T_INT32, [SHA256_ALGO])
    h.add(TAG['PROVIDENAME'], T_STRARRAY, [p[0] for p in provides])
    h.add(TAG['PROVIDEFLAGS'], T_INT32, [p[1] for p in provides])
    h.add(TAG['PROVIDEVERSION'], T_STRARRAY, [p[2] for p in provides])
    h.add(TAG['REQUIRENAME'], T_STRARRAY, [r[0] for r in requires])
    h.add(TAG['REQUIREFLAGS'], T_INT32, [r[1] for r in requires])
    h.add(TAG['REQUIREVERSION'], T_STRARRAY, [r[2] for r in requires])
    if not el7:
        h.add(TAG['RECOMMENDNAME'], T_STRARRAY, RECOMMENDS)
        h.add(TAG['RECOMMENDFLAGS'], T_INT32, [0] * len(RECOMMENDS))
        h.add(TAG['RECOMMENDVERSION'], T_STRARRAY, [''] * len(RECOMMENDS))
    file_tags(h, files)
    header = h.build(REGION_IMMUTABLE)

    # The header digests are signature tags: a header cannot contain its own hash.
    sig = Header()
    sig.add(SIGTAG_SHA1, T_STRING, hashlib.sha1(header).hexdigest())
    sig.add(SIGTAG_SHA256, T_STRING, sha256(header))
    sig.add(SIGTAG_SIZE, T_INT32, [len(header) + len(payload)])
    sig.add(SIGTAG_MD5, T_BIN, hashlib.md5(header + payload).digest())
    sig.add(SIGTAG_PAYLOADSIZE, T_INT32, [len(cpio)])
    sigblob = sig.build(REGION_SIG)
    sigblob += b'\0' * (-len(sigblob) % 8)

    name = f'{NAME}-{evr}'.encode()
    lead = struct.pack('>IBBhh66shh16s', LEAD_MAGIC, 3, 0, 0, 1, name, 1, 5, b'')
    assert len(lead) == 96
    return lead + sigblob + header + payload


def build_rpm(linux_tar=None, out_dir=None, compat=True, bin_dir=None, epoch=None, *, el7: bool = False) -> Path:
    compat = compat or bin_dir is not None or el7
    tar_path = linux_tar or (deb.EL7_TAR if el7 else (deb.COMPAT_TAR if compat else deb.LINUX_TAR))
    if linux_tar is None:
        deb.ensure_linux_tar(tar_path, False, compat, bin_dir, el7=el7)
    elif not tar_path.is_file():
        raise FileNotFoundError(f'Missing Linux bundle {tar_path}')
    flavor = 'rpm-el7' if el7 else 'rpm'
    rpm_name = RPM_NAME_EL7 if el7 else RPM_NAME
    with tempfile.TemporaryDirectory(prefix='xbridge-rpm-') as tmp:
        stage = Path(tmp) / 'pkg'
        stage.mkdir(mode=0o755)
        epoch = deb.populate_stage(stage, tar_path, flavor, epoch)
        data = build_rpm_bytes(stage, epoch, el7=el7)
    target = Path(out_dir or OUT)
    target.mkdir(parents=True, exist_ok=True)
    out = target / rpm_name
    out.write_bytes(data)
    print(f'{out} ({len(data)} bytes) sha256={sha256(data)}')
    return out


# ---------------------------------------------------------------- verifier

class VerifyError(Exception):
    pass


def check(cond, message):
    if not cond:
        raise VerifyError(message)


def parse_header(buf: bytes, pos: int, region_tag: int):
    """Strictly parse one header at pos. Returns (tags, raw_bytes, end)."""
    check(buf[pos:pos + 8] == HEADER_MAGIC, f'bad header magic at {pos}')
    nindex, dsize = struct.unpack_from('>II', buf, pos + 8)
    istart = pos + 16
    dstart = istart + nindex * 16
    end = dstart + dsize
    check(end <= len(buf), 'truncated header')
    store = buf[dstart:end]
    tags, prev = {}, -1
    for i in range(nindex):
        tag, typ, off, count = struct.unpack_from('>IIII', buf, istart + i * 16)
        if i == 0:
            check(tag == region_tag, f'first tag {tag} is not region tag {region_tag}')
            check(typ == T_BIN and count == 16, 'bad region entry')
            tr_tag, tr_typ, tr_off, tr_cnt = struct.unpack_from('>IIiI', store, off)
            check((tr_tag, tr_typ, tr_cnt) == (region_tag, T_BIN, 16), 'bad region trailer')
            check(-tr_off == nindex * 16, 'region trailer does not cover every index entry')
            check(off + 16 == dsize, 'region trailer is not at the end of the data store')
            continue
        check(tag > prev, f'index not sorted at tag {tag}')
        prev = tag
        check(off % ALIGN.get(typ, 1) == 0, f'tag {tag} data is misaligned')
        if typ in (T_STRING, T_I18N):
            value = store[off:store.index(b'\0', off)].decode()
        elif typ == T_STRARRAY:
            value, p = [], off
            for _ in range(count):
                q = store.index(b'\0', p)
                value.append(store[p:q].decode())
                p = q + 1
        elif typ == T_BIN:
            value = store[off:off + count]
        else:
            size = {T_INT16: 2, T_INT32: 4, T_INT64: 8}[typ]
            fmt = {T_INT16: 'H', T_INT32: 'I', T_INT64: 'Q'}[typ]
            value = list(struct.unpack_from('>' + fmt * count, store, off))
            check(off + size * count <= dsize, f'tag {tag} overruns the data store')
        tags[tag] = value
    return tags, buf[pos:end], end


def verify_rpm(path: Path, *, extract_to: Path | None = None) -> int:
    """Return the build epoch. Optionally retain the extracted payload for package tests."""
    buf = Path(path).read_bytes()
    check(len(buf) > 96 and struct.unpack_from('>I', buf)[0] == LEAD_MAGIC, 'bad RPM magic')
    major, minor, rtype, arch = struct.unpack_from('>BBhh', buf, 4)
    osnum, sigtype = struct.unpack_from('>hh', buf, 76)
    check((major, minor, rtype, arch, osnum, sigtype) == (3, 0, 0, 1, 1, 5), 'bad RPM lead')
    sig, sigraw, end = parse_header(buf, 96, REGION_SIG)
    pad = -end % 8
    check(buf[end:end + pad] == b'\0' * pad, 'signature padding is not zero')
    main_pos = end + pad
    check(main_pos % 8 == 0, 'main header is not 8-byte aligned')
    tags, header, payload_pos = parse_header(buf, main_pos, REGION_IMMUTABLE)
    payload = buf[payload_pos:]

    check(sig[SIGTAG_SHA1] == hashlib.sha1(header).hexdigest(), 'SHA1 header digest mismatch')
    check(sig[SIGTAG_SHA256] == sha256(header), 'SHA256 header digest mismatch')
    check(sig[SIGTAG_MD5] == hashlib.md5(header + payload).digest(), 'MD5 digest mismatch')
    check(sig[SIGTAG_SIZE] == [len(header) + len(payload)], 'SIZE mismatch')
    cpio = gzip.decompress(payload)
    check(sig[SIGTAG_PAYLOADSIZE] == [len(cpio)], 'PAYLOADSIZE mismatch')
    check(tags[TAG['PAYLOADDIGEST']] == [sha256(payload)], 'PAYLOADDIGEST mismatch')
    check(tags[TAG['PAYLOADDIGESTALGO']] == [SHA256_ALGO], 'PAYLOADDIGESTALGO is not SHA-256')
    check(tags[TAG['FILEDIGESTALGO']] == [SHA256_ALGO], 'FILEDIGESTALGO is not SHA-256')

    expect = {'NAME': NAME, 'OS': 'linux', 'ARCH': ARCH, 'PAYLOADFORMAT': 'cpio',
              'PAYLOADCOMPRESSOR': 'gzip', 'PAYLOADFLAGS': '9'}
    for key, value in expect.items():
        check(tags.get(TAG[key]) == value, f'{key} should be {value!r}, got {tags.get(TAG[key])!r}')
    check(tags[TAG['VERSION']] == VERSION, f'VERSION {tags[TAG["VERSION"]]!r}')
    release = tags[TAG['RELEASE']]
    is_el7 = release.endswith('.el7_9')
    check(is_el7 or release.endswith('.el8'), f'RELEASE must end with .el8 or .el7_9, got {release!r}')
    for key in ('SUMMARY', 'DESCRIPTION', 'LICENSE', 'GROUP'):
        check(tags.get(TAG[key]), f'missing {key}')
    names = tags[TAG['REQUIRENAME']]
    if is_el7:
        for needed in ('glibc', 'pam', 'shadow-utils', 'systemd', 'openssh-clients', 'xorg-x11-xauth',
                       'xorg-x11-xkb-utils', 'xorg-x11-server-utils', 'xkeyboard-config', 'libXfont2',
                       'libxkbfile', 'libxshmfence', 'libdrm', 'mesa-libGL', 'mesa-dri-drivers',
                       'pixman', 'libXau', 'libXdmcp', 'freetype', 'libfontenc', 'bzip2-libs', 'libpng',
                       '/bin/sh', '/bin/bash', '/usr/bin/python3', '/usr/bin/dbus-run-session'):
            check(needed in names, f'missing EL7 Requires: {needed}')
        for forbidden in ('libzstd', 'libbrotlidec.so.1()(64bit)', '/usr/bin/setpriv'):
            check(forbidden not in names, f'EL7 RPM must not require {forbidden}')
        glibc = names.index('glibc')
        check(tags[TAG['REQUIREFLAGS']][glibc] == SENSE_GE and tags[TAG['REQUIREVERSION']][glibc] == '2.17',
              'EL7 glibc requirement must be >= 2.17')
        check(TAG['RECOMMENDNAME'] not in tags and TAG['RECOMMENDFLAGS'] not in tags and TAG['RECOMMENDVERSION'] not in tags,
              'EL7 RPM must not contain weak dependency Recommends tags')
    else:
        for needed in ('glibc', 'pam', 'shadow-utils', 'systemd', 'openssh-clients', 'xorg-x11-xauth',
                       'xorg-x11-xkb-utils', 'xorg-x11-server-utils', 'xkeyboard-config', 'libXfont2',
                       'mesa-libGL', 'mesa-dri-drivers', 'pixman', 'libXau', 'libXdmcp', 'freetype',
                       'libfontenc', 'libzstd', 'bzip2-libs', 'libpng', '/bin/sh', '/usr/bin/dbus-run-session'):
            check(needed in names, f'missing Requires: {needed}')
        glibc = names.index('glibc')
        check(tags[TAG['REQUIREFLAGS']][glibc] == SENSE_GE and tags[TAG['REQUIREVERSION']][glibc] == '2.28',
              'glibc requirement must be >= 2.28')
        check(set(RECOMMENDS) <= set(tags[TAG['RECOMMENDNAME']]), 'missing Recommends')
    check(len(names) == len(tags[TAG['REQUIREFLAGS']]) == len(tags[TAG['REQUIREVERSION']]),
          'Requires arrays differ in length')

    # File table consistency, ordering and flags.
    base, dirs, idx = tags[TAG['BASENAMES']], tags[TAG['DIRNAMES']], tags[TAG['DIRINDEXES']]
    n = len(base)
    for key in ('FILESIZES', 'FILEMODES', 'FILERDEVS', 'FILEMTIMES', 'FILEDIGESTS', 'FILELINKTOS',
                'FILEFLAGS', 'FILEUSERNAME', 'FILEGROUPNAME'):
        check(len(tags[TAG[key]]) == n, f'{key} length differs from BASENAMES')
    check(len(idx) == n and all(0 <= i < len(dirs) for i in idx), 'bad DIRINDEXES')
    check(all(d.startswith('/') and d.endswith('/') for d in dirs), 'bad DIRNAMES')
    paths = [dirs[i] + b for i, b in zip(idx, base)]
    check(paths == sorted(paths), 'file list is not sorted')
    check(len(set(paths)) == n, 'duplicate file entries')
    modes, flags, digests = tags[TAG['FILEMODES']], tags[TAG['FILEFLAGS']], tags[TAG['FILEDIGESTS']]
    sizes, links = tags[TAG['FILESIZES']], tags[TAG['FILELINKTOS']]
    config_count = 0
    for i, p in enumerate(paths):
        regular = stat.S_ISREG(modes[i])
        if p.startswith('/etc/') and regular:
            check(flags[i] == CONFIG_FLAGS, f'{p} must be %config(noreplace) (flags 17), got {flags[i]}')
            config_count += 1
        else:
            check(not flags[i] & RPMFILE_CONFIG, f'{p} is unexpectedly a config file')
        check((digests[i] != '') == regular, f'{p} digest presence mismatch')
        check((links[i] != '') == stat.S_ISLNK(modes[i]), f'{p} link target mismatch')
    check(config_count > 0, 'no %config files found')
    if is_el7:
        check('/usr/lib/systemd/user/xbridge.service' not in paths,
              'EL7 RPM must not install systemd --user xbridge.service')

    # Scriptlets must be valid shell.
    with tempfile.TemporaryDirectory(prefix='xbridge-rpm-verify-') as tmp:
        tmp = Path(tmp)
        for key in ('POSTIN', 'PREUN', 'POSTUN'):
            script = tags.get(TAG[key])
            check(script, f'missing {key} scriptlet')
            check(tags.get(TAG[key + 'PROG']) == '/bin/sh', f'{key}PROG must be /bin/sh')
            f = tmp / f'{key}.sh'
            f.write_text(script)
            sp.run(['sh', '-n', str(f)], check=True)
        check('getent group xbridge-node || groupadd -r xbridge-node' in tags[TAG['POSTIN']].replace(
            ' >/dev/null 2>&1 ||', ' ||'), 'POSTIN must create the xbridge-node group portably')
        check('useradd -r -g xbridge-node -d /nonexistent -s /sbin/nologin xbridge-node'
              in tags[TAG['POSTIN']], 'POSTIN must create the xbridge-node user portably')

        # Payload: names/order must match the header and extract with GNU cpio.
        listing = sp.run(['cpio', '-t', '--quiet'], input=cpio, check=True, capture_output=True).stdout
        names_in_cpio = [ln for ln in listing.decode().splitlines()]
        check(names_in_cpio == ['.' + p for p in paths], 'cpio file order differs from the header')
        out = tmp / 'root' if extract_to is None else extract_to
        out.mkdir()
        sp.run(['cpio', '-idm', '--quiet', '--no-absolute-filenames'], cwd=out, input=cpio,
               check=True, capture_output=True)
        for i, p in enumerate(paths):
            target = out / p.lstrip('/')
            if stat.S_ISLNK(modes[i]):
                check(os.readlink(target) == links[i], f'{p} symlink target mismatch')
            elif stat.S_ISREG(modes[i]):
                data = target.read_bytes()
                check(len(data) == sizes[i], f'{p} size mismatch')
                check(sha256(data) == digests[i], f'{p} digest mismatch')
                check((target.stat().st_mode & 0o111 != 0) == (modes[i] & 0o111 != 0),
                      f'{p} executable bit mismatch')
            else:
                check(target.is_dir(), f'{p} is not a directory')
        if is_el7:
            for unit_name in ('xbridge-node.service', 'xbridge-pam.service', 'xbridge-session@.service'):
                unit_text = (out / 'usr/lib/systemd/system' / unit_name).read_text(encoding='utf-8')
                for bad in ('StateDirectory', 'ProtectSystem=strict', 'ReadWritePaths'):
                    check(bad not in unit_text, f'EL7 {unit_name} must not contain {bad}')
    rec_count = len(tags.get(TAG['RECOMMENDNAME'], []))
    print(f'{Path(path).name}: OK ({n} files, {config_count} config, '
          f'{len(names)} requires, {rec_count} recommends)')
    return tags[TAG['BUILDTIME']][0]


def main() -> None:
    os.umask(0o022)
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--compat', action='store_true', help='package build/compat/bin glibc 2.28 (default)')
    parser.add_argument('--el7', action='store_true', help='package dedicated RHEL 7.9 (glibc 2.17, systemd 219) .el7_9.x86_64.rpm')
    parser.add_argument('--native', action='store_true', help='package the native host-glibc Linux bundle')
    parser.add_argument('--bin-dir', type=Path, help='package binaries from this directory (implies --compat)')
    parser.add_argument('--linux-tar', type=Path, help='use an existing Linux bundle archive')
    parser.add_argument('--out-dir', type=Path, help='output directory (default dist/)')
    parser.add_argument('--verify', type=Path, metavar='RPM', help='validate an RPM and exit')
    args = parser.parse_args()
    if args.verify:
        try:
            verify_rpm(args.verify)
        except VerifyError as exc:
            sys.exit(f'{args.verify}: INVALID: {exc}')
        return
    if args.native and (args.compat or args.el7 or args.bin_dir is not None):
        parser.error('--native cannot be combined with --compat, --el7 or --bin-dir')
    use_compat = not args.native
    out = build_rpm(args.linux_tar, args.out_dir, use_compat, args.bin_dir, el7=args.el7)
    verify_rpm(out)


if __name__ == '__main__':
    main()
