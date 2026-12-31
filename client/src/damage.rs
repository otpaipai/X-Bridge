//! Damage in committed desktop coordinates. Coalescing a wake-up must not
//! lose earlier writes. Resource-only packets do not change the root image.
use crate::interaction::Viewport;
use std::collections::BTreeMap;
use xb_protocol::{Frame, Handle, LayerPlacement, Op, ROOT, Rect, Segment, Size};
use xb_raster::placement_bounds;

const MAX_REGIONS: usize = 16;
const CLUSTER_WASTE_LIMIT: u64 = 4096;

/// Dirty rectangles recorded against a single live compositing layer since
/// the last drain. `rects: None` requires a full layer texture upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerDirty {
    pub handle: Handle,
    pub rects: Option<Vec<Rect>>,
}

#[derive(Clone, Default)]
struct RectSet {
    full: bool,
    rects: Vec<Rect>,
}

#[derive(Default)]
pub struct Damage {
    /// Retained across damage drains so pointer-only repaints can use this hint.
    pub interactive: Option<crate::drag::MoveHint>,
    size: Option<Size>,
    full: bool,
    rects: Vec<Rect>,
    root_full: bool,
    root_rects: Vec<Rect>,
    layer_dirty: BTreeMap<u32, (u32, RectSet)>,
    surfaces: BTreeMap<u32, u32>,
    layers: BTreeMap<u32, (u32, Size)>,
    scene: Vec<LayerPlacement>,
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

pub(crate) fn clip_rect_i64(a: Rect, b: Rect) -> Option<Rect> {
    let x0 = i64::from(a.x).max(i64::from(b.x));
    let y0 = i64::from(a.y).max(i64::from(b.y));
    let x1 = (i64::from(a.x) + i64::from(a.size.w)).min(i64::from(b.x) + i64::from(b.size.w));
    let y1 = (i64::from(a.y) + i64::from(a.size.h)).min(i64::from(b.y) + i64::from(b.size.h));
    if x0 >= x1 || y0 >= y1 {
        return None;
    }
    Some(Rect {
        x: x0 as i32,
        y: y0 as i32,
        size: Size {
            w: (x1 - x0) as u32,
            h: (y1 - y0) as u32,
        },
    })
}

fn mark_in(full: &mut bool, rects: &mut Vec<Rect>, mut rect: Rect, size: Size) {
    if *full {
        return;
    }
    if rect.checked(size).is_err() || rect.size == size {
        *full = true;
        rects.clear();
        return;
    }
    let mut i = 0;
    while i < rects.len() {
        let other = rects[i];
        let joined = union(rect, other);
        // Merge adjacent spans without paying for distant empty corners.
        if area(joined) <= area(rect) + area(other) {
            rect = joined;
            rects.swap_remove(i);
        } else {
            i += 1;
        }
    }
    rects.push(rect);
    if rects.len() > MAX_REGIONS {
        // Merge the closest pair by dead-area growth instead of collapsing
        // unrelated screen corners into a full-screen bounding box. Keep
        // folding tight clusters (<= 64x64 dead pixels) such as fragments
        // of a single moving window, while stopping at MAX_REGIONS when
        // remaining regions are widely separated.
        while rects.len() > 1 {
            let mut best_pair = (0usize, 1usize);
            let mut best_joined = union(rects[0], rects[1]);
            let mut best_area = u64::from(area(best_joined));
            let mut best_waste =
                best_area.saturating_sub(u64::from(area(rects[0])) + u64::from(area(rects[1])));
            for i in 0..rects.len() {
                let a = rects[i];
                let area_a = u64::from(area(a));
                for (j, &b) in rects.iter().enumerate().skip(i + 1) {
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
            if rects.len() <= MAX_REGIONS && best_waste > CLUSTER_WASTE_LIMIT {
                break;
            }
            rects[best_pair.0] = best_joined;
            rects.swap_remove(best_pair.1);
        }
    }
}

impl Damage {
    fn mark(&mut self, rect: Rect, size: Size) {
        mark_in(&mut self.full, &mut self.rects, rect, size);
    }

    fn mark_root(&mut self, rect: Rect, size: Size) {
        self.mark(rect, size);
        mark_in(&mut self.root_full, &mut self.root_rects, rect, size);
    }

    fn mark_layer_rect(&mut self, layer: Handle, rect: Rect, layer_size: Size, canvas: Size) {
        let entry = self
            .layer_dirty
            .entry(layer.id)
            .or_insert_with(|| (layer.generation, RectSet::default()));
        if entry.0 != layer.generation {
            *entry = (layer.generation, RectSet::default());
        }
        mark_in(&mut entry.1.full, &mut entry.1.rects, rect, layer_size);
        if self.full {
            return;
        }
        let mut hits = Vec::new();
        for p in &self.scene {
            if p.layer == layer
                && let Some(pb) = placement_bounds(canvas, layer_size, p)
            {
                let shifted = Rect {
                    x: i32::from(p.x).saturating_add(rect.x),
                    y: i32::from(p.y).saturating_add(rect.y),
                    size: rect.size,
                };
                if let Some(hit) = clip_rect_i64(pb, shifted) {
                    hits.push(hit);
                }
            }
        }
        for hit in hits {
            self.mark(hit, canvas);
        }
    }

    fn mark_scene_diff(&mut self, canvas: Size, next: &[LayerPlacement]) {
        if !self.full {
            let mut prefix = 0usize;
            while prefix < self.scene.len()
                && prefix < next.len()
                && self.scene[prefix] == next[prefix]
            {
                prefix += 1;
            }
            let mut suffix = 0usize;
            while prefix + suffix < self.scene.len()
                && prefix + suffix < next.len()
                && self.scene[self.scene.len() - 1 - suffix] == next[next.len() - 1 - suffix]
            {
                suffix += 1;
            }
            let old_mid_end = self.scene.len() - suffix;
            let new_mid_end = next.len() - suffix;
            let mut to_mark = Vec::new();
            let mut missing_meta = false;
            for p in &self.scene[prefix..old_mid_end] {
                if let Some(&(generation, layer_size)) = self.layers.get(&p.layer.id)
                    && generation == p.layer.generation
                {
                    if let Some(bounds) = placement_bounds(canvas, layer_size, p) {
                        to_mark.push(bounds);
                    }
                } else {
                    missing_meta = true;
                    break;
                }
            }
            if !missing_meta {
                for p in &next[prefix..new_mid_end] {
                    if let Some(&(generation, layer_size)) = self.layers.get(&p.layer.id)
                        && generation == p.layer.generation
                    {
                        if let Some(bounds) = placement_bounds(canvas, layer_size, p) {
                            to_mark.push(bounds);
                        }
                    } else {
                        missing_meta = true;
                        break;
                    }
                }
            }
            if missing_meta {
                self.full = true;
                self.rects.clear();
            } else {
                for r in to_mark {
                    self.mark(r, canvas);
                    if self.full {
                        break;
                    }
                }
            }
        }
        self.scene.clear();
        self.scene.extend_from_slice(next);
    }

    /// Mark dirty rectangles from an accepted ephemeral `PREVIEW_FRAME` without
    /// altering surface/layer/scene tracking or forcing a full redraw.
    pub fn preview(&mut self, frame: &Frame) {
        self.interactive = None;
        let Some(size) = self.size else {
            return;
        };
        if frame.size != size {
            return;
        }
        for op in &frame.ops {
            if let Op::PreviewPatch { dst, rect, .. } = op {
                if *dst == ROOT {
                    if rect.checked(size).is_ok() {
                        self.mark_root(*rect, size);
                    }
                } else if let Some(&(generation, layer_size)) = self.layers.get(&dst.id)
                    && generation == dst.generation
                    && rect.checked(layer_size).is_ok()
                {
                    self.mark_layer_rect(*dst, *rect, layer_size, size);
                }
            }
        }
    }

    /// Mark dirty rectangles from a progressive `FRAME_SLICE` band without
    /// mutating surface/layer/scene metadata once `canvas` is established.
    pub fn progressive_slice(&mut self, canvas: Size, ops: &[Op]) {
        self.interactive = None;
        if self.size != Some(canvas) {
            self.size = Some(canvas);
            self.full = true;
            self.rects.clear();
            self.root_full = true;
            self.root_rects.clear();
            self.layer_dirty.clear();
            self.surfaces.clear();
            self.layers.clear();
            self.scene.clear();
            return;
        }
        for op in ops {
            match op {
                Op::Patch {
                    dst: ROOT, rect, ..
                } => {
                    if rect.checked(canvas).is_ok() {
                        self.mark_root(*rect, canvas);
                    }
                }
                Op::UpdateLayer { layer, rect, .. } => {
                    if let Some(&(generation, layer_size)) = self.layers.get(&layer.id)
                        && generation == layer.generation
                        && rect.checked(layer_size).is_ok()
                    {
                        self.mark_layer_rect(*layer, *rect, layer_size, canvas);
                    }
                }
                _ => {}
            }
        }
    }

    /// Call only after the transactional rasterizer has accepted this frame.
    pub fn committed(&mut self, frame: &Frame) {
        self.interactive = match frame.ops.last() {
            Some(Op::InteractiveMove(h)) => Some((frame.stamp, *h, std::time::Instant::now())),
            // A WM can repaint the same geometry in the next transaction.
            // Carry the previous confirmation but never renew its deadline.
            _ if frame.base != 0
                && self.size == Some(frame.size)
                && frame.ops.iter().all(|op| match op {
                    Op::SetScene(next) => *next == self.scene,
                    Op::UpdateLayer { .. } => true,
                    _ => false,
                }) =>
            {
                self.interactive.and_then(|(stamp, h, at)| {
                    (stamp.epoch == frame.stamp.epoch
                        && stamp.frame == frame.base
                        && at.elapsed() < crate::drag::MAX_AGE)
                        .then_some((frame.stamp, h, at))
                })
            }
            _ => None,
        };
        let size = frame.size;
        let size_changed = self.size.replace(size).is_some_and(|s| s != size);
        if frame.base == 0 || size_changed {
            self.full = true;
            self.rects.clear();
            self.root_full = true;
            self.root_rects.clear();
            self.layer_dirty.clear();
            self.surfaces.clear();
            self.layers.clear();
            self.scene.clear();
        }
        for op in &frame.ops {
            match op {
                Op::Create { dst, .. } => {
                    self.surfaces.insert(dst.id, dst.generation);
                }
                Op::Drop(h) => {
                    self.surfaces.remove(&h.id);
                }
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
                } => self.mark_root(*rect, size),
                Op::Scroll(patch) => self.mark_root(patch.rect(), size),
                Op::Copy {
                    dst: ROOT, rects, ..
                } => {
                    for b in rects {
                        self.mark_root(b.to, size);
                        if self.full && self.root_full {
                            break;
                        }
                    }
                }
                Op::Line {
                    dst: ROOT, segment, ..
                } => {
                    if let Some(rect) = line_bounds(*segment, size) {
                        self.mark_root(rect, size);
                    }
                }
                Op::GlyphRun { dst, clip, .. } => {
                    if *dst == ROOT {
                        self.mark_root(*clip, size);
                    } else if self.surfaces.get(&dst.id) == Some(&dst.generation) {
                        // Offscreen cached surface; no visible root or layer change.
                    } else if let Some(&(generation, layer_size)) = self.layers.get(&dst.id)
                        && generation == dst.generation
                    {
                        self.mark_layer_rect(*dst, *clip, layer_size, size);
                    } else {
                        self.full = true;
                        self.rects.clear();
                    }
                }
                Op::CreateLayer {
                    layer,
                    size: layer_size,
                    ..
                } => {
                    self.layers
                        .insert(layer.id, (layer.generation, *layer_size));
                }
                Op::UpdateLayer { layer, rect, .. }
                | Op::CopyLayer {
                    layer,
                    blit: xb_protocol::Blit { to: rect, .. },
                } => {
                    if let Some(&(generation, layer_size)) = self.layers.get(&layer.id)
                        && generation == layer.generation
                    {
                        self.mark_layer_rect(*layer, *rect, layer_size, size);
                    } else {
                        self.full = true;
                        self.rects.clear();
                    }
                }
                Op::PreviewPatch { dst, rect, .. } => {
                    if *dst == ROOT {
                        self.mark_root(*rect, size);
                    } else if let Some(&(generation, layer_size)) = self.layers.get(&dst.id)
                        && generation == dst.generation
                    {
                        self.mark_layer_rect(*dst, *rect, layer_size, size);
                    } else {
                        self.full = true;
                        self.rects.clear();
                    }
                }
                Op::DropLayer(layer) => {
                    self.layer_dirty.remove(&layer.id);
                    if let Some((generation, layer_size)) = self.layers.remove(&layer.id)
                        && generation == layer.generation
                    {
                        let mut prior = Vec::new();
                        for p in &self.scene {
                            if p.layer == *layer
                                && let Some(r) = placement_bounds(size, layer_size, p)
                            {
                                prior.push(r);
                            }
                        }
                        for r in prior {
                            self.mark(r, size);
                        }
                    } else if self.scene.iter().any(|p| p.layer == *layer) {
                        self.full = true;
                        self.rects.clear();
                    }
                    self.scene.retain(|p| p.layer != *layer);
                }
                Op::InteractiveMove(_) => {}
                Op::SetScene(placements) => self.mark_scene_diff(size, placements),
                Op::DefineMask(_)
                | Op::DefineAlphaGlyph(_)
                | Op::Fill { .. }
                | Op::Logic { .. }
                | Op::Mask { .. }
                | Op::Patch { .. }
                | Op::Copy { .. }
                | Op::Line { .. } => {}
            }
        }
    }

    /// Raw desktop-space composited dirty rectangles, or `None` when a full
    /// redraw is required.
    pub fn source_rects(&self, expected: Size) -> Option<&[Rect]> {
        if self.full || self.size.is_some_and(|s| s != expected) {
            None
        } else {
            Some(&self.rects)
        }
    }

    /// Raw desktop-space `ROOT`-only dirty rectangles, or `None` when a full
    /// `ROOT` texture upload is required. Unchanged (`Some(&[])`) on pure
    /// `SetScene` moves or layer-only updates.
    pub fn root_source_rects(&self, expected: Size) -> Option<&[Rect]> {
        if self.root_full || self.size.is_some_and(|s| s != expected) {
            None
        } else {
            Some(&self.root_rects)
        }
    }

    /// Snapshot pending per-layer local dirty rectangles without draining.
    pub fn layer_dirty(&self) -> Vec<LayerDirty> {
        self.layer_dirty
            .iter()
            .map(|(&id, (generation, rs))| LayerDirty {
                handle: Handle {
                    id,
                    generation: *generation,
                },
                rects: (!rs.full).then(|| rs.rects.clone()),
            })
            .collect()
    }

    /// Drain pending per-layer local dirty rectangles.
    pub fn take_layer_dirty(&mut self) -> Vec<LayerDirty> {
        std::mem::take(&mut self.layer_dirty)
            .into_iter()
            .map(|(id, (generation, rs))| LayerDirty {
                handle: Handle { id, generation },
                rects: (!rs.full).then_some(rs.rects),
            })
            .collect()
    }

    /// Drain pending dirty state into a standalone batch while keeping tracked
    /// surface, layer, and scene metadata intact for subsequent frames.
    pub fn take_pending(&mut self) -> Self {
        Self {
            interactive: None,
            size: self.size,
            full: std::mem::take(&mut self.full),
            rects: std::mem::take(&mut self.rects),
            root_full: std::mem::take(&mut self.root_full),
            root_rects: std::mem::take(&mut self.root_rects),
            layer_dirty: std::mem::take(&mut self.layer_dirty),
            surfaces: BTreeMap::new(),
            layers: BTreeMap::new(),
            scene: Vec::new(),
        }
    }

    /// Discard pending dirty rectangles while preserving tracked metadata.
    pub fn clear_pending(&mut self) {
        self.full = false;
        self.rects.clear();
        self.root_full = false;
        self.root_rects.clear();
        self.layer_dirty.clear();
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

    #[test]
    fn phase2_ops_track_tight_composited_root_and_layer_damage() {
        use xb_protocol::{AlphaGlyph, GlyphPlacement};
        let l1 = Handle {
            id: 7,
            generation: 2,
        };
        let l2 = Handle {
            id: 8,
            generation: 3,
        };
        let offscreen = Handle {
            id: 9,
            generation: 4,
        };
        let mut d = Damage::default();
        // Reset frame initializes size and marks full root + composited.
        d.committed(&Frame {
            size: SIZE,
            stamp: Stamp { epoch: 1, frame: 1 },
            base: 0,
            ops: vec![],
        });
        assert!(d.source_rects(SIZE).is_none());
        assert!(d.root_source_rects(SIZE).is_none());
        let _ = d.take_pending();
        assert_eq!(d.source_rects(SIZE), Some(&[][..]));
        assert_eq!(d.root_source_rects(SIZE), Some(&[][..]));

        // DefineAlphaGlyph + CreateLayer + Create(offscreen) produce zero pixel damage.
        d.committed(&frame(vec![
            Op::DefineAlphaGlyph(AlphaGlyph {
                index: 1,
                width: 4,
                height: 4,
                subpixel: false,
                alpha: vec![128; 16],
            }),
            Op::CreateLayer {
                layer: l1,
                size: Size { w: 100, h: 80 },
                opaque: false,
            },
            Op::CreateLayer {
                layer: l2,
                size: Size { w: 50, h: 50 },
                opaque: true,
            },
            Op::Create {
                dst: offscreen,
                size: Size { w: 32, h: 32 },
            },
            Op::GlyphRun {
                dst: offscreen,
                clip: r(0, 0),
                fg: 0xffffff,
                glyphs: vec![GlyphPlacement {
                    index: 1,
                    x: 0,
                    y: 0,
                }],
            },
        ]));
        assert_eq!(d.source_rects(SIZE), Some(&[][..]));
        assert_eq!(d.root_source_rects(SIZE), Some(&[][..]));
        assert!(d.layer_dirty().is_empty());

        // Unplaced UpdateLayer records layer_dirty but skips composited damage.
        let l1_patch = Rect {
            x: 10,
            y: 12,
            size: Size { w: 20, h: 15 },
        };
        d.committed(&frame(vec![Op::UpdateLayer {
            layer: l1,
            rect: l1_patch,
            data: vec![],
        }]));
        assert_eq!(d.source_rects(SIZE), Some(&[][..]));
        assert_eq!(d.root_source_rects(SIZE), Some(&[][..]));
        assert_eq!(
            d.take_layer_dirty(),
            vec![LayerDirty {
                handle: l1,
                rects: Some(vec![l1_patch]),
            }]
        );

        // SetScene placement marks only placement_bounds, zero root damage.
        d.committed(&frame(vec![Op::SetScene(vec![LayerPlacement {
            layer: l1,
            x: 100,
            y: 200,
            clip: vec![],
            opacity: 200,
        }])]));
        assert_eq!(
            d.source_rects(SIZE),
            Some(
                &[Rect {
                    x: 100,
                    y: 200,
                    size: Size { w: 100, h: 80 },
                }][..]
            )
        );
        assert_eq!(d.root_source_rects(SIZE), Some(&[][..]));
        let _ = d.take_pending();

        d.committed(&frame(vec![Op::CopyLayer {
            layer: l1,
            blit: xb_protocol::Blit {
                sx: 0,
                sy: 0,
                to: l1_patch,
            },
        }]));
        assert_eq!(
            d.source_rects(SIZE),
            Some(
                &[Rect {
                    x: 110,
                    y: 212,
                    ..l1_patch
                }][..]
            )
        );
        assert_eq!(d.root_source_rects(SIZE), Some(&[][..]));
        assert_eq!(
            d.take_layer_dirty(),
            vec![LayerDirty {
                handle: l1,
                rects: Some(vec![l1_patch])
            }]
        );
        let _ = d.take_pending();

        // UpdateLayer + layer GlyphRun intersect active scene placement; zero root damage.
        let g_clip = Rect {
            x: 5,
            y: 6,
            size: Size { w: 8, h: 9 },
        };
        d.committed(&frame(vec![Op::GlyphRun {
            dst: l1,
            clip: g_clip,
            fg: 0x112233,
            glyphs: vec![GlyphPlacement {
                index: 1,
                x: 5,
                y: 6,
            }],
        }]));
        assert_eq!(
            d.source_rects(SIZE),
            Some(
                &[Rect {
                    x: 105,
                    y: 206,
                    size: Size { w: 8, h: 9 },
                }][..]
            )
        );
        assert_eq!(d.root_source_rects(SIZE), Some(&[][..]));
        assert_eq!(
            d.layer_dirty(),
            vec![LayerDirty {
                handle: l1,
                rects: Some(vec![g_clip]),
            }]
        );
        let _ = d.take_pending();

        // SetScene clip change within same outer bounds still marks placement bounds; zero root damage.
        d.committed(&frame(vec![Op::SetScene(vec![LayerPlacement {
            layer: l1,
            x: 100,
            y: 200,
            clip: vec![
                Rect {
                    x: 100,
                    y: 200,
                    size: Size { w: 20, h: 20 },
                },
                Rect {
                    x: 160,
                    y: 240,
                    size: Size { w: 20, h: 20 },
                },
            ],
            opacity: 200,
        }])]));
        assert_eq!(
            d.source_rects(SIZE),
            Some(
                &[Rect {
                    x: 100,
                    y: 200,
                    size: Size { w: 100, h: 80 },
                }][..]
            )
        );
        assert_eq!(d.root_source_rects(SIZE), Some(&[][..]));
        let _ = d.take_pending();

        // SetScene move marks previous union new bounds with zero root upload.
        d.committed(&frame(vec![Op::SetScene(vec![LayerPlacement {
            layer: l1,
            x: 100,
            y: 200,
            clip: vec![
                Rect {
                    x: 100,
                    y: 200,
                    size: Size { w: 20, h: 20 },
                },
                Rect {
                    x: 160,
                    y: 240,
                    size: Size { w: 20, h: 20 },
                },
            ],
            opacity: 128,
        }])]));
        assert_eq!(
            d.source_rects(SIZE),
            Some(
                &[Rect {
                    x: 100,
                    y: 200,
                    size: Size { w: 80, h: 60 },
                }][..]
            )
        );
        assert_eq!(d.root_source_rects(SIZE), Some(&[][..]));
        let _ = d.take_pending();

        // SetScene jump keeps two disjoint rects rather than full screen.
        d.committed(&frame(vec![Op::SetScene(vec![LayerPlacement {
            layer: l1,
            x: 1000,
            y: 600,
            clip: vec![],
            opacity: 255,
        }])]));
        let moved = d.source_rects(SIZE).unwrap();
        assert_eq!(moved.len(), 2);
        assert!(moved.contains(&Rect {
            x: 100,
            y: 200,
            size: Size { w: 80, h: 60 },
        }));
        assert!(moved.contains(&Rect {
            x: 1000,
            y: 600,
            size: Size { w: 100, h: 80 },
        }));
        assert_eq!(d.root_source_rects(SIZE), Some(&[][..]));
        let _ = d.take_pending();

        // Root GlyphRun marks both composited and root_dirty.
        d.committed(&frame(vec![Op::GlyphRun {
            dst: ROOT,
            clip: r(20, 30),
            fg: 0,
            glyphs: vec![GlyphPlacement {
                index: 1,
                x: 20,
                y: 30,
            }],
        }]));
        assert_eq!(d.source_rects(SIZE), Some(&[r(20, 30)][..]));
        assert_eq!(d.root_source_rects(SIZE), Some(&[r(20, 30)][..]));
        let _ = d.take_pending();

        // DropLayer on unplaced l2 causes zero damage; DropLayer on placed l1 marks prior bounds.
        d.committed(&frame(vec![Op::DropLayer(l2)]));
        assert_eq!(d.source_rects(SIZE), Some(&[][..]));
        d.committed(&frame(vec![Op::DropLayer(l1)]));
        assert_eq!(
            d.source_rects(SIZE),
            Some(
                &[Rect {
                    x: 1000,
                    y: 600,
                    size: Size { w: 100, h: 80 },
                }][..]
            )
        );
        assert_eq!(d.root_source_rects(SIZE), Some(&[][..]));
        assert!(d.layer_dirty().is_empty());
    }

    #[test]
    fn phase2_unknown_layer_falls_back_to_full() {
        let mut d = Damage::default();
        let unknown = Handle {
            id: 42,
            generation: 5,
        };
        d.committed(&frame(vec![Op::UpdateLayer {
            layer: unknown,
            rect: r(0, 0),
            data: vec![],
        }]));
        assert!(d.source_rects(SIZE).is_none());
        assert_eq!(d.root_source_rects(SIZE), Some(&[][..]));
    }

    #[test]
    fn phase2_reset_frame_populates_layers_and_scene_for_incremental_next_frame() {
        let l1 = Handle {
            id: 193,
            generation: 2,
        };
        let mut d = Damage::default();
        d.committed(&Frame {
            size: SIZE,
            stamp: Stamp { epoch: 1, frame: 1 },
            base: 0,
            ops: vec![
                Op::Patch {
                    dst: ROOT,
                    rect: Rect {
                        x: 0,
                        y: 0,
                        size: SIZE,
                    },
                    bgra: vec![],
                },
                Op::CreateLayer {
                    layer: l1,
                    size: Size { w: 100, h: 80 },
                    opaque: false,
                },
                Op::UpdateLayer {
                    layer: l1,
                    rect: Rect {
                        x: 0,
                        y: 0,
                        size: Size { w: 100, h: 80 },
                    },
                    data: vec![],
                },
                Op::SetScene(vec![LayerPlacement {
                    layer: l1,
                    x: 40,
                    y: 50,
                    clip: vec![],
                    opacity: 255,
                }]),
            ],
        });
        assert!(d.source_rects(SIZE).is_none());
        assert!(d.root_source_rects(SIZE).is_none());
        let _ = d.take_pending();

        // Frame 2 updates a subrect of l1: must emit tight damage, not full.
        let sub = Rect {
            x: 10,
            y: 12,
            size: Size { w: 20, h: 15 },
        };
        d.committed(&frame(vec![Op::UpdateLayer {
            layer: l1,
            rect: sub,
            data: vec![],
        }]));
        assert_eq!(
            d.source_rects(SIZE),
            Some(
                &[Rect {
                    x: 50,
                    y: 62,
                    size: Size { w: 20, h: 15 },
                }][..]
            )
        );
        assert_eq!(d.root_source_rects(SIZE), Some(&[][..]));
        assert_eq!(
            d.take_layer_dirty(),
            vec![LayerDirty {
                handle: l1,
                rects: Some(vec![sub]),
            }]
        );
        let _ = d.take_pending();

        // Frame 3 moves l1 via SetScene: must emit old ∪ new bounds, not full.
        d.committed(&frame(vec![Op::SetScene(vec![LayerPlacement {
            layer: l1,
            x: 240,
            y: 150,
            clip: vec![],
            opacity: 255,
        }])]));
        let moved = d.source_rects(SIZE).expect("expected partial move damage");
        assert_eq!(moved.len(), 2);
        assert!(moved.contains(&Rect {
            x: 40,
            y: 50,
            size: Size { w: 100, h: 80 },
        }));
        assert!(moved.contains(&Rect {
            x: 240,
            y: 150,
            size: Size { w: 100, h: 80 },
        }));
        assert_eq!(d.root_source_rects(SIZE), Some(&[][..]));
    }

    #[test]
    fn preview_patch_marks_root_and_layer_damage() {
        let mut d = Damage::default();
        let root_rect = Rect {
            x: 10,
            y: 20,
            size: Size { w: 129, h: 131 },
        };
        d.committed(&frame(vec![Op::PreviewPatch {
            dst: ROOT,
            rect: root_rect,
            sample_size: Size { w: 65, h: 66 },
            data: vec![],
        }]));
        assert_eq!(d.source_rects(SIZE), Some(&[root_rect][..]));
        assert_eq!(d.root_source_rects(SIZE), Some(&[root_rect][..]));
        let _ = d.take_pending();

        let l1 = Handle {
            id: 200,
            generation: 2,
        };
        d.committed(&frame(vec![
            Op::CreateLayer {
                layer: l1,
                size: Size { w: 100, h: 80 },
                opaque: true,
            },
            Op::SetScene(vec![LayerPlacement {
                layer: l1,
                x: 50,
                y: 60,
                clip: vec![],
                opacity: 255,
            }]),
        ]));
        let _ = d.take_pending();
        let local = Rect {
            x: 4,
            y: 6,
            size: Size { w: 40, h: 30 },
        };
        d.committed(&frame(vec![Op::PreviewPatch {
            dst: l1,
            rect: local,
            sample_size: Size { w: 20, h: 15 },
            data: vec![],
        }]));
        assert_eq!(d.root_source_rects(SIZE), Some(&[][..]));
        assert_eq!(
            d.source_rects(SIZE),
            Some(
                &[Rect {
                    x: 54,
                    y: 66,
                    size: Size { w: 40, h: 30 },
                }][..]
            )
        );
        assert_eq!(
            d.layer_dirty(),
            vec![LayerDirty {
                handle: l1,
                rects: Some(vec![local]),
            }]
        );
        let _ = d.take_pending();

        // Unknown layer falls back to full damage.
        let unknown = Handle {
            id: 205,
            generation: 9,
        };
        d.committed(&frame(vec![Op::PreviewPatch {
            dst: unknown,
            rect: r(0, 0),
            sample_size: Size { w: 5, h: 5 },
            data: vec![],
        }]));
        assert!(d.source_rects(SIZE).is_none());
    }
}
