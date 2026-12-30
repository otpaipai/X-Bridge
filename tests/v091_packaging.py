#!/usr/bin/env python3
"""Fast regression tests for preview packaging and runtime preflight.

Runs quickly with zero network, root, systemd, or pre-existing dist/ inputs.
"""
import ast
from contextlib import redirect_stderr, redirect_stdout
import gzip
import importlib.machinery
import importlib.util
import io
import os
from pathlib import Path
import re
import shutil
import socket
import stat
import subprocess as sp
import sys
import tarfile
import tempfile
from types import SimpleNamespace
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]


def load_module(name: str, path: Path):
    loader = importlib.machinery.SourceFileLoader(name, str(path))
    spec = importlib.util.spec_from_loader(name, loader)
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


def _assert_python36_ast(src: str, filename: str) -> None:
    tree = ast.parse(src, filename=filename)
    for node in ast.walk(tree):
        assert not isinstance(node, ast.NamedExpr), f'Python 3.8+ walrus operator at line {node.lineno}'
        if isinstance(node, ast.Subscript) and isinstance(node.value, ast.Name):
            if node.value.id in ('tuple', 'list', 'dict', 'set', 'frozenset', 'type'):
                raise AssertionError(f'Python 3.9+ builtin generic {node.value.id}[...] at line {node.lineno}')
        if isinstance(node, ast.BinOp) and isinstance(node.op, ast.BitOr):
            for parent in ast.walk(tree):
                if isinstance(parent, (ast.FunctionDef, ast.AsyncFunctionDef)):
                    annos = [parent.returns] + [a.annotation for a in parent.args.args]
                    if node in [x for x in annos if x is not None]:
                        raise AssertionError(f'Python 3.10+ PEP 604 union annotation at line {node.lineno}')
        if isinstance(node, ast.Call):
            if isinstance(node.func, ast.Attribute) and node.func.attr in ('isascii', 'removeprefix', 'removesuffix'):
                raise AssertionError(f'Python 3.7+/3.9+ str method .{node.func.attr}() at line {node.lineno}')
            if isinstance(node.func, ast.Attribute) and node.func.attr == 'run':
                bad_kw = {kw.arg for kw in node.keywords} & {'capture_output', 'text'}
                assert not bad_kw, f'Python 3.7+ subprocess.run kwargs {bad_kw} at line {node.lineno}'


def test_python36_activator_compat() -> None:
    """#02: xb-activate-daemon.py must parse and run on Python 3.6 (EL8 platform-python)."""
    path = ROOT / 'packaging/assets/bin/xb-activate-daemon.py'
    src = path.read_text(encoding='utf-8')
    _assert_python36_ast(src, str(path))

    # Also verify runtime validation across ASCII, non-ASCII, and boundary UIDs.
    mod = load_module('xb_activate_daemon_py36_test', path)
    assert mod.validate_target_uid('1000') == (1000, b'')
    assert mod.validate_target_uid('100005') == (100005, b'')
    for bad in ('', '0', '999', '65534', '4294967295', '-1', '1000 ', ' 1000', '²', '١٠٠٠', 'abc'):
        uid, err = mod.validate_target_uid(bad)
        assert uid is None and err.startswith(b'ERR '), f'expected rejection for {bad!r}, got {(uid, err)!r}'


def _parse_env_like_wrapper(snippet: str, var_name: str) -> list[str]:
    """Execute snippet with the exact bash mode and read -r -a used by xb-{node,session}-serve."""
    script = (
        'set -euo pipefail\n'
        f'{snippet}\n'
        'EXTRA=()\n'
        f'if [[ -n "${{{var_name}:-}}" ]]; then read -r -a EXTRA <<<"${{{var_name}}}"; fi\n'
        'printf "%s\\n" "${EXTRA[@]}"\n'
    )
    res = sp.run(['bash', '-c', script], stdout=sp.PIPE, stderr=sp.PIPE, universal_newlines=True, check=True)
    return res.stdout.splitlines()


def test_node_env_examples_parse_safely() -> None:
    """#03: node.env and docs/deployment.md examples must source cleanly under bash strict mode."""
    expected_node = [
        '--clipboard-policy', 'c2s-only',
        '--file-policy', 'upload-only',
        '--audit-log', '/var/lib/xbridge-node/audit.jsonl',
    ]
    expected_session = ['--clipboard-policy', 'c2s-only', '--file-policy', 'upload-only']

    node_env = (ROOT / 'packaging/assets/config/xbridge/node.env').read_text(encoding='utf-8')
    assert 'never passed through a shell' not in node_env
    node_examples = [
        ln.lstrip('#').strip()
        for ln in node_env.splitlines()
        if re.match(r'^#\s+XBRIDGE_(NODE|SESSION)_EXTRA_ARGS=', ln)
    ]
    assert len(node_examples) == 2, f'expected 2 commented DLP examples in node.env, found {node_examples!r}'
    assert _parse_env_like_wrapper(node_examples[0], 'XBRIDGE_NODE_EXTRA_ARGS') == expected_node
    assert _parse_env_like_wrapper(node_examples[1], 'XBRIDGE_SESSION_EXTRA_ARGS') == expected_session

    deployment = (ROOT / 'docs/deployment.md').read_text(encoding='utf-8')
    doc_node = re.findall(r'^XBRIDGE_NODE_EXTRA_ARGS=.*$', deployment, re.M)
    doc_session = re.findall(r'^XBRIDGE_SESSION_EXTRA_ARGS=.*$', deployment, re.M)
    assert doc_node, 'missing XBRIDGE_NODE_EXTRA_ARGS example in docs/deployment.md'
    assert doc_session, 'missing XBRIDGE_SESSION_EXTRA_ARGS example in docs/deployment.md'
    for line in doc_node:
        assert _parse_env_like_wrapper(line, 'XBRIDGE_NODE_EXTRA_ARGS') == expected_node
    for line in doc_session:
        assert _parse_env_like_wrapper(line, 'XBRIDGE_SESSION_EXTRA_ARGS') == expected_session


def test_github_safe_preview_filenames_and_defaults() -> None:
    """#05 & #06: .preview filenames match GitHub Releases while metadata retains ~preview."""
    deb = load_module('xbridge_deb_v091_test', ROOT / 'packaging/deb.py')
    rpm = load_module('xbridge_rpm_v091_test', ROOT / 'packaging/rpm.py')
    bundle = load_module('xbridge_bundle_v091_test', ROOT / 'packaging/bundle.py')

    ver = deb.VERSION
    assert ver == bundle.VERSION
    assert '~' not in deb.DEB_NAME and deb.DEB_NAME == f'xbridge_{ver}.preview-1_amd64.deb'
    assert deb.DEB_VERSION == f'{ver}~preview-1'
    assert '~' not in rpm.RPM_NAME and rpm.RPM_NAME == f'xbridge-{ver}.preview-1.el8.x86_64.rpm'
    assert rpm.VERSION == f'{ver}~preview' and rpm.EVR == f'{ver}~preview-1.el8'
    assert '~' not in rpm.RPM_NAME_EL7 and rpm.RPM_NAME_EL7 == f'xbridge-{ver}.preview-1.el7_9.x86_64.rpm'
    assert rpm.EVR_EL7 == f'{ver}~preview-1.el7_9'
    assert bundle.zip_date_time(0) == (1980, 1, 1, 0, 0, 0)
    assert bundle.zip_date_time(1798601044)[:3] == (2026, 12, 30)

    # Default compat mode on both .deb and .rpm builders (#06).
    assert 'compat: bool = True' in (ROOT / 'packaging/deb.py').read_text(encoding='utf-8')
    assert 'compat=True' in (ROOT / 'packaging/rpm.py').read_text(encoding='utf-8')
    release_sh = (ROOT / 'packaging/release.sh').read_text(encoding='utf-8')
    assert 'mktemp -d "$OUT_DIR/.xbridge-release.' in release_sh
    assert 'sha256sum -c SHA256SUMS' in release_sh
    assert '--skip-build' not in release_sh
    assert 'rm -f' not in release_sh
    assert 'os.replace(stage / name, out_dir / name)' in release_sh


