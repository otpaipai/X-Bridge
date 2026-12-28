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

fn check(d: &mut Desktop, f: Frame) -> (Frame, xb_raster::DeltaStats) {
    check_hint(d, f, None)
}

fn check_hint(
    d: &mut Desktop,
    mut f: Frame,
    hint: Option<(i32, i32)>,
) -> (Frame, xb_raster::DeltaStats) {
    let mut original = d.clone();
    let mut client = d.clone();
    original.apply(&f).unwrap();
    let stats = d.compact_motion_with_hint(&mut f, hint).unwrap();
    assert!(
        stats.candidates <= stats.searches && stats.searches <= 8,
        "capture_stats invariant violated: candidates={} searches={}",
        stats.candidates,
        stats.searches
    );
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
fn clipped_and_overlapping_strips_read_the_state_immediately_before_each_write() {
    let body = Rect {
        x: 37,
        y: 22,
        size: Size { w: 315, h: 180 },
    };
    // Each strip is too thin to start a search. The first overlaps the
    // bottom of the body, the others touch the four screen edges.
    for (dx, dy) in [
        (-18, -4),
        (-18, 4),
        (18, -4),
        (18, 4),
        (-15, 0),
        (15, 0),
        (0, -13),
        (0, 13),
    ] {
        let mut desktop = baseline();
        let mut ops = vec![patch(body, move_patch(&desktop, body, dx, dy))];
        for (x, y, w, h) in [
            (37, 195, 315, 24),
            (0, 0, 378, 19),
            (2, 247, 379, 22),
            (363, 1, 18, 250),
            (0, 9, 28, 260),
        ] {
            let strip = Rect {
                x,
                y,
                size: Size { w, h },
            };
            // Build the reference from every preceding patch, including
            // the writes that may have changed this strip's source.
            let mut pre = desktop.clone();
            pre.apply(&frame(2, ops.clone())).unwrap();
            let root = pre.image().unwrap().1;
            let mut data = Vec::new();
            for r in y..y + h as i32 {
                for c in x..x + w as i32 {
                    let s = r + dy;
                    let t = c + dx;
                    if (0..SCREEN.w as i32).contains(&t) && (0..SCREEN.h as i32).contains(&s) {
                        let ofs = (s * SCREEN.w as i32 + t) as usize * 4;
                        data.extend_from_slice(&root[ofs..ofs + 4]);
                    } else {
                        data.extend_from_slice(&[r as u8, c as u8, 17, 255]);
                    }
                }
            }
            // A mismatching literal must survive even in a repeated band.
            let mid = data.len() / 2;
            data[mid] ^= 0x33;
            ops.push(patch(strip, data));
        }
        let (_, stats) = check(&mut desktop, frame(2, ops));
        assert!(
            stats.translated > body.size.pixels().unwrap() * 3 / 4,
            "{stats:?}"
        );
        assert_eq!(stats.searches, 1, "{stats:?}");
    }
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

#[test]
fn diagonal_and_slight_drift_reuse_2d_translations_byte_for_byte() {
    for (dx, dy) in [
        (18, 1),
        (-18, -1),
        (18, 6),
        (-6, -18),
        (11, -13),
        (1, 1),
        (-37, 29),
    ] {
        let mut d = baseline();
        let old = d.image().unwrap().1.to_vec();
        let mut data = move_patch(&d, R, dx, dy);
        let stride = R.size.w as usize;
        // Inject a few local edits so we verify byte-exact fallback inside the patch.
        for (x, y) in [(0, 0), (103, 73), (200, 128)] {
            data[(y * stride + x) * 4 + 1] ^= 1;
        }
        let (f, stats) = check(&mut d, frame(2, vec![patch(R, data.clone())]));
        assert!(
            stats.translated > R.size.pixels().unwrap() * 3 / 5,
            "dx={dx}, dy={dy}, translated={}",
            stats.translated
        );
        assert!(
            f.ops.iter().any(|op| matches!(
                op,
                Op::Copy {
                    src: ROOT,
                    dst: ROOT,
                    ..
                }
            )),
            "expected Op::Copy for diagonal dx={dx}, dy={dy}"
        );
        assert!(
            !f.ops.iter().any(|op| matches!(op, Op::Scroll(_))),
            "diagonal motion must never emit Op::Scroll"
        );
        for op in &f.ops {
            if let Op::Copy { rects, .. } = op {
                for b in rects {
                    assert_eq!((b.sx - b.to.x, b.sy - b.to.y), (dx, dy));
                    for y in 0..b.to.size.h as i32 {
                        for x in 0..b.to.size.w as i32 {
                            let i = ((b.sy + y) * SCREEN.w as i32 + b.sx + x) as usize * 4;
                            let p = ((b.to.y - R.y + y) * R.size.w as i32 + b.to.x - R.x + x)
                                as usize
                                * 4;
                            assert_eq!(old[i..i + 4], data[p..p + 4]);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn diagonal_far_ring_handles_large_jump() {
    let mut d = baseline();
    let data = move_patch(&d, R, 110, 80);
    let (f, stats) = check(&mut d, frame(2, vec![patch(R, data)]));
    assert!(
        stats.translated > R.size.pixels().unwrap() / 4,
        "translated={}",
        stats.translated
    );
    assert!(f.ops.iter().any(|op| matches!(
        op,
        Op::Copy {
            src: ROOT,
            dst: ROOT,
            ..
        }
    )));
}

#[test]
fn fixed_overlay_inside_a_moving_window_does_not_become_a_large_literal() {
    for (dx, dy) in [(6, 0), (-6, 0), (6, 2), (-6, -2)] {
        let mut d = baseline();
        let mut data = move_patch(&d, R, dx, dy);
        let fixed = move_patch(&d, R, 0, 0);
        // Neither edge of the stationary overlay lies on a tile boundary.
        // Its left and right neighbours change on every affected row.
        for y in 58..147 {
            let row = y * R.size.w as usize;
            let range = (row + 43) * 4..(row + 188) * 4;
            data[range.clone()].copy_from_slice(&fixed[range]);
        }
        // The overlay can itself repaint during the move.
        data[(93 * R.size.w as usize + 132) * 4] ^= 7;
        let (_, stats) = check(&mut d, frame(2, vec![patch(R, data)]));
        let literal = stats.inspected - stats.omitted;
        assert!(
            stats.translated > 45_000 && literal < 8_000,
            "{dx},{dy} {stats:?}"
        );
    }
}

#[test]
fn diagonal_partial_window_over_static_background_reuses_and_omits_unchanged() {
    // Only the left ~48% of R moves diagonally; the right ~52% stays unchanged (0, 0).
    let mut d = baseline();
    let old = d.image().unwrap().1.to_vec();
    let mut data = move_patch(&d, R, 0, 0);
    let moved = move_patch(&d, R, 18, 6);
    let w = R.size.w as usize;
    let h = R.size.h as usize;
    let split = w / 2;
    for y in 0..h {
        let row = y * w * 4;
        data[row..row + split * 4].copy_from_slice(&moved[row..row + split * 4]);
    }
    let (_, stats) = check(&mut d, frame(2, vec![patch(R, data)]));
    assert!(
        stats.translated >= w * h / 4,
        "expected moving window reuse, got translated={}",
        stats.translated
    );
    assert!(
        stats.omitted > stats.translated,
        "expected unchanged static background to be omitted: omitted={} translated={}",
        stats.omitted,
        stats.translated
    );
    let _ = old;
}

fn flat_terminal() -> Desktop {
    // Reproduces Xfce Terminal under +Composite: top 25% holds text/titlebar
    // while bottom 75% is a flat dark body that falsely satisfies (dx, 0).
    let w = R.size.w as usize;
    let h = R.size.h as usize;
    let mut term = [0, 0, 0, 255].repeat(SCREEN.w as usize * SCREEN.h as usize);
    let text_rows = h / 4;
    for y in 0..h {
        for x in 0..w {
            let idx = ((R.y as usize + y) * SCREEN.w as usize + R.x as usize + x) * 4;
            let px = if y < text_rows {
                let v = ((y * 131 + x * 17) as u32).wrapping_mul(2654435761);
                [v as u8, (v >> 8) as u8, (v >> 16) as u8, 255]
            } else if x < 2 || x + 2 >= w || y + 2 >= h {
                // Moving window frame around the flat dark terminal body.
                [70, 74, 86, 255]
            } else {
                [24, 24, 28, 255]
            };
            term[idx..idx + 4].copy_from_slice(&px);
        }
    }
    let mut d = Desktop::new(9).unwrap();
    d.apply(&frame(1, vec![patch(SCREEN.full(), term)]))
        .unwrap();
    d
}

#[test]
fn diagonal_terminal_with_flat_body_does_not_settle_for_1d() {
    let total = R.size.pixels().unwrap();
    for (dx, dy) in [(18, 6), (18, 1), (-12, -3)] {
        let mut d = flat_terminal();
        let moved = move_patch(&d, R, dx, dy);
        let (f, stats) = check(&mut d, frame(2, vec![patch(R, moved)]));
        assert!(
            stats.translated >= total * 88 / 100,
            "dx={dx}, dy={dy}: expected 2D match to recover text area, translated={}/{total}",
            stats.translated
        );
        assert!(f.ops.iter().any(|op| matches!(
            op,
            Op::Copy {
                src: ROOT,
                dst: ROOT,
                ..
            }
        )));
    }
}

#[test]
fn a_flat_background_cannot_lock_in_the_previous_drag_direction() {
    // With no geometry on older producers the turn must be rediscovered.
    // Even an unrelated window moving in the old direction is not proof.
    for stale in [None, Some((-18, 1))] {
        let mut d = flat_terminal();
        let outward = move_patch(&d, R, -18, 1);
        let (_, first) = check(&mut d, frame(2, vec![patch(R, outward)]));
        assert_eq!(first.searches, 1);
        let returning = move_patch(&d, R, 18, -1);
        let (_, turn) = check_hint(&mut d, frame(3, vec![patch(R, returning)]), stale);
        assert_eq!(turn.searches, 1, "{turn:?}");
        assert!(
            turn.translated > R.size.pixels().unwrap() * 9 / 10,
            "{turn:?}"
        );
        let next = move_patch(&d, R, 18, -1);
        let (_, steady) = check(&mut d, frame(4, vec![patch(R, next)]));
        assert_eq!(steady.searches, 0, "{steady:?}");
    }
}

#[test]
fn intact_client_can_reuse_pixels_outside_its_destination() {
    let mut d = baseline();
    let source = Rect {
        x: R.x - 18,
        y: R.y + 6,
        size: R.size,
    };
    let moved = move_patch(&d, source, 0, 0);
    let (result, stats) = check_hint(&mut d, frame(2, vec![patch(R, moved)]), Some((-18, 6)));
    assert_eq!(stats.searches, 0);
    assert_eq!(stats.translated, R.size.pixels().unwrap());
    assert!(matches!(result.ops.as_slice(), [Op::Copy { rects, .. }] if rects.len() == 1));
}

#[test]
fn a_geometry_hint_handles_turns_but_never_substitutes_for_pixel_equality() {
    let mut d = flat_terminal();
    for (i, (dx, dy)) in [(-18, 1), (18, -1), (-18, 6), (18, -6)]
        .into_iter()
        .enumerate()
    {
        let mut moved = move_patch(&d, R, dx, dy);
        // Preserve a single edited pixel inside the moved text.
        moved[4 * (24 * R.size.w as usize + 80)] ^= 1;
        let (_, stats) = check_hint(
            &mut d,
            frame(i as u64 + 2, vec![patch(R, moved)]),
            Some((dx, dy)),
        );
        assert_eq!(stats.searches, 0, "{stats:?}");
        assert!(
            stats.translated > R.size.pixels().unwrap() * 9 / 10,
            "{stats:?}"
        );
    }
}

#[test]
fn repeated_terminal_rows_prefer_true_shift_over_line_height_alias() {
    // Reproduces #108: identical text rows spaced by 19px caused (-6, 2) to
    // alias to (-6, 21) and (-12, 4) to (-12, 23). Unique titlebar/menu rows
    // and full-interior ranking must select the true short displacement.
    let w = R.size.w as usize;
    let h = R.size.h as usize;
    let mut term = [0, 0, 0, 255].repeat(SCREEN.w as usize * SCREEN.h as usize);
    for y in 0..h {
        for x in 0..w {
            let idx = ((R.y as usize + y) * SCREEN.w as usize + R.x as usize + x) * 4;
            let px = if y < 32 {
                let v = ((y * 97 + x * 31) as u32).wrapping_mul(2654435761);
                [v as u8, (v >> 8) as u8, (v >> 16) as u8, 255]
            } else {
                let ry = (y - 32) % 19;
                if ry < 10 && x % 17 < 12 {
                    let v = ((ry * 53 + x * 19) as u32).wrapping_mul(2246822519);
                    [v as u8, (v >> 8) as u8, (v >> 16) as u8, 255]
                } else if x < 2 || x + 2 >= w || y + 2 >= h {
                    [70, 74, 86, 255]
                } else {
                    [20, 22, 26, 255]
                }
            };
            term[idx..idx + 4].copy_from_slice(&px);
        }
    }
    for (dx, dy) in [(-6, 2), (-12, 4), (6, -2), (12, -4)] {
        let mut d = Desktop::new(9).unwrap();
        d.apply(&frame(1, vec![patch(SCREEN.full(), term.clone())]))
            .unwrap();
        let moved = move_patch(&d, R, dx, dy);
        let (f, stats) = check(&mut d, frame(2, vec![patch(R, moved)]));
        let overlap = (w - dx.unsigned_abs() as usize) * (h - dy.unsigned_abs() as usize);
        assert!(
            stats.translated >= overlap * 95 / 100,
            "dx={dx}, dy={dy}: alias selected instead of true shift, stats={stats:?}, overlap={overlap}"
        );
        for op in &f.ops {
            if let Op::Copy { rects, .. } = op {
                for b in rects {
                    assert_eq!((b.sx - b.to.x, b.sy - b.to.y), (dx, dy));
                }
            }
        }
    }
}

#[test]
fn multi_band_patch_still_reuses_moving_window() {
    // Reproduces v2cad slot=434/436/437 where static gaps (>=25%) split a moving
    // window into >=2 bands so delta::plan previously skipped motion search entirely.
    let mut d = baseline();
    let w = R.size.w as usize;
    let h = R.size.h as usize;
    let mut data = move_patch(&d, R, 12, 0);
    let old = move_patch(&d, R, 0, 0);
    // Keep top 28% and middle band static so delta::plan emits >=2 changed bands.
    for y in 0..h {
        if y < h * 28 / 100 || (y >= h * 60 / 100 && y < h * 66 / 100) {
            let row = y * w * 4;
            data[row..row + w * 4].copy_from_slice(&old[row..row + w * 4]);
        }
    }
    let (f, stats) = check(&mut d, frame(2, vec![patch(R, data)]));
    assert!(
        stats.translated > w * h / 4,
        "expected multi-band patch to trigger motion reuse: {stats:?}"
    );
    assert!(f.ops.iter().any(|op| matches!(
        op,
        Op::Copy {
            src: ROOT,
            dst: ROOT,
            ..
        }
    )));
}

#[test]
fn intra_frame_shift_hint_reuses_thin_fragmented_strip() {
    // First patch is large enough to search and prove (18, 4).
    // Second patch is a thin horizontal strip (h=24 < 64) split off by X11 Damage.
    let mut d = baseline();
    let main_rect = Rect {
        x: 37,
        y: 23,
        size: Size { w: 315, h: 180 },
    };
    let strip_rect = Rect {
        x: 37,
        y: 210,
        size: Size { w: 315, h: 24 },
    };
    let main_data = move_patch(&d, main_rect, 18, 4);
    let mut scratch = d.clone();
    scratch
        .apply(&frame(2, vec![patch(main_rect, main_data.clone())]))
        .unwrap();
    let strip_data = move_patch(&scratch, strip_rect, 18, 4);
    let (f, stats) = check(
        &mut d,
        frame(
            2,
            vec![patch(main_rect, main_data), patch(strip_rect, strip_data)],
        ),
    );
    assert_eq!(stats.searches, 1, "thin strip must not burn search budget");
    assert_eq!(stats.candidates, 1);
    let expected = (main_rect.size.pixels().unwrap() + strip_rect.size.pixels().unwrap()) * 4 / 5;
    assert!(
        stats.translated >= expected,
        "expected both main patch and thin strip to reuse: translated={}/{expected}",
        stats.translated
    );
    assert!(
        f.ops
            .iter()
            .filter(|op| matches!(
                op,
                Op::Copy {
                    src: ROOT,
                    dst: ROOT,
                    ..
                }
            ))
            .count()
            >= 2
    );
}

#[test]
fn single_pixel_change_in_large_patch_keeps_row_crop() {
    let mut d = baseline();
    let r = Rect {
        x: 40,
        y: 30,
        size: Size { w: 315, h: 229 },
    };
    let mut pixels = move_patch(&d, r, 0, 0);
    // Flip exactly one pixel inside the 315x229 patch with no usable translation.
    let idx = (114 * r.size.w as usize + 157) * 4;
    pixels[idx] ^= 0xff;
    let (f, stats) = check(&mut d, frame(2, vec![patch(r, pixels)]));
    assert_eq!(stats.translated, 0);
    assert_eq!(f.ops.len(), 1);
    match &f.ops[0] {
        Op::Patch {
            dst: ROOT, rect, ..
        } => {
            assert!(rect.size.w <= 16 && rect.size.h == 1, "got {rect:?}");
        }
        other => panic!("expected cropped patch, got {other:?}"),
    }
}
