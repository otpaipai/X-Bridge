#!/usr/bin/env python3
"""Unit tests for v0.9.1 packaging fixes (#02, #03, #05, #06).

Runs quickly with zero network, root, systemd, or pre-existing dist/ inputs.
"""
import ast
import importlib.machinery
import importlib.util
from pathlib import Path
import re
import subprocess as sp
import sys

ROOT = Path(__file__).resolve().parents[1]


def load_module(name: str, path: Path):
    loader = importlib.machinery.SourceFileLoader(name, str(path))
    spec = importlib.util.spec_from_loader(name, loader)
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


def test_python36_activator_compat() -> None:
    """#02: xb-activate-daemon.py must parse and run on Python 3.6 (EL8 platform-python)."""
    path = ROOT / 'packaging/assets/bin/xb-activate-daemon.py'
    src = path.read_text(encoding='utf-8')
    tree = ast.parse(src, filename=str(path))

    # Reject PEP 604 unions (X | Y in annotations), walrus operator (3.8+),
    # and PEP 585 generic builtins (tuple[...], list[...], etc. — 3.9+).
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


def main() -> int:
    test_python36_activator_compat()
    test_node_env_examples_parse_safely()
    test_github_safe_preview_filenames_and_defaults()
    print('v091 packaging tests passed (#02 python 3.6, #03 node.env quoting, #05 .preview names, #06 clean compat defaults)')
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
