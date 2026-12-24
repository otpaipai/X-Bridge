#!/usr/bin/env python3
"""Check the optional local producer counters against the live client trace."""
import csv
from pathlib import Path
import tempfile
import time

from capture import BUILD, on_termination, process
from desktop import desktop_ready, windows, xenv
from files import wait_detach
from links import certificates, cli, require, service, tls
from panning import pan

AREAS = ('from_root','from_pixmap','from_move')
REASONS = ('used','no_source','bad_gc','cold','invalidated','outside_source')
LEARNS = ('learn_saved','cancel_root','cancel_pixmap')
ACCUMULATE = ('examined','accepted','rejected','accepted_area','rejected_area',
              'copy_calls',*AREAS,*REASONS,'learn_queued',*LEARNS,
              'damage_copy','damage_put','damage_extension','damage_clear','damage_draw',
              'damage_text','damage_window','damage_internal','damage_other','damage_pixmap',
              'fill_root','fill_rejected','composite_auto','draw_ops','dirty','read_bytes','capture_us',
              'plan_us','searches','candidates','translated','predicted','encode_us',
              'copied','restored','patched','wire_bytes')


def read(path, epoch, client):
    require(path.stat().st_mode & 0o777 == 0o600, 'non-private stats')
    with path.open() as f:
        rows = [{k:int(v) for k,v in row.items()} for row in csv.DictReader(f)
                if int(row['epoch']) == epoch]
    require(len(rows) == len(client) > 0, ('sample count',len(rows),len(client)))
    require(len({r['attachment'] for r in rows}) == 1, 'mixed attachments')
    for i, (r, c) in enumerate(zip(rows,client,strict=True)):
        require(r['slot'] == rows[0]['slot']+i and c['tick'] == i, ('sample sequence',i))
        require(r['examined'] == r['accepted']+r['rejected'], ('hook accounting',i))
        require(sum(r[k] for k in AREAS)==sum(r[k] for k in REASONS), ('copy partition',i))
        require(r['max_damage_opcode'] <= 255 and
                r['max_damage_area'] <= sum(v for k,v in r.items() if k.startswith('damage_')
                                            and k!='damage_pixmap'), ('largest damage',i))
        require(r['learn_queued'] >= sum(r[k] for k in LEARNS), ('learning',i))
        require(r['readback_end_us']>=r['publish_us']>0 and
                r['publish_us']>=r['first_damage_us'], ('X server clock',i))
        require(all(r[k] == c[k] for k in ['updated','copied','restored','patched']),
                ('sender vs receiver',i))
        require(r['predicted']<=r['translated']<=r['copied'] and r['candidates']<=r['searches']<=8,
                ('translation accounting',i))
        require(r['wire_bytes']>=c['bytes'], ('packet accounting',i))
    return rows


def totals(rows):
    return {k:sum(row[k] for row in rows) for k in ACCUMULATE}


def check(work,mode):
    profiles = work/'profiles'
    profiles.mkdir(mode=0o700)
    certificates(work)
    log = work/'production.csv'
    args = ['--xvfb',BUILD/'xserver/probe/Xvfb','--profiles',profiles,
            '--audit','--capture-stats',log,'--'+mode]
    with service(work,source=args) as (_,port):
        endpoint = tls(work,port)
        sid = cli(endpoint,'create','Statistics')['id']
        home = profiles/sid
        desktop_ready(home)
        with process([BUILD/'scene','panning'],env=xenv(home)) as app:
            for _ in range(100):
                if 'XBridge PAN' in windows(home):
                    break
                time.sleep(.05)
            for epoch in (1,2):
                pan(work,sid,endpoint,epoch,mode,'tls')
                wait_detach(endpoint,sid)
                require(app.poll() is None, 'application exited')
                with (work/f'pan-{epoch}.csv').open() as f:
                    client = [{k:int(v) for k,v in row.items()} for row in csv.DictReader(f)]
                rows = read(log,epoch,client)
                coverage = totals(rows)
                require(coverage['from_pixmap']>=12*640*420,'missing pixmap measurements')
                if mode=='pixmaps':
                    require(coverage['cold']>=640*420 and coverage['learn_saved']>=640*420
                            and coverage['used']>0,'missing cold or valid pixels')
                else:
                    require(coverage['no_source']>=12*640*420,'unknown source')
                print(mode,epoch,{k:coverage[k] for k in (*AREAS,*REASONS,*LEARNS)},flush=True)
        cli(endpoint,'terminate',sid,'--epoch','2')


if __name__=='__main__':
    with on_termination():
        for strategy in ('split','pixmaps','masks','layers'):
            with tempfile.TemporaryDirectory(dir=BUILD,prefix='capture-stats-') as d:
                check(Path(d),strategy)