def test_runtime_on_minimal_desktops() -> None:
    """Simulate desktop choices without depending on the builder's installed desktop."""
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        tool_dir = root / 'tools'
        tool_dir.mkdir()
        script = root / 'check-runtime.sh'
        # Map Xvfb's absolute rules path into the fixture, including on hosts
        # that have no XKB data installed. PATH isolates the program checks.
        rules = root / 'evdev'
        rules.touch()
        preflight = (ROOT / 'packaging/check-runtime.sh').read_text()
        script.write_text(preflight.replace('/usr/share/X11/xkb/rules/evdev', './evdev'))
        script.chmod(0o755)
        for tool in ('bash', 'dirname', 'grep', 'df', 'awk'):
            (tool_dir / tool).symlink_to(shutil.which(tool))
        for name in ('xb-server', 'xb-client', 'xb-pam-auth', 'xb-replay', 'Xvfb'):
            (root / name).symlink_to('/bin/true')
        for name in ('ldd', 'dbus-run-session', 'xkbcomp', 'xterm'):
            (tool_dir / name).symlink_to('/bin/true')

        def check(expected: int) -> str:
            run = sp.run([script], env={'PATH': str(tool_dir)}, text=True, capture_output=True, timeout=10)
            assert run.returncode == expected, (run.returncode, run.stdout, run.stderr)
            return run.stdout + run.stderr

        terminal = check(0)
        assert 'optional XFCE' in terminal and 'optional --desktop xterm' not in terminal
        (tool_dir / 'xfwm4').symlink_to('/bin/true')
        assert 'optional light-eda' not in check(0)
        (tool_dir / 'xterm').unlink()
        assert 'optional light-eda' in check(0)  # Custom xstartup remains possible.
        (tool_dir / 'xfce4-terminal').symlink_to('/bin/true')
        assert 'optional light-eda' not in check(0)
        for program in ('dbus-run-session', 'xkbcomp'):
            (tool_dir / program).unlink()
            assert f'missing {program}' in check(1)
            (tool_dir / program).symlink_to('/bin/true')
        rules.unlink()
        assert 'missing XKB keyboard data' in check(1)
        rules.touch()
        (tool_dir / 'ldd').unlink()
        (tool_dir / 'ldd').symlink_to('/bin/false')
        assert 'Xvfb' in check(1)


def test_auth_preflight() -> None:
    """Exercise mixed NSS, remote account checks and rpmnew without system PAM."""
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        runtime = root / 'check-runtime.sh'
        src = (ROOT / 'packaging/check-runtime.sh').read_text()
        runtime.write_text(src.replace('/etc/pam.d/', tmp + '/')
                           .replace('/etc/nsswitch.conf', tmp + '/nsswitch.conf')
                           .replace('/run/systemd/system', tmp + '/system')
                           .replace('/usr/bin/getent', tmp + '/getent')
                           .replace('(( EUID == 0 ))', 'true'))
        runtime.chmod(0o755)
        (root / 'nsswitch.conf').write_text('passwd: files sss nis\n')
        for service in ('xbridge', 'xbridge-session'):
            stack = (ROOT / 'packaging/assets/config/pam.d' / (service + '.rpm')).read_text()
            (root / service).write_text(stack)
        (root / 'xbridge.rpmnew').touch()
        for name, script in {
            'runuser': 'test "$1 $2 $3" = "-u xbridge-node --" || exit 1\nshift 3\nexec "$@"',
            'getent': '''case "$*" in
                "-s files "*) exit 2 ;;
                "-s nis "*) uid=1002 ;;
                *"passwd -- alice") uid=1001 ;;
                *) exit 2 ;;
            esac
            echo "alice:MASKED-FIELD:$uid:10:Alice:/home/alice:/bin/csh"''',
            'xb-pam-auth': 'echo "$@"\nexit "${PROBE_STATUS:-0}"',
            'xb-sssd-ad': 'test "$#" -eq 0 || exit 2\necho inspect-sssd\nexit 1',
            'systemctl': 'test "$*" = "is-active --quiet sssd.service" || exit 2\nexit 3',
        }.items():
            (root / name).write_text('#!/bin/sh\n' + script + '\n')
            (root / name).chmod(0o755)

        def probe(*args, status=0):
            env = {'PATH': f'{tmp}:/usr/bin:/bin', 'PROBE_STATUS': str(status)}
            r = sp.run([runtime, '--auth', *args], text=True, env=env,
                       capture_output=True, timeout=5)
            assert 'MASKED-FIELD' not in r.stdout + r.stderr
            return r

        assert probe().returncode == 2
        assert probe('-bad').returncode == 2
        assert probe('unknown').returncode == 1
        assert 'requires' in probe('alice').stderr
        (root / 'password-auth').touch()
        mixed = probe('alice', '192.0.2.1')
        assert mixed.returncode == 1 and 'Conflicting' in mixed.stderr, mixed
        assert '--check-account alice 192.0.2.1' in mixed.stdout and '.rpmnew' in mixed.stdout
        assert 'inspect-sssd' not in mixed.stdout
        (root / 'nsswitch.conf').write_text('passwd: files sss # nis\n')
        denied = probe('alice', status=1)
        assert denied.returncode == 1 and 'inspect-sssd' in denied.stdout
        ok = probe('alice')
        assert ok.returncode == 0 and 'sss uid:gid=1001:10' in ok.stdout, ok
        assert 'inspect-sssd' in ok.stdout and 'fresh password login' in ok.stdout
        (root / 'system').mkdir()
        assert 'systemctl start sssd' in probe('unknown').stderr


