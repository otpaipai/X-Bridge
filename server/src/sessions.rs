use crate::display::{Display, Launch};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU8, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use xb_capture::{
    Capture, RESET, alpha::AlphaGlyphDict, composite::LAYER_FLAG_FALLBACK, layers::Underlay,
    metrics::Coverage,
};
use xb_protocol::{
    Frame, MAX_BODY, Op, ROOT, Rect, Size, Stamp,
    control::{Channel, Denial, DlpPolicy, Id, Info, MAX_SESSIONS, ShadowAccess, Ticket},
    live::{AssistEntry, AssistNotice, CursorShape, Input, MAX_ASSISTANTS},
};
use xb_raster::Desktop;

type Result<T> = std::result::Result<T, Denial>;

/// A registry belongs to exactly one OS identity. Gateways authenticate that
/// identity before interacting with the registry.
#[derive(Clone)]
pub struct Registry {
    entries: Arc<Mutex<BTreeMap<Id, Entry>>>,
    capacity: Arc<Semaphore>,
    next_viewer: Arc<AtomicU64>,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            entries: Arc::default(),
            capacity: Arc::new(Semaphore::new(MAX_SESSIONS)),
            next_viewer: Arc::new(AtomicU64::new(1)),
        }
    }
}

pub type SharedDisplay = Arc<Mutex<Display>>;

struct Entry {
    info: Info,
    primary_busy: bool,
    shadows: BTreeMap<u64, ShadowSlot>,
    hub: Arc<MirrorHub>,
    // `Display` owns `ProfileCleanup` as its final drop field, so `<profiles>/<id>`
    // is removed strictly after Xvfb/XFCE have exited and been waitpid'd (even if
    // an active Lease outlives Registry removal).
    display: Option<SharedDisplay>,
    desktop_info: Option<xb_protocol::control::DesktopInfo>,
    dlp_policy: DlpPolicy,
    grant: Option<Grant>,
    _permit: OwnedSemaphorePermit,
}

struct ShadowSlot {
    name: String,
    access: Arc<AtomicU8>,
    is_admin: bool,
    alive: watch::Sender<bool>,
}

struct Grant {
    ticket: Ticket,
    alive: watch::Sender<bool>,
    clipboard: Arc<Semaphore>,
    files: Arc<Semaphore>,
}

pub struct Binding {
    pub session_id: Id,
    pub display: Weak<Mutex<Display>>,
    pub dlp_policy: DlpPolicy,
    pub active: watch::Receiver<bool>,
    _permit: OwnedSemaphorePermit,
}

/// Coordinates 0-overhead direct capture when 1 viewer is attached, and
/// lossless canonical `Desktop` mirroring when 2+ co-viewers (`Mode 1` Shadow)
/// are attached at independent network rates.
pub struct MirrorHub {
    viewers: AtomicU8,
    mirror: Mutex<MirrorState>,
    assist_tx: watch::Sender<Vec<(u64, AssistEntry)>>,
    assist_rx: watch::Receiver<Vec<(u64, AssistEntry)>>,
}

const MAX_DIRTY_LOG: usize = 64;
const MIRROR_TILE_SIZE: u32 = 256;

/// Immutable-tile Copy-on-Write mirror snapshot indexed on a `256x256` grid.
/// Edge tiles are tightly packed to the exact remaining width/height.
/// Cloning a `TileGrid` copies only the tile `Arc` table; wrapping it in
/// `Arc<TileGrid>` makes viewer snapshot reads a single atomic refcount bump.
#[derive(Clone)]
pub(crate) struct TileGrid {
    size: Size,
    cols: usize,
    rows: usize,
    tiles: Vec<Arc<[u8]>>,
}

impl TileGrid {
    pub(crate) fn from_full(size: Size, full_bgra: &[u8]) -> Self {
        let expected = size.w as usize * size.h as usize * 4;
        debug_assert_eq!(full_bgra.len(), expected);
        if size.w == 0 || size.h == 0 {
            return Self {
                size,
                cols: 0,
                rows: 0,
                tiles: Vec::new(),
            };
        }
        let tile = MIRROR_TILE_SIZE as usize;
        let cols = (size.w as usize).div_ceil(tile);
        let rows = (size.h as usize).div_ceil(tile);
        let mut tiles = Vec::with_capacity(cols * rows);
        for ty in 0..rows {
            for tx in 0..cols {
                let rect = tile_rect_for(size, tx, ty);
                tiles.push(pack_tile(full_bgra, size, rect));
            }
        }
        Self {
            size,
            cols,
            rows,
            tiles,
        }
    }

    #[cfg(test)]
    pub(crate) fn size(&self) -> Size {
        self.size
    }

    #[cfg(test)]
    pub(crate) fn grid_dims(&self) -> (usize, usize) {
        (self.cols, self.rows)
    }

    #[cfg(test)]
    pub(crate) fn tile_rect(&self, tx: usize, ty: usize) -> Option<Rect> {
        (tx < self.cols && ty < self.rows).then(|| tile_rect_for(self.size, tx, ty))
    }

    #[cfg(test)]
    pub(crate) fn tile(&self, tx: usize, ty: usize) -> Option<&Arc<[u8]>> {
        (tx < self.cols && ty < self.rows).then(|| &self.tiles[ty * self.cols + tx])
    }

    fn tile_range_for(&self, rect: Rect) -> Option<(usize, usize, usize, usize)> {
        if self.size.w == 0 || self.size.h == 0 {
            return None;
        }
        let x0 = i64::from(rect.x).max(0);
        let y0 = i64::from(rect.y).max(0);
        let x1 = (i64::from(rect.x) + i64::from(rect.size.w)).min(i64::from(self.size.w));
        let y1 = (i64::from(rect.y) + i64::from(rect.size.h)).min(i64::from(self.size.h));
        if x0 >= x1 || y0 >= y1 {
            return None;
        }
        let tile = MIRROR_TILE_SIZE as usize;
        let tx0 = x0 as usize / tile;
        let ty0 = y0 as usize / tile;
        let tx1 = (x1 as usize - 1) / tile;
        let ty1 = (y1 as usize - 1) / tile;
        Some((tx0, ty0, tx1, ty1))
    }

    pub(crate) fn update_dirty_rects(
        &mut self,
        full_size: Size,
        full_bgra: &[u8],
        dirty_rects: &[Rect],
    ) {
        if self.size != full_size {
            *self = Self::from_full(full_size, full_bgra);
            return;
        }
        let expected = full_size.w as usize * full_size.h as usize * 4;
        debug_assert_eq!(full_bgra.len(), expected);
        if self.cols == 0 || self.rows == 0 || dirty_rects.is_empty() {
            return;
        }
        let mut touched = vec![false; self.tiles.len()];
        for &dirty in dirty_rects {
            let Some((tx0, ty0, tx1, ty1)) = self.tile_range_for(dirty) else {
                continue;
            };
            for ty in ty0..=ty1 {
                for tx in tx0..=tx1 {
                    let idx = ty * self.cols + tx;
                    if !touched[idx] {
                        touched[idx] = true;
                        let rect = tile_rect_for(self.size, tx, ty);
                        self.tiles[idx] = pack_tile(full_bgra, full_size, rect);
                    }
                }
            }
        }
    }

    pub(crate) fn extract_subrect(&self, rect: Rect) -> Vec<u8> {
        let w = rect.size.w as usize;
        let h = rect.size.h as usize;
        if w == 0 || h == 0 {
            return Vec::new();
        }
        debug_assert!(rect.x >= 0 && rect.y >= 0);
        debug_assert!(
            i64::from(rect.x) + i64::from(rect.size.w) <= i64::from(self.size.w)
                && i64::from(rect.y) + i64::from(rect.size.h) <= i64::from(self.size.h)
        );
        let Some((tx0, ty0, tx1, ty1)) = self.tile_range_for(rect) else {
            return Vec::new();
        };
        let rx0 = rect.x as usize;
        let ry0 = rect.y as usize;
        let rx1 = rx0 + w;
        let ry1 = ry0 + h;
        let dst_stride = w * 4;
        let mut out = vec![0u8; dst_stride * h];
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                let tr = tile_rect_for(self.size, tx, ty);
                let tx_px0 = tr.x as usize;
                let ty_px0 = tr.y as usize;
                let tile_w = tr.size.w as usize;
                let tile_stride = tile_w * 4;
                let tile = &self.tiles[ty * self.cols + tx];

                let ix0 = rx0.max(tx_px0);
                let iy0 = ry0.max(ty_px0);
                let ix1 = rx1.min(tx_px0 + tile_w);
                let iy1 = ry1.min(ty_px0 + tr.size.h as usize);
                let copy_bytes = (ix1 - ix0) * 4;
                for y in iy0..iy1 {
                    let src_off = (y - ty_px0) * tile_stride + (ix0 - tx_px0) * 4;
                    let dst_off = (y - ry0) * dst_stride + (ix0 - rx0) * 4;
                    out[dst_off..dst_off + copy_bytes]
                        .copy_from_slice(&tile[src_off..src_off + copy_bytes]);
                }
            }
        }
        out
    }
}

