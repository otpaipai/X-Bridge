#!/usr/bin/env python3
"""Offline single-update cost screen for identical, slowly paced lossless traces."""
import argparse
import csv
import json
from pathlib import Path
from statistics import fmean
from eda_latency import pair, require, rows

TIERS = {'lz4': 1, 'zstd1': 2, 'zstd4': 3, 'auto': None}


def trace(path, tier):
    slots = rows(path/'capture.csv')
    frames, paints = pair(slots, rows(path/'view.csv'), True)
    out = {}
    for phase in sorted(path.glob('test-*.csv')):
        with phase.open() as source:
            events = list(csv.reader(source))
        require(len(events) >= 4, 'not enough events for a held-out half')
        start, end = int(events[0][3]), int(events[-1][4])
        updates = [s for s in slots if start <= s['publish_us'] <= end+450_000 and s['updated']]
        require(len(events) == len(updates), 'merged or extra updates')
        records = []
        for i, (row, update) in enumerate(zip(events, updates)):
            deadline = int(events[i+1][3]) if i+1 < len(events) else end+450_001
            number = update['frame']
            require(int(row[3]) <= update['publish_us'] < deadline and number in paints,
                    'missing independent update or presentation')
            require(tier is None or update['compression_tier'] == tier, 'wrong fixed tier')
            view = frames[number]
            require(not view['lz4_parallel'], 'use identical serial decoder settings')
            # Codec service time + protocol payload. Do not add overlapping
            # sub-timers such as XEDA inside body_us, or RTT inside goodput.
            resource = update['encode_us'] + view['decoded_us'] - view['read_us']
            shape = tuple(update[k] for k in ('copied', 'restored', 'patched', 'layer_patched',
                                               'layer_copied', 'layer_read_bytes'))
            records.append((tuple(row[:2])+shape, resource, update['wire_bytes']))
        out[phase.stem] = records
    require(out, 'no replay sections')
    return out


def compare(records, mbps):
    require(set(records) == set(TIERS) and mbps > 0, 'need all tiers and positive goodput')
    reference = [r[0] for r in records['lz4']]
    require(len(reference) >= 4 and all([r[0] for r in seq] == reference for seq in records.values()),
            'unequal stimulus, update count or copied/updated areas')
    split = len(reference)//2
    result = {}
    for name, seq in records.items():
        cost = [cpu + 8*size/mbps for _, cpu, size in seq]
        predicted = fmean(cost[:split])
        observed = fmean(cost[split:])
        result[name] = dict(updates=len(seq), protocol_bytes=sum(r[2] for r in seq),
                            codec_us=round(fmean(r[1] for r in seq)),
                            prediction_us=round(predicted), held_out_estimate_us=round(observed),
                            error_us=round(observed-predicted))
    fixed = [t for t in TIERS if t != 'auto']
    pick = min(fixed, key=lambda t: result[t]['prediction_us'])
    best = min(fixed, key=lambda t: result[t]['held_out_estimate_us'])
    return dict(effective_mbps=mbps, candidate=pick, best_held_out=best,
                excess_us=result[pick]['held_out_estimate_us']-result[best]['held_out_estimate_us'],
                tiers=result)


FIXED_TIERS = ('lz4', 'zstd1', 'zstd4')
SHADOW_COLS = ('shadow_pred_lz4_us', 'shadow_pred_zstd1_us', 'shadow_pred_zstd4_us',
               'shadow_pred_lz4_bytes', 'shadow_pred_zstd1_bytes', 'shadow_pred_zstd4_bytes',
               'shadow_probe_bytes', 'estimated_Bps')


def shadow_updates(path):
    slots = rows(path/'capture.csv')
    if not slots or not all(k in slots[0] for k in SHADOW_COLS):
        return None
    out = {}
    for phase in sorted(path.glob('test-*.csv')):
        with phase.open() as source:
            events = list(csv.reader(source))
        start, end = int(events[0][3]), int(events[-1][4])
        updates = [s for s in slots if start <= s['publish_us'] <= end+450_000 and s['updated']]
        require(len(events) == len(updates), 'merged or extra updates')
        out[phase.stem] = updates
    return out


def evaluate_shadow(updates, entry, mbps):
    require(len(updates) >= 4 and mbps > 0, 'need shadow updates and positive goodput')
    split = len(updates)//2
    tiers = {}
    for name in FIXED_TIERS:
        pred_us_col = f'shadow_pred_{name}_us'
        pred_b_col = f'shadow_pred_{name}_bytes'
        projected = []
        for u in updates:
            wb = u[pred_b_col]
            beff = u['estimated_Bps']
            live_xfer_us = (wb * 1_000_000) // beff if beff > 0 else 0
            cpu_us = max(0, u[pred_us_col] - live_xfer_us)
            projected.append(cpu_us + 8 * wb / mbps)
        tiers[name] = dict(
            predicted_bytes=sum(u[pred_b_col] for u in updates),
            actual_bytes=entry['tiers'][name]['protocol_bytes'],
            prediction_us=round(fmean(projected[:split])),
            full_prediction_us=round(fmean(projected)),
        )
    pick = min(FIXED_TIERS, key=lambda t: tiers[t]['full_prediction_us'])
    best = entry['best_held_out']
    return dict(
        shadow_candidate=pick,
        matches_held_out=(pick == best),
        shadow_excess_us=entry['tiers'][pick]['held_out_estimate_us']
        - entry['tiers'][best]['held_out_estimate_us'],
        probes=sum(1 for u in updates if u['shadow_probe_bytes'] > 0),
        probe_bytes=sum(u['shadow_probe_bytes'] for u in updates),
        tiers=tiers,
    )


def report(root, rates):
    runs = {name: trace(root/name, tier) for name, tier in TIERS.items()}
    require(all(run.keys() == runs['lz4'].keys() for run in runs.values()), 'unequal sections')
    shadow = shadow_updates(root/'auto')
    out = {}
    for phase in runs['lz4']:
        entries = []
        for mbps in rates:
            entry = compare({t: runs[t][phase] for t in TIERS}, mbps)
            if shadow is not None and phase in shadow:
                entry['shadow_auto'] = evaluate_shadow(shadow[phase], entry, mbps)
            entries.append(entry)
        out[phase] = entries
    return out


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('root', type=Path, help='contains lz4, zstd1, zstd4 and auto runs')
    parser.add_argument('--mbps', type=int, nargs='+', default=[1000, 100, 10])
    args = parser.parse_args()
    print(json.dumps(report(args.root, args.mbps), indent=2))
