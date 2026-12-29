#!/usr/bin/env python3
"""End-to-end verification of v0.5.0:
1. Personal 1-server + multi-client (--auto-tls, ephemeral password login without cert residue,
   multi-device hot-pairing, SSH 1-click TLS pairing, instant device revocation).
2. HPC multi-node cluster discovery, P2P & gateway relay, NIS/LDAP admin_groups RBAC
   (admin -> regular user ALLOWED in Mode 1 Shadow; admin A -> admin B HARD DENIED + omitted),
   and live simultaneous Mode 1 Shadow co-viewing without disconnecting the primary user.
"""
from contextlib import ExitStack
import json
import os
import socket
from pathlib import Path
import pwd
import select
import subprocess as sp
import tempfile
import time

from capture import BUILD, ROOT, process
from desktop import source, desktop_ready
from links import SERVER, CLIENT, require, ssh, ssh_pair

# Allow testing against Astra's freshly built client binary before branch merge if requested.
TEST_CLIENT = Path(os.environ.get('XBRIDGE_ALT_CLIENT', str(CLIENT)))


def run_cli(args, stdin_text=None, error=None, timeout=30):
    res = sp.run(
        [str(TEST_CLIENT), *[str(a) for a in args]],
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
    require(select.select([proc.stdout], [], [], 10)[0], 'server startup timed out')
    line = proc.stdout.readline().strip()
    require(line.startswith('ready tls=127.0.0.1:'), ('unexpected ready line', line))
    return int(line.rsplit(':', 1)[1])


def scenario_personal_single_server(work):
    me = pwd.getpwuid(os.getuid()).pw_name
    base = work / 'personal'
    base.mkdir(mode=0o700)
    profiles = base / 'profiles'
    profiles.mkdir(mode=0o700)
    tls_dir = base / 'tls'
    auth_dir = base / 'authorized_clients'
    pw_file = base / 'passwd'
    sock = base / 'service.sock'

    set_passwd(pw_file, me, 'Solo-Server-Pass#2026')

    cmd = [
        str(SERVER), 'serve',
        '--socket', str(sock),
        '--listen', '127.0.0.1:0',
        '--auto-tls',
        '--tls-dir', str(tls_dir),
        '--authorized-dir', str(auth_dir),
        '--passwd-file', str(pw_file),
        # The portable --auto-tls default is the independent password file.
        '--cluster-dir', str(base / 'cluster'),
        *source(profiles),
    ]
    env = dict(os.environ, XB_PAM_SOCKET=str(base / 'absent-pam.sock'))
    with process(cmd, stdout=sp.PIPE, stderr=sp.PIPE, text=True, env=env) as srv:
        port = wait_ready_tls(srv)
        endpoint = f'127.0.0.1:{port}'

        # 1. Unauthenticated access without password or cert must be rejected
        run_cli(['--tls', endpoint, '--tofu', 'list'], error='authentication required')

        # 2. Wrong password rejected
        run_cli(
            ['--tls', endpoint, '--tofu', '--user', me, '--password-stdin', 'list'],
            stdin_text='wrong-pass\n',
            error='authentication required',
        )

        # 3. Option 2 Ephemeral login ("不留证书临时登"): creates session, leaves ZERO paired certs!
        ident = run_cli(
            ['--tls', endpoint, '--tofu', '--user', me, '--password-stdin', 'whoami'],
            stdin_text='Solo-Server-Pass#2026\n',
        )
        require(
            ident['authenticated'] and ident['user'] == me and ident['paired_fingerprint'] is None,
            ('ephemeral whoami', ident),
        )
        created = run_cli(
            ['--tls', endpoint, '--tofu', '--user', me, '--password-stdin', 'create', 'Solo-EDA'],
            stdin_text='Solo-Server-Pass#2026\n',
        )
        sid = created['id']
        devs = json.loads(
            sp.check_output([str(SERVER), 'devices', '--dir', str(auth_dir), '--json', 'list'], text=True)
        )
        require(devs == [], ('ephemeral login left unexpected cert', devs))

        # 4. Device 1 (Home PC) pairs via password login + --pair-cert-out
        pc1 = base / 'client-home-pc'
        ident1 = run_cli(
            [
                '--tls', endpoint, '--tofu',
                '--user', me, '--password-stdin',
                '--pair-cert-out', str(pc1),
                'whoami',
            ],
            stdin_text='Solo-Server-Pass#2026\n',
        )
        fp1 = ident1['paired_fingerprint']
        require(fp1 and fp1.startswith('sha256:'), ('missing pc1 fp', ident1))
        srv_fp = (pc1 / 'server.sha256').read_text().strip()

        # 5. Device 2 (Laptop) pairs without restarting server or disturbing Device 1!
        pc2 = base / 'client-laptop'
        ident2 = run_cli(
            [
                '--tls', endpoint, '--server-fingerprint', srv_fp,
                '--user', me, '--password-stdin',
                '--pair-cert-out', str(pc2),
                'whoami',
            ],
            stdin_text='Solo-Server-Pass#2026\n',
        )
        fp2 = ident2['paired_fingerprint']
        require(fp2 and fp2 != fp1, ('expected distinct device certs', fp1, fp2))

        # Both devices now connect via zero-password mTLS!
        for folder in (pc1, pc2):
            rows = run_cli([
                '--tls', endpoint,
                '--server-fingerprint', srv_fp,
                '--cert', str(folder / 'client.pem'),
                '--key', str(folder / 'client.key'),
                'list',
            ])
            require([r['id'] for r in rows] == [sid], ('mTLS list mismatch', rows))

        # 6. Device 3 (Office PC) pairs via SSH 1-click auto-pairing!
        ssh_work = base / 'ssh-work'
        ssh_work.mkdir(mode=0o700)
        with ssh_pair(ssh_work, sock):
            pc3 = base / 'client-office-ssh'
            paired = run_cli([*ssh(ssh_work), 'pair-tls', '--label', 'office-pc', '--out', str(pc3)])
            require(
                paired['tls_port'] == port and paired['fingerprint'] == srv_fp,
                ('SSH pair-tls bootstrap mismatch', paired, port, srv_fp),
            )
            rows3 = run_cli([
                '--tls', f"127.0.0.1:{paired['tls_port']}",
                '--server-fingerprint', paired['fingerprint'],
                '--cert', str(pc3 / 'client.pem'),
                '--key', str(pc3 / 'client.key'),
                'list',
            ])
            require([r['id'] for r in rows3] == [sid], ('SSH-paired mTLS failed', rows3))

        # 7. Instant hot revocation of Laptop (pc2) without restarting server
        sp.run(
            [str(SERVER), 'devices', '--dir', str(auth_dir), 'revoke', fp2[:20]],
            check=True,
            capture_output=True,
        )
        run_cli(
            [
                '--tls', endpoint,
                '--server-fingerprint', srv_fp,
                '--cert', str(pc2 / 'client.pem'),
                '--key', str(pc2 / 'client.key'),
                'list',
            ],
            error='negotiation failed',
        )
        # Home PC (pc1) still works immediately!
        rows1 = run_cli([
            '--tls', endpoint,
            '--server-fingerprint', srv_fp,
            '--cert', str(pc1 / 'client.pem'),
            '--key', str(pc1 / 'client.key'),
            'list',
        ])
        require(len(rows1) == 1, 'pc1 broken by pc2 revocation')
    print('personal single-server: auto-TLS, ephemeral login, multi-device hot pairing, SSH 1-click pairing, and hot revocation passed', flush=True)


def scenario_hpc_cluster_admin_and_mode1_shadow(work):
    uid = os.getuid()
    gid = os.getgid()
    cluster_root = work / 'hpc'
    cluster_root.mkdir(mode=0o700)
    shared_cluster_dir = cluster_root / 'cluster-nodes'
    shared_cluster_dir.mkdir(mode=0o700)
    pw_file = cluster_root / 'passwd'

    users = [
        ('alice', ['eda'], 'chan_alice', 'Alice-Pass!1'),
        ('bob', ['eda'], 'chan_bob', 'Bob-Pass!2'),
        ('admin_wang', ['eda', 'xbridge-admins'], 'chan_wang', 'Wang-Admin!3'),
        ('admin_li', ['xbridge-admins'], 'chan_li', 'Li-Admin!4'),
    ]
    accounts_data = []
    homes = {}
    for uname, groups, chan, pw in users:
        h = cluster_root / f'home-{uname}'
        h.mkdir(mode=0o700)
        homes[uname] = h
        set_passwd(pw_file, uname, pw)
        accounts_data.append({
            'uid': uid,
            'gid': gid,
            'user': uname,
            'home': str(h),
            'groups': groups,
            'channel': chan,
        })
    accounts_file = cluster_root / 'accounts.json'
    accounts_file.write_text(json.dumps(accounts_data, indent=2))
    accounts_file.chmod(0o600)

    with ExitStack() as stack:
        # Start per-user services on node cad01 for alice, bob, admin_wang, admin_li
        user_Profiles = {}
        for uname, _, chan, _ in users:
            prof = homes[uname] / 'profiles-cad01'
            prof.mkdir(mode=0o700)
            user_Profiles[uname] = prof
            sock = homes[uname] / 'cad01.sock'
            p = stack.enter_context(process([
                str(SERVER), 'serve',
                '--socket', str(sock),
                '--owner-user', uname,
                '--node-name', 'cad01',
                '--cluster-dir', str(shared_cluster_dir),
                '--ingress-uid', str(uid),
                '--channel', chan,
                *source(prof),
            ], stdout=sp.PIPE, stderr=sp.PIPE, text=True))
            require(select.select([p.stdout], [], [], 10)[0], f'{uname} serve timeout')
            require(p.stdout.readline().startswith('ready tls=off'), f'{uname} serve ready')

        # Generate an internal cluster gateway identity so cad01 can transparently relay RouteNode hops to cad02
        gw_keys = cluster_root / 'gw-keys'
        sp.run(
            [str(SERVER), 'init-tls', '--output', str(gw_keys), '--host', '127.0.0.1', '--clients', '1'],
            check=True,
            capture_output=True,
        )
        gw_client_cert = gw_keys / 'client/client.pem'
        gw_client_key = gw_keys / 'client/client.key'

        # Also start a second compute node cad02 running an independent service + node gateway for alice!
        prof_cad02 = homes['alice'] / 'profiles-cad02'
        prof_cad02.mkdir(mode=0o700)
        p_cad02_srv = stack.enter_context(process([
            str(SERVER), 'serve',
            '--socket', str(homes['alice'] / 'cad02.sock'),
            '--owner-user', 'alice',
            '--node-name', 'cad02',
            '--cluster-dir', str(shared_cluster_dir),
            '--ingress-uid', str(uid),
            '--channel', 'chan_alice_cad02',
            *source(prof_cad02),
        ], stdout=sp.PIPE, stderr=sp.PIPE, text=True))
        require(select.select([p_cad02_srv.stdout], [], [], 10)[0], 'cad02 serve timeout')
        require(p_cad02_srv.stdout.readline().startswith('ready tls=off'), 'cad02 serve ready')

        accounts_cad02 = cluster_root / 'accounts-cad02.json'
        accounts_cad02.write_text(json.dumps([
            dict(row, channel='chan_alice_cad02' if row['user'] == 'alice' else row['channel'])
            for row in accounts_data
        ], indent=2))
        accounts_cad02.chmod(0o600)

        p_cad02 = stack.enter_context(process([
            str(SERVER), 'node',
            '--listen', '127.0.0.1:0',
            '--auto-tls',
            '--tls-dir', str(cluster_root / 'cad02-tls'),
            '--passwd-file', str(pw_file),
            '--password-auth', 'passwd',
            '--accounts-file', str(accounts_cad02),
            '--admin-group', 'xbridge-admins',
            '--node-name', 'cad02',
            '--cluster-dir', str(shared_cluster_dir),
            '--trusted-gateway-cert', str(gw_client_cert),
        ], stdout=sp.PIPE, stderr=sp.PIPE, text=True))
        cad02_port = wait_ready_tls(p_cad02)
        cad02_ep = f'127.0.0.1:{cad02_port}'

        # Re-update cad02 serve advertise endpoint via node gateway
        node_log = cluster_root / 'node-cad01.err'
        node_err = stack.enter_context(node_log.open('w+'))
        public = cluster_root / "server.pem"
        public.write_text("old")
        public.chmod(0o600)
        ready = stack.enter_context(socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM))
        ready.settimeout(10)
        notify = str(cluster_root / "ready.sock")
        ready.bind(notify)
        p_node = stack.enter_context(process([
            str(SERVER), 'node',
            '--listen', '127.0.0.1:0',
            '--auto-tls',
            '--tls-dir', str(cluster_root / 'node01-tls'),
            '--public-cert-out', str(public),
            '--passwd-file', str(pw_file),
            '--password-auth', 'passwd',
            '--accounts-file', str(accounts_file),
            '--admin-group', 'xbridge-admins',
            '--node-name', 'cad01',
            '--cluster-dir', str(shared_cluster_dir),
            '--peer-node', f'cad02={cad02_ep}',
            '--peer-cert', str(gw_client_cert),
            '--peer-key', str(gw_client_key),
        ], stdout=sp.PIPE, stderr=node_err, text=True, umask=0o077,
           env=dict(os.environ, NOTIFY_SOCKET=notify)))
        require(ready.recv(128) == b'READY=1', 'missing gateway readiness signal')
        require(public.stat().st_mode & 0o777 == 0o644 and public.read_text().startswith('-----BEGIN CERTIFICATE-----'), 'gateway public certificate must be readable under UMask=0077')
        node_port = wait_ready_tls(p_node)
        node_ep = f'127.0.0.1:{node_port}'

        # Create sessions across users and nodes:
        s_alice_1 = run_cli(
            ['--tls', node_ep, '--tofu', '--user', 'alice', '--password-stdin', 'create', 'Alice-Virtuoso-01'],
            stdin_text='Alice-Pass!1\n',
        )['id']
        s_alice_2 = run_cli(
            ['--tls', cad02_ep, '--tofu', '--user', 'alice', '--password-stdin', 'create', 'Alice-Calibre-02'],
            stdin_text='Alice-Pass!1\n',
        )['id']
        s_bob = run_cli(
            ['--tls', node_ep, '--tofu', '--user', 'bob', '--password-stdin', 'create', 'Bob-Spice'],
            stdin_text='Bob-Pass!2\n',
        )['id']
        s_wang = run_cli(
            ['--tls', node_ep, '--tofu', '--user', 'admin_wang', '--password-stdin', 'create', 'Wang-Admin-Desk'],
            stdin_text='Wang-Admin!3\n',
        )['id']
        s_li = run_cli(
            ['--tls', node_ep, '--tofu', '--user', 'admin_li', '--password-stdin', 'create', 'Li-Admin-Secret'],
            stdin_text='Li-Admin!4\n',
        )['id']
        require(len({s_alice_1, s_alice_2, s_bob, s_wang, s_li}) == 5, 'distinct session IDs')

        # 1. Alice sees BOTH cad01 and cad02 sessions via ListCluster on login/node gateway!
        alice_cluster = run_cli(
            ['--tls', node_ep, '--tofu', '--user', 'alice', '--password-stdin', 'cluster-list'],
            stdin_text='Alice-Pass!1\n',
        )
        require(
            {r['id'] for r in alice_cluster} == {s_alice_1, s_alice_2},
            ('alice multi-node cluster list mismatch', alice_cluster),
        )
        cad02_row = next(r for r in alice_cluster if r['id'] == s_alice_2)
        require(cad02_row['node'] == 'cad02', ('cad02 node missing', cad02_row))

        # Test transparent cross-node RouteNode fallback through cad01 gateway into cad02!
        relayed_cad02 = run_cli(
            ['--tls', node_ep, '--tofu', '--user', 'alice', '--password-stdin', '--route-node', 'cad02', 'list'],
            stdin_text='Alice-Pass!1\n',
        )
        require([r['id'] for r in relayed_cad02] == [s_alice_2], ('cross-node RouteNode relay failed', relayed_cad02))

        # 2. Regular user Alice CANNOT list all users or route into Bob's desktop
        run_cli(
            ['--tls', node_ep, '--tofu', '--user', 'alice', '--password-stdin', 'cluster-list', '--all-users'],
            stdin_text='Alice-Pass!1\n',
            error='access denied',
        )
        run_cli(
            ['--tls', node_ep, '--tofu', '--user', 'alice', '--password-stdin', '--target-user', 'bob', 'list'],
            stdin_text='Alice-Pass!1\n',
            error='access denied',
        )

        # 3. Admin Wang queries cluster-list --all-users:
        #    MUST see alice (cad01 + cad02), bob, and admin_wang, and MUST NOT see admin_li!
        wang_cert = cluster_root / 'wang-device'
        wang_id = run_cli(
            [
                '--tls', node_ep, '--tofu',
                '--user', 'admin_wang', '--password-stdin',
                '--pair-cert-out', str(wang_cert),
                'whoami',
            ],
            stdin_text='Wang-Admin!3\n',
        )
        require(wang_id['is_admin'] is True, ('admin_wang must be admin', wang_id))
        wang_tls = [
            '--tls', node_ep,
            '--server-fingerprint', (wang_cert / 'server.sha256').read_text().strip(),
            '--cert', str(wang_cert / 'client.pem'),
            '--key', str(wang_cert / 'client.key'),
        ]
        visible_to_wang = run_cli([*wang_tls, 'cluster-list', '--all-users'])
        visible_ids = {r['id'] for r in visible_to_wang}
        require(
            visible_ids == {s_alice_1, s_alice_2, s_bob, s_wang} and s_li not in visible_ids,
            ('admin_li session leaked to admin_wang!', visible_to_wang),
        )

        # 4. Admin Wang explicitly trying to route to Admin Li is HARD DENIED + audit logged!
        run_cli(
            [*wang_tls, '--target-user', 'admin_li', 'list'],
            error='access denied',
        )

        # 5. Mode 1 Shadow Co-viewing: Alice is actively observing her desktop while Admin Wang
        #    co-views simultaneously without kicking Alice off!
        alice_home = user_Profiles['alice'] / s_alice_1
        desktop_ready(alice_home)
        alice_cert = cluster_root / 'alice-device'
        run_cli(
            [
                '--tls', node_ep, '--tofu',
                '--user', 'alice', '--password-stdin',
                '--pair-cert-out', str(alice_cert),
                'whoami',
            ],
            stdin_text='Alice-Pass!1\n',
        )
        alice_tls = [
            '--tls', node_ep,
            '--server-fingerprint', (alice_cert / 'server.sha256').read_text().strip(),
            '--cert', str(alice_cert / 'client.pem'),
            '--key', str(alice_cert / 'client.key'),
        ]

        with process(
            [str(TEST_CLIENT), *alice_tls, 'observe', s_alice_1, '--ticks', '140', '--interval-ms', '25'],
            stdout=sp.PIPE, stderr=sp.PIPE, text=True,
        ) as alice_primary:
            # Give Alice's primary stream a moment to attach
            time.sleep(0.4)
            require(alice_primary.poll() is None, 'alice primary exited early')

            # Admin Wang cannot terminate Alice's session!
            run_cli(
                [*wang_tls, '--target-user', 'alice', 'terminate', s_alice_1, '--epoch', '1'],
                error='access denied',
            )

            # Admin Wang attaches in Mode 1 Shadow (ViewOnly) while Alice stays connected!
            shadow_obs = run_cli([
                *wang_tls,
                '--target-user', 'alice',
                'observe', s_alice_1,
                '--shadow', 'view',
                '--ticks', '12',
                '--interval-ms', '20',
            ])
            require(shadow_obs['frames'] >= 1, ('admin shadow received no frames', shadow_obs))
            # Alice's primary connection must STILL be alive (not kicked off!)
            require(alice_primary.poll() is None, 'Mode 1 violation: primary viewer was disconnected by admin shadow!')

            out_alice, err_alice = alice_primary.communicate(timeout=15)
            require(alice_primary.returncode == 0, ('alice primary failed after shadow', err_alice))
            alice_summary = json.loads([ln for ln in out_alice.splitlines() if ln.strip()][-1])
            require(alice_summary['frames'] >= 1, ('alice primary summary', alice_summary))

        # 6. Primary live Resize while Shadow is co-viewing: Shadow must stay connected and follow new size!
        with process(
            [str(TEST_CLIENT), *wang_tls, '--target-user', 'alice', 'observe', s_alice_1,
             '--shadow', 'view', '--ticks', '80', '--interval-ms', '30'],
            stdout=sp.PIPE, stderr=sp.PIPE, text=True,
        ) as wang_shadow:
            time.sleep(0.35)
            require(wang_shadow.poll() is None, 'wang shadow exited before resize')
            resized_res = run_cli([*alice_tls, 'resize', s_alice_1, '1280x800'])
            require(resized_res['accepted'] == 1, ('primary resize failed during shadow', resized_res))
            out_w, err_w = wang_shadow.communicate(timeout=15)
            require(wang_shadow.returncode == 0, ('shadow disconnected on primary resize!', err_w))
            w_summary = json.loads([ln for ln in out_w.splitlines() if ln.strip()][-1])
            require(w_summary['resets'] >= 2, ('shadow did not receive base=0 resize baseline', w_summary))

        # 7. Node pairing index hot revocation (`xb-server devices revoke --node-tls-dir`):
        #    Test BOTH revoking by exact filename from `devices list` (alice) AND by fingerprint prefix (admin_wang),
        #    verifying deduplicated `revoked == 1` even when present in both authorized_clients/ and paired_clients.json!
        alice_auth_dir = homes['alice'] / '.config/xbridge/authorized_clients'
        alice_devs = json.loads(
            sp.check_output([str(SERVER), 'devices', '--dir', str(alice_auth_dir), '--json', 'list'], text=True)
        )
        require(len(alice_devs) == 1, ('expected 1 alice device', alice_devs))
        rev_alice = json.loads(
            sp.check_output([
                str(SERVER), 'devices',
                '--dir', str(alice_auth_dir),
                '--node-tls-dir', str(cluster_root / 'node01-tls'),
                '--json', 'revoke', alice_devs[0]['file'],
            ], text=True)
        )
        require(rev_alice['revoked'] == 1, ('filename revoke count must be 1', rev_alice))
        run_cli([*alice_tls, 'whoami'], error='negotiation failed')

        rev_wang = json.loads(
            sp.check_output([
                str(SERVER), 'devices',
                '--dir', str(homes['admin_wang'] / '.config/xbridge/authorized_clients'),
                '--node-tls-dir', str(cluster_root / 'node01-tls'),
                '--json', 'revoke', wang_id['paired_fingerprint'][:20],
            ], text=True)
        )
        require(rev_wang['revoked'] == 1, ('fingerprint prefix revoke count must be deduplicated to 1', rev_wang))
        run_cli([*wang_tls, 'whoami'], error='negotiation failed')

        audit_text = Path(node_log).read_text()
        require(
            'AUDIT DENY admin=admin_wang target=admin_li reason=target_is_admin_or_root' in audit_text,
            ('missing admin-to-admin deny audit log', audit_text),
        )
        require(
            'AUDIT ATTACH_SHADOW admin=admin_wang target=alice' in audit_text,
            ('missing admin attach shadow audit log', audit_text),
        )
    print('HPC multi-node discovery, P2P endpoint, admin->admin hard block, and Mode 1 live simultaneous shadow co-viewing passed', flush=True)


def main():
    with tempfile.TemporaryDirectory(dir=BUILD, prefix='cluster-v05-') as tmp:
        work = Path(tmp)
        scenario_personal_single_server(work)
        scenario_hpc_cluster_admin_and_mode1_shadow(work)


if __name__ == '__main__':
    main()
