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

impl Capture {
    /// The live source must never include pixels or drawing colors addressed
    /// to hidden resources. A replica can only be populated by local copies
    /// of data already available to the client. Raw XIDs stay on the host.
    pub fn validate_live(&self, pixmaps: bool, raster: bool, masks: bool) -> Result<()> {
        let layers = self.scene.is_some() || self.stopped_after != 0;
        let replica = |h: Handle| pixmaps && layers::replica(h, layers);
        let valid = |h| h == ROOT || replica(h);
        if !self.frame.ops.iter().all(|op| match *op {
            Op::Fill { dst, .. } | Op::Patch { dst, .. } => dst == ROOT,
            Op::Logic { dst, .. } | Op::Line { dst, .. } => raster && dst == ROOT,
            // The optional motion planner runs only after capture.
            Op::Scroll(_) => false,
            Op::DefineMask(_) => masks,
            Op::Mask { dst, .. } => masks && dst == ROOT,
            Op::Copy { dst, src, .. } => valid(src) && valid(dst),
            Op::Create { dst, .. } | Op::Drop(dst) => replica(dst),
        }) {
            return Err(Error::Unsupported);
        }
        Ok(())
    }
}

/// Host-only XBC1/XBG1 slots always store four 32-bit rectangle fields,
/// independent of XBR2's compact 8-byte wire rectangles. Fixed-size records
/// such as `Op::Drop` (kind 2) carry zeroed rectangle fields, so bounds checks
/// stay on the record kinds and scene fields that actually use geometry.
pub(crate) fn read_rect(r: &mut Reader<'_>) -> Result<Rect> {
    Ok(Rect {
        x: r.u32()? as i32,
        y: r.u32()? as i32,
        size: r.size()?,
    })
}

/// A compact slot has no padding between the last record and first pixel.
pub fn parse(data: &[u8], epoch: u64) -> Result<Capture> {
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
    let layers = match (layers_tag, layers_bytes, layer_count_hdr, layer_flags) {
        (0, 0, 0, 0) | (0, 0, 0, composite::LAYER_FLAG_FALLBACK) => None,
        (
            composite::TAG,
            16..=composite::MAX_LAYER_SECTION_BYTES,
            0..=composite::MAX_COMPOSITE_LAYERS,
            composite::LAYER_FLAG_ACTIVE,
        ) => {
            if flags & (RESET | PIXELS) != 0 {
                return Err(Error::Unsupported);
            }
            Some(composite::parse_section(
                r.take(layers_bytes)?,
                layer_count_hdr,
                size,
            )?)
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
                let mut bgra = payload.take(rect.checked(size)? * 4)?.to_vec();
                for p in bgra.as_chunks_mut::<4>().0 {
                    p[3] = 255;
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
