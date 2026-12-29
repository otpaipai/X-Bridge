//! Damage in committed desktop coordinates. Coalescing a wake-up must not
//! lose earlier writes. Resource-only packets do not change the root image.
use crate::interaction::Viewport;
use xb_protocol::{Frame, Op, ROOT, Rect, Segment, Size};

const MAX_REGIONS: usize = 16;
const CLUSTER_WASTE_LIMIT: u64 = 4096;

#[derive(Default)]
pub struct Damage {
    size: Option<Size>,
    full: bool,
    rects: Vec<Rect>,
}

fn union(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let right = (a.x + a.size.w as i32).max(b.x + b.size.w as i32);
    let bottom = (a.y + a.size.h as i32).max(b.y + b.size.h as i32);
    Rect {
        x,
        y,
        size: Size {
            w: (right - x) as u32,
            h: (bottom - y) as u32,
        },
    }
}

fn area(r: Rect) -> u32 {
    r.size.w * r.size.h
}

fn line_bounds(s: Segment, size: Size) -> Option<Rect> {
    if s.count == 0 {
        return None;
    }
    // The validated Bresenham fragment advances by at most one per step
    // and both axes are monotone, even for a clipped segment.
    let steps = (s.count - 1) as i32;
    let end_x = (s.x + s.dx.clamp(-steps, steps)).clamp(0, size.w as i32 - 1);
    let end_y = (s.y + s.dy.clamp(-steps, steps)).clamp(0, size.h as i32 - 1);
    Some(Rect {
        x: s.x.min(end_x),
        y: s.y.min(end_y),
        size: Size {
            w: s.x.abs_diff(end_x) + 1,
            h: s.y.abs_diff(end_y) + 1,
        },
    })
}

impl Damage {
    fn mark(&mut self, mut rect: Rect, size: Size) {
        if self.full {
            return;
        }
        if rect.checked(size).is_err() || rect.size == size {
            self.full = true;
            return;
        }
        let mut i = 0;
        while i < self.rects.len() {
            let other = self.rects[i];
            let joined = union(rect, other);
            // Merge adjacent spans without paying for distant empty corners.
            if area(joined) <= area(rect) + area(other) {
                rect = joined;
                self.rects.swap_remove(i);
            } else {
                i += 1;
            }
        }
        self.rects.push(rect);
        if self.rects.len() > MAX_REGIONS {
            // Merge the closest pair by dead-area growth instead of collapsing
            // unrelated screen corners into a full-screen bounding box. Keep
            // folding tight clusters (<= 64x64 dead pixels) such as fragments
            // of a single moving window, while stopping at MAX_REGIONS when
            // remaining regions are widely separated.
            while self.rects.len() > 1 {
                let mut best_pair = (0usize, 1usize);
                let mut best_joined = union(self.rects[0], self.rects[1]);
                let mut best_area = u64::from(area(best_joined));
                let mut best_waste = best_area.saturating_sub(
                    u64::from(area(self.rects[0])) + u64::from(area(self.rects[1])),
                );
                for i in 0..self.rects.len() {
                    let a = self.rects[i];
                    let area_a = u64::from(area(a));
                    for (j, &b) in self.rects.iter().enumerate().skip(i + 1) {
                        let joined = union(a, b);
                        let joined_area = u64::from(area(joined));
                        let waste = joined_area.saturating_sub(area_a + u64::from(area(b)));
                        if (waste, joined_area) < (best_waste, best_area) {
                            best_pair = (i, j);
                            best_joined = joined;
                            best_waste = waste;
                            best_area = joined_area;
                        }
                    }
                }
                if self.rects.len() <= MAX_REGIONS && best_waste > CLUSTER_WASTE_LIMIT {
                    break;
                }
                self.rects[best_pair.0] = best_joined;
                self.rects.swap_remove(best_pair.1);
            }
        }
    }