fn tile_rect_for(size: Size, tx: usize, ty: usize) -> Rect {
    let tile = MIRROR_TILE_SIZE as usize;
    let x0 = tx * tile;
    let y0 = ty * tile;
    let tw = (size.w as usize - x0).min(tile);
    let th = (size.h as usize - y0).min(tile);
    Rect {
        x: x0 as i32,
        y: y0 as i32,
        size: Size {
            w: tw as u32,
            h: th as u32,
        },
    }
}

fn pack_tile(full_bgra: &[u8], full_size: Size, rect: Rect) -> Arc<[u8]> {
    let row_bytes = rect.size.w as usize * 4;
    let stride = full_size.w as usize * 4;
    let mut out = Vec::with_capacity(row_bytes * rect.size.h as usize);
    let x_off = rect.x as usize * 4;
    for row in 0..rect.size.h as usize {
        let start = (rect.y as usize + row) * stride + x_off;
        out.extend_from_slice(&full_bgra[start..start + row_bytes]);
    }
    Arc::from(out)
}

struct MirrorState {
    active: bool,
    force_single_reset: bool,
    desktop: Option<Desktop>,
    layer: Option<Underlay>,
    alpha_dict: AlphaGlyphDict,
    in_layer_fallback: bool,
    server_layer_fallback: bool,
    snapshot: Option<Arc<TileGrid>>,
    dirty_log: VecDeque<(u64, Rect)>,
    sequence: u64,
    generation: u64,
    size: Size,
    cursor: Option<CursorShape>,
    last_sample: Option<Instant>,
}

impl Default for MirrorState {
    fn default() -> Self {
        Self {
            active: false,
            force_single_reset: false,
            desktop: None,
            layer: None,
            alpha_dict: AlphaGlyphDict::default(),
            in_layer_fallback: false,
            server_layer_fallback: false,
            snapshot: None,
            dirty_log: VecDeque::new(),
            sequence: 0,
            generation: 0,
            size: Size { w: 0, h: 0 },
            cursor: None,
            last_sample: None,
        }
    }
}

fn union_rect(a: Rect, b: Rect) -> Rect {
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    let x1 = (a.x + a.size.w as i32).max(b.x + b.size.w as i32);
    let y1 = (a.y + a.size.h as i32).max(b.y + b.size.h as i32);
    Rect {
        x: x0,
        y: y0,
        size: Size {
            w: (x1 - x0) as u32,
            h: (y1 - y0) as u32,
        },
    }
}

fn dirty_rects_for_frame(frame: &Frame) -> Vec<Rect> {
    if frame.base == 0 {
        return vec![frame.size.full()];
    }
    let mut rects = Vec::new();
    for op in &frame.ops {
        match op {
            Op::Patch { dst, rect, .. }
            | Op::Fill { dst, rect, .. }
            | Op::Logic { dst, rect, .. }
            | Op::Mask { dst, rect, .. }
                if *dst == ROOT =>
            {
                rects.push(*rect);
            }
            Op::GlyphRun { dst, clip, .. } if *dst == ROOT => {
                rects.push(*clip);
            }
            Op::Copy {
                dst, rects: blits, ..
            } if *dst == ROOT => {
                for b in blits {
                    rects.push(b.to);
                }
            }
            Op::Line { dst, segment, .. } if *dst == ROOT => {
                if let Ok(points) = segment.points(frame.size) {
                    let mut min_x = i32::MAX;
                    let mut min_y = i32::MAX;
                    let mut max_x = i32::MIN;
                    let mut max_y = i32::MIN;
                    for (x, y) in points {
                        min_x = min_x.min(x);
                        min_y = min_y.min(y);
                        max_x = max_x.max(x);
                        max_y = max_y.max(y);
                    }
                    if min_x <= max_x && min_y <= max_y {
                        rects.push(Rect {
                            x: min_x,
                            y: min_y,
                            size: Size {
                                w: (max_x - min_x + 1) as u32,
                                h: (max_y - min_y + 1) as u32,
                            },
                        });
                    }
                } else {
                    return vec![frame.size.full()];
                }
            }
            Op::Scroll(_) => return vec![frame.size.full()],
            _ => {}
        }
    }
    if rects.is_empty() {
        rects.push(frame.size.full());
    }
    rects
}

#[cfg(test)]
fn dirty_bounds_for_frame(frame: &Frame) -> Rect {
    dirty_rects_for_frame(frame)
        .into_iter()
        .reduce(union_rect)
        .unwrap_or_else(|| frame.size.full())
}

impl MirrorState {
    #[cfg(test)]
    fn record_snapshot(&mut self, dirty: Rect, full_reset: bool) {
        self.record_snapshot_rects(&[dirty], dirty, full_reset);
    }

    fn record_snapshot_rects(
        &mut self,
        dirty_rects: &[Rect],
        dirty_bounds: Rect,
        full_reset: bool,
    ) {
        let Some((size, bgra)) = self.desktop.as_mut().and_then(Desktop::composited_bgra) else {
            self.snapshot = None;
            return;
        };
        let resized = self.size != size;
        self.size = size;
        if full_reset || resized || self.snapshot.is_none() {
            self.snapshot = Some(Arc::new(TileGrid::from_full(size, bgra)));
        } else if let Some(grid_arc) = self.snapshot.as_mut() {
            let grid = Arc::make_mut(grid_arc);
            grid.update_dirty_rects(size, bgra, dirty_rects);
        }
        self.generation = self.generation.wrapping_add(1).max(1);
        if full_reset || resized {
            self.dirty_log.clear();
        }
        self.dirty_log.push_back((self.generation, dirty_bounds));
        while self.dirty_log.len() > MAX_DIRTY_LOG {
            self.dirty_log.pop_front();
        }
    }

    fn dirty_rect_since(&self, last_gen: u64) -> Rect {
        if last_gen == 0 || last_gen > self.generation {
            return self.size.full();
        }
        let Some(&(oldest_gen, _)) = self.dirty_log.front() else {
            return self.size.full();
        };
        if last_gen.saturating_add(1) < oldest_gen {
            return self.size.full();
        }
        let mut combined: Option<Rect> = None;
        for &(g, rect) in &self.dirty_log {
            if g > last_gen {
                combined = Some(match combined {
                    Some(prev) => union_rect(prev, rect),
                    None => rect,
                });
            }
        }
        combined.unwrap_or_else(|| self.size.full())
    }
}

impl Default for MirrorHub {
    fn default() -> Self {
        let (assist_tx, assist_rx) = watch::channel(Vec::new());
        Self {
            viewers: AtomicU8::new(0),
            mirror: Mutex::new(MirrorState::default()),
            assist_tx,
            assist_rx,
        }
    }
}

pub struct SampledCapture {
    pub capture: Capture,
    pub reference: Option<Vec<u8>>,
    pub cursor: Option<CursorShape>,
    pub mirror_gen: u64,
    pub from_mirror: bool,
}

impl MirrorHub {
    pub fn total_viewers(&self) -> u8 {
        self.viewers.load(Ordering::Acquire)
    }

    pub fn subscribe_assist(&self) -> watch::Receiver<Vec<(u64, AssistEntry)>> {
        self.assist_rx.clone()
    }

