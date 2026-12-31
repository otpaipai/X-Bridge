//! Translate the private X server slot into portable drawing operations.
#![forbid(unsafe_code)]
use xb_protocol::*;
pub mod alpha;
pub mod composite;
pub mod layers;
pub mod masks;
pub mod metrics;
pub mod scene;

pub const HEADER_SIZE: usize = 128;
pub const OP_SIZE: usize = 48;
pub const IMAGE_OFFSET: usize = HEADER_SIZE + OP_SIZE * MAX_OPS;
pub const RESET: u32 = 1;
pub const OVERFLOW: u32 = 2;
pub const BUSY: u32 = 4;
pub const FORCED: u32 = 8;
pub const PIXELS: u32 = 16;
pub const UNPROVEN: u32 = 32;

#[derive(Debug)]
pub struct Capture {
    pub coverage: metrics::Coverage,
    pub metrics: Option<metrics::Metrics>,
    pub flags: u32,
    pub dirty: usize,
    pub read: usize,
    pub moved: usize,
    /// Distinct validated CopyWindow groups, irrespective of clipping.
    pub move_groups: usize,
    pub frame: Frame,
    pub scene: Option<scene::Scene>,
    pub redirected_subtrees: u32,
    pub stopped_after: u32,
    pub alpha_glyphs: Vec<alpha::AlphaGlyphDef>,
    pub alpha_runs: Vec<alpha::AlphaGlyphRun>,
    pub layers: Option<composite::LayerFrame>,
    pub layer_flags: u32,
}

/// The caller needs the original unmodified capture for exact overflow
/// recovery. No dictionary changes are committed on this path.
pub enum BoundedFrame {
    Ready(Frame, Option<scene::Scene>),
    Overflow(Box<Capture>),
}

impl Capture {
    /// The live source must never include pixels or drawing colors addressed
    /// to hidden resources. A replica can only be populated by local copies
    /// of data already available to the client. Raw XIDs stay on the host.
    pub fn validate_live(&self, pixmaps: bool, raster: bool, masks: bool) -> Result<()> {
        if !self.alpha_glyphs.is_empty() || !self.alpha_runs.is_empty() || self.layers.is_some() {
            return Err(Error::Unsupported);
        }
        let layers = self.scene.is_some() || self.stopped_after != 0;
        let replica = |h: Handle| pixmaps && layers::replica(h, layers);
        let valid = |h| h == ROOT || replica(h);
        if !self.frame.ops.iter().all(|op| match *op {
            Op::Fill { dst, .. } | Op::Patch { dst, .. } => dst == ROOT,
            Op::Logic { dst, .. } | Op::Line { dst, .. } => raster && dst == ROOT,
            // The optional motion planner runs only after capture.
            Op::Scroll(_) | Op::CopyLayer { .. } => false,
            Op::DefineMask(_) => masks,
            Op::Mask { dst, .. } => masks && dst == ROOT,
            Op::Copy { dst, src, .. } => valid(src) && valid(dst),
            Op::Create { dst, .. } | Op::Drop(dst) => replica(dst),
            Op::DefineAlphaGlyph(_)
            | Op::GlyphRun { .. }
            | Op::CreateLayer { .. }
            | Op::UpdateLayer { .. }
            | Op::DropLayer(_)
            | Op::SetScene(_)
            | Op::InteractiveMove(_)
            | Op::PreviewPatch { .. } => false,
        }) {
            return Err(Error::Unsupported);
        }
        Ok(())
    }

