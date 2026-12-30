#!/usr/bin/env python3
"""Join one isolated capture + viewer trace. See docs/benchmarks/eda-latency.md."""
import argparse
import csv
import json
import math
from pathlib import Path
from statistics import median

PREVIEW = ('preview_ops', 'preview_pixels', 'preview_data_bytes', 'preview_packet_bytes', 'repair_ops')


def require(ok, why):
    if not ok:
        raise ValueError(why)


def rows(path):
    with path.open(newline='') as source:
        return [{k: (v if k in ('event', 'presenter') else int(v)) for k, v in row.items()}
                for row in csv.DictReader(source)]


def samples(values):
    values = sorted(values)
    if not values:
        return None
    return dict(n=len(values), p50=median(values), p95=values[math.ceil(.95*len(values))-1],
                max=values[-1])


def pair(slots, view, strict):
    # Viewer CSV lacks epoch. Never guess at ambiguous session or reconnect boundaries.
    require(len({(s['attachment'], s['epoch']) for s in slots}) == 1, 'need one attachment and epoch')
    require(not any(v['event'] == 'overflow' for v in view), 'viewer log overflow')
    if strict:
        require(all(k in slots[0] for k in PREVIEW), 'missing preview accounting')
        require(not any(s[k] for s in slots for k in PREVIEW), 'preview or repair in strict run')
    frames = [s['frame'] for s in slots if s['updated']]
    require(frames and frames == sorted(set(frames)), 'missing or duplicate reliable frames')
    events = [v for v in view if v['event'] == 'frame']
    require([v['frame'] for v in events] == frames, 'incomplete or mismatched frame sequence')
    decoded = {v['frame']: v for v in events}
    painted = {}
    for v in view:
        if v['event'] == 'paint' and v['frame'] in decoded:
            # Window exposes can paint the same frame more than once.
            painted.setdefault(v['frame'], v)
    require(painted, 'no paints recorded')
    return decoded, painted


def displayed_age(decoded, paints):
    """Receipt-to-display age over time, not source age or external visibility.

    Each distinct paint starts a linear age ramp that ends at the next
    paint. Quantile by elapsed microseconds, so a freeze is not one sample.
    """
    ramps = []
    for a, b in zip(paints, paints[1:]):
        received = decoded[a['frame']]['read_us']
        start, stop = a['end_us']-received, b['end_us']-received
        require(stop >= start >= 0, 'inconsistent presentation clock')
        if stop > start:
            ramps.append((start, stop))
    if not ramps:
        return None
    duration = sum(b-a for a, b in ramps)
    last = max(b for _, b in ramps)

    def quantile(p):
        low, high = 0, last
        while low < high:
            mid = (low+high)//2
            below = sum(max(0, min(mid, b)-a) for a, b in ramps)
            if below*100 < duration*p:
                low = mid+1
            else:
                high = mid
        return low

    return dict(duration_us=duration, p50=quantile(50), p95=quantile(95), max=last)


def summarize(slots, decoded, painted):
    sent = [s for s in slots if s['updated']]
    require(sent, 'no updates in this interval')
    views = [decoded[s['frame']] for s in sent]
    paints = [painted[s['frame']] for s in sent if s['frame'] in painted]
    result = dict(updates=len(sent), painted=len(paints), unpainted=len(sent)-len(paints),
                  planned_bytes=sum(s['wire_bytes'] for s in slots))
    for k in ('read_bytes', 'layer_read_bytes', 'layer_copied', 'layer_patched',
              'cache_lookups', 'cache_hits', 'cache_saved_raw_bytes', 'cache_skip_size',
              'cache_skip_uniform', 'cache_skip_budget', 'cache_evictions', 'cache_reset_entries',
              'mask_history_draws', 'alpha_glyphs', 'scenes', 'underlay_restored', *PREVIEW):
        result[k] = sum(s[k] for s in slots) if k in slots[0] else None
    for group, fields in ((sent, ('capture_us', 'plan_us', 'serialize_image_us',
                                   'outer_compress_us', 'encode_us', 'wire_bytes')),
                          (views, ('decompress_us', 'xeda_us', 'body_us', 'xeda_tiles'))):
        for k in fields:
            result[k] = samples(v[k] for v in group) if k in group[0] else None
    result['parallel_frames'] = sum(v['lz4_parallel'] for v in views) if 'lz4_parallel' in views[0] else None
    result['readback_us'] = samples(s['readback_end_us']-s['publish_us'] for s in sent)
    result['wait_for_frame_us'] = samples(v['read_us']-v['begin_us'] for v in views)
    result['decode_us'] = samples(v['decoded_us']-v['read_us'] for v in views)
    result['apply_us'] = samples(v['applied_us']-v['decoded_us'] for v in views)
    result['draw_us'] = samples(v['end_us']-v['begin_us'] for v in paints)
    result['paint_interval_us'] = samples(b['end_us']-a['end_us'] for a, b in zip(paints, paints[1:]))
    result['age_since_receive_us'] = displayed_age(decoded, paints)
    return result