    pub fn assist_for(&self, exclude_shadow_id: Option<u64>) -> AssistNotice {
        let raw = self.assist_rx.borrow();
        let viewers = raw
            .iter()
            .filter(|(vid, _)| Some(*vid) != exclude_shadow_id)
            .map(|(_, entry)| entry.clone())
            .collect();
        AssistNotice { viewers }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sample(
        &self,
        device: &mut Display,
        allows_input: bool,
        previous: Stamp,
        resized: bool,
        events: &[Input],
        arm: bool,
        last_mirror_gen: u64,
        last_viewer_size: Option<Size>,
        force_mirror_reset: bool,
    ) -> anyhow::Result<SampledCapture> {
        let effective_events: &[Input] = if allows_input { events } else { &[] };
        let viewers = self.total_viewers();
        if viewers <= 1 {
            let force_reset = {
                let mut m = self.mirror.lock().unwrap();
                if m.active {
                    m.active = false;
                    m.desktop = None;
                    m.layer = None;
                    m.alpha_dict.clear();
                    m.in_layer_fallback = false;
                    m.server_layer_fallback = false;
                    m.snapshot = None;
                    m.dirty_log.clear();
                    m.force_single_reset = true;
                }
                std::mem::take(&mut m.force_single_reset)
            };
            let size_changed = last_viewer_size.is_some_and(|s| s != device.current_size());
            let reset = previous.frame == 0 || resized || force_reset || size_changed;
            let (capture, reference) =
                device.update(previous.epoch, reset, effective_events, arm)?;
            let cursor = device.cursor(previous.frame == 0 || force_reset || size_changed)?;
            return Ok(SampledCapture {
                capture,
                reference,
                cursor,
                mirror_gen: 0,
                from_mirror: false,
            });
        }

        if !effective_events.is_empty() {
            device.input(effective_events)?;
        }
        let mut m = self.mirror.lock().unwrap();
        let need_full =
            !m.active || m.desktop.is_none() || resized || m.size != device.current_size();
        if need_full {
            let (cap, _) = device.update(1, true, &[], arm)?;
            let mut cap = cap;
            m.alpha_dict.clear();
            m.in_layer_fallback = cap.layer_flags == LAYER_FLAG_FALLBACK;
            m.server_layer_fallback = false;
            m.layer = cap.scene.is_some().then(Underlay::default);
            if let Some(u) = &mut m.layer {
                u.plan(&mut cap.frame, cap.scene)?;
            }
            m.sequence = 1;
            cap.frame.base = 0;
            cap.frame.stamp = Stamp { epoch: 1, frame: 1 };
            let mut desk = Desktop::new(1)?;
            desk.apply(&cap.frame)?;
            let _ = desk.take_dirty_rects();
            if let Some(cur) = device.cursor(true)? {
                m.cursor = Some(cur);
            }
            m.size = cap.frame.size;
            m.desktop = Some(desk);
            m.active = true;
            let full = cap.frame.size.full();
            m.record_snapshot_rects(&[full], full, true);
            m.last_sample = Some(Instant::now());
        } else if !effective_events.is_empty()
            || m.last_sample
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(4))
        {
            let (cap, _) = device.update(1, false, &[], arm)?;
            let alpha_on = device.alpha_enabled();
            let layers_on = device.layers_enabled();
            if cap.frame.base == 0 {
                m.alpha_dict.clear();
            }
            let in_layer_fallback = m.in_layer_fallback;
            let (mut frame, has_phase2, scene_meta) = if m.server_layer_fallback
                && cap.frame.base != 0
                && cap.frame.ops.is_empty()
                && cap.layers.is_none()
                && cap.alpha_runs.is_empty()
            {
                (cap.frame, false, cap.scene)
            } else {
                match crate::live::render::convert_phase2_capture(
                    cap,
                    &mut m.alpha_dict,
                    alpha_on,
                    layers_on,
                    in_layer_fallback,
                    MAX_BODY,
                )? {
                    crate::live::render::Phase2Convert::Ready {
                        frame,
                        has_phase2,
                        scene_meta,
                        layer_fallback,
                    } => {
                        m.in_layer_fallback = layer_fallback;
                        if frame.base == 0 || !has_phase2 {
                            m.server_layer_fallback = false;
                        }
                        (frame, has_phase2, scene_meta)
                    }
                    crate::live::render::Phase2Convert::Overflow(ov_cap) => {
                        let mat = crate::live::render::materialize_composited_reset(
                            *ov_cap,
                            m.desktop.as_ref(),
                            1,
                            m.sequence,
                            MAX_BODY,
                        )?;
                        m.alpha_dict.clear();
                        m.layer = None;
                        m.server_layer_fallback = true;
                        (mat, false, None)
                    }
                    crate::live::render::Phase2Convert::Fallback => {
                        let (fb, _) = device.update(1, true, &[], arm)?;
                        m.alpha_dict.clear();
                        m.layer = None;
                        m.in_layer_fallback = fb.layer_flags == LAYER_FLAG_FALLBACK;
                        m.server_layer_fallback = false;
                        (fb.frame, false, fb.scene)
                    }
                }
            };
            if !frame.ops.is_empty() {
                let full_reset = frame.base == 0;
                if full_reset {
                    m.alpha_dict.clear();
                    m.layer = (!has_phase2 && scene_meta.is_some()).then(Underlay::default);
                } else {
                    frame.base = m.sequence;
                }
                if has_phase2 {
                    m.layer = None;
                }
                if let Some(u) = &mut m.layer {
                    u.plan(&mut frame, scene_meta)?;
                }
                m.sequence = m.sequence.saturating_add(1);
                frame.stamp = Stamp {
                    epoch: 1,
                    frame: m.sequence,
                };
                let (dirty_rects, dirty_bounds) = {
                    let desk = m.desktop.as_mut().unwrap();
                    desk.apply(&frame)?;
                    if full_reset {
                        let _ = desk.take_dirty_rects();
                        let full = frame.size.full();
                        (vec![full], full)
                    } else {
                        let tracked = desk.take_dirty_rects();
                        let rects = if tracked.is_empty() && !has_phase2 {
                            dirty_rects_for_frame(&frame)
                        } else {
                            tracked
                        };
                        let bounds = rects.iter().copied().reduce(union_rect);
                        (rects, bounds.unwrap_or_else(|| frame.size.full()))
                    }
                };
                if full_reset || !dirty_rects.is_empty() {
                    m.record_snapshot_rects(&dirty_rects, dirty_bounds, full_reset);
                }
            }
            if let Some(cur) = device.cursor(false)? {
                m.cursor = Some(cur);
            }
            m.last_sample = Some(Instant::now());
        }

        let current_gen = m.generation;
        let cursor = m.cursor.clone();
        let size_changed = last_viewer_size.is_some_and(|s| s != m.size);
        let reset_viewer = previous.frame == 0 || resized || force_mirror_reset || size_changed;
        if !reset_viewer && last_mirror_gen == current_gen {
            let empty = Capture {
                coverage: Coverage::default(),
                metrics: None,
                flags: 0,
                dirty: 0,
                read: 0,
                moved: 0,
                move_groups: 0,
                frame: Frame {
                    stamp: Stamp {
                        epoch: previous.epoch,
                        frame: previous.frame,
                    },
                    base: previous.frame,
                    size: m.size,
                    ops: Vec::new(),
                },
                scene: None,
                redirected_subtrees: 0,
                stopped_after: 0,
                alpha_glyphs: Vec::new(),
                alpha_runs: Vec::new(),
                layers: None,
                layer_flags: 0,
            };
            return Ok(SampledCapture {
                capture: empty,
                reference: None,
                cursor,
                mirror_gen: current_gen,
                from_mirror: true,
            });
        }

        let snapshot = m
            .snapshot
            .clone()
            .ok_or_else(|| anyhow::anyhow!("mirror baseline missing"))?;
        let size = m.size;
        let patch_rect = if reset_viewer {
            size.full()
        } else {
            m.dirty_rect_since(last_mirror_gen)
        };
        drop(m);
        let patch_bytes = snapshot.extract_subrect(patch_rect);
        let flags = if reset_viewer { RESET } else { 0 };
        let base = if reset_viewer { 0 } else { previous.frame };
        let next_frame = previous.frame.saturating_add(1);
        let synth = Capture {
            coverage: Coverage::default(),
            metrics: None,
            flags,
            dirty: patch_rect.size.pixels()?,
            read: patch_bytes.len(),
            moved: 0,
            move_groups: 0,
            frame: Frame {
                stamp: Stamp {
                    epoch: previous.epoch,
                    frame: next_frame,
                },
                base,
                size,
                ops: vec![Op::Patch {
                    dst: ROOT,
                    rect: patch_rect,
                    bgra: patch_bytes,
                }],
            },
            scene: None,
            redirected_subtrees: 0,
            stopped_after: 0,
            alpha_glyphs: Vec::new(),
            alpha_runs: Vec::new(),
            layers: None,
            layer_flags: 0,
        };
        Ok(SampledCapture {
            capture: synth,
            reference: None,
            cursor,
            mirror_gen: current_gen,
            from_mirror: true,
        })
    }
}

