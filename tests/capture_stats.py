#!/usr/bin/env python3
"""Check the optional local producer counters against the live client trace."""
import csv
import os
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
PREVIEW = ('preview_ops', 'preview_pixels', 'preview_data_bytes', 'preview_packet_bytes', 'repair_ops')
SHADOW_COLS = (
    'shadow_tier', 'shadow_candidate_tier',
    'shadow_pred_lz4_us', 'shadow_pred_zstd1_us', 'shadow_pred_zstd4_us',
    'shadow_pred_lz4_bytes', 'shadow_pred_zstd1_bytes', 'shadow_pred_zstd4_bytes',
    'shadow_probe_bytes',
)


def env_flag_enabled(name, default_on=True):
    val = os.environ.get(name)
    if val is None:
        return default_on
    norm = val.strip().lower()
    if norm in ('1', 'true', 'on', 'yes'):
        return True
    if norm in ('0', 'false', 'off', 'no'):
        return False
    return default_on
ACCUMULATE = ('examined','accepted','rejected','accepted_area','rejected_area',
              'copy_calls',*AREAS,*REASONS,'learn_queued',*LEARNS,
              'damage_copy','damage_put','damage_extension','damage_clear','damage_draw',
              'damage_text','damage_window','damage_internal','damage_other','damage_pixmap',
              'fill_root','fill_rejected','composite_auto','draw_ops','dirty','read_bytes','capture_us',
              'plan_us','searches','candidates','translated','predicted','encode_us',
              'copied','restored','patched','wire_bytes','layer_copied','layer_read_bytes',
              'serialize_image_us','outer_compress_us','cache_lookups','cache_hits',
              'cache_stores','cache_evictions','cache_saved_raw_bytes','raw_frame_bytes',*PREVIEW)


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
        require(r['layer_read_bytes'] % 4 == 0 and r['layer_patched'] <= r['patched']
                and r['layer_copied'] <= r['copied'], ('layer accounting', i))
        require(r['cache_hits'] + r['cache_stores'] + r['cache_skip_budget'] == r['cache_lookups']
                and bool(r['cache_hits']) == bool(r['cache_saved_raw_bytes'])
                and r['cache_peak_bytes'] <= 16*1024*1024, ('cache accounting', i))
        require(r['serialize_image_us'] + r['outer_compress_us'] <= r['encode_us']
                and bool(r['compression_tier']) == bool(r['updated']), ('encode stages', i))
        require(bool(r['raw_frame_bytes']) == bool(r['updated'])
                and (r['lz4_blocks'] >= 2) == bool(r['frame_flags'] & 32), ('encode meta', i))
        require(r['shadow_tier'] in (0, 1, 2, 3)
                and r['shadow_candidate_tier'] in (0, 1, 2, 3)
                and r['shadow_probe_bytes'] <= 65536
                and (r['shadow_probe_bytes'] == 0 or r['updated'] == 1), ('shadow bounds', i))
        if env_flag_enabled('XB_SHADOW_PREDICTOR', True):
            require(bool(r['shadow_tier']) == bool(r['updated'])
                    and bool(r['shadow_candidate_tier']) == bool(r['updated'])
                    and bool(r['shadow_pred_lz4_bytes']) == bool(r['updated'])
                    and bool(r['shadow_pred_zstd1_bytes']) == bool(r['updated'])
                    and bool(r['shadow_pred_zstd4_bytes']) == bool(r['updated']),
                    ('shadow predictor', i))
            if r['updated']:
                require(r['shadow_pred_lz4_bytes'] >= r['shadow_pred_zstd1_bytes']
                        >= r['shadow_pred_zstd4_bytes'] > 0,
                        ('shadow byte order', i))
            else:
                require(all(r[k] == 0 for k in SHADOW_COLS), ('shadow idle zero', i))
        else:
            require(all(r[k] == 0 for k in SHADOW_COLS), ('shadow disabled zero', i))
        require(r['client_process_us'] < 5_000_000 and r['applied_frame'] <= r['frame'],
                ('receipt sample', i))
        require(r['captures'] >= 1 and r['mask_history_draws'] <= r['mask_draws']
                and r['underlay_restored'] <= r['underlay_tested'], ('reuse accounting', i))
    return rows


def totals(rows):
    return {k:sum(row[k] for row in rows) for k in ACCUMULATE}


def check(work,mode):
    profiles = work/'profiles'
    profiles.mkdir(mode=0o700)
    certificates(work)
    log = work/'production.csv'
    args = ['--xvfb',BUILD/'xserver/probe/Xvfb','--profiles',profiles,
            '--audit','--capture-stats',log,'--strict-lossless','--'+mode]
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
                require(not any(coverage[k] for k in PREVIEW), 'preview in strict lossless mode')
                if env_flag_enabled('XB_LAYERS'):
                    pixels = sum(r['layer_patched'] for r in rows if not r['flags'] & 1)
                    require(pixels >= 12*640*420 and coverage['layer_read_bytes'] >= pixels*4
                            and any(r['scenes'] for r in rows), ('missing layer updates', pixels, coverage['layer_read_bytes']))
                    print('XBL1', epoch, 'layer pixels', pixels, 'bytes', coverage['layer_read_bytes'], flush=True)
                    continue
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
        # Root pixmap reuse and redirected window painting are separate paths.
        os.environ.setdefault('XB_LAYERS', '0')
        modes = ('layers',) if env_flag_enabled('XB_LAYERS') else ('split','pixmaps','masks','layers')
        for strategy in modes:
            with tempfile.TemporaryDirectory(dir=BUILD,prefix='capture-stats-') as d:
                check(Path(d),strategy)
