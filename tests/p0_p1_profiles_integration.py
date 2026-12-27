#!/usr/bin/env python3
"""Empirical end-to-end verification of v0.6.0 P0 + P1 + Phase 2 features:
1. `xb-client ... catalog` returns discovered desktop profiles (`auto`, `xfce`, `light-eda`, `xterm`, etc.) and cluster nodes.
2. `xb-client ... create <name> --desktop-profile xterm` and `--desktop-profile light-eda` dynamically launch distinct
   desktop environments on the SAME running `xb-server serve` daemon.
3. `validate_xstartup` warns + falls back (never crashes `serve`) on non-executable `0644` `~/.config/xbridge/xstartup`,
   and accepts Ubuntu UPG `0775` (`gid == current_gid`) executable `xstartup` (with isolated `ERRFILE`/`ICEAUTHORITY` & `TERM`).
4. `ensure_valid_xfce_desktop_xml` preserves `<property name="desktop-icons">` in-place (and patches `xfwm4.xml` compositing).
5. `Group::drop` waits gracefully for non-leader processes in PGID on `SIGTERM`, and `<profiles>/<id>` is cleaned up on
   `terminate` in `--real-home` mode without harming real `$HOME` files.
6. `NodeGateway` (`xb-server node`) discovers remote cluster sessions via the user's UID backend even when on-disk cluster/HOME
   is `0700`/`0000` unreadable to the gateway user, and `NodePublisher` writes zero idle NFS heartbeat files & unlinks on empty.
"""
from contextlib import ExitStack
import json
import os
from pathlib import Path
import pwd
import select
import subprocess as sp
import tempfile
import time

from capture import BUILD, process
from desktop import observe, source, windows, xenv
from links import CLIENT, SERVER, require