fn sync_entry_assist(entry: &mut Entry) {
    entry.info.busy = entry.primary_busy || !entry.shadows.is_empty();
    let total = (u8::from(entry.primary_busy)).saturating_add(entry.shadows.len() as u8);
    entry.hub.viewers.store(total, Ordering::Release);
    let mut list = Vec::with_capacity(entry.shadows.len());
    let mut x11_labels = Vec::with_capacity(entry.shadows.len());
    for (&vid, slot) in &entry.shadows {
        let access = match slot.access.load(Ordering::Acquire) {
            2 => ShadowAccess::SharedInput,
            _ => ShadowAccess::ViewOnly,
        };
        let mode_str = match access {
            ShadowAccess::ViewOnly => "view-only",
            ShadowAccess::SharedInput => "shared-input",
        };
        x11_labels.push(format!("{} ({mode_str})", slot.name));
        list.push((
            vid,
            AssistEntry {
                name: slot.name.clone(),
                access,
                is_admin: slot.is_admin,
            },
        ));
    }
    entry.hub.assist_tx.send_replace(list);
    if let Some(display) = &entry.display
        && let Ok(mut d) = display.try_lock()
    {
        d.set_assistants_property(&x11_labels.join(", "));
    }
}

impl Registry {
    pub fn list(&self) -> Vec<Info> {
        self.entries
            .lock()
            .unwrap()
            .values()
            .map(|e| e.info.clone())
            .collect()
    }

    pub fn list_with_viewers(&self) -> Vec<(Info, u8)> {
        self.entries
            .lock()
            .unwrap()
            .values()
            .map(|e| (e.info.clone(), e.hub.total_viewers()))
            .collect()
    }

    pub fn get(&self, id: Id) -> Result<Info> {
        self.entries
            .lock()
            .unwrap()
            .get(&id)
            .map(|e| e.info.clone())
            .ok_or(Denial::Unavailable)
    }

    pub fn desktop_info(&self, id: Id, node: &str) -> Result<xb_protocol::control::DesktopInfo> {
        let mut details = self
            .entries
            .lock()
            .unwrap()
            .get(&id)
            .and_then(|e| e.desktop_info.clone())
            .ok_or(Denial::Unavailable)?;
        details.node = node.to_owned();
        details
            .valid()
            .then_some(details)
            .ok_or(Denial::Unavailable)
    }

    pub fn session_dlp(&self, id: Id) -> Option<DlpPolicy> {
        self.entries.lock().unwrap().get(&id).map(|e| e.dlp_policy)
    }

    pub fn create(&self, name: String, size: Size, live: Option<&Launch>) -> Result<Info> {
        self.create_with_profile(name, size, live, None)
    }

    pub fn create_with_profile(
        &self,
        name: String,
        size: Size,
        live: Option<&Launch>,
        profile: Option<&str>,
    ) -> Result<Info> {
        // Reserve before starting any external processes. Failed launches
        // release the slot without putting a partial entry into the list.
        let permit = self
            .capacity
            .clone()
            .try_acquire_owned()
            .map_err(|_| Denial::Capacity)?;
        let mut buf = [0; 16];
        getrandom::fill(&mut buf).map_err(|_| Denial::Unavailable)?;
        let id = Id(buf);
        let (display, desktop_info, dlp_policy) = match live {
            None => {
                if let Some(pid) = profile.map(str::trim)
                    && !pid.is_empty()
                    && pid != "auto"
                {
                    return Err(Denial::Unavailable);
                }
                (None, None, DlpPolicy::default())
            }
            Some(cfg) => {
                xb_protocol::control::desktop_size(size).map_err(|_| Denial::Geometry)?;
                if size.w > cfg.capacity.w || size.h > cfg.capacity.h {
                    return Err(Denial::Geometry);
                }
                let mut effective = cfg.with_profile(profile).map_err(|e| {
                    eprintln!("desktop profile unavailable: {e:#}");
                    Denial::Unavailable
                })?;
                effective.size = size;
                let cleanup = effective
                    .real_home
                    .is_some()
                    .then(|| effective.profiles.join(id.to_string()));
                let mut launched = match Display::launch(&effective, id) {
                    Ok(d) => d,
                    Err(e) => {
                        if let Some(dir) = &cleanup {
                            let _ = fs::remove_dir_all(dir);
                        }
                        eprintln!("desktop setup failed: {e:#}");
                        return Err(Denial::Unavailable);
                    }
                };
                if let Some(dir) = cleanup {
                    launched.attach_cleanup_dir(dir);
                }
                let desktop_info = Some(launched.desktop_info.clone());
                (
                    Some(Arc::new(Mutex::new(launched))),
                    desktop_info,
                    effective.dlp_policy,
                )
            }
        };
        let mut sessions = self.entries.lock().unwrap();
        if sessions.contains_key(&id) {
            return Err(Denial::Capacity);
        }
        let info = Info {
            id,
            name,
            size,
            epoch: 0,
            busy: false,
            live: display.is_some(),
        };
        sessions.insert(
            id,
            Entry {
                info: info.clone(),
                primary_busy: false,
                shadows: BTreeMap::new(),
                hub: Arc::new(MirrorHub::default()),
                display,
                desktop_info,
                dlp_policy,
                grant: None,
                _permit: permit,
            },
        );
        Ok(info)
    }

    /// Probe only our own, detached children with nonblocking waitid.
    /// Destructors may wait for process exit, so run them outside the lock.
    pub fn reap(&self) {
        let retired = {
            let mut sessions = self.entries.lock().unwrap();
            let finished = sessions
                .iter()
                .filter_map(|(&id, entry)| {
                    if entry.info.busy {
                        return None;
                    }
                    let device = entry.display.as_ref()?.try_lock().ok()?;
                    device.finished().then_some(id)
                })
                .collect::<Vec<_>>();
            finished
                .into_iter()
                .filter_map(|id| sessions.remove(&id))
                .collect::<Vec<_>>()
        };
        drop(retired);
    }