    /// Call only after the transactional rasterizer has accepted this frame.
    pub fn committed(&mut self, frame: &Frame) {
        let size = frame.size;
        if frame.base == 0 || self.size.replace(size).is_some_and(|s| s != size) {
            self.full = true;
        }
        for op in &frame.ops {
            if self.full {
                break;
            }
            match op {
                Op::Fill {
                    dst: ROOT, rect, ..
                }
                | Op::Logic {
                    dst: ROOT, rect, ..
                }
                | Op::Mask {
                    dst: ROOT, rect, ..
                }
                | Op::Patch {
                    dst: ROOT, rect, ..
                } => self.mark(*rect, size),
                Op::Scroll(patch) => self.mark(patch.rect(), size),
                Op::Copy {
                    dst: ROOT, rects, ..
                } => {
                    for b in rects {
                        self.mark(b.to, size);
                        if self.full {
                            break;
                        }
                    }
                }
                Op::Line {
                    dst: ROOT, segment, ..
                } => {
                    if let Some(rect) = line_bounds(*segment, size) {
                        self.mark(rect, size);
                    }
                }
                Op::GlyphRun {
                    dst: ROOT, clip, ..
                } => self.mark(*clip, size),
                Op::UpdateLayer { .. } | Op::DropLayer(_) | Op::SetScene(_) => self.full = true,
                Op::Create { .. }
                | Op::Drop(_)
                | Op::DefineMask(_)
                | Op::DefineAlphaGlyph(_)
                | Op::CreateLayer { .. }
                | Op::GlyphRun { .. }
                | Op::Fill { .. }
                | Op::Logic { .. }
                | Op::Mask { .. }
                | Op::Patch { .. }
                | Op::Copy { .. }
                | Op::Line { .. } => {}
            }
        }
    }

    /// Raw desktop-space dirty rectangles, or `None` when a full upload is required.
    pub fn source_rects(&self, expected: Size) -> Option<&[Rect]> {
        if self.full || self.size.is_some_and(|s| s != expected) {
            None
        } else {
            Some(&self.rects)
        }
    }

    /// None means a full invalidate. Some(empty) means no visible writes.
    /// Coordinates can be negative while scrolling in native mode.
    pub fn take(mut self, v: Viewport) -> Option<Vec<Rect>> {
        if self.full || !unscaled(v) || self.size.is_some_and(|s| s != v.source) {
            return None;
        }
        for r in &mut self.rects {
            r.x += v.left;
            r.y += v.top;
        }
        Some(self.rects)
    }

    /// Map accumulated damage to scaled destination viewport coordinates
    /// (`0..v.width, 0..v.height`) and client window coordinates, expanded by
    /// the resampling kernel margin (at least 3 dest pixels, scaled up for
    /// 4-tap bicubic magnification) for seamless edges.
    pub fn take_scaled(self, v: Viewport) -> Option<(Vec<Rect>, Vec<Rect>)> {
        if self.full
            || self.size.is_some_and(|s| s != v.source)
            || v.width <= 0
            || v.height <= 0
            || v.source.w == 0
            || v.source.h == 0
        {
            return None;
        }
        if unscaled(v) {
            let mut client = self.rects.clone();
            for r in &mut client {
                r.x += v.left;
                r.y += v.top;
            }
            return Some((self.rects, client));
        }
        let sw = i64::from(v.source.w);
        let sh = i64::from(v.source.h);
        let dw = i64::from(v.width);
        let dh = i64::from(v.height);
        let mut dst_rects = Vec::with_capacity(self.rects.len());
        let mut client_rects = Vec::with_capacity(self.rects.len());
        for r in self.rects {
            let sx0 = i64::from(r.x.max(0));
            let sy0 = i64::from(r.y.max(0));
            let sx1 = (sx0 + i64::from(r.size.w)).min(sw);
            let sy1 = (sy0 + i64::from(r.size.h)).min(sh);
            if sx0 >= sx1 || sy0 >= sy1 {
                continue;
            }
            let mx = ((2 * dw + sw - 1) / sw + 1).max(3);
            let my = ((2 * dh + sh - 1) / sh + 1).max(3);
            let dx0 = ((sx0 * dw) / sw - mx).clamp(0, dw) as i32;
            let dy0 = ((sy0 * dh) / sh - my).clamp(0, dh) as i32;
            let dx1 = (((sx1 * dw + sw - 1) / sw) + mx).clamp(0, dw) as i32;
            let dy1 = (((sy1 * dh + sh - 1) / sh) + my).clamp(0, dh) as i32;
            if dx0 < dx1 && dy0 < dy1 {
                let size = Size {
                    w: (dx1 - dx0) as u32,
                    h: (dy1 - dy0) as u32,
                };
                dst_rects.push(Rect {
                    x: dx0,
                    y: dy0,
                    size,
                });
                client_rects.push(Rect {
                    x: v.left + dx0,
                    y: v.top + dy0,
                    size,
                });
            }
        }
        Some((dst_rects, client_rects))
    }
}

pub fn unscaled(v: Viewport) -> bool {
    v.width == v.source.w as i32 && v.height == v.source.h as i32
}