def run_cli(args, stdin_text=None, error=None, timeout=40):
    res = sp.run(
        [str(CLIENT), *[str(a) for a in args]],
        input=stdin_text,
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    if error:
        require(
            res.returncode != 0 and error.lower() in (res.stderr + res.stdout).lower(),
            ('expected error', error, res.returncode, res.stderr, res.stdout[-300:]),
        )
        return None
    require(res.returncode == 0, ('cli failed', args, res.stderr, res.stdout[-300:]))
    lines = [ln for ln in res.stdout.splitlines() if ln.strip()]
    return json.loads(lines[-1]) if lines else None


def set_passwd(pw_file, user, password):
    res = sp.run(
        [str(SERVER), 'passwd', '--file', str(pw_file), '--user', user, '--stdin'],
        input=password + '\n',
        capture_output=True,
        text=True,
        timeout=10,
    )
    require(res.returncode == 0, ('passwd failed', res.stderr))


def wait_ready_tls(proc):
    require(select.select([proc.stdout], [], [], 12)[0], 'server startup timed out')
    line = proc.stdout.readline().strip()
    if not line.startswith('ready tls=127.0.0.1:'):
        err_out = proc.stderr.read() if proc.stderr else ''
        raise RuntimeError(('unexpected ready line', line, 'rc', proc.poll(), 'stderr', err_out))
    return int(line.rsplit(':', 1)[1])


def wait_for_x11_tree(session_dir, predicate, desc, timeout=25.0):
    deadline = time.monotonic() + timeout
    last_tree = ''
    while time.monotonic() < deadline:
        if (session_dir / '.run/status').is_file():
            try:
                last_tree = windows(session_dir)
                if predicate(last_tree):
                    return last_tree
            except Exception:
                pass
        time.sleep(0.15)
    raise RuntimeError((f'timed out waiting for {desc}', last_tree[-1200:]))


def verify_dynamic_profiles_on_single_daemon(work):
    me = pwd.getpwuid(os.getuid()).pw_name
    base = work / 'dynamic-profiles'
    base.mkdir(mode=0o700)
    profiles_dir = base / 'profiles'
    profiles_dir.mkdir(mode=0o700)
    pw_file = base / 'passwd'
    set_passwd(pw_file, me, 'Profile-Pass#060')

    cmd = [
        str(SERVER), 'serve',
        '--socket', str(base / 'service.sock'),
        '--listen', '127.0.0.1:0',
        '--auto-tls',
        '--tls-dir', str(base / 'tls'),
        '--authorized-dir', str(base / 'auth'),
        '--passwd-file', str(pw_file),
        '--password-auth', 'passwd',
        '--node-name', 'eda-solo',
        *source(profiles_dir),
    ]
    with process(cmd, stdout=sp.PIPE, stderr=sp.PIPE, text=True) as srv:
        port = wait_ready_tls(srv)
        ep = f'127.0.0.1:{port}'
        pair_dir = base / 'paired'
        run_cli(
            ['--tls', ep, '--tofu', '--user', me, '--password-stdin', '--pair-cert-out', str(pair_dir), 'whoami'],
            stdin_text='Profile-Pass#060\n',
        )
        tls_args = [
            '--tls', ep,
            '--server-fingerprint', (pair_dir / 'server.sha256').read_text().strip(),
            '--cert', str(pair_dir / 'client.pem'),
            '--key', str(pair_dir / 'client.key'),
        ]

        cat = run_cli([*tls_args, 'catalog'])
        prof_ids = [p['id'] for p in cat['profiles']]
        require('auto' in prof_ids, ('missing auto profile', cat))
        require('xterm' in prof_ids, ('missing xterm profile', cat))
        require('light-eda' in prof_ids, ('missing light-eda profile', cat))
        require(any(x in prof_ids for x in ('xfce', 'ubuntu', 'gnome')), ('missing system xsession profile', cat))
        require(cat['nodes'] == ['eda-solo'], ('unexpected catalog nodes', cat))

        # Launch BOTH `xterm` and `light-eda` on the SAME running `xb-server serve` daemon!
        s_xterm = run_cli([*tls_args, 'create', 'TermSession', '--desktop-profile', 'xterm'])
        s_leda = run_cli([*tls_args, 'create', 'LightEdaSession', '--desktop-profile', 'light-eda'])

        dir_xterm = profiles_dir / s_xterm['id']
        dir_leda = profiles_dir / s_leda['id']

        tree_xterm = wait_for_x11_tree(
            dir_xterm,
            lambda t: 'xterm' in t.lower(),
            'xterm window in xterm profile',
        )
        # Settle briefly and confirm NO window manager / full XFCE panel spawned in `xterm` profile
        time.sleep(0.5)
        tree_xterm = windows(dir_xterm).lower()
        require('xterm' in tree_xterm and 'xfwm4' not in tree_xterm and 'xfdesktop' not in tree_xterm,
                ('xterm profile launched unexpected DE components', tree_xterm))

        tree_leda = wait_for_x11_tree(
            dir_leda,
            lambda t: 'xfwm4' in t.lower() and ('xfce4-terminal' in t.lower() or 'xterm' in t.lower()),
            'xfwm4 + terminal in light-eda profile',
        ).lower()
        time.sleep(0.5)
        tree_leda = windows(dir_leda).lower()
        require(
            'xfwm4' in tree_leda
            and ('xfce4-terminal' in tree_leda or 'xterm' in tree_leda)
            and 'xfdesktop' not in tree_leda
            and 'xfce4-panel' not in tree_leda,
            ('light-eda profile tree mismatch', tree_leda),
        )

        # Observe frames from both live sessions (which increments epoch 0 -> 1)
        obs_xterm = observe(base, tls_args, s_xterm['id'], 8)
        obs_leda = observe(base, tls_args, s_leda['id'], 8)

        run_cli([*tls_args, 'terminate', s_xterm['id'], '--epoch', str(obs_xterm['epoch'])])
        run_cli([*tls_args, 'terminate', s_leda['id'], '--epoch', str(obs_leda['epoch'])])
    print('1-2. catalog discovery + dynamic per-session profiles (xterm & light-eda on same daemon) passed', flush=True)


def verify_xstartup_0644_fallback_0775_upg_xfce_xml_and_pgid_cleanup(work):
    me = pwd.getpwuid(os.getuid()).pw_name
    base = work / 'real-home-checks'
    base.mkdir(mode=0o700)
    fake_home = base / 'home'
    fake_home.mkdir(mode=0o750)
    xb_cfg = fake_home / '.config/xbridge'
    xb_cfg.mkdir(parents=True, mode=0o700)

    # Seed precious symlink target + custom XFCE desktop-icons XML & xfwm4.xml in fake_home
    precious_dir = base / 'external-dotfiles/my-eda-tool'
    precious_dir.mkdir(parents=True, mode=0o700)
    (precious_dir / 'license.rc').write_text('KEEP_ME=1\n')
    (fake_home / '.config/my-eda-tool').symlink_to(precious_dir)

    xfconf_dir = fake_home / '.config/xfce4/xfconf/xfce-perchannel-xml'
    xfconf_dir.mkdir(parents=True, mode=0o700)
    (xfconf_dir / 'xfce4-desktop.xml').write_text(
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<channel name="xfce4-desktop" version="1.0">\n'
        '  <property name="desktop-icons" type="empty">\n'
        '    <property name="icon-size" type="uint" value="48"/>\n'
        '    <property name="file-icons" type="empty">\n'
        '      <property name="show-trash" type="bool" value="false"/>\n'
        '    </property>\n'
        '  </property>\n'
        '  <property name="backdrop" type="empty">\n'
        '    <property name="screen0" type="empty"/>\n'
        '  </property>\n'
        '</channel>\n'
    )
    (xfconf_dir / 'xfwm4.xml').write_text(
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<channel name="xfwm4" version="1.0">\n'
        '  <property name="general" type="empty">\n'
        '    <property name="use_compositing" type="bool" value="true"/>\n'
        '  </property>\n'
        '</channel>\n'
    )

    # Part A: Non-executable 0644 ~/.config/xbridge/xstartup MUST warn & fall back without crashing serve!
    xstartup = xb_cfg / 'xstartup'
    xstartup.write_text('#!/bin/sh\nexec /usr/bin/xterm\n')
    xstartup.chmod(0o644)

    profiles_a = base / 'profiles-a'
    profiles_a.mkdir(mode=0o700)
    pw_file = base / 'passwd'
    set_passwd(pw_file, me, 'RealHome#060')
    err_a_path = base / 'serve-a.err'

    env_home = os.environ.copy()
    env_home['HOME'] = str(fake_home)

    with err_a_path.open('w+') as err_a:
        cmd_a = [
            str(SERVER), 'serve',
            '--socket', str(base / 'a.sock'),
            '--listen', '127.0.0.1:0',
            '--auto-tls',
            '--tls-dir', str(base / 'tls-a'),
            '--authorized-dir', str(base / 'auth-a'),
            '--passwd-file', str(pw_file),
            '--password-auth', 'passwd',
            '--owner-home', str(fake_home),
            '--real-home',
            *source(profiles_a),
        ]
        with process(cmd_a, env=env_home, stdout=sp.PIPE, stderr=err_a, text=True) as srv_a:
            port_a = wait_ready_tls(srv_a)
            ep_a = f'127.0.0.1:{port_a}'
            cat_a = run_cli(
                ['--tls', ep_a, '--tofu', '--user', me, '--password-stdin', 'catalog'],
                stdin_text='RealHome#060\n',
            )
            ids_a = [p['id'] for p in cat_a['profiles']]
            require('xstartup' not in ids_a, ('invalid 0644 xstartup should not appear in catalog', cat_a))

            # Create an xfce session in --real-home mode to verify in-place XFCE XML preservation!
            s_xfce = run_cli(
                ['--tls', ep_a, '--tofu', '--user', me, '--password-stdin',
                 'create', 'XfceXmlCheck', '--desktop-profile', 'xfce'],
                stdin_text='RealHome#060\n',
            )
            sess_xfce_dir = profiles_a / s_xfce['id']
            patched_desktop_xml = (
                sess_xfce_dir / '.config/xfce4/xfconf/xfce-perchannel-xml/xfce4-desktop.xml'
            ).read_text()
            require(
                'name="desktop-icons"' in patched_desktop_xml
                and 'name="icon-size" type="uint" value="48"' in patched_desktop_xml
                and 'name="show-trash" type="bool" value="false"' in patched_desktop_xml
                and 'name="monitorscreen"' in patched_desktop_xml
                and 'name="monitor0"' in patched_desktop_xml,
                ('ensure_valid_xfce_desktop_xml failed to preserve desktop-icons in-place', patched_desktop_xml),
            )
            patched_xfwm4_xml = (
                sess_xfce_dir / '.config/xfce4/xfconf/xfce-perchannel-xml/xfwm4.xml'
            ).read_text()
            require(
                'name="use_compositing" type="bool" value="false"' in patched_xfwm4_xml,
                ('xfwm4.xml compositing not disabled in-place', patched_xfwm4_xml),
            )
            # Symlinked config directory was copied safely with owner-write permissions
            copied_lic = sess_xfce_dir / '.config/my-eda-tool/license.rc'
            require(copied_lic.is_file() and os.access(copied_lic, os.W_OK), 'copied symlink file not writable')

            # Wait briefly for session startup, then terminate and confirm <profiles>/<id> cleanup!
            wait_for_x11_tree(sess_xfce_dir, lambda t: 'xfwm4' in t.lower(), 'xfwm4 in xfce session')
            run_cli(
                ['--tls', ep_a, '--tofu', '--user', me, '--password-stdin',
                 'terminate', s_xfce['id'], '--epoch', str(s_xfce['epoch'])],
                stdin_text='RealHome#060\n',
            )
            require(not sess_xfce_dir.exists(), ('--real-home session dir was not cleaned up', sess_xfce_dir))
            require((precious_dir / 'license.rc').read_text() == 'KEEP_ME=1\n', 'precious external target damaged')

    err_text_a = err_a_path.read_text()
    require('warning: skipping invalid xstartup' in err_text_a, ('missing invalid xstartup warning', err_text_a))

    # Part B: 0775 (Ubuntu UPG group-writable with current GID) ~/.config/xbridge/xstartup MUST be accepted,
    # AND Group::drop MUST wait gracefully for non-leader PGID children on SIGTERM!
    env_dump_file = base / 'xstartup_env.txt'
    nonleader_ready = base / 'pgid_nonleader_ready'
    nonleader_graceful = base / 'pgid_nonleader_graceful'
    xstartup.write_text(
        "#!/bin/sh\n"
        f'printf "%s\\n%s\\n%s\\n%s\\n" "$TERM" "$ICEAUTHORITY" "$ERRFILE" "$XDG_RUNTIME_DIR" > "{env_dump_file}"\n'
        "(\n"
        f'  trap \'sleep 0.35; printf "graceful\\n" > "{nonleader_graceful}"; exit 0\' TERM\n'
        f'  printf "ready\\n" > "{nonleader_ready}"\n'
        "  while :; do sleep 0.1; done\n"
        ") &\n"
        "exec /usr/bin/xterm\n"
    )
    os.chmod(xstartup, 0o775)
    require((xstartup.stat().st_mode & 0o777) == 0o775, 'chmod 0775 was masked')

    profiles_b = base / 'profiles-b'
    profiles_b.mkdir(mode=0o700)
    cmd_b = [
        str(SERVER), 'serve',
        '--socket', str(base / 'b.sock'),
        '--listen', '127.0.0.1:0',
        '--auto-tls',
        '--tls-dir', str(base / 'tls-b'),
        '--authorized-dir', str(base / 'auth-b'),
        '--passwd-file', str(pw_file),
        '--password-auth', 'passwd',
        '--owner-home', str(fake_home),
        '--real-home',
        *source(profiles_b),
    ]
    with process(cmd_b, env=env_home, stdout=sp.PIPE, stderr=sp.PIPE, text=True) as srv_b:
        port_b = wait_ready_tls(srv_b)
        ep_b = f'127.0.0.1:{port_b}'
        cat_b = run_cli(
            ['--tls', ep_b, '--tofu', '--user', me, '--password-stdin', 'catalog'],
            stdin_text='RealHome#060\n',
        )
        ids_b = [p['id'] for p in cat_b['profiles']]
        require('xstartup' in ids_b, ('0775 UPG xstartup not discovered in catalog', cat_b))

        s_xs = run_cli(
            ['--tls', ep_b, '--tofu', '--user', me, '--password-stdin', 'create', 'Upg0775Session'],
            stdin_text='RealHome#060\n',
        )
        sess_xs_dir = profiles_b / s_xs['id']
        wait_for_x11_tree(sess_xs_dir, lambda t: 'xterm' in t.lower(), 'xterm from 0775 xstartup')
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and not (env_dump_file.is_file() and nonleader_ready.is_file()):
            time.sleep(0.05)
        require(env_dump_file.is_file() and nonleader_ready.is_file(), '0775 xstartup helpers did not start')

        term_v, ice_v, err_v, xdg_v = env_dump_file.read_text().splitlines()[:4]
        require(term_v == 'xterm-256color', ('TERM mismatch', term_v))
        require(
            ice_v == f"{xdg_v}/ICEauthority"
            and err_v == f"{xdg_v}/xsession-errors",
            ('ICEAUTHORITY/ERRFILE not isolated to session XDG_RUNTIME_DIR', ice_v, err_v, xdg_v),
        )
        require(not (fake_home / '.xsession-errors').exists(), 'shared ~/.xsession-errors was polluted!')
        require(not (fake_home / '.ICEauthority').exists(), 'shared ~/.ICEauthority was polluted!')

        # Terminate session: leader (xterm) exits immediately on SIGTERM while non-leader child sleeps 0.35s in trap!
        run_cli(
            ['--tls', ep_b, '--tofu', '--user', me, '--password-stdin',
             'terminate', s_xs['id'], '--epoch', str(s_xs['epoch'])],
            stdin_text='RealHome#060\n',
        )
        require(
            nonleader_graceful.is_file() and nonleader_graceful.read_text().strip() == 'graceful',
            'Group::drop killed non-leader PGID process before SIGTERM grace handler finished!',
        )
        require(not sess_xs_dir.exists(), ('<profiles>/<id> not cleaned up on terminate', sess_xs_dir))
    print('3-5. validate_xstartup (0644 fallback & 0775 UPG), XFCE XML desktop-icons preservation, and PGID graceful drop + cleanup passed', flush=True)


def verify_0700_cluster_discovery_and_idle_nfs_heartbeats(work):
    uid = os.getuid()
    gid = os.getgid()
    base = work / 'cluster-0700'
    base.mkdir(mode=0o700)

    alice_home = base / 'home-alice'
    alice_home.mkdir(mode=0o700)
    # Default user cluster nodes dir inside 0700 $HOME:
    user_cluster_nodes = alice_home / '.config/xbridge/cluster/nodes'

    # Unreadable directory passed to NodeGateway (--cluster-dir) to simulate User=xbridge-node
    # getting EACCES on 0700 NFS $HOME/.config/xbridge/cluster/nodes!
    unreadable_gateway_cdir = base / 'gateway-eacces-cdir'
    unreadable_gateway_cdir.mkdir(mode=0o000)

    pw_file = base / 'passwd'
    set_passwd(pw_file, 'alice', 'Alice-0700#Pass')

    accounts_cad01 = base / 'accounts-cad01.json'
    accounts_cad01.write_text(json.dumps([{
        'uid': uid,
        'gid': gid,
        'user': 'alice',
        'home': str(alice_home),
        'groups': ['eda'],
        'channel': 'chan_0700_cad01',
    }], indent=2))
    accounts_cad01.chmod(0o600)
    accounts_cad02 = base / 'accounts-cad02.json'
    accounts_cad02.write_text(json.dumps([{
        'uid': uid,
        'gid': gid,
        'user': 'alice',
        'home': str(alice_home),
        'groups': ['eda'],
        'channel': 'chan_0700_cad02',
    }], indent=2))
    accounts_cad02.chmod(0o600)

    env_alice = os.environ.copy()
    env_alice['HOME'] = str(alice_home)

    try:
        with ExitStack() as stack:
            gw_keys = base / 'gw-keys'
            sp.run(
                [str(SERVER), 'init-tls', '--output', str(gw_keys), '--host', '127.0.0.1', '--clients', '1'],
                check=True,
                capture_output=True,
            )
            gw_cert = gw_keys / 'client/client.pem'
            gw_key = gw_keys / 'client/client.key'

            # Start cad02 node gateway first so we know its advertise endpoint
            p_node2 = stack.enter_context(process([
                str(SERVER), 'node',
                '--listen', '127.0.0.1:0',
                '--auto-tls',
                '--tls-dir', str(base / 'node2-tls'),
                '--passwd-file', str(pw_file),
                '--password-auth', 'passwd',
                '--accounts-file', str(accounts_cad02),
                '--node-name', 'cad02',
                '--cluster-dir', str(unreadable_gateway_cdir),
                '--trusted-gateway-cert', str(gw_cert),
            ], stdout=sp.PIPE, stderr=sp.PIPE, text=True))
            port_node2 = wait_ready_tls(p_node2)
            ep_node2 = f'127.0.0.1:{port_node2}'

            prof1 = base / 'prof-cad01'
            prof1.mkdir(mode=0o700)
            prof2 = base / 'prof-cad02'
            prof2.mkdir(mode=0o700)

            # Start cad01 and cad02 user `xb-server serve` daemons using default $HOME/.config/xbridge/cluster/nodes
            p_srv1 = stack.enter_context(process([
                str(SERVER), 'serve',
                '--socket', str(base / 'cad01.sock'),
                '--owner-user', 'alice',
                '--owner-home', str(alice_home),
                '--node-name', 'cad01',
                '--ingress-uid', str(uid),
                '--channel', 'chan_0700_cad01',
                *source(prof1),
            ], env=env_alice, stdout=sp.PIPE, stderr=sp.PIPE, text=True))
            require(select.select([p_srv1.stdout], [], [], 10)[0], 'cad01 serve timeout')
            require(p_srv1.stdout.readline().startswith('ready tls=off'), 'cad01 ready')

            p_srv2 = stack.enter_context(process([
                str(SERVER), 'serve',
                '--socket', str(base / 'cad02.sock'),
                '--owner-user', 'alice',
                '--owner-home', str(alice_home),
                '--node-name', 'cad02',
                '--advertise-endpoint', ep_node2,
                '--ingress-uid', str(uid),
                '--channel', 'chan_0700_cad02',
                *source(prof2),
            ], env=env_alice, stdout=sp.PIPE, stderr=sp.PIPE, text=True))
            require(select.select([p_srv2.stdout], [], [], 10)[0], 'cad02 serve timeout')
            require(p_srv2.stdout.readline().startswith('ready tls=off'), 'cad02 ready')

            # Start cad01 NodeGateway with unreadable (0000) --cluster-dir!
            p_node1 = stack.enter_context(process([
                str(SERVER), 'node',
                '--listen', '127.0.0.1:0',
                '--auto-tls',
                '--tls-dir', str(base / 'node1-tls'),
                '--passwd-file', str(pw_file),
                '--password-auth', 'passwd',
                '--accounts-file', str(accounts_cad01),
                '--node-name', 'cad01',
                '--cluster-dir', str(unreadable_gateway_cdir),
                '--peer-node', f'cad02={ep_node2}',
                '--peer-cert', str(gw_cert),
                '--peer-key', str(gw_key),
            ], stdout=sp.PIPE, stderr=sp.PIPE, text=True))
            port_node1 = wait_ready_tls(p_node1)
            ep_node1 = f'127.0.0.1:{port_node1}'

            # Wait past a 3-second heartbeat cycle while BOTH nodes have 0 sessions:
            # NodePublisher MUST NOT write any JSON heartbeat files while idle!
            time.sleep(3.5)
            idle_files = list(user_cluster_nodes.glob('*.json')) if user_cluster_nodes.exists() else []
            require(idle_files == [], ('NodePublisher wrote heartbeat files while sessions.is_empty()!', idle_files))

            # Create a remote `xterm` desktop on cad02 by routing through cad01 gateway!
            s_remote = run_cli(
                ['--tls', ep_node1, '--tofu', '--user', 'alice', '--password-stdin',
                 '--route-node', 'cad02', 'create', 'Cad02-Remote-Term', '--desktop-profile', 'xterm'],
                stdin_text='Alice-0700#Pass\n',
            )
            active_files = list(user_cluster_nodes.glob('*.json'))
            require(len(active_files) == 1, ('expected 1 heartbeat file when cad02 has 1 session', active_files))

            # Query `cluster-list` and `catalog` on cad01 NodeGateway (which has 0000 --cluster-dir!):
            # MUST discover cad02's session via `Control::ListCluster { all_users: false }` on alice's cad01 backend!
            cluster_rows = run_cli(
                ['--tls', ep_node1, '--tofu', '--user', 'alice', '--password-stdin', 'cluster-list'],
                stdin_text='Alice-0700#Pass\n',
            )
            require(
                len(cluster_rows) == 1
                and cluster_rows[0]['id'] == s_remote['id']
                and cluster_rows[0]['node'] == 'cad02',
                ('NodeGateway failed to discover remote session when cluster-dir/HOME is unreadable!', cluster_rows),
            )

            gw_cat = run_cli(
                ['--tls', ep_node1, '--tofu', '--user', 'alice', '--password-stdin', 'catalog'],
                stdin_text='Alice-0700#Pass\n',
            )
            require(
                gw_cat['nodes'] == ['cad01', 'cad02'] and 'xterm' in [p['id'] for p in gw_cat['profiles']],
                ('NodeGateway catalog missing cluster nodes or backend profiles', gw_cat),
            )

            # Terminate the cad02 session and confirm NodePublisher immediately unlinks the heartbeat file
            # and writes zero new files across the next 3-second tick!
            run_cli(
                ['--tls', ep_node1, '--tofu', '--user', 'alice', '--password-stdin',
                 '--route-node', 'cad02', 'terminate', s_remote['id'], '--epoch', str(s_remote['epoch'])],
                stdin_text='Alice-0700#Pass\n',
            )
            after_files = list(user_cluster_nodes.glob('*.json'))
            require(after_files == [], ('NodePublisher failed to unlink heartbeat file on empty sessions!', after_files))
            time.sleep(3.5)
            after_tick_files = list(user_cluster_nodes.glob('*.json'))
            require(after_tick_files == [], ('NodePublisher re-created heartbeat file while idle!', after_tick_files))
    finally:
        unreadable_gateway_cdir.chmod(0o700)
    print('6. NodeGateway 0700/EACCES remote cluster discovery + NodePublisher zero idle NFS heartbeats passed', flush=True)


def main():
    BUILD.mkdir(exist_ok=True)
    # Leave room for the desktop's nested per-session Unix socket paths
    # even when BUILD is inside a long checkout or release staging directory.
    with tempfile.TemporaryDirectory(dir='/tmp', prefix='xpf-') as folder:
        work = Path(folder)
        verify_dynamic_profiles_on_single_daemon(work)
        verify_xstartup_0644_fallback_0775_upg_xfce_xml_and_pgid_cleanup(work)
        verify_0700_cluster_discovery_and_idle_nfs_heartbeats(work)
    print('ALL v0.6.0 P0 + P1 + Phase 2 empirical integration checks passed!', flush=True)


if __name__ == '__main__':
    main()