def test_restart_self() -> None:
    """No signals, systemctl actions or host services in these tests."""
    path = ROOT / 'packaging/assets/bin/xb-restart-self.py'
    _assert_python36_ast(path.read_text(), str(path))
    helper = load_module('xb_restart_self_test', path)
    uid = 10750
    unit = 'xbridge-session@10750.service'
    sock = '/run/xbridge-10750/service.sock'
    active = ('active', 431)
    new = ('active', 512)

    def run(states, lists=(), check=False, fail='', user=uid, argv=None, force=False):
        if argv is None:
            argv = [helper.SERVER, 'serve', '--managed', '--socket', sock]
        with patch.object(helper.os, 'getuid', return_value=user), \
             patch.object(helper.os, 'geteuid', return_value=user), \
             patch.object(helper.os, 'lstat', return_value=SimpleNamespace(st_mode=stat.S_IFSOCK)), \
             patch.object(helper.os, 'pidfd_open', create=True, side_effect=OSError(helper.errno.ENOSYS, 'EL8')), \
             patch.object(helper.os, 'kill') as stop, \
             patch.object(Path, 'exists', return_value=False), \
             patch.object(Path, 'stat', return_value=SimpleNamespace(st_uid=uid)), \
             patch.object(Path, 'read_bytes', return_value=b'\0'.join(os.fsencode(a) for a in argv)), \
             patch.object(helper, 'state', side_effect=states) as state, \
             patch.object(helper, 'activate') as start, \
             patch.object(helper.subprocess, 'check_output', side_effect=lists) as query, \
             redirect_stdout(io.StringIO()):
            try:
                helper.restart(check, force)
            except helper.Refused as exc:
                assert fail and fail in str(exc), exc
            else:
                assert not fail
            assert all(args == (unit,) for args, _ in state.call_args_list)
            if force:
                query.assert_not_called()
            else:
                assert all(args[0] == [helper.SERVER, 'list', '--socket', sock, '--json']
                           for args, _ in query.call_args_list)
            assert all(args == (uid,) for args, _ in start.call_args_list)
            if fail or check:
                stop.assert_not_called()
                if check or len(lists) <= 1:
                    start.assert_not_called()
            else:
                stop.assert_called_once_with(active[1], helper.signal.SIGTERM)
                assert start.call_count == 2

    run([], user=0, fail='without sudo')
    run([active], argv=['other-process'], fail='MainPID')
    run([active], argv=[helper.SERVER, 'serve', '--managed', '--socket', '/run/xbridge-1001/service.sock'],
        fail='MainPID')
    run([active], [b'[]'], check=True)
    run([active], [b'[{"busy":false}]'], fail='Desktops still exist')
    run([active], [sp.CalledProcessError(1, [helper.SERVER, 'list'], stderr=b'Error: X-Bridge version mismatch')],
        fail='--force')
    run([active, active], [b'[]', b'[{"busy":true}]'], fail='Desktops still exist')
    run([active, new], [b'[]', b'[]'], fail='Service changed')
    run([active, active, ('inactive', 0), new], [b'[]', b'[]'])
    run([active, active, ('inactive', 0), new], force=True)


def test_sssd_install_check() -> None:
    """Exercise all scriptlets without systemd or a host SSSD installation."""
    for rel in ('debian/postinst', 'rpm/postin.sh', 'rpm/postin.el7.sh'):
        script = (ROOT / 'packaging/assets' / rel).read_text()
        marker = '# SSSD preflight' if rel.startswith('rpm/') else '# Read-only SSSD preflight'
        section = script.split(marker, 1)[1].split('# End SSSD preflight', 1)[0]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            probe = root / 'probe'
            probe.write_text('#!/bin/sh\necho "probe $#"\nfor arg; do echo "arg=$arg"; done\nexit 1\n')
            probe.chmod(0o755)
            section = section.replace('/etc/sssd', tmp).replace('/opt/xbridge/xb-sssd-ad', str(probe))
            def check(domain=''):
                return sp.run(['sh', '-eu', '-c', section], capture_output=True, text=True, check=True,
                              env=dict(os.environ, XBRIDGE_SSSD_AD=domain))
            assert 'probe' not in check().stdout
            if rel.startswith('rpm/'):
                assert 'no SSSD configuration' in check('auto').stderr
            (root / 'conf.d').mkdir()
            for path in (root / 'conf.d/01-site.conf', root / 'sssd.conf'):
                path.write_text('[sssd]\n')
                result = check()
                assert result.stdout.splitlines().count('probe 0') == 1
                assert '--auth USER CLIENT_IP' in result.stderr
                for domain in ('auto', 'hpc.test', 'invalid --remove'):
                    result = check(domain)
                    if rel.startswith('rpm/'):
                        extra = [] if domain == 'auto' else ['arg=--domain=' + domain]
                        assert result.stdout.splitlines()[1:] == [
                            'probe ' + str(1 + len(extra)), 'arg=--apply-and-restart', *extra]
                        assert 'SSSD setup failed' in result.stderr
                    else:
                        assert 'probe 0' in result.stdout
                assert path.read_text() == '[sssd]\n'