    /// Validate Phase-2 `XBA1` alpha glyphs/runs and `XBL1` Composite layers
    /// against `xb_protocol` limits before translating into ops `12..=17`.
    pub fn validate_phase2(&self, alpha: bool, layers: bool) -> Result<()> {
        use std::collections::{BTreeMap, BTreeSet};

        let has_alpha = !self.alpha_glyphs.is_empty() || !self.alpha_runs.is_empty();
        let has_layers = self.layers.is_some();
        if (!alpha && has_alpha) || (!layers && has_layers) {
            return Err(Error::Unsupported);
        }
        if (self.layer_flags & !(composite::LAYER_FLAG_FALLBACK | composite::LAYER_FLAG_ACTIVE))
            != 0
            || self.layer_flags == (composite::LAYER_FLAG_FALLBACK | composite::LAYER_FLAG_ACTIVE)
        {
            return Err(Error::Unsupported);
        }
        if self.flags & PIXELS != 0 && (has_alpha || has_layers) {
            return Err(Error::Unsupported);
        }
        if self.flags & RESET != 0 && has_alpha {
            return Err(Error::Unsupported);
        }
        if (self.layer_flags == composite::LAYER_FLAG_ACTIVE) != has_layers {
            return Err(Error::Unsupported);
        }
        let root_size = self.frame.size;
        root_size.pixels()?;

        if let Some(lf) = &self.layers {
            if lf.drops.len() > composite::MAX_LAYER_DROPS
                || lf.defs.len() > MAX_LAYERS
                || lf.scene.len() > MAX_LAYERS
                || lf.patches.len() > MAX_OPS
            {
                return Err(Error::Limit);
            }
            let mut dropped = BTreeSet::new();
            for d in &lf.drops {
                composite::check_layer_handle(d.layer)?;
                if !dropped.insert((d.layer.id, d.layer.generation)) {
                    return Err(Error::Generation);
                }
            }
            let mut def_map: BTreeMap<u32, composite::LayerDef> = BTreeMap::new();
            let mut def_bytes = 0usize;
            for def in &lf.defs {
                composite::check_layer_handle(def.layer)?;
                if dropped.contains(&(def.layer.id, def.layer.generation)) {
                    return Err(Error::Generation);
                }
                let pixels = def.size.pixels()?;
                if pixels > MAX_PIXELS {
                    return Err(Error::Limit);
                }
                let alloc = pixels.checked_mul(4).ok_or(Error::Limit)?;
                def_bytes = def_bytes.checked_add(alloc).ok_or(Error::Limit)?;
                if def_bytes > MAX_CAPTURE_RESOURCES {
                    return Err(Error::Limit);
                }
                if def_map.insert(def.layer.id, *def).is_some() {
                    return Err(Error::Generation);
                }
            }
            let mut scene_map: BTreeMap<u32, (Handle, Size, bool)> = BTreeMap::new();
            let mut scene_bytes = 0usize;
            let mut total_clips = 0usize;
            for p in &lf.scene {
                composite::check_layer_handle(p.layer)?;
                if dropped.contains(&(p.layer.id, p.layer.generation)) {
                    return Err(Error::Generation);
                }
                let pixels = p.size.pixels()?;
                if pixels > MAX_PIXELS {
                    return Err(Error::Limit);
                }
                if let Some(def) = def_map.get(&p.layer.id)
                    && (def.layer != p.layer || def.size != p.size || def.opaque != p.opaque)
                {
                    return Err(Error::Sequence);
                }
                let alloc = pixels.checked_mul(4).ok_or(Error::Limit)?;
                scene_bytes = scene_bytes.checked_add(alloc).ok_or(Error::Limit)?;
                if scene_bytes > MAX_CAPTURE_RESOURCES {
                    return Err(Error::Limit);
                }
                if p.clip.is_empty() {
                    return Err(Error::Bounds);
                }
                if p.clip.len() > MAX_SCENE_CLIPS {
                    return Err(Error::Limit);
                }
                total_clips = total_clips.checked_add(p.clip.len()).ok_or(Error::Limit)?;
                if total_clips > composite::MAX_TOTAL_LAYER_CLIPS {
                    return Err(Error::Limit);
                }
                for clip in &p.clip {
                    clip.checked(root_size)?;
                }
                if scene_map
                    .insert(p.layer.id, (p.layer, p.size, p.opaque))
                    .is_some()
                {
                    return Err(Error::Generation);
                }
            }
            for def in &lf.defs {
                if !scene_map.contains_key(&def.layer.id) {
                    return Err(Error::Sequence);
                }
            }
            for patch in &lf.patches {
                composite::check_layer_handle(patch.layer)?;
                let Some(&(live_handle, layer_size, opaque)) = scene_map.get(&patch.layer.id)
                else {
                    return Err(Error::Missing);
                };
                if live_handle != patch.layer {
                    return Err(Error::Generation);
                }
                let pixels = patch.rect.checked(layer_size)?;
                let expected = pixels.checked_mul(4).ok_or(Error::Limit)?;
                if patch.bgra.len() != expected {
                    return Err(Error::Length);
                }
                if opaque && !is_opaque(patch.bgra.as_chunks::<4>().0) {
                    return Err(Error::Pixels);
                }
            }
        }

        if has_alpha {
            if self.alpha_glyphs.len() > MAX_ALPHA_GLYPHS || self.alpha_runs.len() > MAX_OPS {
                return Err(Error::Limit);
            }
            if !self.alpha_glyphs.is_empty() && self.alpha_runs.is_empty() {
                return Err(Error::Sequence);
            }
            for (i, def) in self.alpha_glyphs.iter().enumerate() {
                if usize::from(def.index) != i {
                    return Err(Error::Bounds);
                }
                def.check()?;
            }
            let mut prev_after = 0usize;
            for run in &self.alpha_runs {
                if run.after_op < prev_after || run.after_op > self.frame.ops.len() {
                    return Err(Error::Sequence);
                }
                prev_after = run.after_op;
                if run.fg > 0xffffff {
                    return Err(Error::Pixels);
                }
                if run.glyphs.is_empty() {
                    return Err(Error::Length);
                }
                if run.glyphs.len() > MAX_GLYPH_RUN {
                    return Err(Error::Limit);
                }
                let target_size = if run.dst == ROOT {
                    root_size
                } else if let Some((lsize, _)) =
                    self.layers.as_ref().and_then(|lf| lf.find(run.dst))
                {
                    lsize
                } else {
                    return Err(Error::Missing);
                };
                run.clip.checked(target_size)?;
                for g in &run.glyphs {
                    if usize::from(g.index) >= self.alpha_glyphs.len() {
                        return Err(Error::Missing);
                    }
                }
            }
        }
        Ok(())
    }

    /// Map an `XBL1` slot layer handle (`id` in `1..=16`) onto the disjoint
    /// wire layer ID namespace (`LAYER_ID_BASE..`).
    pub fn map_layer_handle(layer: Handle) -> Result<Handle> {
        composite::check_layer_handle(layer)?;
        let id = LAYER_ID_BASE
            .checked_add(layer.id - 1)
            .ok_or(Error::Bounds)?;
        Ok(Handle {
            id,
            generation: layer.generation,
        })
    }

