use xb_protocol::*;
use xb_raster::Desktop;

const SCREEN: Size = Size { w: 381, h: 269 };
const R: Rect = Rect {
    x: 37,
    y: 23,
    size: Size { w: 315, h: 229 },
};

fn patch(rect: Rect, pixels: Vec<u8>) -> Op {
    Op::Patch {
        dst: ROOT,
        rect,
        bgra: pixels,
    }
}

fn frame(n: u64, ops: Vec<Op>) -> Frame {
    Frame {
        stamp: Stamp { epoch: 9, frame: n },
        base: n - 1,
        size: SCREEN,
        ops,
    }
}

fn baseline() -> Desktop {
    let image = (0..SCREEN.w * SCREEN.h)
        .flat_map(|i| {
            let value = i.wrapping_mul(531_097_649).to_le_bytes();
            [value[0], value[1], value[2], 255]
        })
        .collect();
    let mut desk = Desktop::new(9).unwrap();
    let mut f = frame(1, vec![patch(SCREEN.full(), image)]);
    let baseline = f.clone();
    assert_eq!(desk.compact_motion(&mut f).unwrap(), Default::default());
    assert_eq!(baseline, f);
    desk
}

fn move_patch(d: &Desktop, r: Rect, dx: i32, dy: i32) -> Vec<u8> {
    let (_, screen) = d.image().unwrap();
    let mut data = Vec::new();
    for y in 0..r.size.h as i32 {
        for x in 0..r.size.w as i32 {
            if (0..r.size.w as i32).contains(&(x + dx)) && (0..r.size.h as i32).contains(&(y + dy))
            {
                let i = ((r.y + y + dy) * SCREEN.w as i32 + r.x + x + dx) as usize * 4;
                data.extend_from_slice(&screen[i..i + 4]);
            } else {
                data.extend_from_slice(&[x as u8, y as u8, 255, 255]);
            }
        }
    }
    data
}

fn check(d: &mut Desktop, mut f: Frame) -> (Frame, xb_raster::DeltaStats) {
    let mut original = d.clone();
    let mut client = d.clone();
    original.apply(&f).unwrap();
    let stats = d.compact_motion(&mut f).unwrap();
    if !f.ops.is_empty() {
        client
            .apply(&decode_frame(&encode_frame(&f).unwrap()).unwrap())
            .unwrap();
        assert!(original == client);
    } else {
        assert_eq!(original.image(), client.image());
    }
    assert!(client == *d);
    (f, stats)
}

