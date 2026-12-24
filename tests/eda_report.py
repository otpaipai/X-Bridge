#!/usr/bin/env python3
"""Validate opt-in Virtuoso runs and summarize timing and pixel areas offline."""
import argparse
from pathlib import Path
from statistics import median

from summarize import percentile, read, require
from eda_motion_report import single_viewer


PAN = {'left', 'right', 'up', 'down'}
ZOOM = {'in', 'out'}
OVERVIEW = 'expand in right up left down in out fit'.split()
CLOSE = 'detail in right up left down toggle toggle out refresh fit collapse expand'.split()
END = 'toggle toggle refresh collapse expand'.split()


def check_run(report):
    require(report['complete'] and report['inputs_unchanged'] and report['readonly'],
            'unfinished run or modified input')
    require(report['size'] == [1280, 800] and report['hierarchy'] == 31 and
            report['resolution'] == 'VeryHigh' and report['filter_px'] == 0 and
            report['highest_pr'], 'display settings')
    if 'manager_selected' in report or 'exit_ms' in report:
        require(report.get('manager_selected') is report['manager'] is report['manager_closed']
                and 0<report.get('exit_ms',0)<=46000 and report['exit_after'] and report['editors_closed'],
                'manager or exit status')
    steps = OVERVIEW + (CLOSE if report['detail'] else END)
    runs = report['linux']
    viewers = report['visible']
    single = single_viewer(report,False)
    routes = [report['viewer_route']] if single else [r['route'] for r in runs]
    ref = report.get('reference')
    standalone = report['mode'] == 'x11'
    if standalone:
        require(not runs and not viewers and ref and ref['transport']=='x11' and
                len(ref['Xvfb'])==64 and report.get('direct'), 'X11 control')
    elif ref is not None:
        peer = report['mode']
        require(peer in ('tiger','xpra') and not runs and len(viewers)==1 and
                viewers[0]['route']==peer and viewers[0]['screen_checks']==2 and
                viewers[0]['final_diff']==0,'reference client')
        if peer=='xpra':
            require(ref['tile_cache'] is False and ref['transport']=='ssh' and
                    ref['encoding']=='eda' and any(k.endswith('.total_frames.eda') and v>0
                    for k,v in ref['counters'].items()),'Xpra reference')
        else:
            require(ref['jpeg'] is False and ref['encoding']=='Tight' and
                    ref['transport']=='unix','TigerVNC reference')
    else:
        require(routes and set(routes) <= {'tls', 'ssh', 'jump'}, 'routes')
    print('mode', report['mode'], 'audit', report['audit'], 'detail', report['detail'],
          'X11 transport needed cleanup', report['lingering_x11'])
    for epoch, r in enumerate(runs + viewers if ref is None else [], 1):
        require(r['epoch'] == epoch and r['frames'] > 0 and r['final_diff'] == 0,
                ('invalid attachment', epoch))
    for r in runs:
        require(r['actions'] == len(steps) and r['resets'] == 1 and
                [v['action'] for v in r['steps']] == steps, 'CLI trace')
        pan = [v for v in r['steps'] if v['action'] in PAN]
        areas = {k: sum(v[k] for v in pan) for k in ('copied', 'patched', 'restored')}
        print(r['route'], 'steps', len(steps), 'frames', r['frames'], 'bytes', r['bytes'],
              'pan windows', len(pan), 'pixels', areas)
    if not viewers and not standalone:
        require('direct' not in report and not report['comparison'], 'missing visible output')
        return
    if ref is None:
        require([r['route'] for r in viewers] == routes, 'viewer routes')
        require(all(r['screen_checks'] == 2 and r['draws'] for r in viewers), 'paint or screen')
    expected = ['collapse', *steps]
    if report['comparison']:
        expected[2:2] = ['medium', 'maximum']
    runs = [] if single else [('X11', report['direct'])]
    runs.extend((r['route'], r['steps']) for r in viewers)
    if 'repeat_direct' in report:
        require(standalone, 'repeated direct steps require X11')
        runs.append(('X11-repeat', report['repeat_direct']['steps']))
    blocks = 1 if single else len(report['direct']) // len(expected)
    require(1 <= blocks <= 10, 'block count')
    for name, rows in runs:
        require([(r['block'], r['action']) for r in rows] ==
                [(b+1, action) for b in range(blocks) for action in expected],
                ('visible trace', name))
        for r in rows:
            for prefix in ['', 'inner_']:
                require(0 <= r[prefix+'first_us'] <= r[prefix+'last_us'] and
                        r['samples'] >= 2 and 0 <= r['changed_pixels'] <= 730*410,
                        ('sampling', name))
            if r['action'] in PAN | ZOOM | {'fit', 'detail', 'expand'} or (
                    report['detail'] and r['action'] in {'toggle', 'medium', 'maximum'}):
                require(r['changed_pixels'] >= 256 and r['inner_first_us'] and r['first_us'],
                        ('no visible result', name, r['action']))
        nav = [r for r in rows if r['action'] in PAN | ZOOM]
        first = [r['first_us']/1000 for r in nav]
        last = [r['last_us']/1000 for r in nav]
        gap = max(r['max_sample_gap_us'] for r in nav)/1000
        diff = [r['changed_pixels'] for r in rows if r['action'] == 'maximum']
        print(f'{name} checks={len(rows)} moves={len(nav)} first_ms={median(first):.2f}'
              f' p90={percentile(first, .9):.2f} last_ms={median(last):.2f}'
              f' max_gap_ms={gap:.2f} max_resolution_delta={diff}')


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('reports', nargs='+', type=Path)
    for path in parser.parse_args().reports:
        print(path)
        check_run(read(path/'report.json' if path.is_dir() else path))


if __name__ == '__main__':
    main()
