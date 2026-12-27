#!/usr/bin/env python3
"""Fast regression tests for preview packaging and runtime preflight.

Runs quickly with zero network, root, systemd, or pre-existing dist/ inputs.
"""
import ast
import importlib.machinery
import importlib.util
import io
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess as sp
import sys
import tarfile
import tempfile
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
        wrapper = root / 'xb-user-serve'
        wrapper.write_text(
            serve_src.replace('/run/xbridge-', str(root / 'xbridge-'))
            .replace('/etc/xbridge/', str(root / 'site') + '/')
            .replace('/opt/xbridge/xb-server', '/bin/true')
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

        # 2. Malformed XBRIDGE_LISTEN fails with exit 78 and actionable guidance.
        for bad in ('invalid', '127.0.0.1:0', '127.0.0.1:70000', '127.0.0.1:abc', '[::1'):
            res = sp.run([wrapper, '--check'], env={**base_env, 'XBRIDGE_LISTEN': bad},
                         text=True, capture_output=True, timeout=5)
            assert res.returncode == 78 and 'XBRIDGE_NO_LISTEN=1' in res.stderr, (bad, res)

        # 3. Same process holding BOTH service.sock and TCP listener is recognized as own service.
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
            for name, data in entries.items():
                member = tarfile.TarInfo('tiny/' + name)
                member.size = len(data)
                archive.addfile(member, io.BytesIO(data))

        deb_stage = root / 'deb'
        deb.populate_stage(deb_stage, tar, 'deb')
        assert not (deb_stage / 'etc/ssh/sshd_config.d/xbridge.conf').exists()
        assert (deb_stage / 'usr/share/xbridge/sshd_config.d/xbridge.conf').read_text(encoding='utf-8') == default_conf
        assert not (deb_stage / 'opt/xbridge/sshd_config.d/xbridge.conf').exists()

        rpm_stage = root / 'rpm'
        deb.populate_stage(rpm_stage, tar, 'rpm')
        assert (rpm_stage / 'etc/ssh/sshd_config.d/xbridge.conf').read_text(encoding='utf-8') == default_conf

        # Exercise postinst/postrm drop-in lifecycle in an isolated temp tree.
        dropin = root / 'etc_sshd/xbridge.conf'
        tmpl = root / 'usr_share/xbridge.conf'
        tmpl.parent.mkdir(parents=True)
        tmpl.write_text(default_conf, encoding='utf-8')
        fake_sshd = root / 'sshd'
        fake_sshd.write_text('#!/bin/sh\nif [ "$1" = "-t" ]; then exit 0; fi\nif [ "$1" = "-T" ]; then exit 0; fi\nexit 1\n')
        fake_sshd.chmod(0o755)
        fake_postinst = root / 'postinst'
        fake_postrm = root / 'postrm'
        # Extract only the drop-in management block + guidance from postinst (avoid touching host accounts/systemd).
        inst_block = postinst_src.replace('/usr/share/xbridge/sshd_config.d/xbridge.conf', str(tmpl)) \
            .replace('/etc/ssh/sshd_config.d/xbridge.conf', str(dropin)) \
            .replace('/etc/ssh/sshd_config.d', str(dropin.parent))
        assert 'Minimal (--no-install-recommends' in inst_block and 'Full Chinese desktop' in inst_block
        assert 'XBRIDGE_NO_LISTEN=1' in inst_block
        snippet = '#!/bin/sh\nset -e\n' + inst_block[inst_block.index('if [ -f '):inst_block.index('# Ensure shared auth')]
        fake_postinst.write_text(snippet, encoding='utf-8')
        fake_postinst.chmod(0o755)

        fake_postrm.write_text(
            postrm_src.replace('/etc/ssh/sshd_config.d/xbridge.conf', str(dropin))
            .replace('/usr/sbin/sshd', str(fake_sshd))
            .replace('/run/systemd/system', str(root / 'no-systemd')),
            encoding='utf-8',
        )
        fake_postrm.chmod(0o755)

        # Fresh install creates drop-in.
        sp.run(['sh', str(fake_postinst)], check=True)
        assert dropin.read_text(encoding='utf-8') == default_conf
        # Remove with unmodified default deletes it and prints cleanup notes.
        rem = sp.run(['sh', str(fake_postrm), 'remove'], text=True, capture_output=True, check=True)
        assert not dropin.exists()
        assert 'apt purge xbridge' in rem.stderr and 'disable-linger' in rem.stderr and 'preserved' in rem.stderr
        # Reinstall restores it cleanly.
        sp.run(['sh', str(fake_postinst)], check=True)
        assert dropin.read_text(encoding='utf-8') == default_conf
        # Custom edit is preserved across remove AND purge with a warning.
        custom = default_conf + '# local override\n'
        dropin.write_text(custom, encoding='utf-8')
        sp.run(['sh', str(fake_postinst)], check=True)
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
        assert not dropin.exists()
        assert 'sshd still advertises Subsystem xbridge' in warn.stderr, warn.stderr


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


def main() -> int:
    test_python36_activator_compat()
    test_node_env_examples_parse_safely()
    test_github_safe_preview_filenames_and_defaults()
    test_runtime_on_minimal_desktops()
    test_service_preflight()
    test_personal_port_conflict_and_own_service()
    test_deb_sshd_dropin_and_install_hints()
    test_installed_manifest_and_epoch()
    print('Packaging tests passed (Python 3.6, node.env, filenames, staging, minimal desktops, port conflicts, sshd drop-in, manifests, epoch)')
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