    /// Conservative exact upper bound on the expanded uncompressed protocol
    /// body bytes this capture will produce against `alpha_dict`, without
    /// mutating `alpha_dict`.
    pub fn estimate_protocol_body_bytes(
        &self,
        alpha_dict: &alpha::AlphaGlyphDict,
    ) -> Result<usize> {
        use std::collections::BTreeSet;

        let mut total = estimate_frame_body_bytes(&self.frame)?;
        if !self.alpha_glyphs.is_empty() {
            let mut seen_new: BTreeSet<(u8, u8, bool, &[u8])> = BTreeSet::new();
            for def in &self.alpha_glyphs {
                def.check()?;
                if alpha_dict
                    .lookup_subpixel(def.width, def.height, def.subpixel, &def.alpha)
                    .is_some()
                {
                    continue;
                }
                if seen_new.insert((def.width, def.height, def.subpixel, def.alpha.as_slice())) {
                    let entry = 16usize.checked_add(def.alpha.len()).ok_or(Error::Limit)?;
                    total = total.checked_add(entry).ok_or(Error::Limit)?;
                }
            }
        }
        for run in &self.alpha_runs {
            if run.glyphs.is_empty() {
                return Err(Error::Length);
            }
            if run.glyphs.len() > MAX_GLYPH_RUN {
                return Err(Error::Limit);
            }
            let entry = 26usize
                .checked_add(run.glyphs.len().checked_mul(6).ok_or(Error::Limit)?)
                .ok_or(Error::Limit)?;
            total = total.checked_add(entry).ok_or(Error::Limit)?;
        }
        if let Some(lf) = &self.layers {
            let drop_bytes = lf.drops.len().checked_mul(12).ok_or(Error::Limit)?;
            let def_bytes = lf.defs.len().checked_mul(17).ok_or(Error::Limit)?;
            total = total
                .checked_add(drop_bytes)
                .and_then(|n| n.checked_add(def_bytes))
                .ok_or(Error::Limit)?;
            for patch in &lf.patches {
                let bytes = patch
                    .rect
                    .size
                    .pixels()?
                    .checked_mul(4)
                    .ok_or(Error::Limit)?;
                if patch.bgra.len() != bytes {
                    return Err(Error::Length);
                }
                let entry = 24usize.checked_add(bytes).ok_or(Error::Limit)?;
                total = total.checked_add(entry).ok_or(Error::Limit)?;
            }
            if lf.scene.len() > MAX_LAYERS {
                return Err(Error::Limit);
            }
            let mut scene_bytes = 14usize;
            for p in &lf.scene {
                if p.clip.is_empty() {
                    return Err(Error::Bounds);
                }
                if p.clip.len() > MAX_SCENE_CLIPS {
                    return Err(Error::Limit);
                }
                let entry = 15usize
                    .checked_add(p.clip.len().checked_mul(8).ok_or(Error::Limit)?)
                    .ok_or(Error::Limit)?;
                scene_bytes = scene_bytes.checked_add(entry).ok_or(Error::Limit)?;
            }
            total = total.checked_add(scene_bytes).ok_or(Error::Limit)?;
        }
        Ok(total)
    }

    /// Translate captured `frame.ops`, `XBA1` alpha glyphs/runs, and `XBL1`
    /// Composite layers into validated `xb_protocol::Op` (`12..=17`).
    ///
    /// Ordering:
    /// 1. `DropLayer` (frees reused `XBL1` slots before creates).
    /// 2. Newly inserted `DefineAlphaGlyph` entries mapped into `alpha_dict`.
    /// 3. `CreateLayer` (sorted by generation, mapped onto `LAYER_ID_BASE..`)
    ///    interleaved with `frame.ops` and `GlyphRun` so every `Create` and
    ///    `CreateLayer` executes in strictly ascending global `generation` order.
    /// 4. `UpdateLayer` patches (post-glyph `GetImage` truth if a rect overlapped).
    /// 5. `SetScene` preserving original bottom-to-top Z-order.
    pub fn into_protocol_ops(self, alpha_dict: &mut alpha::AlphaGlyphDict) -> Result<Vec<Op>> {
        self.into_protocol_frame(alpha_dict).map(|f| f.ops)
    }

    /// Consume this `Capture` and return a protocol [`Frame`] containing ops `12..=17`
    /// for any parsed `XBA1` / `XBL1` sections. Leaves `alpha_dict` unchanged on error.
    pub fn into_protocol_frame(self, alpha_dict: &mut alpha::AlphaGlyphDict) -> Result<Frame> {
        if self.alpha_glyphs.is_empty() && self.alpha_runs.is_empty() && self.layers.is_none() {
            return Ok(self.frame);
        }
        self.validate_phase2(true, true)?;
        self.convert_validated(alpha_dict)
    }

    /// Validate, preflight and translate without scanning every opaque layer
    /// twice. Validation must precede the size check, including on overflow.
    pub fn into_bounded_frame(
        mut self,
        alpha_dict: &mut alpha::AlphaGlyphDict,
        alpha_enabled: bool,
        layers_enabled: bool,
        max_body: usize,
    ) -> Result<BoundedFrame> {
        self.validate_phase2(alpha_enabled, layers_enabled)?;
        match self.estimate_protocol_body_bytes(alpha_dict) {
            Ok(bytes) if bytes <= max_body.min(MAX_BODY) => {}
            Ok(_) | Err(Error::Limit) => return Ok(BoundedFrame::Overflow(Box::new(self))),
            Err(e) => return Err(e),
        }
        let scene = self.scene.take();
        Ok(BoundedFrame::Ready(
            self.convert_validated(alpha_dict)?,
            scene,
        ))
    }

