#!/usr/bin/env python3
"""Compare real TCP/TLS and QUIC via mTLS gateway -> Unix service -> Xvfb.

Build xb-client, xb-server and --example quic_wan in release mode, plus
build/ticker and build/inspect_x11. Runs without root in fresh Linux user
and network namespaces. No host qdisc, desktop, or network is accessed.
"""
import argparse
from bisect import bisect_right
from contextlib import contextmanager
import csv
import json
import math
import os
from pathlib import Path
import select
import subprocess as sp
import sys
import tempfile
import time

from capture import BUILD, ROOT, process
from desktop import source, xenv
from ingress import ingress, mapping, routes
from links import SERVER, certificates, cli, require, service, tls
from netem import action, setup, stats

PROBE = Path(os.environ.get('XBRIDGE_WAN_PROBE', ROOT/'target/release/examples/quic_wan'))
CASES = {'limited': (60, 0, 0, 8), 'loss': (60, 4, 0.5, 8),
         'slow': (100, 6, 1, 4)}


@contextmanager
def gateway(work, channel, mode):
    if mode == 'ingress':
        routes(work, [mapping(work, 'client', channel)])
        with ingress(work) as (port, _):
            yield port
        return
    # Identical disposable client credentials, authorized by a test-only
    # account catalogue instead of the machine's PAM or account database.
    auth = work/'.config/xbridge/authorized_clients'
    auth.mkdir(parents=True)
    (auth/'wan.pem').write_bytes((work/'client.crt').read_bytes())
    users = work/'accounts.json'
    users.write_text(json.dumps([dict(user='viewer', uid=os.getuid(), gid=os.getgid(),
                                      home=str(work), groups=[], channel=channel)]))
    cmd = [SERVER, 'node', '--listen', '127.0.0.1:0', '--tls-dir', work/'node-tls',
           '--cert', work/'server.crt', '--key', work/'server.key', '--accounts-file', users,
           '--cluster-dir', work/'cluster', '--node-name', 'test-node', '--audit-log', 'off']
    with process(cmd, stdout=sp.PIPE, text=True) as node:
        require(select.select([node.stdout], [], [], 10)[0], 'node not ready')
        status = node.stdout.readline().strip()
        require(status.startswith('ready tls=127.0.0.1:'), status)
        yield int(status.rsplit(':', 1)[-1])


def shape(case, seed):
    rtt, jitter, loss, rate = CASES[case]
    opts = ['limit', 8192, 'delay', f'{rtt // 2}ms']
    if jitter:
        opts += [f'{jitter}ms']
    if loss:
        opts += ['loss', 'random', f'{loss}%']
    action('tc', 'qdisc', 'add', 'dev', 'lo', 'root', 'handle', '20:',
           'netem', *opts, 'rate', f'{rate}mbit', 'seed', seed)
    action('tc', 'qdisc', 'add', 'dev', 'lo', 'parent', '20:1', 'handle', '21:',
           'pfifo', 'limit', 8192)


def quantile_ms(values, q):
    return round(sorted(values)[math.ceil(len(values)*q)-1] / 1000, 2)


def analyze(work, args, before, after):
    with (work/'clock.csv').open() as clock:
        times = {int(r['frame']): int(r['submitted_us']) for r in csv.DictReader(clock)}
    start, end = times[1], times[len(times)]
    seen = []
    previews = invalid = regressions = 0
    last = 0
    prior = None
    with (work/'visible.csv').open() as log:
        for ts, kind, n, inv in csv.reader(log):
            when, frame = int(ts), int(n)
            if when < start:
                continue
            previews += kind == 'Preview'
            if frame not in times or frame ^ int(inv) != 0xffffff:
                invalid += 1
                continue
            if frame < last:
                print('marker regressed', prior, (when, kind, frame), file=sys.stderr)
                regressions += 1
            prior = (when, kind, frame)
            if frame > last:
                require(when >= times[frame], 'inconsistent clocks')
                seen.append((when, frame))
                last = frame
    require(seen and last == len(times), ('missing final marker', last, len(times)))
    live = [(t, n) for t, n in seen if t <= end]
    require(live, 'no visible updates during motion')
    delays = [t-times[n] for t, n in live]
    stamps = [start, *[t for t, _ in live], end]
    gaps = [b-a for a, b in zip(stamps, stamps[1:])]
    # Time-weighted freshness includes frozen intervals, even if few
    # old frames arrived in them. Sample the last readable marker every ms.
    submitted = [start, *[times[n] for _, n in live]]
    ages = [t-submitted[bisect_right(stamps, t)-1] for t in range(start, end, 1000)]
    if args.profile == 'patches' and args.mode == 'quic':
        require(previews, 'no ephemeral previews delivered via gateway')
    require(not regressions, ('out-of-order markers', regressions))
    return dict(case=args.case, net=CASES[args.case], mode=args.mode, seed=args.seed,
                gateway=args.gateway, age_p95_ms=quantile_ms(ages, .95),
                profile=args.profile, generated=len(times), updates=len(live),
                fps=round(1e6*len(live)/(end-start), 2), previews=previews,
                invalid_markers=invalid, lag_p50_ms=quantile_ms(delays, .5),
                lag_p95_ms=quantile_ms(delays, .95), gap_p95_ms=quantile_ms(gaps, .95),
                max_gap_ms=quantile_ms(gaps, 1), last_marker_ms=round((seen[-1][0]-end)/1000, 2),
                packets=after['packets']-before['packets'], drops=after['drops']-before['drops'],
                bytes=after['bytes']-before['bytes'], final_exact=True)