    pub fn attach(&self, id: Id) -> Result<Lease> {
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|_| Denial::Unavailable)?;
        let mut sessions = self.entries.lock().unwrap();
        let entry = sessions.get_mut(&id).ok_or(Denial::Unavailable)?;
        let next_epoch = entry.info.epoch.checked_add(1).ok_or(Denial::Capacity)?;
        if let Some(old_grant) = entry.grant.take() {
            let _ = old_grant.alive.send(false);
        }
        entry.info.epoch = next_epoch;
        entry.primary_busy = true;
        sync_entry_assist(entry);
        let ticket = Ticket {
            id,
            epoch: entry.info.epoch,
            key,
        };
        let (alive, active) = watch::channel(true);
        entry.grant = Some(Grant {
            ticket: ticket.clone(),
            alive,
            clipboard: Arc::new(Semaphore::new(4)),
            files: Arc::new(Semaphore::new(1)),
        });
        Ok(Lease {
            registry: self.clone(),
            active,
            ticket,
            display: entry.display.clone(),
            info: entry.info.clone(),
            hub: entry.hub.clone(),
            shadow_id: None,
            shadow_access: None,
            held_buttons: Mutex::new(BTreeSet::new()),
            held_keys: Mutex::new(BTreeSet::new()),
        })
    }

    /// Mode 1 Co-viewing / Admin Shadow attachment: never kicks off the primary
    /// user or existing co-viewers, and enforces explicit `ViewOnly` / `SharedInput`.
    pub fn attach_shadow(
        &self,
        id: Id,
        access: ShadowAccess,
        assistant: String,
        is_admin: bool,
    ) -> Result<Lease> {
        let mut sessions = self.entries.lock().unwrap();
        let entry = sessions.get_mut(&id).ok_or(Denial::Unavailable)?;
        if !entry.info.live {
            return Err(Denial::Unavailable);
        }
        if entry.shadows.len() >= MAX_ASSISTANTS {
            return Err(Denial::Capacity);
        }
        if entry.info.epoch == 0 {
            entry.info.epoch = 1;
        }
        let viewer_id = self.next_viewer.fetch_add(1, Ordering::Relaxed);
        let label = if assistant.trim().is_empty() {
            "协同查看".to_owned()
        } else {
            assistant
        };
        let access_atom = Arc::new(AtomicU8::new(access as u8));
        let (alive, active) = watch::channel(true);
        entry.shadows.insert(
            viewer_id,
            ShadowSlot {
                name: label,
                access: access_atom.clone(),
                is_admin,
                alive,
            },
        );
        sync_entry_assist(entry);
        let mut dummy_key = [0u8; 32];
        let _ = getrandom::fill(&mut dummy_key);
        let info = entry.info.clone();
        Ok(Lease {
            registry: self.clone(),
            active,
            ticket: Ticket {
                id,
                epoch: info.epoch,
                key: dummy_key,
            },
            display: entry.display.clone(),
            info,
            hub: entry.hub.clone(),
            shadow_id: Some(viewer_id),
            shadow_access: Some(access_atom),
            held_buttons: Mutex::new(BTreeSet::new()),
            held_keys: Mutex::new(BTreeSet::new()),
        })
    }

    pub fn bind(&self, t: &Ticket, channel: Channel) -> Result<Binding> {
        let sessions = self.entries.lock().unwrap();
        let entry = sessions.get(&t.id).ok_or(Denial::Unavailable)?;
        let grant = entry.grant.as_ref().ok_or(Denial::Unavailable)?;
        if t.epoch != grant.ticket.epoch || !bool::from(t.key.ct_eq(&grant.ticket.key)) {
            return Err(Denial::Unavailable);
        }
        let limit = match channel {
            Channel::Clipboard => &grant.clipboard,
            Channel::Files => &grant.files,
        };
        Ok(Binding {
            session_id: t.id,
            display: entry
                .display
                .as_ref()
                .map_or_else(Weak::new, Arc::downgrade),
            dlp_policy: entry.dlp_policy,
            active: grant.alive.subscribe(),
            _permit: limit
                .clone()
                .try_acquire_owned()
                .map_err(|_| Denial::Busy)?,
        })
    }

    pub fn terminate(&self, id: Id, expected: u64) -> Result<()> {
        let mut sessions = self.entries.lock().unwrap();
        let info = &sessions.get(&id).ok_or(Denial::Unavailable)?.info;
        if expected != 0 && info.epoch != expected {
            return Err(Denial::Stale);
        }
        let mut removed = sessions.remove(&id);
        drop(sessions);
        if let Some(entry) = &mut removed {
            if let Some(grant) = entry.grant.take() {
                let _ = grant.alive.send(false);
            }
            for slot in entry.shadows.values() {
                let _ = slot.alive.send(false);
            }
            if let Some(disp) = &entry.display {
                let deadline = Instant::now() + Duration::from_millis(300);
                while Arc::strong_count(disp) > 1 && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(2));
                }
            }
        }
        drop(removed);
        Ok(())
    }
}

pub struct Lease {
    registry: Registry,
    pub active: watch::Receiver<bool>,
    pub ticket: Ticket,
    pub info: Info,
    pub display: Option<SharedDisplay>,
    pub hub: Arc<MirrorHub>,
    shadow_id: Option<u64>,
    shadow_access: Option<Arc<AtomicU8>>,
    held_buttons: Mutex<BTreeSet<u8>>,
    held_keys: Mutex<BTreeSet<u8>>,
}

impl Lease {
    pub fn is_shadow(&self) -> bool {
        self.shadow_id.is_some()
    }

    pub fn shadow_id(&self) -> Option<u64> {
        self.shadow_id
    }

    pub fn allows_input(&self) -> bool {
        match &self.shadow_access {
            None => true,
            Some(a) => a.load(Ordering::Acquire) == ShadowAccess::SharedInput as u8,
        }
    }

    pub fn filter_input(&self, raw: &[Input]) -> Vec<Input> {
        let mut buttons = self.held_buttons.lock().unwrap();
        let mut keys = self.held_keys.lock().unwrap();
        let mut out = Vec::with_capacity(raw.len());
        for event in raw {
            match *event {
                Input::Button { button, down } => {
                    if !(4..=7).contains(&button) {
                        if down {
                            buttons.insert(button);
                        } else {
                            buttons.remove(&button);
                        }
                    }
                    out.push(Input::Button { button, down });
                }
                Input::Key { code, down } => {
                    if down {
                        keys.insert(code);
                    } else {
                        keys.remove(&code);
                    }
                    out.push(Input::Key { code, down });
                }
                Input::ReleaseAll => {
                    for button in std::mem::take(&mut *buttons) {
                        out.push(Input::Button {
                            button,
                            down: false,
                        });
                    }
                    for code in std::mem::take(&mut *keys) {
                        out.push(Input::Key { code, down: false });
                    }
                }
                other => out.push(other),
            }
        }
        out
    }

    pub fn drain_held_releases(&self) -> Vec<Input> {
        let buttons = std::mem::take(&mut *self.held_buttons.lock().unwrap());
        let keys = std::mem::take(&mut *self.held_keys.lock().unwrap());
        let mut releases = Vec::with_capacity(buttons.len() + keys.len());
        for button in buttons {
            releases.push(Input::Button {
                button,
                down: false,
            });
        }
        for code in keys {
            releases.push(Input::Key { code, down: false });
        }
        releases
    }

    fn release_held_on_display(&self) {
        let releases = self.drain_held_releases();
        if !releases.is_empty()
            && let Some(display) = &self.display
            && let Ok(mut d) = display.lock()
            && !d.finished()
        {
            let _ = d.input(&releases);
        }
    }

    pub fn set_shadow_access(&self, access: ShadowAccess) -> Result<()> {
        let (Some(vid), Some(atom)) = (self.shadow_id, &self.shadow_access) else {
            return Err(Denial::Forbidden);
        };
        atom.store(access as u8, Ordering::Release);
        {
            let mut sessions = self.registry.entries.lock().unwrap();
            let entry = sessions.get_mut(&self.info.id).ok_or(Denial::Unavailable)?;
            if !entry.shadows.contains_key(&vid) {
                return Err(Denial::Unavailable);
            }
            sync_entry_assist(entry);
        }
        if access == ShadowAccess::ViewOnly {
            self.release_held_on_display();
        }
        Ok(())
    }