    fn convert_validated(self, alpha_dict: &mut alpha::AlphaGlyphDict) -> Result<Frame> {
        let Self {
            frame,
            alpha_glyphs,
            alpha_runs,
            layers,
            ..
        } = self;
        let Frame {
            stamp,
            base,
            size,
            ops: base_ops,
        } = frame;

        let mut op_cost = 0usize;
        for op in &base_ops {
            let c = match op {
                Op::Copy { rects, .. } => rects.len().max(1),
                _ => 1,
            };
            op_cost = op_cost.checked_add(c).ok_or(Error::Limit)?;
        }
        let layer_fixed = layers.as_ref().map_or(0usize, |lf| {
            lf.drops.len() + lf.defs.len() + lf.patches.len() + 1
        });
        let fixed_ops = op_cost
            .checked_add(alpha_runs.len())
            .and_then(|n| n.checked_add(layer_fixed))
            .ok_or(Error::Limit)?;
        let max_new_defs = MAX_OPS.checked_sub(fixed_ops).ok_or(Error::Limit)?;

        // Prepare and verify strictly monotonic Create/CreateLayer generation order
        // BEFORE mutating `alpha_dict` so any Error::Generation leaves it untouched.
        let mut drops = Vec::new();
        let mut pending_defs = Vec::new();
        let mut layer_tail = None;
        if let Some(lf) = layers {
            drops = lf
                .drops
                .into_iter()
                .map(|d| Self::map_layer_handle(d.layer))
                .collect::<Result<Vec<_>>>()?;
            pending_defs = lf
                .defs
                .into_iter()
                .map(|def| {
                    Ok(composite::LayerDef {
                        layer: Self::map_layer_handle(def.layer)?,
                        size: def.size,
                        opaque: def.opaque,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            pending_defs.sort_unstable_by_key(|def| def.layer.generation);
            for pair in pending_defs.windows(2) {
                if pair[0].layer.generation == pair[1].layer.generation {
                    return Err(Error::Generation);
                }
            }
            let patches = lf
                .patches
                .into_iter()
                .map(|p| {
                    Ok(composite::LayerPatch {
                        layer: Self::map_layer_handle(p.layer)?,
                        rect: p.rect,
                        bgra: p.bgra,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let scene = lf
                .scene
                .into_iter()
                .map(|p| {
                    Ok(LayerPlacement {
                        layer: Self::map_layer_handle(p.layer)?,
                        x: p.x,
                        y: p.y,
                        clip: p.clip,
                        opacity: p.opacity,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            layer_tail = Some((patches, scene));
        }

        // Dry-run creation interleaving order so `alpha_dict` stays unchanged on failure.
        {
            let mut next_def = 0usize;
            let mut max_gen = ROOT.generation;
            let mut run_idx = 0usize;
            for (idx, op) in base_ops.iter().enumerate() {
                while let Some(run) = alpha_runs.get(run_idx).filter(|r| r.after_op == idx) {
                    if run.dst != ROOT {
                        let mapped = Self::map_layer_handle(run.dst)?;
                        if let Some(pos) = pending_defs[next_def..]
                            .iter()
                            .position(|d| d.layer == mapped)
                        {
                            let end = next_def + pos + 1;
                            for def in &pending_defs[next_def..end] {
                                if def.layer.generation <= max_gen {
                                    return Err(Error::Generation);
                                }
                                max_gen = def.layer.generation;
                            }
                            next_def = end;
                        }
                    }
                    run_idx += 1;
                }
                if let Op::Create { dst, .. } = op {
                    while let Some(def) = pending_defs.get(next_def) {
                        if def.layer.generation == dst.generation {
                            return Err(Error::Generation);
                        }
                        if def.layer.generation > dst.generation {
                            break;
                        }
                        if def.layer.generation <= max_gen {
                            return Err(Error::Generation);
                        }
                        max_gen = def.layer.generation;
                        next_def += 1;
                    }
                    if dst.generation <= max_gen {
                        return Err(Error::Generation);
                    }
                    max_gen = dst.generation;
                }
            }
            for run in &alpha_runs[run_idx..] {
                if run.dst != ROOT {
                    let mapped = Self::map_layer_handle(run.dst)?;
                    if let Some(pos) = pending_defs[next_def..]
                        .iter()
                        .position(|d| d.layer == mapped)
                    {
                        let end = next_def + pos + 1;
                        for def in &pending_defs[next_def..end] {
                            if def.layer.generation <= max_gen {
                                return Err(Error::Generation);
                            }
                            max_gen = def.layer.generation;
                        }
                        next_def = end;
                    }
                }
            }
            for def in &pending_defs[next_def..] {
                if def.layer.generation <= max_gen {
                    return Err(Error::Generation);
                }
                max_gen = def.layer.generation;
            }
        }

        let (remap, new_defs) = if alpha_glyphs.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            alpha_dict.insert_frame(&alpha_glyphs, max_new_defs)?
        };

        let mut out =
            Vec::with_capacity(base_ops.len() + alpha_runs.len() + new_defs.len() + layer_fixed);
        // On a RESET frame (`base == 0`), keep the full-screen `ROOT` Patch at index 0
        // and append `CreateLayer` / `UpdateLayer` / `SetScene` immediately after it.
        if base == 0 {
            out.extend(base_ops);
            for def in pending_defs {
                out.push(Op::CreateLayer {
                    layer: def.layer,
                    size: def.size,
                    opaque: def.opaque,
                });
            }
            if let Some((patches, placements)) = layer_tail {
                for patch in patches {
                    out.push(Op::UpdateLayer {
                        layer: patch.layer,
                        rect: patch.rect,
                        data: patch.bgra,
                    });
                }
                out.push(Op::SetScene(placements));
            }
            return Ok(Frame {
                stamp,
                base,
                size,
                ops: out,
            });
        }
        for d in drops {
            out.push(Op::DropLayer(d));
        }
        for def in new_defs {
            out.push(Op::DefineAlphaGlyph(AlphaGlyph {
                index: def.index,
                width: def.width,
                height: def.height,
                subpixel: def.subpixel,
                alpha: def.alpha,
            }));
        }
        let mut next_def = 0usize;
        let emit_defs_for_run = |dst: Handle, next_def: &mut usize, out: &mut Vec<Op>| {
            if dst != ROOT
                && let Some(pos) = pending_defs[*next_def..]
                    .iter()
                    .position(|d| d.layer == dst)
            {
                let end = *next_def + pos + 1;
                for def in &pending_defs[*next_def..end] {
                    out.push(Op::CreateLayer {
                        layer: def.layer,
                        size: def.size,
                        opaque: def.opaque,
                    });
                }
                *next_def = end;
            }
        };
        let mut runs = alpha_runs.into_iter().peekable();
        for (idx, op) in base_ops.into_iter().enumerate() {
            while let Some(run) = runs.next_if(|r| r.after_op == idx) {
                let dst = if run.dst == ROOT {
                    ROOT
                } else {
                    Self::map_layer_handle(run.dst)?
                };
                emit_defs_for_run(dst, &mut next_def, &mut out);
                let glyphs = run
                    .glyphs
                    .into_iter()
                    .map(|g| GlyphPlacement {
                        index: remap[usize::from(g.index)],
                        x: g.x,
                        y: g.y,
                    })
                    .collect();
                out.push(Op::GlyphRun {
                    dst,
                    clip: run.clip,
                    fg: run.fg,
                    glyphs,
                });
            }
            if let Op::Create { dst, .. } = &op {
                while let Some(def) = pending_defs.get(next_def) {
                    if def.layer.generation > dst.generation {
                        break;
                    }
                    out.push(Op::CreateLayer {
                        layer: def.layer,
                        size: def.size,
                        opaque: def.opaque,
                    });
                    next_def += 1;
                }
            }
            out.push(op);
        }
        for run in runs {
            let dst = if run.dst == ROOT {
                ROOT
            } else {
                Self::map_layer_handle(run.dst)?
            };
            emit_defs_for_run(dst, &mut next_def, &mut out);
            let glyphs = run
                .glyphs
                .into_iter()
                .map(|g| GlyphPlacement {
                    index: remap[usize::from(g.index)],
                    x: g.x,
                    y: g.y,
                })
                .collect();
            out.push(Op::GlyphRun {
                dst,
                clip: run.clip,
                fg: run.fg,
                glyphs,
            });
        }
        for def in &pending_defs[next_def..] {
            out.push(Op::CreateLayer {
                layer: def.layer,
                size: def.size,
                opaque: def.opaque,
            });
        }
        if let Some((patches, placements)) = layer_tail {
            for patch in patches {
                out.push(Op::UpdateLayer {
                    layer: patch.layer,
                    rect: patch.rect,
                    data: patch.bgra,
                });
            }
            out.push(Op::SetScene(placements));
        }
        Ok(Frame {
            stamp,
            base,
            size,
            ops: out,
        })
    }
}

/// Host-only XBC1/XBG1 slots always store four 32-bit rectangle fields,
/// independent of XBR3's compact 8-byte wire rectangles. Fixed-size records
/// such as `Op::Drop` (kind 2) carry zeroed rectangle fields, so bounds checks
/// stay on the record kinds and scene fields that actually use geometry.
pub(crate) fn read_rect(r: &mut Reader<'_>) -> Result<Rect> {
    Ok(Rect {
        x: r.u32()? as i32,
        y: r.u32()? as i32,
        size: r.size()?,
    })
}

const MIN_POOL_BUF_BYTES: usize = 64 * 1024;
const MAX_POOL_BUF_BYTES: usize = 32 * 1024 * 1024;
const MAX_POOL_TOTAL_BYTES: usize = 32 * 1024 * 1024;

#[derive(Default)]
struct PoolInner {
    bufs: Vec<Vec<u8>>,
    total_bytes: usize,
}

/// Bounded per-session buffer pool for large capture pixel payloads.
/// Avoids repeated `mmap`/`munmap` page faults across frames while releasing
/// evicted allocations outside the mutex.
#[derive(Clone, Default)]
pub struct ImagePool(std::sync::Arc<std::sync::Mutex<PoolInner>>);

impl ImagePool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Take a pooled buffer of length `len` (preserving initialized high-water
    /// bytes so callers can `read_exact_at` or `copy_from_slice` without an
    /// intermediate `memset(0)`). Callers must completely overwrite `0..len`.
    pub fn take_initialized(&self, len: usize) -> Vec<u8> {
        let mut buf = if (MIN_POOL_BUF_BYTES..=MAX_POOL_BUF_BYTES).contains(&len) {
            let mut inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let best = inner
                .bufs
                .iter()
                .enumerate()
                .filter(|(_, b)| b.capacity() >= len)
                .min_by_key(|(_, b)| b.capacity())
                .map(|(idx, _)| idx);
            if let Some(idx) = best {
                let b = inner.bufs.swap_remove(idx);
                inner.total_bytes = inner.total_bytes.saturating_sub(b.capacity());
                b
            } else {
                vec![0u8; len]
            }
        } else {
            vec![0u8; len]
        };
        if buf.len() >= len {
            buf.truncate(len);
        } else {
            buf.resize(len, 0);
        }
        buf
    }

    /// Take a pooled buffer large enough for `src` (smallest-fit) or allocate
    /// a fresh one, then overwrite `0..src.len()` completely outside the lock.
    pub fn take_copy(&self, src: &[u8]) -> Vec<u8> {
        let mut buf = self.take_initialized(src.len());
        buf.copy_from_slice(src);
        buf
    }

    /// Return a buffer to the pool if its capacity fits the per-buffer and
    /// per-session caps. Preserves initialized high-water length for
    /// [`Self::take_initialized`] and drops evicted buffers after unlocking.
    pub fn recycle(&self, buf: Vec<u8>) {
        let cap = buf.capacity();
        if !(MIN_POOL_BUF_BYTES..=MAX_POOL_BUF_BYTES).contains(&cap) {
            return;
        }
        let mut to_drop = Vec::new();
        {
            let mut inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
            while inner.total_bytes.saturating_add(cap) > MAX_POOL_TOTAL_BYTES
                && !inner.bufs.is_empty()
            {
                let victim = inner
                    .bufs
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, b)| b.capacity())
                    .map(|(idx, _)| idx)
                    .unwrap();
                let evicted = inner.bufs.swap_remove(victim);
                inner.total_bytes = inner.total_bytes.saturating_sub(evicted.capacity());
                to_drop.push(evicted);
            }
            if inner.total_bytes.saturating_add(cap) <= MAX_POOL_TOTAL_BYTES {
                inner.total_bytes += cap;
                inner.bufs.push(buf);
            }
        }
        drop(to_drop);
    }

    /// Drain reusable image buffers out of a finished `Frame` after encoding.
    pub fn recycle_frame(&self, frame: &mut Frame) {
        for op in &mut frame.ops {
            let buf = match op {
                Op::Patch { bgra, .. } => std::mem::take(bgra),
                Op::UpdateLayer { data, .. } => std::mem::take(data),
                Op::PreviewPatch { data, .. } => std::mem::take(data),
                _ => continue,
            };
            self.recycle(buf);
        }
    }

    pub fn clear(&self) {
        let drained = {
            let mut inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
            inner.total_bytes = 0;
            std::mem::take(&mut inner.bufs)
        };
        drop(drained);
    }
}

/// A compact slot has no padding between the last record and first pixel.
pub fn parse(data: &[u8], epoch: u64) -> Result<Capture> {
    parse_with_pool(data, epoch, None)
}

/// Same as [`parse`], reusing large pixel buffers from `pool` when provided.
pub fn parse_with_pool(data: &[u8], epoch: u64, pool: Option<&ImagePool>) -> Result<Capture> {
    parse_inner(data, epoch, pool, None)
}

/// Parse a slot whose `XBL1` layer section is still in the backing file/memfd,
/// letting the caller `read_exact_at` patch pixels directly into pooled
/// high-water buffers without copying them through a staging buffer.
pub fn parse_prefix_and_layers<F>(
    prefix: &[u8],
    layers_len: usize,
    epoch: u64,
    pool: Option<&ImagePool>,
    mut read_layers_at: F,
) -> Result<Capture>
where
    F: FnMut(usize, &mut [u8]) -> Result<()>,
{
    parse_inner(prefix, epoch, pool, Some((layers_len, &mut read_layers_at)))
}

type LayerReader<'a> = &'a mut dyn FnMut(usize, &mut [u8]) -> Result<()>;

fn parse_inner(
    data: &[u8],
    epoch: u64,
    pool: Option<&ImagePool>,
    external_layers: Option<(usize, LayerReader<'_>)>,
) -> Result<Capture> {
    let mut r = Reader::new(data);
    let id = u64::from(r.u32()?);
    r.take(12)?;
    if r.take(4)? != b"XBC1" {
        return Err(Error::Unsupported);
    }
    let flags = r.u32()?;
    if flags & !63 != 0
        || (flags & (OVERFLOW | BUSY | FORCED | UNPROVEN) != 0 && flags & RESET == 0)
    {
        return Err(Error::Unsupported);
    }
    let size = r.size()?;
    let n = r.u32()? as usize;
    let read = r.u32()? as usize;
    let dirty = r.u32()? as usize;
    let pixels = size.pixels()?;
    if n > MAX_OPS || pixels > MAX_PIXELS || dirty > pixels || read > pixels * 4 {
        return Err(Error::Limit);
    }
    let coverage = metrics::Coverage::read(&mut r)?;
    let tag = r.u32()?;
    let tree_bytes = r.u32()? as usize;
    let nodes = r.u32()? as usize;
    let redirected_subtrees = r.u32()?;
    let stopped_after = r.u32()?;
    let mask_bytes = r.u32()? as usize;
    if mask_bytes > MAX_MASK_ROWS * 4 {
        return Err(Error::Limit);
    }
    let metrics_tag = r.u32()?;
    let metrics_bytes = r.u32()? as usize;
    let alpha_tag = r.u32()?;
    let alpha_bytes = r.u32()? as usize;
    let alpha_defs_hdr = r.u32()? as usize;
    let layers_tag = r.u32()?;
    let layers_bytes = r.u32()? as usize;
    let layer_count_hdr = r.u32()? as usize;
    let layer_flags = r.u32()?;
    let reserved_zero = r.u32()?;
    if reserved_zero != 0
        || (layer_flags & !(composite::LAYER_FLAG_FALLBACK | composite::LAYER_FLAG_ACTIVE)) != 0
        || (layer_flags == (composite::LAYER_FLAG_FALLBACK | composite::LAYER_FLAG_ACTIVE))
    {
        return Err(Error::Unsupported);
    }
    if alpha_bytes > alpha::MAX_ALPHA_GLYPH_BYTES
        || layers_bytes > composite::MAX_LAYER_SECTION_BYTES
    {
        return Err(Error::Limit);
    }
    let mut records = Reader::new(r.take(n * OP_SIZE)?);
    let mut payload = Reader::new(r.take(read)?);
    let scene = match (tag, tree_bytes, nodes) {
        (0, 0, 0) => None,
        (scene::MAGIC, 1..=scene::MAX_TREE, 1..=scene::MAX_NODES) => {
            Some(scene::Scene::parse(r.take(tree_bytes)?, nodes, size)?)
        }
        _ => return Err(Error::Unsupported),
    };
    let mut bitmaps = Reader::new(r.take(mask_bytes)?);
    let metrics = metrics::read(&mut r, metrics_tag, metrics_bytes)?;
    let (alpha_glyphs, raw_alpha_runs) = match (alpha_tag, alpha_bytes, alpha_defs_hdr) {
        (0, 0, 0) => (Vec::new(), Vec::new()),
        (alpha::TAG, 8..=alpha::MAX_ALPHA_GLYPH_BYTES, 1..=alpha::MAX_ALPHA_GLYPHS) => {
            if flags & (RESET | PIXELS) != 0 {
                return Err(Error::Unsupported);
            }
            alpha::parse_section(r.take(alpha_bytes)?, alpha_defs_hdr)?
        }
        _ => return Err(Error::Unsupported),
    };
    if let Some((ext_len, _)) = &external_layers
        && *ext_len != layers_bytes
    {
        return Err(Error::Length);
    }
    let layers = match (layers_tag, layers_bytes, layer_count_hdr, layer_flags) {
        (0, 0, 0, 0) | (0, 0, 0, composite::LAYER_FLAG_FALLBACK) => None,
        (
            composite::TAG,
            16..=composite::MAX_LAYER_SECTION_BYTES,
            0..=composite::MAX_COMPOSITE_LAYERS,
            composite::LAYER_FLAG_ACTIVE,
        ) => {
            if flags & PIXELS != 0 {
                return Err(Error::Unsupported);
            }
            Some(match external_layers {
                Some((_, read_at)) => {
                    composite::parse_section_at(layers_bytes, layer_count_hdr, size, pool, read_at)?
                }
                None => {
                    composite::parse_section(r.take(layers_bytes)?, layer_count_hdr, size, pool)?
                }
            })
        }
        _ => return Err(Error::Unsupported),
    };
    r.end()?;
    let mut ops = Vec::with_capacity(n);
    let mut alpha_runs = Vec::with_capacity(raw_alpha_runs.len());
    let mut raw_alpha_iter = raw_alpha_runs.into_iter();
    let mut masks = masks::Dictionary::default();
    let mut group = 0;
    let mut moved = 0;
    let mut move_groups = 0;
    let mut in_patches = false;
    let mut in_saves = false;
    for _ in 0..n {
        let kind = records.u32()?;
        let dst = records.handle()?;
        let src = records.handle()?;
        let rect = read_rect(&mut records)?;
        let sx = records.u32()? as i32;
        let sy = records.u32()? as i32;
        let arg = records.u32()?;
        if (in_patches && !matches!(kind, 6 | 7))
            || (in_saves && kind != 7)
            || (flags & PIXELS != 0 && kind != 6)
        {
            return Err(Error::Unsupported);
        }
        match kind {
            10 => {
                let Size { w, h } = rect.size;
                if dst != ROOT
                    || arg > 0xffffff
                    || sx != 0
                    || sy != 0
                    || src.id != 0
                    || src.generation != 0
                    || !(1..=32).contains(&w)
                    || !(1..=64).contains(&h)
                {
                    return Err(Error::Unsupported);
                }
                rect.checked(size)?;
                let rows = (0..h).map(|_| bitmaps.u32()).collect::<Result<_>>()?;
                masks.paint(&mut ops, Bitmap { width: w, rows }, rect, arg, None)?;
            }
            11 => {
                if flags & (RESET | PIXELS) != 0
                    || arg > 0xffffff
                    || sx != 0
                    || sy != 0
                    || src.id as usize != alpha_runs.len()
                {
                    return Err(Error::Unsupported);
                }
                let target_size = if dst == ROOT {
                    size
                } else if let Some((lsize, _)) = layers.as_ref().and_then(|lf| lf.find(dst)) {
                    lsize
                } else {
                    return Err(Error::Missing);
                };
                rect.checked(target_size)?;
                let glyphs = raw_alpha_iter.next().ok_or(Error::Sequence)?;
                if src.generation as usize != glyphs.len() {
                    return Err(Error::Length);
                }
                alpha_runs.push(alpha::AlphaGlyphRun {
                    after_op: ops.len(),
                    dst,
                    clip: rect,
                    fg: arg,
                    glyphs,
                });
            }
            1 => ops.push(Op::Create {
                dst,
                size: rect.size,
            }),
            2 => ops.push(Op::Drop(dst)),
            3 => ops.push(Op::Fill {
                dst,
                rect,
                rgb: arg,
            }),
            8 | 9 => {
                if dst != ROOT {
                    return Err(Error::Unsupported);
                }
                let logic = Logic {
                    and: src.id,
                    xor: src.generation,
                }
                .checked()?;
                if kind == 8 {
                    if arg != 0 || sx != 0 || sy != 0 {
                        return Err(Error::Unsupported);
                    }
                    rect.checked(size)?;
                    ops.push(Op::Logic { dst, rect, logic });
                } else {
                    let segment = Segment {
                        x: rect.x,
                        y: rect.y,
                        dx: sx,
                        dy: sy,
                        error: arg as i32,
                        count: rect.size.w,
                    };
                    if rect.size.h != 1
                        || rect.size.w == 0
                        || segment.points(size)?.len() != rect.size.w as usize
                    {
                        return Err(Error::Length);
                    }
                    ops.push(Op::Line {
                        dst,
                        segment,
                        logic,
                    });
                }
            }
            4 | 5 | 7 => {
                if kind == 7 {
                    if !in_patches
                        || src != ROOT
                        || dst.id == 0
                        || dst.generation < 2
                        || arg <= group
                    {
                        return Err(Error::Unsupported);
                    }
                    Rect {
                        x: sx,
                        y: sy,
                        size: rect.size,
                    }
                    .checked(size)?;
                    in_saves = true;
                }
                if kind == 5 {
                    moved += rect.checked(size)?;
                    move_groups += usize::from(arg > group);
                }
                let b = Blit { sx, sy, to: rect };
                if arg > group {
                    group = arg;
                    ops.push(Op::Copy {
                        src,
                        dst,
                        rects: vec![b],
                    });
                } else if let Some(Op::Copy {
                    src: s,
                    dst: d,
                    rects,
                }) = ops.last_mut()
                    && arg == group
                    && src == *s
                    && dst == *d
                {
                    rects.push(b);
                } else {
                    return Err(Error::Sequence);
                }
            }
            6 => {
                in_patches = true;
                if dst != ROOT {
                    return Err(Error::Unsupported);
                }
                let mut bgra = composite::take_bgra(pool, payload.take(rect.checked(size)? * 4)?);
                if !is_opaque(bgra.as_chunks::<4>().0) {
                    for p in bgra.as_chunks_mut::<4>().0 {
                        p[3] = 255;
                    }
                }
                ops.push(Op::Patch { dst, rect, bgra });
            }
            _ => return Err(Error::Unsupported),
        }
    }
    records.end()?;
    payload.end()?;
    bitmaps.end()?;
    if raw_alpha_iter.next().is_some() {
        return Err(Error::Sequence);
    }
    if ops.len() > MAX_OPS {
        return Err(Error::Limit);
    }
    if id == 0 || epoch == 0 || (id == 1 && flags & RESET == 0) {
        return Err(Error::Sequence);
    }
    if flags & RESET != 0
        && !matches!(&ops[..], [Op::Patch{dst:ROOT, rect, ..}] if *rect==size.full())
    {
        return Err(Error::Reset);
    }
    let base = if flags & RESET != 0 { 0 } else { id - 1 };
    Ok(Capture {
        coverage,
        metrics,
        redirected_subtrees,
        stopped_after,
        scene,
        alpha_glyphs,
        alpha_runs,
        layers,
        layer_flags,
        flags,
        read,
        dirty,
        moved,
        move_groups,
        frame: Frame {
            stamp: Stamp { epoch, frame: id },
            base,
            size,
            ops,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_pool_reuses_exact_allocation_and_enforces_budget() {
        let pool = ImagePool::new();
        let size = 128 * 1024;
        let a = vec![0x11u8; size];
        let mut frame = Frame {
            stamp: Stamp { epoch: 1, frame: 1 },
            base: 0,
            size: Size { w: 256, h: 128 },
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: Rect {
                    x: 0,
                    y: 0,
                    size: Size { w: 256, h: 128 },
                },
                bgra: pool.take_copy(&a),
            }],
        };
        let ptr_before = match &frame.ops[0] {
            Op::Patch { bgra, .. } => bgra.as_ptr(),
            _ => unreachable!(),
        };
        let cap_before = match &frame.ops[0] {
            Op::Patch { bgra, .. } => bgra.capacity(),
            _ => unreachable!(),
        };
        pool.recycle_frame(&mut frame);

        let b = vec![0x22u8; size];
        let reused = pool.take_copy(&b);
        assert_eq!(reused.as_ptr(), ptr_before);
        assert_eq!(reused.capacity(), cap_before);
        assert_eq!(reused, b);
        pool.recycle(reused);

        // Enforce 32 MiB total cap by evicting smallest buffers.
        let big = 20 * 1024 * 1024;
        pool.recycle(vec![0u8; big]);
        pool.recycle(vec![0u8; big]);
        {
            let inner = pool.0.lock().unwrap();
            assert!(inner.total_bytes <= MAX_POOL_TOTAL_BYTES);
            assert_eq!(inner.bufs.len(), 1);
        }

        // Oversized and tiny buffers are never pooled.
        pool.recycle(vec![0u8; 1024]);
        pool.recycle(vec![0u8; MAX_POOL_BUF_BYTES + 1]);
        {
            let inner = pool.0.lock().unwrap();
            assert_eq!(inner.bufs.len(), 1);
        }

        pool.clear();
        let inner = pool.0.lock().unwrap();
        assert_eq!(inner.total_bytes, 0);
        assert!(inner.bufs.is_empty());
    }

    #[test]
    fn truncated_layer_patch_rejects_before_taking_from_pool() {
        let pool = ImagePool::new();
        let warm = vec![0x5au8; 96 * 1024];
        let warm_ptr = warm.as_ptr();
        pool.recycle(warm);

        // XBL1 header: 0 drops, 0 defs, 1 patch, 1 scene item.
        let mut xbl = Vec::new();
        for w in [0u32, 0, 1, 1] {
            xbl.extend_from_slice(&w.to_le_bytes());
        }
        // Scene item: layer (1, 2), x=0, y=0, size=256x128, opacity=255, opaque=1, 1 clip.
        for w in [1u32, 2, 0, 0, 256, 128, 255, 1, 1, 0, 0, 256, 128] {
            xbl.extend_from_slice(&w.to_le_bytes());
        }
        // Patch header claims 256x96 (96 KiB), but zero pixel bytes follow.
        for w in [1u32, 2, 0, 0, 256, 96] {
            xbl.extend_from_slice(&w.to_le_bytes());
        }
        let err = composite::parse_section_at(
            xbl.len(),
            1,
            Size { w: 256, h: 128 },
            Some(&pool),
            |off, dst| {
                let end = off.checked_add(dst.len()).ok_or(Error::Length)?;
                dst.copy_from_slice(xbl.get(off..end).ok_or(Error::Length)?);
                Ok(())
            },
        );
        assert_eq!(err.unwrap_err(), Error::Length);
        // The 96 KiB pooled buffer must still be sitting untouched in the pool.
        let inner = pool.0.lock().unwrap();
        assert_eq!(inner.bufs.len(), 1);
        assert_eq!(inner.bufs[0].as_ptr(), warm_ptr);
    }

    #[test]
    fn parse_prefix_and_layers_rejects_nonzero_external_length_without_layers() {
        let mut prefix = vec![0u8; 128];
        // id=2, flags=0 empty incremental frame so word 30 (layer_flags) is tested cleanly.
        prefix[0..4].copy_from_slice(&2u32.to_le_bytes());
        prefix[16..20].copy_from_slice(b"XBC1");
        prefix[20..24].copy_from_slice(&0u32.to_le_bytes());
        prefix[24..28].copy_from_slice(&16u32.to_le_bytes());
        prefix[28..32].copy_from_slice(&16u32.to_le_bytes());
        for layer_flags in [0u32, composite::LAYER_FLAG_FALLBACK] {
            prefix[120..124].copy_from_slice(&layer_flags.to_le_bytes());
            let ok = parse_prefix_and_layers(&prefix, 0, 1, None, |_, _| Ok(())).unwrap();
            assert_eq!(ok.layer_flags, layer_flags);
            let err = parse_prefix_and_layers(&prefix, 16, 1, None, |_, _| Ok(()));
            assert_eq!(err.unwrap_err(), Error::Length);
        }
    }
}