def test_sssd_ad_policy() -> None:
    """No system settings, PAM, directory service, or real credentials involved."""
    path = ROOT / 'packaging/assets/bin/xb-sssd-ad.py'
    _assert_python36_ast(path.read_text(), str(path))
    ad = load_module('xb_sssd_ad_test', path)
    base = ('[sssd]\ndomains = hpc.test\n[domain/hpc.test]\nid_provider = ad\naccess_provider = ad\n'
            'ldap_default_authtok = DO-NOT-PRINT%1\n')
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        snippets = root / 'conf.d'
        snippets.mkdir(mode=0o700)
        conf = root / 'sssd.conf'
        conf.touch(mode=0o600)
        conf.write_text(base)
        managed = snippets / '90-xbridge-hpc.test.conf'

        def run(action='', domain=None, fail='', checks=(), ctl=()):
            args = SimpleNamespace(apply=action == 'apply', activate=action == 'install',
                                   remove=action == 'remove', domain=domain)
            output = io.StringIO()
            calls = []
            service_calls = []
            existed = managed.exists()

            def command(argv, **kw):
                if argv[0] == '/usr/bin/systemctl':
                    op, code, state, published = ctl[len(service_calls)]
                    assert argv[1:] == [*op.split(), 'sssd.service']
                    assert managed.exists() == published
                    service_calls.append(op)
                    return SimpleNamespace(returncode=code, stdout=state)
                assert argv == ['/usr/sbin/sssctl', 'config-check']
                calls.append(managed.exists())
                return SimpleNamespace(returncode=checks[len(calls) - 1])

            with patch.object(ad.subprocess, 'run', command), redirect_stdout(output), redirect_stderr(output):
                try:
                    status = ad.run(root, args)
                except (OSError, ad.PolicyError) as exc:
                    assert fail and fail in str(exc), exc
                    print(exc)
                else:
                    assert not fail and (status == 0 or not action)
            assert 'DO-NOT-PRINT' not in output.getvalue()
            assert calls == [existed, True][:len(checks)]
            assert len(service_calls) == len(ctl)
            return output.getvalue()

        show = 'show --property=ActiveState'
        active = (show, 0, b'ActiveState=active\n', False)
        restart = ('restart', 0, b'', True)
        ready = ('is-active --quiet', 0, b'', True)
        restore = (('restart', 0, b'', False), ('is-active --quiet', 0, b'', False))
        assert 'restarted and active' in run('install', checks=(0, 0), ctl=(active, restart, ready))
        assert 'Both PAM services' in run('install', domain='hpc.test')
        run('remove')
        assert 'next SSSD start' in run('install', checks=(0, 0), ctl=((show, 0, b'ActiveState=inactive', False),))
        run('remove')
        run('install', checks=(0,), ctl=((show, 0, b'ActiveState=failed', False),), fail='stable state')
        run('install', checks=(0, 1), ctl=(active,), fail='validation failed')
        failure = ('restart', 1, b'', True)
        for failed in ((failure,), (restart, ('is-active --quiet', 3, b'', True))):
            result = run('install', checks=(0, 0), ctl=(active, *failed, *restore), fail='systemctl')
            assert 'active again' in result and not managed.exists()
        run('install', checks=(0, 0), ctl=(active, failure, ('restart', 1, b'', False)), fail='recovery failed')
        assert not list(snippets.iterdir()) and conf.read_text() == base

        # EL8 ships service-owned directories, but private files belong to
        # root. Never authorize a same-named user returned by remote NSS.
        service_uid = os.geteuid() + 100
        service_gid = os.getegid() + 101
        record = f'sssd:x:{service_uid}:{service_gid}:Service:/:/sbin/nologin\n'.encode()
        for entries, expected in [(b'', None), (record, (service_uid, service_gid)),
                                  (record * 2, None), (b'sssd:x:bad:bad::/:/bin/false\n', None)]:
            with patch('builtins.open', return_value=io.BytesIO(entries)) as accounts:
                assert ad.local_sssd_account() == expected
                accounts.assert_called_once_with('/etc/passwd', 'rb')

        fstat = os.fstat
        def el8_dir(fd):
            st = fstat(fd)
            if st.st_ino not in (root.stat().st_ino, snippets.stat().st_ino):
                return st
            return SimpleNamespace(st_uid=service_uid, st_gid=service_gid, st_mode=st.st_mode)

        root.chmod(0o700)
        snippets.chmod(0o711)
        with patch.object(ad.os, 'fstat', el8_dir):
            for account in (None, (service_uid + 1, service_gid), (service_uid, service_gid + 1)):
                with patch.object(ad, 'local_sssd_account', return_value=account):
                    assert 'mode=0700' in run(fail='ownership')
                    run('apply', fail='ownership')
            with patch.object(ad, 'local_sssd_account', return_value=(service_uid, service_gid)):
                assert 'Unmapped' in run()
                run('apply', checks=(0, 0))
                assert 'Both PAM services' in run()
                run('remove', domain='hpc.test')
                assert not managed.exists()
                for folder in (root, snippets):
                    old = folder.stat().st_mode & 0o777
                    folder.chmod(0o775)
                    run('apply', fail='permissions')
                    folder.chmod(old)
        try:
            ad.check_owner(conf, SimpleNamespace(st_uid=service_uid, st_gid=service_gid,
                                                st_mode=conf.stat().st_mode), service=(service_uid, service_gid))
        except ad.PolicyError:
            pass
        else:
            raise AssertionError('The EL8 directory exception must not extend to config files')
        snippets.rename(root / 'actual')
        snippets.symlink_to(root / 'actual', target_is_directory=True)
        for action in ('', 'apply', 'remove'):
            run(action, domain='hpc.test', fail='conf.d')
        snippets.unlink()
        (root / 'actual').rename(snippets)
        assert '--domain hpc.test --apply' in run() and not managed.exists()
        run('apply', fail='validation failed', checks=(1,))
        run('apply', fail='validation failed', checks=(0, 1))
        assert not list(snippets.iterdir())
        assert 'NOT been restarted' in run('apply', checks=(0, 0))
        assert managed.stat().st_mode & 0o777 == 0o600
        rules = [s for s in managed.read_text().splitlines() if not s.startswith('#')]
        assert rules == ['[domain/hpc.test]', 'ad_gpo_map_remote_interactive = +xbridge, +xbridge-session']
        inode = managed.stat().st_ino
        assert 'Both PAM services' in run('apply') and inode == managed.stat().st_ino
        data = managed.read_bytes()
        managed.write_bytes(data + b'# site edits\n')
        run('remove', fail='modified')
        managed.write_bytes(data)
        run('remove')
        assert not managed.exists() and conf.read_text() == base
        managed.symlink_to(conf)
        run('apply', fail='symlink')
        managed.unlink()
        managed.touch(mode=0o600)
        managed.write_text('# unrelated\n')
        run('apply', fail='File exists', checks=(0,))
        assert managed.read_text() == '# unrelated\n'
        managed.unlink()
        for key, err in (
            ('ad_gpo_map_deny = +xbridge', 'ad_gpo_map_deny'),
            ('ad_gpo_map_service = +xbridge-session', 'ad_gpo_map_service'),
            ('ad_gpo_map_remote_interactive = -xbridge', 'Existing rule'),
            ('ad_gpo_default_right = network', 'Custom'),
            ('ad_gpo_access_control = permissive', 'enforcement'),
            ('ad_gpo_access_control = disabled', 'enforcement'),
        ):
            conf.write_text(base + '    ' + key + '\n')
            run('apply', fail=err)
            run('install', fail=err)
            assert not managed.exists()
        conf.write_text(base.replace('access_provider = ad', 'access_provider = simple'))
        run('apply', fail='simple access provider')
        conf.write_text(base + 'ad_gpo_default_right = remote_interactive\n')
        assert 'Both PAM services' in run('apply') and not managed.exists()
        conf.write_text(base.replace('domains = hpc.test', 'domains = hpc.test, second.test') +
                        '[domain/second.test]\nid_provider=ad\naccess_provider=ad\n')
        run('apply', fail='Multiple domains')
        run('install', fail='Multiple domains')
        run('apply', domain='../other', fail='active domain')
        run('install', domain='hpc.test', checks=(0, 0), ctl=(active, restart, ready))
        assert 'second.test' not in managed.read_text()
        conf.write_text(base + 'ad_gpo_map_remote_interactive = +custom\n')
        run('apply', domain='hpc.test', fail='Ambiguous')
        run('remove', domain='../other', fail='Invalid domain')
        run('remove', domain='hpc.test')
        conf.write_text(base)
        custom = snippets / '10-site.conf'
        custom.touch(mode=0o600)
        custom.write_text('[domain/hpc.test]\nad_gpo_map_remote_interactive = +site, +xbridge, -cockpit\n')
        assert 'append only: +xbridge-session' in run('apply', fail='append only')
        run('install', fail='append only')
        assert '+site, +xbridge, -cockpit' in custom.read_text() and not managed.exists()
        custom.write_text('[domain/hpc.test]\nDO-NOT-PRINT malformed line\n')
        run('apply', fail='parse')
        custom.chmod(0o644)
        run('apply', fail='permissions')