    pub fn resized(&self, size: Size) -> Result<()> {
        if self.is_shadow() {
            return Err(Denial::Forbidden);
        }
        let mut sessions = self.registry.entries.lock().unwrap();
        let entry = sessions.get_mut(&self.info.id).ok_or(Denial::Unavailable)?;
        if !entry.primary_busy || entry.info.epoch != self.info.epoch {
            return Err(Denial::Stale);
        }
        entry.info.size = size;
        Ok(())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let releases = self.drain_held_releases();
        let display = self.display.take();

        let should_disconnect = if let Some(vid) = self.shadow_id {
            let mut still_any = true;
            let removed = {
                let mut entries = self.registry.entries.lock().unwrap();
                if let Some(entry) = entries.get_mut(&self.info.id) {
                    let slot = entry.shadows.remove(&vid);
                    sync_entry_assist(entry);
                    still_any = entry.info.busy;
                    slot
                } else {
                    None
                }
            };
            if let Some(slot) = removed {
                slot.alive.send_replace(false);
            }
            !still_any
        } else {
            // Primary lease drop: guard against evicted older epoch clobbering a newer takeover.
            let (grant, should_disconnect) = {
                let mut entries = self.registry.entries.lock().unwrap();
                if let Some(entry) = entries.get_mut(&self.info.id) {
                    let is_current = entry.info.epoch == self.info.epoch;
                    let grant = if is_current { entry.grant.take() } else { None };
                    if is_current {
                        entry.primary_busy = false;
                        sync_entry_assist(entry);
                    }
                    (grant, is_current && !entry.info.busy)
                } else {
                    (None, false)
                }
            };
            if let Some(grant) = grant {
                grant.alive.send_replace(false);
            }
            should_disconnect
        };

        if let Some(disp) = display {
            let cleanup = move || {
                if !releases.is_empty()
                    && let Ok(mut d) = disp.lock()
                    && !d.finished()
                {
                    let _ = d.input(&releases);
                }
                if should_disconnect && let Ok(mut d) = disp.lock() {
                    let _ = d.disconnect();
                }
                // Drop the final Arc<Mutex<Display>> on the blocking worker when inside Tokio.
                drop(disp);
            };
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(cleanup);
            } else {
                cleanup();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_current_lease_can_bind_one_stream_per_kind() {
        let r = Registry::default();
        let size = Size { w: 320, h: 240 };
        let a = r.create("a".into(), size, None).unwrap();
        let b = r.create("b".into(), size, None).unwrap();
        let primary = r.attach(a.id).unwrap();
        let _second = r.attach(b.id).unwrap();
        let ticket = primary.ticket.clone();
        let mut foreign = ticket.clone();
        foreign.id = b.id;
        assert_eq!(
            r.bind(&foreign, Channel::Clipboard).err(),
            Some(Denial::Unavailable)
        );
        let mut bad = ticket.clone();
        bad.key[31] ^= 1;
        assert_eq!(
            r.bind(&bad, Channel::Files).err(),
            Some(Denial::Unavailable)
        );
        let text1 = r.bind(&ticket, Channel::Clipboard).unwrap();
        let text2 = r.bind(&ticket, Channel::Clipboard).unwrap();
        let text3 = r.bind(&ticket, Channel::Clipboard).unwrap();
        let text4 = r.bind(&ticket, Channel::Clipboard).unwrap();
        assert_eq!(
            r.bind(&ticket, Channel::Clipboard).err(),
            Some(Denial::Busy)
        );
        let files = r.bind(&ticket, Channel::Files).unwrap();
        assert_eq!(r.bind(&ticket, Channel::Files).err(), Some(Denial::Busy));
        assert!(*text1.active.borrow());
        drop((text2, text3, text4));
        drop(primary);
        assert!(!*text1.active.borrow());
        assert!(!*files.active.borrow());
        let next = r.attach(a.id).unwrap();
        assert_eq!(
            r.bind(&ticket, Channel::Files).err(),
            Some(Denial::Unavailable)
        );
        assert!(r.bind(&next.ticket, Channel::Files).is_ok());
    }

    #[test]
    fn admission_reserves_capacity_until_termination() {
        let registry = Registry::default();
        let size = Size { w: 320, h: 240 };
        let mut entries = vec![];
        let pending = registry.capacity.clone().try_acquire_owned().unwrap();
        for _ in 1..MAX_SESSIONS {
            entries.push(registry.create("demo".into(), size, None).unwrap());
        }
        assert_eq!(
            registry.create("extra".into(), size, None),
            Err(Denial::Capacity)
        );
        drop(pending);
        registry.create("last".into(), size, None).unwrap();
        registry.reap();
        assert_eq!(registry.list().len(), MAX_SESSIONS);
        assert_eq!(
            registry.create("extra".into(), size, None),
            Err(Denial::Capacity)
        );
        registry.terminate(entries[0].id, 0).unwrap();
        registry.create("next".into(), size, None).unwrap();
    }

    #[test]
    fn ownership_lease_takeover_and_force_terminate() {
        let a = Registry::default();
        let b = Registry::default();
        let s = a
            .create("layout".to_string(), Size { w: 320, h: 240 }, None)
            .unwrap();
        assert_eq!(b.get(s.id), Err(Denial::Unavailable));
        assert_eq!(b.terminate(s.id, 0), Err(Denial::Unavailable));

        // Same-owner seamless takeover while lease1 is still held!
        let lease1 = a.attach(s.id).unwrap();
        assert_eq!(lease1.info.epoch, 1);
        let clip1 = a.bind(&lease1.ticket, Channel::Clipboard).unwrap();
        assert!(*lease1.active.borrow());
        assert!(*clip1.active.borrow());

        let lease2 = a.attach(s.id).unwrap();
        assert_eq!(lease2.info.epoch, 2);
        assert!(!*lease1.active.borrow());
        assert!(!*clip1.active.borrow());
        assert!(*lease2.active.borrow());
        assert_eq!(
            a.bind(&lease1.ticket, Channel::Clipboard).err(),
            Some(Denial::Unavailable)
        );

        // CRITICAL: dropping evicted lease1 AFTER lease2 took over must NOT clobber
        // lease2's primary_busy flag or grant!
        drop(lease1);
        let cur = a.get(s.id).unwrap();
        assert!(cur.busy);
        assert_eq!(cur.epoch, 2);
        assert!(*lease2.active.borrow());
        let clip2 = a.bind(&lease2.ticket, Channel::Clipboard).unwrap();
        let files2 = a.bind(&lease2.ticket, Channel::Files).unwrap();
        assert!(*clip2.active.borrow());
        assert!(*files2.active.borrow());

        // Stale epoch is still rejected, while matching epoch (or 0) force-terminates busy session!
        assert_eq!(a.terminate(s.id, 1), Err(Denial::Stale));
        a.terminate(s.id, 2).unwrap();
        assert!(!*lease2.active.borrow());
        assert!(!*clip2.active.borrow());
        assert!(!*files2.active.borrow());
        assert!(a.list().is_empty());
        drop(lease2);
    }

    #[test]
    fn per_lease_key_and_button_isolation_on_release_all_and_disconnect() {
        let r = Registry::default();
        let s = r
            .create("shared-eda".into(), Size { w: 1280, h: 720 }, None)
            .unwrap();
        r.entries.lock().unwrap().get_mut(&s.id).unwrap().info.live = true;

        let primary = r.attach(s.id).unwrap();
        let shadow = r
            .attach_shadow(s.id, ShadowAccess::SharedInput, "admin".into(), true)
            .unwrap();

        // Primary holds Shift_L (50), left button (1), and scrolls wheel (4 — not tracked as held).
        let p_out = primary.filter_input(&[
            Input::Key {
                code: 50,
                down: true,
            },
            Input::Button {
                button: 1,
                down: true,
            },
            Input::Button {
                button: 4,
                down: true,
            },
        ]);
        assert_eq!(p_out.len(), 3);

        // Shadow holds 'a' (38) and right button (3).
        let s_out = shadow.filter_input(&[
            Input::Key {
                code: 38,
                down: true,
            },
            Input::Button {
                button: 3,
                down: true,
            },
        ]);
        assert_eq!(s_out.len(), 2);

        // Shadow focus-loss ReleaseAll releases ONLY shadow's button 3 and key 38!
        let s_rel = shadow.filter_input(&[Input::ReleaseAll]);
        assert_eq!(
            s_rel,
            vec![
                Input::Button {
                    button: 3,
                    down: false,
                },
                Input::Key {
                    code: 38,
                    down: false,
                },
            ]
        );
        // Primary's Shift_L (50) and button 1 are STILL held!
        assert_eq!(*primary.held_keys.lock().unwrap(), BTreeSet::from([50]));
        assert_eq!(*primary.held_buttons.lock().unwrap(), BTreeSet::from([1]));

        // Shadow presses 'b' (56) and abruptly disconnects -> drains ONLY key 56, leaving primary untouched!
        shadow.filter_input(&[Input::Key {
            code: 56,
            down: true,
        }]);
        assert_eq!(
            shadow.drain_held_releases(),
            vec![Input::Key {
                code: 56,
                down: false,
            }]
        );
        drop(shadow);
        assert_eq!(*primary.held_keys.lock().unwrap(), BTreeSet::from([50]));
        assert_eq!(*primary.held_buttons.lock().unwrap(), BTreeSet::from([1]));

        // Primary ReleaseAll now releases primary's button 1 and key 50.
        assert_eq!(
            primary.filter_input(&[Input::ReleaseAll]),
            vec![
                Input::Button {
                    button: 1,
                    down: false,
                },
                Input::Key {
                    code: 50,
                    down: false,
                },
            ]
        );
    }

    #[test]
    fn mode1_shadow_coexists_with_primary_and_broadcasts_assist_notices() {
        let r = Registry::default();
        let s = r
            .create("cad".into(), Size { w: 1280, h: 720 }, None)
            .unwrap();
        // Trace-only non-live sessions reject shadow attach; simulate live flag for state test
        r.entries.lock().unwrap().get_mut(&s.id).unwrap().info.live = true;

        let primary = r.attach(s.id).unwrap();
        assert!(primary.allows_input());
        assert!(
            primary
                .hub
                .assist_for(primary.shadow_id())
                .viewers
                .is_empty()
        );

        let admin = r
            .attach_shadow(
                s.id,
                ShadowAccess::ViewOnly,
                "admin_wang (管理员)".into(),
                true,
            )
            .unwrap();
        assert!(admin.is_shadow());
        assert!(!admin.allows_input());
        assert_eq!(
            r.bind(&admin.ticket, Channel::Files).err(),
            Some(Denial::Unavailable)
        );
        assert_eq!(
            admin.resized(Size { w: 800, h: 600 }),
            Err(Denial::Forbidden)
        );
        assert_eq!(primary.hub.total_viewers(), 2);

        let notice = primary.hub.assist_for(primary.shadow_id());
        assert_eq!(notice.viewers.len(), 1);
        assert_eq!(notice.viewers[0].name, "admin_wang (管理员)");
        assert_eq!(notice.viewers[0].access, ShadowAccess::ViewOnly);
        assert!(notice.viewers[0].is_admin);

        // Toggle shadow to SharedInput at runtime
        admin.set_shadow_access(ShadowAccess::SharedInput).unwrap();
        assert!(admin.allows_input());
        assert_eq!(
            primary.hub.assist_for(primary.shadow_id()).viewers[0].access,
            ShadowAccess::SharedInput
        );

        // Primary disconnects while admin is still viewing -> owner can reclaim Primary!
        drop(primary);
        assert!(r.get(s.id).unwrap().busy);
        let reclaimed = r.attach(s.id).unwrap();
        assert_eq!(reclaimed.hub.total_viewers(), 2);

        drop(admin);
        assert!(reclaimed.hub.assist_for(None).viewers.is_empty());
        assert_eq!(reclaimed.hub.total_viewers(), 1);

        // Force-terminate cancels active primary and shadow viewers immediately
        let admin2 = r
            .attach_shadow(s.id, ShadowAccess::ViewOnly, "admin_li".into(), true)
            .unwrap();
        assert!(*reclaimed.active.borrow());
        assert!(*admin2.active.borrow());
        r.terminate(s.id, reclaimed.info.epoch).unwrap();
        assert!(!*reclaimed.active.borrow());
        assert!(!*admin2.active.borrow());
    }

    #[test]
    fn create_with_profile_and_real_home_profile_cleanup_preserve_symlink_targets() {
        let r = Registry::default();
        let sz = Size { w: 800, h: 600 };
        let auto_info = r
            .create_with_profile("auto-ok".into(), sz, None, Some("auto"))
            .unwrap();
        r.terminate(auto_info.id, 0).unwrap();
        assert_eq!(
            r.create_with_profile("nonlive-prof".into(), sz, None, Some("xterm")),
            Err(Denial::Unavailable)
        );

        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).unwrap();
        let hex: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
        let base = std::env::temp_dir().join(format!("xb-sess-cleanup-{hex}"));
        let real_app = base.join("real-home/.config/my-app");
        let session_dir = base.join("profiles/0123456789abcdef0123456789abcdef");
        fs::create_dir_all(&real_app).unwrap();
        fs::write(real_app.join("precious.conf"), "keep=1\n").unwrap();
        fs::create_dir_all(session_dir.join(".config")).unwrap();
        std::os::unix::fs::symlink(&real_app, session_dir.join(".config/my-app")).unwrap();

        let mut cleanup = crate::display::ProfileCleanup::empty();
        cleanup.attach(session_dir.clone());
        drop(cleanup);
        assert!(!session_dir.exists());
        assert_eq!(
            fs::read_to_string(real_app.join("precious.conf")).unwrap(),
            "keep=1\n"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn mirror_hub_shares_arc_snapshot_and_extracts_dirty_subrect_only() {
        let size = Size { w: 1920, h: 1080 };
        let full_bytes = size.pixels().unwrap() * 4;
        let mut desk = Desktop::new(1).unwrap();
        let mut bg = vec![0u8; full_bytes];
        for px in bg.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&0xff10_2030_u32.to_le_bytes());
        }
        let init_frame = Frame {
            stamp: Stamp { epoch: 1, frame: 1 },
            base: 0,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: bg,
            }],
        };
        desk.apply(&init_frame).unwrap();