def measure(work, args, port, sid):
    endpoint = tls(work, port)
    if args.mode == 'quic':
        endpoint[0] = '--quic'
    env = xenv(work/'profiles'/sid)
    shape(args.case, args.seed)
    with process([PROBE, *endpoint, '--id', sid, '--output', work],
                 stdout=sp.PIPE, text=True) as probe:
        require(select.select([probe.stdout], [], [], 20)[0], 'no baseline')
        require(probe.stdout.readline().strip() == 'ready '+args.mode, 'wrong carrier or no baseline')
        before = stats()
        with (work/'clock.csv').open('w') as clock, process(
                [BUILD/'ticker', '--hold-after', str(args.seconds)], env=env,
                stdout=clock, stderr=sp.PIPE, text=True) as ticker:
            require(select.select([ticker.stderr], [], [], args.seconds+5)[0], 'no ticker')
            require(ticker.stderr.readline().startswith('held '), 'ticker failed')
            time.sleep(1.5)
            (work/'stop').touch()
            require(probe.wait(timeout=15) == 0, 'probe failed')
            after = stats()
            actual = (work/'final.bgra').read_bytes()
            expected = sp.check_output([BUILD/'inspect_x11', 'screen'], env=env, timeout=5)
            require(actual == expected and len(actual) == 1280*800*4, 'final XGetImage mismatch')
    return analyze(work, args, before, after)


def trial(args):
    os.umask(0o077)
    setup()
    with tempfile.TemporaryDirectory(dir=BUILD, prefix='wan-') as tmp:
        work = Path(tmp)
        certificates(work)
        channel = work.name
        profiles = work/'profiles'
        profiles.mkdir(mode=0o700)
        script = profiles/'xstartup'
        script.write_text('#!/bin/sh\nexec /bin/sleep 120\n')
        script.chmod(0o700)
        src = [*source(profiles, audit=False), '--channel', channel, '--ingress-uid',
               str(os.getuid())]
        if args.profile == 'patches':
            # Force large root patches instead of layer moves and scroll copies.
            os.environ['XB_LAYERS'] = '0'
            src += ['--delta', '--xeda', '--compression', 'auto', '--idle-wake']
        else:
            src += ['--profile', args.profile]
        src[1] = args.xvfb
        if args.gateway == 'node':
            src += ['--owner-user', 'viewer', '--owner-home', work, '--node-name', 'test-node']
        with service(work, 'ssh', src), gateway(work, channel, args.gateway) as port:
            sid = cli(tls(work, port), 'create', 'WAN')['id']
            return measure(work, args, port, sid)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--case', choices=CASES, default='loss')
    parser.add_argument('--seconds', type=int, default=6)
    parser.add_argument('--repeat', type=int, default=2)
    parser.add_argument('--seed', type=int, default=1581)
    parser.add_argument('--gateway', choices=['node', 'ingress'], default='node')
    parser.add_argument('--profile', choices=['default', 'eda', 'patches'], default='eda')
    parser.add_argument('--xvfb', type=Path, default=BUILD/'xserver/probe/Xvfb')
    parser.add_argument('--mode', choices=['tcp', 'quic'], help=argparse.SUPPRESS)
    args = parser.parse_args()
    require(2 <= args.seconds <= 60 and 1 <= args.repeat <= 10 and
            1 <= args.seed < 2**31-10, 'invalid benchmark parameters')
    if args.mode:
        print(json.dumps(trial(args)), flush=True)
        return
    env = dict(os.environ, XB_NETEM_ORIGINAL=os.readlink('/proc/self/ns/net'))
    for i in range(args.repeat):
        for mode in (['tcp', 'quic'] if i % 2 == 0 else ['quic', 'tcp']):
            sp.run(['unshare', '--user', '--map-current-user', '--keep-caps', '--net', '--',
                    sys.executable, '-B', __file__, *sys.argv[1:], '--mode', mode,
                    '--seed', str(args.seed+i)], check=True, env=env, timeout=args.seconds+65)


if __name__ == '__main__':
    main()