def test_service_preflight() -> None:
    """Use the effective subsystem list, including on hosts ignoring sshd_config.d."""
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        sshd = root / 'sshd'
        runtime = root / 'check-runtime.sh'
        text = (ROOT / 'packaging/check-runtime.sh').read_text()
        runtime.write_text(text.replace('/usr/sbin/sshd', str(sshd)))
        runtime.chmod(0o755)
        for line, ok in [('subsystem sftp internal-sftp', False),
                         ('subsystem xbridge /opt/xbridge/xb-gateway-old', False),
                         ('subsystem xbridge /opt/xbridge/xb-gateway', True)]:
            sshd.write_text(f'#!/bin/sh\ntest "$1" = "-T" || exit 1\necho "{line}"\n')
            sshd.chmod(0o755)
            result = sp.run([runtime, '--ssh'], text=True, capture_output=True, timeout=5)
            assert (result.returncode == 0) == ok, result
            if not ok:
                assert 'before Match' in result.stderr and 'Subsystem xbridge' in result.stderr
        for part in ('system/xbridge-session@.service', 'user/xbridge.service'):
            unit = (ROOT / 'packaging/assets/systemd' / part).read_text()
            assert 'Type=notify' in unit and 'RestartPreventExitStatus=78' in unit
        node_unit = (ROOT / 'packaging/assets/systemd/system/xbridge-node.service').read_text()
        assert 'Type=notify' in node_unit and 'TimeoutStartSec=30s' in node_unit
        # A disabled linger must block personal startup before creating any profiles.
        loginctl = root / 'loginctl'
        loginctl.write_text('#!/bin/sh\necho Linger=no\n')
        loginctl.chmod(0o755)
        check = root / 'personal'
        text = (ROOT / 'packaging/assets/bin/xb-user-serve').read_text()
        check.write_text(text.replace('/run/xbridge-', str(root / 'xbridge-'))
                         .replace('/etc/xbridge/', str(root / 'site') + '/')
                         .replace('/opt/xbridge/xb-server', '/bin/true'))
        check.chmod(0o755)
        result = sp.run([check, '--systemd'], env={'PATH': f'{root}:/usr/bin:/bin', 'HOME': tmp},
                        text=True, capture_output=True, timeout=5)
        assert result.returncode == 78 and 'enable-linger' in result.stderr, result
        loginctl.write_text('#!/bin/sh\necho Linger=yes\n')
        for config, hint in [({}, '127.0.0.1:14501'),
                             ({'XBRIDGE_LISTEN': '127.0.0.1:16008'}, '127.0.0.1:16008'),
                             ({'XBRIDGE_LISTEN': ''}, 'TLS disabled'),
                             ({'XBRIDGE_NO_LISTEN': '1'}, 'TLS disabled')]:
            env = {'PATH': f'{root}:/usr/bin:/bin', 'HOME': tmp, 'XDG_RUNTIME_DIR': tmp, **config}
            output = sp.check_output([check, '--check'], env=env, text=True, timeout=5)
            assert hint in output and f'{tmp}/xbridge/service.sock' in output, output
            if config:
                assert '127.0.0.1:14501' not in output, output
            assert not (root / 'xbridge').exists(), 'preflight created a runtime directory'


def test_personal_port_conflict_and_own_service() -> None:
    """v0.9.4 Task 1: detect port conflicts with exit 78 without false-positiving own service."""
    serve_src = (ROOT / 'packaging/assets/bin/xb-user-serve').read_text(encoding='utf-8')
    match = re.search(r"python3 - \"\$mode\" \"\$listen_addr\" \"\$service_sock\" <<'PY'\n(.*?)\nPY\n", serve_src, re.S)
    assert match, 'missing inline port check in xb-user-serve'
    _assert_python36_ast(match.group(1), 'xb-user-serve:check_personal_listen_port')

    user_env = (ROOT / 'packaging/assets/config/xbridge/user.env').read_text(encoding='utf-8')
    assert 'XBRIDGE_NO_LISTEN=1' in user_env

    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        loginctl = root / 'loginctl'
        loginctl.write_text('#!/bin/sh\necho Linger=yes\n')
        loginctl.chmod(0o755)
        fake_server = root / 'xb-server'
        fake_server.write_text('#!/bin/sh\necho "check-desktop called: $*"\n')
        fake_server.chmod(0o755)
        wrapper = root / 'xb-user-serve'
        wrapper.write_text(
            serve_src.replace('/run/xbridge-', str(root / 'xbridge-'))
            .replace('/etc/xbridge/', str(root / 'site') + '/')
            .replace('/opt/xbridge/xb-server', str(fake_server))
        )
        wrapper.chmod(0o755)
        base_env = {'PATH': f'{root}:/usr/bin:/bin', 'HOME': tmp, 'XDG_RUNTIME_DIR': tmp}

        # 1. Another listener holds the port -> both --check and --systemd fail cleanly with 78.
        blocker = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        blocker.bind(('127.0.0.1', 0))
        blocker.listen(1)
        port = blocker.getsockname()[1]
        try:
            for flag in ('--check', '--systemd'):
                res = sp.run([wrapper, flag], env={**base_env, 'XBRIDGE_LISTEN': f'127.0.0.1:{port}'},
                             text=True, capture_output=True, timeout=5)
                assert res.returncode == 78, (flag, res.returncode, res.stdout, res.stderr)
                assert f'127.0.0.1:{port}' in res.stderr, res.stderr
                assert 'XBRIDGE_NO_LISTEN=1' in res.stderr and 'XBRIDGE_LISTEN=127.0.0.1:' in res.stderr, res.stderr
                assert 'xbridge-node.service' in res.stderr, res.stderr
                assert not (root / 'xbridge').exists(), 'port conflict must not create runtime dir'
            # SSH-only skips the occupied port cleanly.
            ok_ssh = sp.run([wrapper, '--check'],
                            env={**base_env, 'XBRIDGE_LISTEN': f'127.0.0.1:{port}', 'XBRIDGE_NO_LISTEN': '1'},
                            text=True, capture_output=True, timeout=5)
            assert ok_ssh.returncode == 0 and 'TLS disabled' in ok_ssh.stdout, ok_ssh
        finally:
            blocker.close()

        # 2. Malformed, hostname, or over-long XBRIDGE_LISTEN fails with exit 78 and no DNS.
        for bad in (
            'invalid', 'localhost:14501', 'example.com:14501', '[127.0.0.1]:14501',
            '::1:14501', '127.0.0.1:0', '127.0.0.1:000001', '127.0.0.1:70000',
            '127.0.0.1:9999999999', '127.0.0.1:abc', '[::1',
        ):
            res = sp.run([wrapper, '--check'], env={**base_env, 'XBRIDGE_LISTEN': bad},
                         text=True, capture_output=True, timeout=5)
            assert res.returncode == 78 and 'XBRIDGE_NO_LISTEN=1' in res.stderr, (bad, res)

        # 3. Same process holding BOTH service.sock and TCP listener is recognized as own service,
        #    and --check still executes check-desktop.
        sock_dir = root / 'xbridge'
        sock_dir.mkdir(mode=0o700)
        sock_path = sock_dir / 'service.sock'
        helper_code = (
            'import socket, sys\n'
            'u = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n'
            'u.bind(sys.argv[1]); u.listen(1)\n'
            't = socket.socket(socket.AF_INET, socket.SOCK_STREAM)\n'
            't.bind(("127.0.0.1", 0)); t.listen(1)\n'
            'print(t.getsockname()[1], flush=True)\n'
            'sys.stdin.read()\n'
        )
        owner = sp.Popen([sys.executable, '-c', helper_code, str(sock_path)],
                         stdin=sp.PIPE, stdout=sp.PIPE, text=True)
        try:
            own_port = int(owner.stdout.readline().strip())
            chk = sp.run([wrapper, '--check'], env={**base_env, 'XBRIDGE_LISTEN': f'127.0.0.1:{own_port}'},
                         text=True, capture_output=True, timeout=5)
            assert chk.returncode == 0, (chk.returncode, chk.stdout, chk.stderr)
            assert 'already running' in chk.stdout and f'127.0.0.1:{own_port}' in chk.stdout, chk.stdout
            assert 'check-desktop called:' in chk.stdout, chk.stdout
            assert f'Personal socket: {sock_path}' in chk.stdout, chk.stdout
            sd = sp.run([wrapper, '--systemd'], env={**base_env, 'XBRIDGE_LISTEN': f'127.0.0.1:{own_port}'},
                        text=True, capture_output=True, timeout=5)
            assert sd.returncode == 78 and 'already running' in sd.stdout, sd
            assert 'another user' not in sd.stderr, sd.stderr
        finally:
            owner.stdin.close()
            owner.wait(timeout=5)