        let mut state = MirrorState {
            active: true,
            desktop: Some(desk),
            sequence: 1,
            size,
            ..MirrorState::default()
        };
        state.record_snapshot(size.full(), true);
        let snap1 = state.snapshot.clone().unwrap();
        assert_eq!(snap1.size(), size);
        // Second viewer reading the same generation gets the exact same Arc<TileGrid>.
        let snap1_co = state.snapshot.clone().unwrap();
        assert!(Arc::ptr_eq(&snap1, &snap1_co));
        let (cols, rows) = snap1.grid_dims();
        assert_eq!((cols, rows), (8, 5));

        // Apply a small 16x16 dirty patch strictly inside tile (0, 0).
        let small = Rect {
            x: 100,
            y: 200,
            size: Size { w: 16, h: 16 },
        };
        let patch_frame = Frame {
            stamp: Stamp { epoch: 1, frame: 2 },
            base: 1,
            size,
            ops: vec![Op::Fill {
                dst: ROOT,
                rect: small,
                rgb: 0x00ff_00aa,
            }],
        };
        let dirty = dirty_bounds_for_frame(&patch_frame);
        assert_eq!(dirty, small);
        state.desktop.as_mut().unwrap().apply(&patch_frame).unwrap();
        state.sequence = 2;
        state.record_snapshot(dirty, false);

        let snap2 = state.snapshot.clone().unwrap();
        // Modified tile (0, 0) got a new Arc allocation; all other tiles share pointers!
        assert!(!Arc::ptr_eq(
            snap1.tile(0, 0).unwrap(),
            snap2.tile(0, 0).unwrap()
        ));
        for ty in 0..rows {
            for tx in 0..cols {
                if (tx, ty) != (0, 0) {
                    assert!(
                        Arc::ptr_eq(snap1.tile(tx, ty).unwrap(), snap2.tile(tx, ty).unwrap()),
                        "unchanged tile ({tx}, {ty}) should share Arc"
                    );
                }
            }
        }

