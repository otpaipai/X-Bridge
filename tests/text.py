#!/usr/bin/env python3
"""Guard direct bitmap text, period proof, and complete pixel fallbacks."""
from summarize import BUILD, read, require, write_csv


def main():
    root = BUILD/'traces/text'
    runs = [read(root/mode/'replay.json') for mode in ('pixels', 'flat', 'masks')]
    caps = read(root/'masks/frames.json')
    rows = []
    for pixels, flat, active, cap in zip(*runs, caps, strict=True):
        name, frame = active['label'], active['frame']
        for result in (pixels, flat, active):
            require((result['label'], result['frame']) == (name, frame), name)
            require(result['pixels'] == active['pixels'] and not result['pixels']['different']
                    and not result['pixels']['uncovered'], name)
        require(cap['label'] == name and cap['bytes'] == active['read'], name)
        require(cap['ops'].get('glyph', 0) == active['glyphs'], name)
        rows.append(dict(frame=frame, label=name, changed=active['pixels']['changed'],
                         pixels_read=pixels['read'], flat_read=flat['read'], masks_read=active['read'],
                         flat_wire=flat['wire'], masks_wire=active['wire'], mask_bytes=cap['mask_bytes'],
                         definitions=active['definitions'], reused=active['reused'],
                         cached_paints=active['cached_paints'], glyphs=active['glyphs'], patterns=active['patterns'],
                         different=active['pixels']['different'], uncovered=active['pixels']['uncovered']))
    cases = {r['label']: r for r in rows}
    require(len(cases) == len(rows) == 18, 'scenario count')
    for name, count in [('core-repeated', 40), ('image-background', 40), ('switch-font', 9),
                        ('core-16bit', 10), ('translated-recolored', 80)]:
        r = cases[name]
        require(r['glyphs'] == count and 0 < r['definitions'] + r['reused'] < count, name)
        require(r['mask_bytes'] and not r['masks_read'] and r['masks_wire'] < r['flat_wire'], name)
    for name in ('tile-negative-origin', 'tile-shifted', 'opaque-stipple', 'transparent-stipple'):
        r = cases[name]
        require(r['patterns'] == r['definitions'] + r['reused'] == 1 and not r['glyphs'], name)
        require(r['masks_read'] == r['flat_read'] and r['masks_wire'] < r['flat_wire'], name)
    for name in ('mutated-three-colors', 'clipped-text', 'negative-text', 'xor-text',
                 'stipple-over-art', 'render-cjk', 'transparent-popup'):
        r = cases[name]
        require(r['masks_read'] > 0 and not (r['patterns'] or r['glyphs'] or r['mask_bytes']), name)
        require(r['changed'] > 0 and r['flat_wire'] == r['masks_wire'], name)
    for name in ('image-background', 'core-16bit'):
        r = cases[name]
        require(r['definitions'] == 0 and r['cached_paints'] == r['glyphs'], name)
    for name, count in [('windows', 19), ('suite', 35)]:
        items = read(BUILD/'traces'/name/'masks/replay.json')
        require(len(items) == count and all(not r['pixels']['different'] and
                not r['pixels']['uncovered'] for r in items), name)
    (BUILD/'report').mkdir(exist_ok=True)
    write_csv(BUILD/'report/p6-text.csv', rows)
    print('P6 text', {k: sum(r[k] for r in rows) for k in rows[0] if k not in ('frame', 'label')})


if __name__ == '__main__':
    main()