def test_deb_sshd_dropin_and_install_hints() -> None:
    """v0.9.4 Task 3: DEB removes unmodified sshd drop-in on remove, preserves custom edits, and documents footprints."""
    deb = load_module('xbridge_deb_v094_test', ROOT / 'packaging/deb.py')
    conffiles = (ROOT / 'packaging/assets/debian/conffiles').read_text(encoding='utf-8').splitlines()
    assert '/etc/ssh/sshd_config.d/xbridge.conf' not in conffiles

    default_conf = (ROOT / 'packaging/assets/config/sshd_config.d/xbridge.conf').read_text(encoding='utf-8')
    postinst_src = (ROOT / 'packaging/assets/debian/postinst').read_text(encoding='utf-8')
    postrm_src = (ROOT / 'packaging/assets/debian/postrm').read_text(encoding='utf-8')
    m = re.search(r"cat >\"\$default_tmp\" <<'EOF'\n(.*?)EOF\n", postrm_src, re.S)
    assert m and m.group(1) == default_conf, 'postrm default sshd drop-in text drifted from asset file'

    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        tar = root / 'tiny.tar.gz'
        with tarfile.open(tar, 'w:gz') as archive:
            entries = {
                'BUILD.txt': b'SOURCE_DATE_EPOCH=123\nsource sha256 ' + b'0' * 64 + b'\n',
                'notices/cargo.txt': b'notice',
            }
            for cmd in ('xb-server', 'xb-client', 'xb-restart-self', 'xb-replay'):
                raw = (ROOT / 'packaging/assets/man' / f'{cmd}.1').read_text(encoding='utf-8')
                entries[f'man/man1/{cmd}.1'] = raw.replace('@VERSION@', '1.1.1-preview').encode('utf-8')
            for name, data in entries.items():
                member = tarfile.TarInfo('tiny/' + name)
                member.size = len(data)
                archive.addfile(member, io.BytesIO(data))

        deb_stage = root / 'deb'
        deb.populate_stage(deb_stage, tar, 'deb')
        assert not (deb_stage / 'etc/ssh/sshd_config.d/xbridge.conf').exists()
        assert (deb_stage / 'usr/share/xbridge/sshd_config.d/xbridge.conf').read_text(encoding='utf-8') == default_conf
        assert not (deb_stage / 'opt/xbridge/sshd_config.d/xbridge.conf').exists()
        assert os.readlink(deb_stage / 'usr/bin/xb-restart-self') == '/opt/xbridge/xb-restart-self'
        for cmd in ('xb-server', 'xb-client', 'xb-restart-self', 'xb-replay'):
            gz = (deb_stage / 'usr/share/man/man1' / f'{cmd}.1.gz').read_bytes()
            assert gz[4:8] == b'\0\0\0\0'
            assert b'@VERSION@' not in gzip.decompress(gz)

        rpm_stage = root / 'rpm'
        deb.populate_stage(rpm_stage, tar, 'rpm')
        assert (rpm_stage / 'etc/ssh/sshd_config.d/xbridge.conf').read_text(encoding='utf-8') == default_conf

        # Exercise postinst/postrm drop-in lifecycle in an isolated temp tree.
        dropin = root / 'etc_sshd/xbridge.conf'
        tmpl = root / 'usr_share/xbridge.conf'
        marker = root / 'state/sshd-dropin.removed'
        tmpl.parent.mkdir(parents=True)
        tmpl.write_text(default_conf, encoding='utf-8')
        fake_sshd = root / 'sshd'
        fake_sshd.write_text('#!/bin/sh\nif [ "$1" = "-t" ]; then exit 0; fi\nif [ "$1" = "-T" ]; then exit 0; fi\nexit 1\n')
        fake_sshd.chmod(0o755)
        fake_postinst = root / 'postinst'
        fake_postrm = root / 'postrm'
        inst_block = (
            postinst_src
            .replace('/usr/share/xbridge/sshd_config.d/xbridge.conf', str(tmpl))
            .replace('/etc/ssh/sshd_config.d', str(dropin.parent))
            .replace('/var/lib/xbridge', str(marker.parent))
        )
        assert 'Minimal (--no-install-recommends' in inst_block and 'Full Chinese desktop' in inst_block
        assert 'XBRIDGE_NO_LISTEN=1' in inst_block
        snippet = '#!/bin/sh\nset -e\n' + inst_block[inst_block.index('SSHD_DROPIN='):inst_block.index('# Ensure shared auth')]
        fake_postinst.write_text(snippet, encoding='utf-8')
        fake_postinst.chmod(0o755)

        fake_postrm.write_text(
            postrm_src
            .replace('/etc/ssh/sshd_config.d', str(dropin.parent))
            .replace('/var/lib/xbridge', str(marker.parent))
            .replace('/usr/sbin/sshd', str(fake_sshd))
            .replace('/run/systemd/system', str(root / 'no-systemd')),
            encoding='utf-8',
        )
        fake_postrm.chmod(0o755)

        # Fresh install creates drop-in.
        sp.run(['sh', str(fake_postinst), 'configure', ''], check=True)
        assert dropin.read_text(encoding='utf-8') == default_conf and not marker.exists()
        # Upgrade when admin manually deleted drop-in (no marker) must NOT resurrect it.
        dropin.unlink()
        sp.run(['sh', str(fake_postinst), 'configure', '0.9.3~preview-1'], check=True)
        assert not dropin.exists() and not marker.exists()
        # Remove with unmodified default deletes it, writes marker, and prints cleanup notes.
        dropin.write_text(default_conf, encoding='utf-8')
        rem = sp.run(['sh', str(fake_postrm), 'remove'], text=True, capture_output=True, check=True)
        assert not dropin.exists() and marker.exists()
        assert 'apt purge xbridge' in rem.stderr and 'disable-linger' in rem.stderr and 'obsolete conffiles' in rem.stderr
        # Reinstall after remove restores drop-in and clears marker.
        sp.run(['sh', str(fake_postinst), 'configure', '0.9.4~preview-1'], check=True)
        assert dropin.read_text(encoding='utf-8') == default_conf and not marker.exists()
        # Custom edit is preserved across remove AND purge with a warning.
        custom = default_conf + '# local override\n'
        dropin.write_text(custom, encoding='utf-8')
        sp.run(['sh', str(fake_postinst), 'configure', '0.9.4~preview-1'], check=True)
        assert dropin.read_text(encoding='utf-8') == custom
        for action in ('remove', 'purge'):
            res = sp.run(['sh', str(fake_postrm), action], text=True, capture_output=True, check=True)
            assert dropin.read_text(encoding='utf-8') == custom
            assert 'preserved customized' in res.stderr, res.stderr
        # Unmodified drop-in + manual sshd -T entry warns about the manual entry.
        dropin.write_text(default_conf, encoding='utf-8')
        fake_sshd.write_text('#!/bin/sh\nif [ "$1" = "-t" ]; then exit 0; fi\nif [ "$1" = "-T" ]; then echo "subsystem xbridge /usr/local/bin/xb"; exit 0; fi\nexit 1\n')
        fake_sshd.chmod(0o755)
        warn = sp.run(['sh', str(fake_postrm), 'remove'], text=True, capture_output=True, check=True)
        assert not dropin.exists() and marker.exists()
        assert 'sshd still advertises Subsystem xbridge' in warn.stderr, warn.stderr
        purge = sp.run(['sh', str(fake_postrm), 'purge'], text=True, capture_output=True, check=True)
        assert not marker.exists() and 'obsolete conffiles from <= 0.9.3' in purge.stderr

        # Isolated real dpkg simulation for 0.9.3 conffile -> 0.9.4 managed drop-in transitions.
        if shutil.which('dpkg') and shutil.which('dpkg-deb'):
            _verify_dpkg_obsolete_conffile_transitions(root, default_conf, postinst_src, postrm_src)