        let viewer_dirty = state.dirty_rect_since(1);
        assert_eq!(viewer_dirty, small);
        let sub = snap2.extract_subrect(viewer_dirty);
        // Must extract ONLY 16*16*4 = 1024 bytes, NOT the 8 MiB full-screen buffer!
        assert_eq!(sub.len(), 16 * 16 * 4);
        assert!(sub.len() < full_bytes / 1000);
        // Check pixel value matches 0xff_ff_00_aa (alpha forced to 0xff by Desktop::fill).
        assert_eq!(&sub[..4], &0xffff_00aa_u32.to_le_bytes());
    }

    fn make_pattern(size: Size, seed: u8) -> Vec<u8> {
        let mut buf = vec![0u8; size.w as usize * size.h as usize * 4];
        for y in 0..size.h as usize {
            for x in 0..size.w as usize {
                let off = (y * size.w as usize + x) * 4;
                buf[off] = seed.wrapping_add((x * 3) as u8);
                buf[off + 1] = seed.wrapping_mul(5).wrapping_add((y * 7) as u8);
                buf[off + 2] = (x ^ y) as u8;
                buf[off + 3] = 0xff;
            }
        }
        buf
    }

    fn reference_subrect(full_bgra: &[u8], full_size: Size, rect: Rect) -> Vec<u8> {
        let row_bytes = rect.size.w as usize * 4;
        let stride = full_size.w as usize * 4;
        let mut out = Vec::with_capacity(row_bytes * rect.size.h as usize);
        let x_off = rect.x as usize * 4;
        for row in 0..rect.size.h as usize {
            let start = (rect.y as usize + row) * stride + x_off;
            out.extend_from_slice(&full_bgra[start..start + row_bytes]);
        }
        out
    }

    #[test]
    fn tile_grid_cow_edge_tiles_resize_and_exact_subrect_reads() {
        // Arbitrary non-multiple dimensions covering interior and partial edge tiles.
        let size = Size { w: 515, h: 300 };
        let mut full = make_pattern(size, 11);
        let mut grid = Arc::new(TileGrid::from_full(size, &full));
        assert_eq!(grid.grid_dims(), (3, 2));
        assert_eq!(
            grid.tile_rect(0, 0),
            Some(Rect {
                x: 0,
                y: 0,
                size: Size { w: 256, h: 256 }
            })
        );
        assert_eq!(
            grid.tile_rect(2, 0),
            Some(Rect {
                x: 512,
                y: 0,
                size: Size { w: 3, h: 256 }
            })
        );
        assert_eq!(
            grid.tile_rect(0, 1),
            Some(Rect {
                x: 0,
                y: 256,
                size: Size { w: 256, h: 44 }
            })
        );
        assert_eq!(
            grid.tile_rect(2, 1),
            Some(Rect {
                x: 512,
                y: 256,
                size: Size { w: 3, h: 44 }
            })
        );
        assert_eq!(grid.tile(2, 1).unwrap().len(), 3 * 44 * 4);
        assert_eq!(grid.tile(3, 0), None);
        assert_eq!(grid.extract_subrect(size.full()), full);

        // Cross-boundary dirty update spanning (0, 0), (1, 0), (0, 1), (1, 1) while leaving col 2 untouched.
        let snap1 = Arc::clone(&grid);
        let dirty = Rect {
            x: 250,
            y: 250,
            size: Size { w: 12, h: 12 },
        };
        for y in 250..262 {
            for x in 250..262 {
                let off = (y * size.w as usize + x) * 4;
                full[off..off + 4].copy_from_slice(&0xffaa_bbcc_u32.to_le_bytes());
            }
        }
        Arc::make_mut(&mut grid).update_dirty_rects(size, &full, &[dirty]);
        for ty in 0..2 {
            for tx in 0..2 {
                assert!(
                    !Arc::ptr_eq(snap1.tile(tx, ty).unwrap(), grid.tile(tx, ty).unwrap()),
                    "touched tile ({tx}, {ty}) should get new Arc"
                );
            }
            assert!(
                Arc::ptr_eq(snap1.tile(2, ty).unwrap(), grid.tile(2, ty).unwrap()),
                "untouched edge tile (2, {ty}) should share Arc"
            );
        }
        // Snapshot 1 must remain completely unmodified by CoW update.
        assert_ne!(snap1.extract_subrect(dirty), grid.extract_subrect(dirty));

        // Verify byte-exact subrect reads across interior, boundary, and edge tiles.
        for rect in [
            dirty,
            Rect {
                x: 200,
                y: 100,
                size: Size { w: 315, h: 200 },
            },
            Rect {
                x: 511,
                y: 255,
                size: Size { w: 4, h: 45 },
            },
            Rect {
                x: 0,
                y: 0,
                size: Size { w: 1, h: 1 },
            },
            size.full(),
        ] {
            assert_eq!(
                grid.extract_subrect(rect),
                reference_subrect(&full, size, rect)
            );
        }

        // Disjoint multi-rect dirty update leaves middle tiles untouched.
        let snap2 = Arc::clone(&grid);
        let d_a = Rect {
            x: 1,
            y: 1,
            size: Size { w: 2, h: 2 },
        };
        let d_b = Rect {
            x: 513,
            y: 298,
            size: Size { w: 2, h: 2 },
        };
        for r in [d_a, d_b] {
            for y in r.y as usize..(r.y as usize + r.size.h as usize) {
                for x in r.x as usize..(r.x as usize + r.size.w as usize) {
                    let off = (y * size.w as usize + x) * 4;
                    full[off..off + 4].copy_from_slice(&0xff11_2233_u32.to_le_bytes());
                }
            }
        }
        Arc::make_mut(&mut grid).update_dirty_rects(size, &full, &[d_a, d_b]);
        assert!(!Arc::ptr_eq(
            snap2.tile(0, 0).unwrap(),
            grid.tile(0, 0).unwrap()
        ));
        assert!(!Arc::ptr_eq(
            snap2.tile(2, 1).unwrap(),
            grid.tile(2, 1).unwrap()
        ));
        for &(tx, ty) in &[(1, 0), (2, 0), (0, 1), (1, 1)] {
            assert!(Arc::ptr_eq(
                snap2.tile(tx, ty).unwrap(),
                grid.tile(tx, ty).unwrap()
            ));
        }
        assert_eq!(grid.extract_subrect(size.full()), full);

        // Resize replaces tile layout cleanly and keeps prior snapshot valid.
        let resized = Size { w: 260, h: 520 };
        let resized_full = make_pattern(resized, 99);
        Arc::make_mut(&mut grid).update_dirty_rects(resized, &resized_full, &[d_a]);
        assert_eq!(grid.size(), resized);
        assert_eq!(grid.grid_dims(), (2, 3));
        assert_eq!(grid.extract_subrect(resized.full()), resized_full);
        assert_eq!(snap2.size(), size);
    }

    #[test]
    fn mirror_state_snapshots_composited_layers_and_updates_on_move() {
        use xb_protocol::{Handle, LayerPlacement};

        let size = Size { w: 300, h: 300 };
        let mut desk = Desktop::new(1).unwrap();
        let bg = vec![0x20u8; size.pixels().unwrap() * 4];
        let mut bg_opaque = bg;
        for px in bg_opaque.as_chunks_mut::<4>().0 {
            px[3] = 0xff;
        }
        desk.apply(&Frame {
            stamp: Stamp { epoch: 1, frame: 1 },
            base: 0,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: bg_opaque,
            }],
        })
        .unwrap();
        let _ = desk.take_dirty_rects();

        let mut state = MirrorState {
            active: true,
            desktop: Some(desk),
            sequence: 1,
            size,
            ..MirrorState::default()
        };
        state.record_snapshot(size.full(), true);

        let layer = Handle {
            id: 1,
            generation: 2,
        };
        let f2 = Frame {
            stamp: Stamp { epoch: 1, frame: 2 },
            base: 1,
            size,
            ops: vec![
                Op::CreateLayer {
                    layer,
                    size: Size { w: 16, h: 16 },
                    opaque: false,
                },
                Op::UpdateLayer {
                    layer,
                    rect: Size { w: 16, h: 16 }.full(),
                    // Premultiplied 50% alpha bright blue over rgb(0x20,0x20,0x20):
                    // b = 0x80 + mul_un8(0x20, 0x7f) = 0x90, g=r=0x10, a=0xff.
                    data: [0x80u8, 0x00, 0x00, 0x80].repeat(16 * 16),
                },
                Op::SetScene(vec![LayerPlacement {
                    layer,
                    x: 10,
                    y: 10,
                    clip: Vec::new(),
                    opacity: 255,
                }]),
            ],
        };
        let dirty2 = {
            let d = state.desktop.as_mut().unwrap();
            d.apply(&f2).unwrap();
            d.take_dirty_rects()
        };
        let bounds2 = dirty2.iter().copied().reduce(union_rect).unwrap();
        state.record_snapshot_rects(&dirty2, bounds2, false);
        let snap2 = state.snapshot.clone().unwrap();
        let px_at_12 = snap2.extract_subrect(Rect {
            x: 12,
            y: 12,
            size: Size { w: 1, h: 1 },
        });
        assert_eq!(px_at_12, vec![0x90, 0x10, 0x10, 0xff]);
        // Raw ROOT remains untouched behind the composited layer.
        let (_, raw_root) = state.desktop.as_ref().unwrap().image().unwrap();
        let root_off = (12 * size.w as usize + 12) * 4;
        assert_eq!(&raw_root[root_off..root_off + 4], &[0x20, 0x20, 0x20, 0xff]);

        // Move layer to (260, 10) -> (12, 12) returns to ROOT background, (262, 12) gets blended!
        let f3 = Frame {
            stamp: Stamp { epoch: 1, frame: 3 },
            base: 2,
            size,
            ops: vec![Op::SetScene(vec![LayerPlacement {
                layer,
                x: 260,
                y: 10,
                clip: Vec::new(),
                opacity: 255,
            }])],
        };
        let dirty3 = {
            let d = state.desktop.as_mut().unwrap();
            d.apply(&f3).unwrap();
            d.take_dirty_rects()
        };
        let bounds3 = dirty3.iter().copied().reduce(union_rect).unwrap();
        state.record_snapshot_rects(&dirty3, bounds3, false);
        let snap3 = state.snapshot.clone().unwrap();
        assert_eq!(
            snap3.extract_subrect(Rect {
                x: 12,
                y: 12,
                size: Size { w: 1, h: 1 },
            }),
            vec![0x20, 0x20, 0x20, 0xff]
        );
        assert_eq!(
            snap3.extract_subrect(Rect {
                x: 262,
                y: 12,
                size: Size { w: 1, h: 1 },
            }),
            vec![0x90, 0x10, 0x10, 0xff]
        );
    }
}