/// Translate a 1:1 WM_PAINT rectangle to a bounded source in the top-down
/// DIB. Margins are handled separately, outside the bitmap.
pub fn source_clip(v: Viewport, left: i32, top: i32, right: i32, bottom: i32) -> Option<Rect> {
    if !unscaled(v) {
        return None;
    }
    let x = left.saturating_sub(v.left).max(0);
    let y = top.saturating_sub(v.top).max(0);
    let end_x = right.saturating_sub(v.left).min(v.width);
    let end_y = bottom.saturating_sub(v.top).min(v.height);
    if end_x <= x || end_y <= y {
        return None;
    }
    Some(Rect {
        x,
        y,
        size: Size {
            w: (end_x - x) as u32,
            h: (end_y - y) as u32,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use xb_protocol::{Blit, Handle, Stamp};
    const SIZE: Size = Size { w: 1280, h: 800 };
    const CACHE: Handle = Handle {
        id: 1,
        generation: 42,
    };
    fn viewport() -> Viewport {
        Viewport::fit(1280, 800, SIZE).unwrap()
    }
    fn r(x: i32, y: i32) -> Rect {
        Rect {
            x,
            y,
            size: Size { w: 10, h: 10 },
        }
    }
    fn frame(ops: Vec<Op>) -> Frame {
        Frame {
            size: SIZE,
            stamp: Stamp { epoch: 2, frame: 2 },
            base: 1,
            ops,
        }
    }
    fn fill(x: i32, y: i32) -> Op {
        Op::Fill {
            dst: ROOT,
            rect: r(x, y),
            rgb: 123,
        }
    }
    #[test]
    fn coalesces_only_visible_destinations() {
        let mut d = Damage::default();
        d.committed(&frame(vec![
            Op::Fill {
                dst: CACHE,
                rect: r(120, 52),
                rgb: 17,
            },
            Op::Copy {
                src: CACHE,
                dst: ROOT,
                rects: vec![Blit {
                    sx: 120,
                    sy: 52,
                    to: r(20, 20),
                }],
            },
        ]));
        d.committed(&frame(vec![fill(30, 20), fill(1000, 700)]));
        let areas = d.take(viewport()).unwrap();
        assert_eq!(areas, vec![union(r(20, 20), r(30, 20)), r(1000, 700)]);
    }

    #[test]
    fn translated_pixels_and_literals_cover_the_whole_patch() {
        let rect = r(123, 456);
        let mut pixels = [0, 0, 0, 255].repeat(100);
        pixels[4] = 42;
        let patch = xb_protocol::Scroll::new(rect, -1, 0, 42, pixels).unwrap();
        assert_eq!(patch.inherited(), 1);
        let mut damage = Damage::default();
        damage.committed(&frame(vec![Op::Scroll(patch)]));
        assert_eq!(damage.take(viewport()), Some(vec![rect]));
    }

    #[test]
    fn reset_scaling_and_resize_force_full_repaint() {
        let mut d = Damage::default();
        d.committed(&Frame {
            base: 0,
            ..frame(vec![])
        });
        assert!(d.take(viewport()).is_none());
        assert!(
            Damage::default()
                .take(Viewport::fit(900, 600, SIZE).unwrap())
                .is_none()
        );
        let mut d = Damage::default();
        d.committed(&frame(vec![fill(20, 20)]));
        assert!(
            d.take(Viewport::native(1024, 768, Size { w: 1365, h: 767 }, 0, 0).unwrap())
                .is_none()
        );
    }

    #[test]
    fn fragmented_drag_stays_local_and_keeps_later_writes() {
        let mut d = Damage::default();
        let x = |i: usize| 64 + i as i32 * 32;
        d.committed(&frame((0..=MAX_REGIONS).map(|i| fill(x(i), 120)).collect()));
        let bounds = union(r(x(0), 120), r(x(MAX_REGIONS), 120));
        assert_eq!(d.rects, [bounds]);
        let later = Frame {
            stamp: Stamp { epoch: 2, frame: 3 },
            base: 2,
            ..frame(vec![fill(1100, 710)])
        };
        d.committed(&later);
        assert_eq!(d.take(viewport()), Some(vec![bounds, r(1100, 710)]));
    }

    #[test]
    fn repeated_overflow_matches_a_fresh_fractional_resample() {
        use crate::scaler::ScaledSurface;
        let size = Size { w: 320, h: 200 };
        let vp = Viewport::fit(213, 145, size).unwrap();
        let (w, h) = (vp.width as u32, vp.height as u32);
        let mut pixels = [10, 30, 50, 255].repeat(size.pixels().unwrap());
        let mut cache = ScaledSurface::default();
        cache.resample(size, &pixels, (2, 1), w, h, None);
        let mut d = Damage::default();
        let stripe = [123, 0, 0, 255].repeat(10);
        for row in 0..4 {
            let mut ops = Vec::new();
            for col in 0..18 {
                let x = 25 + 12 * col;
                let y = 42 + 20 * row;
                ops.push(fill(x, y));
                for j in y..y + 10 {
                    let at = (j * size.w as i32 + x) as usize * 4;
                    pixels[at..at + 40].copy_from_slice(&stripe);
                }
            }
            let base = row as u64 + 1;
            d.committed(&Frame {
                size,
                stamp: Stamp {
                    epoch: 2,
                    frame: base + 1,
                },
                base,
                ops,
            });
            assert!(d.rects.len() <= MAX_REGIONS);
        }
        let (dirty, _) = d.take_scaled(vp).unwrap();
        assert!(dirty.iter().all(|r| area(*r) < w * h / 2));
        let partial = cache.resample(size, &pixels, (2, 5), w, h, Some(&dirty));
        let mut fresh = ScaledSurface::default();
        assert!(partial == fresh.resample(size, &pixels, (2, 5), w, h, None));
    }

    #[test]
    fn inverse_clip_supports_native_scroll_and_centered_margins() {
        let v = Viewport::native(800, 900, SIZE, 480, 0).unwrap();
        assert_eq!((v.left, v.top), (-480, 50));
        let mut damage = Damage::default();
        damage.committed(&frame(vec![fill(100, 20), fill(1270, 790)]));
        assert_eq!(damage.take(v), Some(vec![r(-380, 70), r(790, 840)]));
        assert_eq!(source_clip(v, 790, 840, 810, 900), Some(r(1270, 790)));
        assert_eq!(source_clip(v, 0, 0, 800, 50), None);
        assert_eq!(source_clip(v, 0, 40, 10, 60), Some(r(480, 0)));
        assert_eq!(
            source_clip(v, 0, 0, 800, 900).unwrap().size,
            Size { w: 800, h: 800 }
        );
    }

    #[test]
    fn bounds_include_every_validated_raster_point() {
        for dx in -10_i32..=10 {
            for dy in -10_i32..=10 {
                let major = dx.abs().max(dy.abs());
                for error in -2 * major.max(1)..0 {
                    let s = Segment {
                        x: 20,
                        y: 20,
                        dx,
                        dy,
                        error,
                        count: major as u32 + 1,
                    };
                    if let Ok(points) = s.points(SIZE) {
                        let rect = line_bounds(s, SIZE).unwrap();
                        assert!(rect.checked(SIZE).is_ok());
                        for (x, y) in points {
                            assert!((rect.x..rect.x + rect.size.w as i32).contains(&x));
                            assert!((rect.y..rect.y + rect.size.h as i32).contains(&y));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn take_scaled_expands_margin_for_upscaling_kernel() {
        let mut damage = Damage {
            size: Some(SIZE),
            ..Default::default()
        };
        damage.mark(
            Rect {
                x: 100,
                y: 100,
                size: Size { w: 20, h: 10 },
            },
            SIZE,
        );
        let vp = Viewport {
            source: SIZE,
            left: 0,
            top: 0,
            width: 3840,
            height: 2400,
        };
        let (dst, _) = damage.take_scaled(vp).unwrap();
        assert_eq!(dst.len(), 1);
        // 3x upscale -> ceil(2 * 3) + 1 = 7 dest pixels margin on every side.
        assert_eq!(dst[0].x, 300 - 7);
        assert_eq!(dst[0].y, 300 - 7);
        assert_eq!(dst[0].size.w, 60 + 14);
        assert_eq!(dst[0].size.h, 30 + 14);
    }

    #[test]
    fn distant_corner_updates_do_not_collapse_into_fullscreen_box() {
        let mut d = Damage::default();
        let mut ops: Vec<Op> = (0..MAX_REGIONS)
            .map(|i| fill(40 + i as i32 * 24, 60))
            .collect();
        ops.push(fill(1240, 770));
        d.committed(&frame(ops));
        let src = d.source_rects(SIZE).expect("expected partial source rects");
        assert_eq!(src.len(), 2);
        let total_area: u64 = src.iter().map(|rect| u64::from(area(*rect))).sum();
        assert!(
            total_area < 15_000,
            "unexpected total dirty area {total_area}: {src:?}"
        );
    }

    #[test]
    fn seventeen_widely_scattered_updates_merge_only_closest_pair() {
        let mut d = Damage::default();
        let mut ops = Vec::with_capacity(MAX_REGIONS + 1);
        for row in 0..4 {
            for col in 0..4 {
                ops.push(fill(col * 300 + row * 70 + 20, row * 180 + col * 30 + 20));
            }
        }
        ops.push(fill(180, 120));
        d.committed(&frame(ops));
        let src = d.source_rects(SIZE).expect("expected partial source rects");
        assert_eq!(src.len(), MAX_REGIONS);
    }
}