def _verify_dpkg_obsolete_conffile_transitions(base: Path, default_conf: str, postinst_src: str, postrm_src: str) -> None:
    """Exercise real dpkg install/upgrade/remove/purge using --instdir/--admindir without root."""
    def make_pkg(name: str, version: str, with_conffile: bool, instdir: Path) -> Path:
        stage = base / f'pkg-{name}-{version}'
        ctrl = stage / 'DEBIAN'
        ctrl.mkdir(parents=True)
        (ctrl / 'control').write_text(
            f'Package: xbridge-dropin-test\nVersion: {version}\nArchitecture: all\n'
            'Maintainer: test <test@example.invalid>\nDescription: dropin transition test\n',
            encoding='utf-8',
        )
        dropin = instdir / 'etc/ssh/sshd_config.d/xbridge.conf'
        tmpl = instdir / 'usr/share/xbridge/sshd_config.d/xbridge.conf'
        marker = instdir / 'var/lib/xbridge/sshd-dropin.removed'
        if with_conffile:
            cfg = stage / 'etc/ssh/sshd_config.d/xbridge.conf'
            cfg.parent.mkdir(parents=True, exist_ok=True)
            cfg.write_text(default_conf, encoding='utf-8')
            (ctrl / 'conffiles').write_text('/etc/ssh/sshd_config.d/xbridge.conf\n', encoding='utf-8')
        else:
            tfile = stage / 'usr/share/xbridge/sshd_config.d/xbridge.conf'
            tfile.parent.mkdir(parents=True, exist_ok=True)
            tfile.write_text(default_conf, encoding='utf-8')
            inst_body = (
                postinst_src
                .replace('/usr/share/xbridge', str(instdir / 'usr/share/xbridge'))
                .replace('/etc/ssh/sshd_config.d', str(dropin.parent))
                .replace('/var/lib/xbridge', str(marker.parent))
            )
            pi = ctrl / 'postinst'
            pi.write_text('#!/bin/sh\nset -e\nif [ "$1" = "configure" ]; then\n'
                          + inst_body[inst_body.index('SSHD_DROPIN='):inst_body.index('# Ensure shared auth')]
                          + 'fi\nexit 0\n', encoding='utf-8')
            pi.chmod(0o755)
            pr = ctrl / 'postrm'
            pr.write_text(
                postrm_src
                .replace('/etc/ssh/sshd_config.d', str(dropin.parent))
                .replace('/var/lib/xbridge', str(marker.parent))
                .replace('/usr/sbin/sshd', '/bin/false')
                .replace('/run/systemd/system', str(instdir / 'no-systemd')),
                encoding='utf-8',
            )
            pr.chmod(0o755)
        out = base / f'{name}-{version}.deb'
        sp.run(['dpkg-deb', '--root-owner-group', '--build', str(stage), str(out)], check=True, capture_output=True)
        return out

    def new_root(label: str) -> tuple[Path, list[str]]:
        inst = base / f'dpkg-{label}'
        adm = inst / 'var/lib/dpkg'
        for sub in ('updates', 'info', 'triggers'):
            (adm / sub).mkdir(parents=True, exist_ok=True)
        (adm / 'status').write_text('', encoding='utf-8')
        flags = ['dpkg', f'--admindir={adm}', f'--instdir={inst}', '--force-not-root',
                 '--force-architecture', '--force-script-chrootless', '--log=/dev/null']
        return inst, flags

    # Scenario A: 0.9.3 -> admin deletes conffile -> upgrade 0.9.4 stays deleted.
    inst_a, dpkg_a = new_root('deleted')
    old_a = make_pkg('a', '0.9.3~preview-1', True, inst_a)
    new_a = make_pkg('a', '0.9.4~preview-1', False, inst_a)
    sp.run([*dpkg_a, '-i', str(old_a)], check=True, capture_output=True)
    drop_a = inst_a / 'etc/ssh/sshd_config.d/xbridge.conf'
    assert drop_a.read_text(encoding='utf-8') == default_conf
    drop_a.unlink()
    sp.run([*dpkg_a, '-i', str(new_a)], check=True, capture_output=True)
    assert not drop_a.exists(), '0.9.4 upgrade must not resurrect admin-deleted sshd drop-in'

    # Scenario B: 0.9.3 -> upgrade 0.9.4 -> remove cleans default -> reinstall restores.
    inst_b, dpkg_b = new_root('reinstall')
    old_b = make_pkg('b', '0.9.3~preview-1', True, inst_b)
    new_b = make_pkg('b', '0.9.4~preview-1', False, inst_b)
    sp.run([*dpkg_b, '-i', str(old_b)], check=True, capture_output=True)
    sp.run([*dpkg_b, '-i', str(new_b)], check=True, capture_output=True)
    drop_b = inst_b / 'etc/ssh/sshd_config.d/xbridge.conf'
    assert drop_b.read_text(encoding='utf-8') == default_conf
    sp.run([*dpkg_b, '-r', 'xbridge-dropin-test'], check=True, capture_output=True)
    assert not drop_b.exists(), 'remove must clean unmodified default drop-in'
    sp.run([*dpkg_b, '-i', str(new_b)], check=True, capture_output=True)
    assert drop_b.read_text(encoding='utf-8') == default_conf, 'reinstall after remove must restore drop-in'

    # Scenario C: 0.9.3 -> custom edit -> upgrade 0.9.4 -> remove preserves -> purge shows dpkg obsolete-conffile removal.
    inst_c, dpkg_c = new_root('custom')
    old_c = make_pkg('c', '0.9.3~preview-1', True, inst_c)
    new_c = make_pkg('c', '0.9.4~preview-1', False, inst_c)
    sp.run([*dpkg_c, '-i', str(old_c)], check=True, capture_output=True)
    drop_c = inst_c / 'etc/ssh/sshd_config.d/xbridge.conf'
    custom_c = default_conf + '# site custom\n'
    drop_c.write_text(custom_c, encoding='utf-8')
    sp.run([*dpkg_c, '-i', str(new_c)], check=True, capture_output=True)
    assert drop_c.read_text(encoding='utf-8') == custom_c
    rem_c = sp.run([*dpkg_c, '-r', 'xbridge-dropin-test'], check=True, text=True, capture_output=True)
    assert drop_c.read_text(encoding='utf-8') == custom_c
    assert 'preserved customized' in rem_c.stderr and 'obsolete conffile' in rem_c.stderr
    sp.run([*dpkg_c, '-P', 'xbridge-dropin-test'], check=True, capture_output=True)
    # Real dpkg removes <= 0.9.3 obsolete conffiles on purge; our warning must match this behavior.
    assert not drop_c.exists()