#[test]
fn every_copied_byte_is_identical_and_destinations_partition_the_patch() {
    for (dx, dy) in [
        (1, 0),
        (-1, 0),
        (27, 0),
        (-39, 0),
        (0, 17),
        (0, -19),
        (0, 1),
        (0, -1),
    ] {
        let mut d = baseline();
        let old = d.image().unwrap().1.to_vec();
        let mut data = move_patch(&d, R, dx, dy);
        let stride = R.size.w as usize;
        for (x, y) in [(0, 0), (103, 73), (200, 128), (stride - 1, 228)] {
            data[(y * stride + x) * 4 + 1] ^= 1;
        }
        let (f, stats) = check(&mut d, frame(2, vec![patch(R, data.clone())]));
        assert!(stats.translated > R.size.pixels().unwrap() * 3 / 4);
        assert_eq!(stats.translated, stats.omitted);
        let mut written = vec![0u8; R.size.pixels().unwrap()];
        let mut count = 0;
        for op in f.ops {
            let pieces: Vec<_> = match op {
                Op::Copy {
                    src: ROOT,
                    dst: ROOT,
                    rects,
                } => rects.into_iter().map(|b| (b.to, Some(b))).collect(),
                Op::Patch {
                    dst: ROOT, rect, ..
                } => vec![(rect, None)],
                _ => panic!("unexpected command"),
            };
            for (dest, copy) in pieces {
                for y in 0..dest.size.h as i32 {
                    for x in 0..dest.size.w as i32 {
                        let p = ((dest.y - R.y + y) * R.size.w as i32 + dest.x - R.x + x) as usize;
                        written[p] += 1;
                        if let Some(b) = copy {
                            assert_eq!((b.sx - dest.x, b.sy - dest.y), (dx, dy));
                            let i = ((b.sy + y) * SCREEN.w as i32 + b.sx + x) as usize * 4;
                            assert_eq!(old[i..i + 4], data[4 * p..4 * p + 4]);
                            count += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(count, stats.translated);
        assert!(written.iter().all(|n| *n == 1));
    }
}

#[test]
fn observes_each_patch_in_order_including_writes_before_it() {
    let mut d = baseline();
    let mut scratch = d.clone();
    let mut ops = vec![Op::Fill {
        dst: ROOT,
        rect: Rect {
            x: 60,
            y: 88,
            size: Size { w: 128, h: 15 },
        },
        rgb: 0x162233,
    }];
    scratch.apply(&frame(2, ops.clone())).unwrap();
    for (i, (dx, dy)) in [(13, 0), (0, -15), (-27, 0)].into_iter().enumerate() {
        let op = patch(R, move_patch(&scratch, R, dx, dy));
        scratch
            .apply(&frame(i as u64 + 3, vec![op.clone()]))
            .unwrap();
        ops.push(op);
    }
    let (_, stats) = check(&mut d, frame(2, ops));
    assert_eq!(stats.candidates, 3);
    assert!(stats.translated > R.size.pixels().unwrap() * 2);
    let stable = move_patch(&d, R, 0, 0);
    let (idle, stats) = check(&mut d, frame(3, vec![patch(R, stable)]));
    assert!(idle.ops.is_empty());
    assert_eq!(stats.unchanged, 1);
    let pixels = move_patch(&d, R, 0, 1);
    check(&mut d, frame(3, vec![patch(R, pixels)]));
}

#[test]
fn full_budget_and_fragmented_or_unrelated_images_keep_authoritative_pixels() {
    let mut d = baseline();
    let mut ops = vec![
        Op::Fill {
            dst: ROOT,
            rect: Rect {
                x: 0,
                y: 0,
                size: Size { w: 1, h: 1 }
            },
            rgb: 0
        };
        MAX_OPS - 1
    ];
    ops.push(patch(R, move_patch(&d, R, 5, 0)));
    let (_, stats) = check(&mut d, frame(2, ops));
    assert_eq!(stats.translated, 0);

    let mut noisy = move_patch(&d, R, -7, 0);
    for pixel in noisy.as_chunks_mut::<4>().0.iter_mut().step_by(43) {
        pixel[0] ^= 40;
    }
    let (f, stats) = check(&mut d, frame(3, vec![patch(R, noisy)]));
    assert!(matches!(&f.ops[..], [Op::Scroll(_)]));
    assert!(stats.predicted > 9 * R.size.pixels().unwrap() / 10);
    assert_eq!(stats.translated, stats.predicted);
    let flat = [1, 2, 3, 255].repeat(R.size.pixels().unwrap());
    let (_, stats) = check(&mut d, frame(4, vec![patch(R, flat)]));
    assert_eq!(stats.candidates, 0);
}

#[test]
fn repeated_patterns_random_dimensions_and_rare_edits_never_hide_a_difference() {
    let mut d = baseline();
    let mut state = 12u32;
    let mut next = || {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        state
    };
    let mut translated = 0;
    for i in 2..=130 {
        let w = 40 + next() % 330;
        let h = 43 + next() % 210;
        let r = Rect {
            x: (next() % (SCREEN.w - w + 1)) as i32,
            y: (next() % (SCREEN.h - h + 1)) as i32,
            size: Size { w, h },
        };
        let offset = (next() % 71) as i32 - 35;
        let (dx, dy) = match next() % 5 {
            0 => (offset, 3),
            1 | 2 => (offset, 0),
            _ => (0, offset),
        };
        let mut data = move_patch(&d, r, dx, dy);
        if i % 9 == 0 {
            for (j, p) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                p[0] = (j % 7) as u8;
                p[1] = (j / 21 % 3) as u8;
                p[2] = 44;
            }
        }
        for _ in 0..next() % 9 {
            let p = next() as usize % r.size.pixels().unwrap() * 4;
            data[p] ^= 3;
        }
        let (_, stats) = check(&mut d, frame(i, vec![patch(r, data)]));
        translated += stats.translated;
    }
    assert!(translated > 100_000);
}

#[test]
fn sparse_overlay_preserves_literals_both_directions_and_odd_stride() {
    let code = [37, 53, 91, 255];
    let key = u32::from_le_bytes(code) & 0xffffff;
    let w = R.size.w as usize;
    let h = R.size.h as usize;
    for (dx, dy) in [(15, 0), (-15, 0), (0, 11), (0, -11)] {
        let mut d = baseline();
        let mut original = d.clone();
        let mut colors = move_patch(&d, R, dx, dy);
        let mut overlay = code.repeat(w * h);
        let mut count = 0;
        // Exposed edge pixels are literals, even if they equal the key.
        for (i, (p, o)) in colors
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(overlay.as_chunks_mut::<4>().0)
            .enumerate()
        {
            let x = (i % w) as i32;
            let y = (i / w) as i32;
            if !(0..w as i32).contains(&(x + dx)) || !(0..h as i32).contains(&(y + dy)) {
                *p = code;
            } else if i % 19 == 0 {
                *p = [1, 2, 3, 255];
                *o = *p;
            } else {
                count += 1;
            }
        }
        original.apply(&frame(2, vec![patch(R, colors)])).unwrap();
        let scroll = Scroll::new(R, dx, dy, key, overlay).unwrap();
        assert_eq!(scroll.inherited(), count);
        let op = frame(2, vec![Op::Scroll(scroll)]);
        let wire = live::encode_live_with(&op, true).unwrap();
        d.apply(&live::decode_live(&wire).unwrap()).unwrap();
        assert!(d == original);
    }
}

#[test]
fn real_key_colors_are_never_treated_as_references() {
    for n in 1..=3 {
        let mut d = baseline();
        let mut pixels = move_patch(&d, R, 9, 0);
        for (i, p) in pixels
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .enumerate()
            .step_by(43)
        {
            *p = [[17, 205, 113, 255], [200, 39, 11, 255], [222, 73, 198, 255]][i % n];
        }
        let (f, stats) = check(&mut d, frame(2, vec![patch(R, pixels)]));
        if n == 3 {
            assert!(matches!(&f.ops[..], [Op::Patch { .. }]));
            assert_eq!(stats.predicted, 0);
        } else {
            assert!(matches!(&f.ops[..], [Op::Scroll(_)]));
        }
    }
}

#[test]
fn periodic_edges_do_not_override_a_better_interior_alignment() {
    // A long table with repeated horizontal / vertical separators. Each
    // sampled separator gives the same votes to several offsets. The labels
    // between separators disambiguate the actual motion.
    let w = SCREEN.w as usize;
    let h = SCREEN.h as usize;
    for vertical in [true, false] {
        let (length, lines) = if vertical { (h, w) } else { (w, h) };
        let mut data = vec![0; w * h * 4];
        for line in 0..lines {
            let rule = (0..24).any(|n| (2 * n + 1) * lines / 48 == line);
            for p in 0..length {
                let at = if vertical { p * w + line } else { line * w + p };
                let id = if rule { p % 51 } else { p };
                data[4 * at..4 * at + 4].copy_from_slice(&[
                    id as u8,
                    (id / 256) as u8,
                    line as u8,
                    255,
                ]);
            }
        }
        let mut d = Desktop::new(9).unwrap();
        d.apply(&frame(1, vec![patch(SCREEN.full(), data)]))
            .unwrap();
        let (dx, dy) = if vertical { (0, 61) } else { (61, 0) };
        let shifted = move_patch(&d, SCREEN.full(), dx, dy);
        let (_, stats) = check(&mut d, frame(2, vec![patch(SCREEN.full(), shifted)]));
        assert_eq!(stats.translated, (length - 61) * lines);
    }
}
