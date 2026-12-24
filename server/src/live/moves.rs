//! Fold two copies from the *same* transaction. Keep the first copy's
//! exposed edge, including any pixels the window manager has yet to repaint.
//! This pass never reads a framebuffer, a hidden surface or an older frame.
use xb_protocol::{Blit, Frame, MAX_PIXELS, Op, ROOT, Rect, Size};

#[derive(Default, Debug)]
pub(super) struct Stats {
    pub tried: usize,
    pub merged: usize,
    pub saved: usize,
    pub bounded: usize,
    pub clipped: usize,
    pub conflict: usize,
    pub missing: usize,
    pub unchanged: usize,
}

enum Decline {
    Clipped,
    Conflict,
    Missing,
    Unchanged,
}

fn source(b: Blit) -> Rect {
    Rect {
        x: b.sx,
        y: b.sy,
        size: b.to.size,
    }
}

// All geometry has been checked against the root size before arithmetic.
fn right(r: Rect) -> i32 {
    r.x + r.size.w as i32
}
fn bottom(r: Rect) -> i32 {
    r.y + r.size.h as i32
}
fn overlaps(a: Rect, b: Rect) -> bool {
    a.x < right(b) && b.x < right(a) && a.y < bottom(b) && b.y < bottom(a)
}
fn contains(a: Rect, b: Rect) -> bool {
    a.x <= b.x && a.y <= b.y && right(a) >= right(b) && bottom(a) >= bottom(b)
}
fn validate(size: Size, group: &[Blit]) -> Option<usize> {
    let mut pixels = 0;
    for (i, &b) in group.iter().enumerate() {
        source(b).checked(size).ok()?;
        pixels += b.to.checked(size).ok()?;
        if pixels > MAX_PIXELS || group[..i].iter().any(|p| overlaps(p.to, b.to)) {
            return None;
        }
    }
    Some(pixels)
}

// Subtract one overwritten edge without splitting a rectangle. Decline a
// hole or a corner rather than grow the command or temporary storage budget.
fn trim(r: &mut Rect, cover: Rect) -> Option<u32> {
    if !overlaps(*r, cover) {
        return Some(0);
    }
    let w = (right(*r).min(right(cover)) - r.x.max(cover.x)) as u32;
    let h = (bottom(*r).min(bottom(cover)) - r.y.max(cover.y)) as u32;
    if h == r.size.h && (cover.x <= r.x || right(cover) >= right(*r)) {
        r.size.w -= w;
        if cover.x <= r.x {
            r.x += w as i32;
        }
    } else if w == r.size.w && (cover.y <= r.y || bottom(cover) >= bottom(*r)) {
        r.size.h -= h;
        if cover.y <= r.y {
            r.y += h as i32;
        }
    } else {
        return None;
    }
    Some(w * h)
}

fn join(
    size: Size,
    prior: &[Blit],
    middle: &[Op],
    next: &[Blit],
) -> Result<(Vec<Blit>, usize), Decline> {
    use Decline::*;
    let before = validate(size, prior).ok_or(Clipped)? + validate(size, next).ok_or(Clipped)?;
    // Intervening fills stay after the combined group. They cannot supply
    // data for the second copy or overwrite its result.
    for op in middle {
        let Op::Fill {
            dst: ROOT,
            rect,
            rgb,
        } = op
        else {
            return Err(Conflict);
        };
        rect.checked(size).map_err(|_| Clipped)?;
        if *rgb > 0xffffff
            || next
                .iter()
                .any(|&b| overlaps(*rect, source(b)) || overlaps(*rect, b.to))
        {
            return Err(Conflict);
        }
    }
    let mut group = Vec::with_capacity(prior.len() + next.len());
    for &b in next {
        let a = prior
            .iter()
            .find(|a| contains(a.to, source(b)))
            .ok_or(Missing)?;
        group.push(Blit {
            sx: a.sx + b.sx - a.to.x,
            sy: a.sy + b.sy - a.to.y,
            to: b.to,
        });
    }
    let mut saved = 0;
    for &a in prior {
        let mut to = a.to;
        for b in next {
            saved += trim(&mut to, b.to).ok_or(Clipped)? as usize;
            if to.size.w == 0 || to.size.h == 0 {
                break;
            }
        }
        if to.size.w != 0 && to.size.h != 0 {
            group.push(Blit {
                sx: a.sx + to.x - a.to.x,
                sy: a.sy + to.y - a.to.y,
                to,
            });
        }
    }
    if saved == 0 {
        return Err(Unchanged);
    }
    if before - saved > MAX_PIXELS {
        return Err(Clipped);
    }
    // Keep the client's in-place path: each rectangle may overlap itself,
    // but no destination may damage a subsequent source in this snapshot.
    for (i, a) in group.iter().enumerate() {
        if group[i + 1..].iter().any(|&b| overlaps(a.to, source(b))) {
            return Err(Conflict);
        }
    }
    Ok((group, saved))
}