def test_installed_manifest_and_epoch() -> None:
    deb = load_module('xbridge_install_test', ROOT / 'packaging/deb.py')
    with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, SOURCE_DATE_EPOCH=''):
        root = Path(tmp)
        deb.ROOT = root  # A source archive must not use its parent repository's timestamp.
        assert deb.source_date_epoch() == 0
        assert deb.source_date_epoch(recorded='123') == 123
        for invalid in ('-1', '4294967296', 'abc', '2.5'):
            with patch.dict(os.environ, SOURCE_DATE_EPOCH=invalid):
                try:
                    deb.source_date_epoch()
                except ValueError:
                    continue
                raise AssertionError(f'accepted invalid epoch {invalid!r}')
        tar = root / 'tiny.tar.gz'
        with tarfile.open(tar, 'w:gz') as archive:
            entries = {
                'BUILD.txt': b'SOURCE_DATE_EPOCH=123\nsource sha256 ' + b'0' * 64 + b'\n',
                'SHA256SUMS': b'stale\n',
                'notices/cargo.txt': b'notice',
                'systemd/xbridge-ingress.service': b'example',
            }
            for name, data in entries.items():
                member = tarfile.TarInfo('tiny/' + name)
                member.size = len(data)
                archive.addfile(member, io.BytesIO(data))
        for flavor, expected, env in (('deb', 123, ''), ('rpm', 456, '456')):
            stage = root / flavor
            with patch.dict(os.environ, SOURCE_DATE_EPOCH=env):
                assert deb.populate_stage(stage, tar, flavor) == expected
            opt = stage / 'opt/xbridge'
            assert (opt / 'BUILD.txt').read_text().splitlines() == [
                f'SOURCE_DATE_EPOCH={expected}', 'source sha256 ' + '0' * 64]
            assert (opt / 'systemd/xbridge-ingress.service').read_bytes() == b'example'
            assert not (stage / 'usr/lib/systemd/system/xbridge-ingress.service').exists()
            names = [line.split('  ', 1)[1] for line in (opt / 'SHA256SUMS').read_text().splitlines()]
            assert sorted(names) == sorted(p.relative_to(opt).as_posix() for p in opt.rglob('*')
                                           if p.is_file() and p.name != 'SHA256SUMS')
            sp.run(['sha256sum', '--quiet', '-c', 'SHA256SUMS'], cwd=opt, check=True)


def test_el7_rpm_and_activator_state_dir() -> None:
    """RHEL 7.9 (glibc 2.17, systemd 219, rpm 4.11) invariants and locale fallback."""
    act_path = ROOT / 'packaging/assets/bin/xb-activate-daemon.py'
    _assert_python36_ast(act_path.read_text(encoding='utf-8'), str(act_path))
    act_mod = load_module('xb_activate_daemon_el7_test', act_path)
    rpm_mod = load_module('xbridge_rpm_el7_test', ROOT / 'packaging/rpm.py')

    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        state_root = root / 'var-lib'
        state_root.mkdir()
        uid = os.getuid()
        gid = os.getgid()
        created = act_mod.ensure_user_state_dir(uid, gid, root=state_root)
        assert created == state_root / f'xbridge-{uid}'
        assert created.is_dir() and stat.S_IMODE(created.stat().st_mode) == 0o700
        # Calling again on existing dir owned by user succeeds and enforces 0700.
        created.chmod(0o755)
        act_mod.ensure_user_state_dir(uid, gid, root=state_root)
        assert stat.S_IMODE(created.stat().st_mode) == 0o700
        # Symlink must be refused.
        evil_target = root / 'evil'
        evil_target.mkdir()
        bad_link = state_root / 'xbridge-100999'
        bad_link.symlink_to(evil_target)
        try:
            act_mod.ensure_user_state_dir(100999, gid, root=state_root)
        except RuntimeError as exc:
            assert 'unsafe non-directory' in str(exc), exc
        else:
            raise AssertionError('ensure_user_state_dir must reject symlinks')

        # Build and verify a synthetic .el7_9.x86_64.rpm.
        tar = root / f'X-Bridge-{rpm_mod.deb.VERSION}-preview-linux-rhel7.9-x64.tar.gz'
        stem = tar.name.removesuffix('.tar.gz')
        with tarfile.open(tar, 'w:gz') as archive:
            entries = {
                'BUILD.txt': b'SOURCE_DATE_EPOCH=123\nsource sha256 ' + b'0' * 64 + b'\n',
                'notices/cargo.txt': b'notice',
                'LICENSE': (ROOT / 'LICENSE').read_bytes(),
                'COMMERCIAL.md': (ROOT / 'COMMERCIAL.md').read_bytes(),
                'systemd/xbridge-session@.service': (ROOT / 'packaging/assets/systemd/el7/xbridge-session@.service').read_bytes(),
            }
            for name, data in entries.items():
                member = tarfile.TarInfo(f'{stem}/{name}')
                member.size = len(data)
                archive.addfile(member, io.BytesIO(data))
        rpm_out = rpm_mod.build_rpm(linux_tar=tar, out_dir=root / 'out', epoch=123, el7=True)
        assert rpm_out.name == rpm_mod.RPM_NAME_EL7
        extract_dir = root / 'extracted'
        assert rpm_mod.verify_rpm(rpm_out, extract_to=extract_dir) == 123
        assert not (extract_dir / 'usr/lib/systemd/user/xbridge.service').exists()
        for unit in ('xbridge-node.service', 'xbridge-pam.service', 'xbridge-session@.service'):
            text = (extract_dir / 'usr/lib/systemd/system' / unit).read_text(encoding='utf-8')
            for bad in ('StateDirectory', 'ProtectSystem=strict', 'ReadWritePaths'):
                assert bad not in text, (unit, bad)

        # Verify xb-session-serve /etc/locale.conf parsing and en_US.UTF-8 fallback.
        serve_src = (ROOT / 'packaging/assets/bin/xb-session-serve').read_text(encoding='utf-8')
        snippet = serve_src[:serve_src.index('parse_user_env()')]
        loc_conf = root / 'locale.conf'
        loc_conf.write_text('LANG="ja_JP.UTF-8"\n', encoding='utf-8')
        probe_set = (
            snippet
            .replace('/etc/default/locale', str(root / 'no-default-locale'))
            .replace('/etc/locale.conf', str(loc_conf))
            .replace('/usr/lib/locale', str(root / 'no-locale-dir'))
            + '\nprintf "%s" "$LANG"\n'
        )
        clean_env = os.environ.copy()
        clean_env.pop('LANG', None)
        got = sp.check_output(['bash', '-c', probe_set], text=True, env=clean_env)
        assert got == 'ja_JP.UTF-8', got
        loc_conf.write_text('# unset LANG\n', encoding='utf-8')
        # Exercise an unset LANG regardless of the build host's locale.
        got_fallback = sp.check_output(['bash', '-c', probe_set], text=True, env=clean_env)
        assert got_fallback == 'en_US.UTF-8', got_fallback
        inherited = sp.check_output(['bash', '-c', probe_set], text=True,
                                    env=dict(clean_env, LANG='C'))
        assert inherited == 'C', inherited


def main() -> int:
    test_python36_activator_compat()
    test_node_env_examples_parse_safely()
    test_github_safe_preview_filenames_and_defaults()
    test_runtime_on_minimal_desktops()
    test_auth_preflight()
    test_restart_self()
    test_sssd_install_check()
    test_sssd_ad_policy()
    test_service_preflight()
    test_personal_port_conflict_and_own_service()
    test_deb_sshd_dropin_and_install_hints()
    test_installed_manifest_and_epoch()
    test_el7_rpm_and_activator_state_dir()
    print('Packaging tests passed (Python 3.6, node.env, filenames, staging, minimal desktops, port conflicts, sshd drop-in, manifests, epoch, el7.9)')
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