def transport_summary(slots, transport_rows, marks=None):
    sent = {s['frame']: s for s in slots if s['updated']}
    admits, writtens, acks = {}, {}, {}
    for row in transport_rows:
        f = row['frame']
        if not f:
            continue
        ev = row['event']
        if ev == 'admit' and row['changed']:
            admits.setdefault(f, row)
        elif ev == 'written' and f in admits:
            writtens.setdefault(f, row)
        elif ev == 'ack' and f in admits:
            acks.setdefault(f, row)
    server_wait, write_dur, ack_after, client_proc = [], [], [], []
    for frame, s in sorted(sent.items()):
        a, w, k = admits.get(frame), writtens.get(frame), acks.get(frame)
        if not (a and w and k):
            continue
        server_wait.append(a['mono_us'] - s['readback_end_us'])
        write_dur.append(w['mono_us'] - a['mono_us'])
        ack_after.append(k['mono_us'] - w['mono_us'])
        client_proc.append(k['client_process_us'])
    out = dict(
        paired_frames=len(server_wait),
        server_wait_us=samples(server_wait),
        write_us=samples(write_dur),
        ack_after_write_us=samples(ack_after),
        client_process_us=samples(client_proc),
    )
    if marks is not None:
        spikes = []
        for idx, a_ts, b_ts in marks:
            dur = b_ts - a_ts
            if dur <= 200_000:
                continue
            frames = []
            for s in slots:
                if not s['updated']:
                    continue
                pub = s['publish_us']
                if a_ts <= pub <= b_ts:
                    f = s['frame']
                    ad, wr, ak = admits.get(f), writtens.get(f), acks.get(f)
                    frames.append(dict(
                        frame=f,
                        publish_rel_us=pub - a_ts,
                        readback_rel_us=s['readback_end_us'] - a_ts,
                        admit_rel_us=ad['mono_us'] - a_ts if ad else None,
                        written_rel_us=wr['mono_us'] - a_ts if wr else None,
                        ack_rel_us=ak['mono_us'] - a_ts if ak else None,
                        capture_us=s['capture_us'],
                        plan_us=s['plan_us'],
                        encode_us=s['encode_us'],
                        wire_bytes=s['wire_bytes'],
                        pending=ad['pending'] if ad else None,
                        client_process_us=ak['client_process_us'] if ak else None,
                    ))
            spikes.append(dict(
                key=idx,
                duration_us=dur,
                no_publish=not frames,
                frames=frames,
            ))
        out['spikes'] = spikes
    return out


def analyze(path, strict=False):
    slots = rows(path/'capture.csv')
    decoded, painted = pair(slots, rows(path/'view.csv'), strict)
    result = {'whole': summarize(slots, decoded, painted)}
    # Only the optional X11 fixture and Xvfb share a CLOCK_MONOTONIC domain.
    for data in sorted(path.glob('test-*.csv')):
        with data.open() as f:
            ops = list(csv.reader(f))
        require(ops and all(len(r) == 5 and int(r[1]) == i+1 for i, r in enumerate(ops)),
                'invalid stimulus sequence')
        first, last = int(ops[0][3]), int(ops[-1][4])
        section = [s for s in slots if first <= s['publish_us'] <= last+450_000]
        summary = summarize(section, decoded, painted)
        summary['submitted'] = len(ops)
        summary['xsync_us'] = samples(int(r[4])-int(r[3]) for r in ops)
        result[data.stem] = summary
    marks = None
    if (path/'timing.csv').exists():
        with (path/'timing.csv').open() as f:
            marks = [tuple(map(int, row)) for row in csv.reader(f)]
        require(marks and all(n == i+1 and b >= a for i, (n, a, b) in enumerate(marks)),
                'invalid key marker sequence')
        require(sum(v['submitted'] for k, v in result.items() if k.startswith('test-k-')) == len(marks),
                'key marker count mismatch')
        result['key_visible_us'] = samples(b-a for _, a, b in marks)
    sidecar = path/'capture-transport.csv'
    if sidecar.exists():
        tr = transport_summary(slots, rows(sidecar), marks)
        result['spikes'] = tr.pop('spikes', [])
        result['transport'] = tr
    return result


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--strict', action='store_true', help='require zero previews and repairs')
    parser.add_argument('run', type=Path, nargs='+')
    args = parser.parse_args()
    print(json.dumps({str(p): analyze(p, args.strict) for p in args.run}, indent=2))