pub(super) fn compact(frame: &mut Frame) -> Stats {
    let mut stats = Stats::default();
    let mut last: Option<usize> = None;
    // Bound all quadratic tests, including repeated trials on long chains.
    let mut budget = 65_536;
    let old = std::mem::take(&mut frame.ops);
    frame.ops.reserve(old.len());
    for op in old {
        match &op {
            Op::Copy {
                src: ROOT,
                dst: ROOT,
                rects: b,
            } if !b.is_empty() => {
                if let Some(i) = last {
                    let (prior, fills) = frame.ops.split_at_mut(i + 1);
                    let Op::Copy { rects: a, .. } = &mut prior[i] else {
                        unreachable!()
                    };
                    stats.tried += 1;
                    let n = a.len() + b.len() + fills.len();
                    if n > 64 || n * n > budget {
                        stats.bounded += 1;
                    } else {
                        budget -= n * n;
                        match join(frame.size, a, fills, b) {
                            Ok((joined, saved)) => {
                                *a = joined;
                                stats.merged += 1;
                                stats.saved += saved;
                                continue;
                            }
                            Err(Decline::Clipped) => stats.clipped += 1,
                            Err(Decline::Conflict) => stats.conflict += 1,
                            Err(Decline::Missing) => stats.missing += 1,
                            Err(Decline::Unchanged) => stats.unchanged += 1,
                        }
                    }
                }
                last = Some(frame.ops.len());
            }
            Op::Fill { dst: ROOT, .. } => {}
            _ => last = None,
        }
        frame.ops.push(op);
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    use xb_protocol::{Stamp, decode_frame, encode_frame};
    use xb_raster::Desktop;

    const SIZE: Size = Size { w: 36, h: 24 };
    fn rect(x: i32, y: i32, w: u32, h: u32) -> Rect {
        Rect {
            x,
            y,
            size: Size { w, h },
        }
    }
    fn shift(r: Rect, dx: i32, dy: i32) -> Blit {
        Blit {
            sx: r.x,
            sy: r.y,
            to: Rect {
                x: r.x + dx,
                y: r.y + dy,
                ..r
            },
        }
    }
    fn copy(rects: &[Blit]) -> Op {
        Op::Copy {
            src: ROOT,
            dst: ROOT,
            rects: rects.to_vec(),
        }
    }
    fn fill(r: Rect) -> Op {
        Op::Fill {
            dst: ROOT,
            rect: r,
            rgb: 0xd175b4,
        }
    }
    fn check(ops: Vec<Op>) -> Stats {
        let mut expected = Desktop::new(1).unwrap();
        let pixels = (0..SIZE.pixels().unwrap() as u32)
            .flat_map(|c| (c | 0xff000000).to_le_bytes())
            .collect();
        expected
            .apply(&Frame {
                stamp: Stamp { epoch: 1, frame: 1 },
                base: 0,
                size: SIZE,
                ops: vec![Op::Patch {
                    dst: ROOT,
                    rect: SIZE.full(),
                    bgra: pixels,
                }],
            })
            .unwrap();
        let mut actual = expected.clone();
        let mut frame = Frame {
            stamp: Stamp { epoch: 1, frame: 2 },
            base: 1,
            size: SIZE,
            ops,
        };
        expected.apply(&frame).unwrap();
        let previous = frame.clone();
        let stats = compact(&mut frame);
        assert_eq!(
            stats.tried,
            stats.merged
                + stats.bounded
                + stats.clipped
                + stats.conflict
                + stats.missing
                + stats.unchanged
        );
        if stats.merged == 0 {
            assert_eq!(previous, frame);
        }
        let bytes = encode_frame(&frame).unwrap();
        actual.apply(&decode_frame(&bytes).unwrap()).unwrap();
        assert_eq!(expected, actual, "before {previous:?}, after {frame:?}");
        stats
    }

    #[test]
    fn leaves_trailing_pixels_and_joins_repeated_motion() {
        for (dx, dy) in [(-2, 0), (2, 0), (0, -2), (0, 2)] {
            let mut source = rect(9, 7, 18, 10);
            let mut ops = vec![];
            for _ in 0..3 {
                let b = shift(source, dx, dy);
                ops.push(copy(&[b]));
                ops.push(fill(rect(0, 0, 1, 1)));
                source = b.to;
            }
            let stats = check(ops);
            assert_eq!(stats.merged, 2);
            assert_eq!(
                stats.saved,
                2 * (18 - dx.unsigned_abs() as usize) * (10 - dy.unsigned_abs() as usize)
            );
        }
    }

    #[test]
    fn clipped_bands_can_change_order_and_shrink() {
        let a = shift(rect(2, 3, 10, 12), 2, 0);
        let b = shift(rect(18, 3, 11, 12), 2, 0);
        let s = check(vec![
            copy(&[b, a]),
            fill(rect(2, 3, 2, 12)),
            copy(&[shift(rect(4, 3, 8, 12), 2, 0), shift(b.to, 2, 0)]),
        ]);
        assert_eq!((s.merged, s.saved), (1, 17 * 12));
    }

    #[test]
    fn fills_read_or_overwritten_by_next_copy_are_barriers() {
        let a = shift(rect(1, 2, 10, 6), 2, 0);
        let b = shift(a.to, 2, 0);
        for x in [3, 6, 14] {
            assert_eq!(
                check(vec![copy(&[a]), fill(rect(x, 2, 1, 1)), copy(&[b])]).merged,
                0
            );
        }
        let changed = Op::Patch {
            dst: ROOT,
            rect: rect(0, 1, 1, 1),
            bgra: vec![0, 0, 0, 255],
        };
        assert_eq!(check(vec![copy(&[a]), changed, copy(&[b])]).tried, 0);
    }

    #[test]
    fn decline_ambiguous_and_expensive_copies() {
        let a = shift(rect(1, 2, 10, 6), 2, 0);
        let b = shift(a.to, 2, 0);
        assert_eq!(check(vec![copy(&[a, a]), copy(&[b])]).merged, 0);
        assert_eq!(check(vec![copy(&[a]), copy(&[b, b])]).merged, 0);
        assert_eq!(
            check(vec![copy(&[a]), copy(&[shift(a.to, 1, 1)])]).merged,
            0
        );
        let mut ops = vec![copy(&[a])];
        ops.extend((0..63).map(|_| fill(rect(0, 0, 1, 1))));
        ops.push(copy(&[b]));
        assert_eq!(check(ops).bounded, 1);
        let bad = Blit { sx: i32::MAX, ..a };
        assert!(matches!(
            join(SIZE, &[bad], &[], &[b]),
            Err(Decline::Clipped)
        ));
    }

    #[test]
    fn classify_unsupported_sources_and_in_place_conflicts() {
        let a = shift(rect(2, 1, 6, 4), 2, 0);
        let outside = shift(rect(3, 1, 6, 4), 2, 0);
        let far = shift(a.to, 12, 0);
        assert_eq!(check(vec![copy(&[a]), copy(&[outside])]).missing, 1);
        assert_eq!(check(vec![copy(&[a]), copy(&[far])]).unchanged, 1);
        // This reversal would overwrite the source of the surviving strip.
        let backwards = shift(a.to, -2, 0);
        assert_eq!(check(vec![copy(&[a]), copy(&[backwards])]).conflict, 1);
        let diagonal = shift(a.to, -1, -1);
        assert_eq!(check(vec![copy(&[a]), copy(&[diagonal])]).clipped, 1);
    }

    #[test]
    fn bounded_work_for_long_copy_chains() {
        let mut ops = Vec::new();
        for _ in 0..100 {
            let a = shift(rect(2, 1, 6, 4), 2, 0);
            ops.push(copy(&[a]));
            ops.extend((0..26).map(|_| fill(rect(0, 0, 1, 1))));
            ops.push(copy(&[shift(a.to, 1, 0)]));
            ops.push(Op::Patch {
                dst: ROOT,
                rect: rect(0, 0, 1, 1),
                bgra: vec![4, 3, 2, 255],
            });
        }
        let stats = check(ops);
        assert_eq!(stats.tried, 100);
        assert!(stats.bounded > 0 && stats.merged > 0);
    }

    #[test]
    fn compare_two_step_overlaps_and_reversals_to_unmodified_replay() {
        let mut count = 0;
        for first in -3..=3 {
            for next in -3..=3 {
                let a = shift(rect(9, 1, 17, 14), first, 0);
                for leading in 0..=3 {
                    for trailing in 0..=3 {
                        let part = rect(a.to.x + leading, 1, (17 - leading - trailing) as u32, 14);
                        let b = shift(part, next, 0);
                        count += check(vec![copy(&[a]), copy(&[b])]).merged;
                    }
                }
            }
        }
        assert!(count > 100);
    }
}
