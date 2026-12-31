//! Connection-scoped residual image rectangle LRU cache (ETX I11 analogue).
//! Operates strictly *after* command replay, underlay restore, and previous-frame
//! delta/scroll compaction. Uses dedicated offscreen surface slots
//! (`MAX_CAPTURE_SURFACES..MAX_SURFACES`) and exact bytewise verification on
//! hash matches, requiring zero new wire opcodes and inheriting full frame
//! transaction / baseline reset recovery.
use std::collections::BTreeMap;
use xb_protocol::{
    Blit, Error, Frame, Handle, MAX_CACHE_RESOURCES, MAX_CAPTURE_SURFACES, MAX_GLYPH_RUN,
    MAX_LAYERS, MAX_OPS, MAX_PIXELS, MAX_RESOURCES, MAX_SCENE_CLIPS, MAX_SURFACES, MAX_WORK, Op,
    ROOT, Result, Size,
};

const CACHE_SLOTS: usize = MAX_SURFACES - MAX_CAPTURE_SURFACES; // 64 slots (129..=192)
const CACHE_BUDGET_BYTES: usize = MAX_CACHE_RESOURCES; // Dedicated 16 MiB pool above 64 MiB capture budget
const MIN_CACHE_PATCH_BYTES: usize = 4096; // >= 1024 px (e.g. 32x32)
const MAX_CACHE_PATCH_BYTES: usize = 4 * 1024 * 1024; // <= 1M px per single entry

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CacheStats {
    pub skipped_size: usize,
    pub skipped_uniform: usize,
    pub skipped_budget: usize,
    pub reset_entries: usize,
    pub peak_bytes: usize,
    pub lookups: usize,
    pub hits: usize,
    pub stores: usize,
    pub evictions: usize,
    pub saved_bytes: usize,
}

#[derive(Clone)]
struct SlotEntry {
    generation: u32,
    size: Size,
    hash: u64,
    last_used: u64,
    bgra: Vec<u8>,
}

#[derive(Clone, Copy)]
struct LayerTrack {
    source_gen: u32,
    external_gen: u32,
    bytes: usize,
}

pub struct ResidualCache {
    wire_gen: u32,
    source_max_gen: u32,
    source_gen: [u32; MAX_CAPTURE_SURFACES],
    external_gen: [u32; MAX_CAPTURE_SURFACES],
    external_bytes: [usize; MAX_CAPTURE_SURFACES],
    layers: BTreeMap<u32, LayerTrack>,
    external_total: usize,
    slots: Vec<Option<SlotEntry>>,
    cache_total: usize,
    tick: u64,
}

impl Default for ResidualCache {
    fn default() -> Self {
        Self::new()
    }
}

fn check_existing(h: Handle, source_gen: &[u32; MAX_CAPTURE_SURFACES]) -> Result<()> {
    if h.id == ROOT.id {
        return if h.generation == ROOT.generation {
            Ok(())
        } else {
            Err(Error::Generation)
        };
    }
    let idx = h.id as usize;
    if idx >= MAX_CAPTURE_SURFACES {
        return Err(Error::Bounds);
    }
    let expected = source_gen[idx];
    if expected <= ROOT.generation {
        return Err(Error::Missing);
    }
    if h.generation != expected {
        return Err(Error::Generation);
    }
    Ok(())
}

fn check_existing_layer(h: Handle, layers: &BTreeMap<u32, LayerTrack>) -> Result<()> {
    if h.id == ROOT.id || h.generation == 0 {
        return Err(Error::Generation);
    }
    let idx = h.id as usize;
    if (MAX_CAPTURE_SURFACES..MAX_SURFACES).contains(&idx) {
        return Err(Error::Bounds);
    }
    let Some(entry) = layers.get(&h.id) else {
        return Err(Error::Missing);
    };
    if entry.source_gen <= ROOT.generation {
        return Err(Error::Missing);
    }
    if h.generation != entry.source_gen {
        return Err(Error::Generation);
    }
    Ok(())
}

impl ResidualCache {
    pub fn new() -> Self {
        Self {
            wire_gen: ROOT.generation,
            source_max_gen: ROOT.generation,
            source_gen: [0; MAX_CAPTURE_SURFACES],
            external_gen: [0; MAX_CAPTURE_SURFACES],
            external_bytes: [0; MAX_CAPTURE_SURFACES],
            layers: BTreeMap::new(),
            external_total: 0,
            slots: vec![None; CACHE_SLOTS],
            cache_total: 0,
            tick: 0,
        }
    }

    pub fn reset(&mut self) {
        self.wire_gen = ROOT.generation;
        self.source_max_gen = ROOT.generation;
        self.source_gen = [0; MAX_CAPTURE_SURFACES];
        self.external_gen = [0; MAX_CAPTURE_SURFACES];
        self.external_bytes = [0; MAX_CAPTURE_SURFACES];
        self.layers.clear();
        self.external_total = 0;
        self.slots.fill(None);
        self.cache_total = 0;
        self.tick = 0;
    }

    fn remap_existing(&self, h: Handle) -> Result<Handle> {
        check_existing(h, &self.source_gen)?;
        if h == ROOT {
            return Ok(ROOT);
        }
        let g = self.external_gen[h.id as usize];
        if g <= ROOT.generation {
            return Err(Error::Missing);
        }
        Ok(Handle {
            id: h.id,
            generation: g,
        })
    }

    fn remap_existing_layer(&self, h: Handle) -> Result<Handle> {
        check_existing_layer(h, &self.layers)?;
        let g = self.layers.get(&h.id).ok_or(Error::Missing)?.external_gen;
        if g <= ROOT.generation {
            return Err(Error::Missing);
        }
        Ok(Handle {
            id: h.id,
            generation: g,
        })
    }

    fn remap_glyph_dst(&self, h: Handle) -> Result<Handle> {
        if h == ROOT {
            return Ok(ROOT);
        }
        let idx = h.id as usize;
        if idx < MAX_CAPTURE_SURFACES && self.source_gen[idx] != 0 {
            self.remap_existing(h)
        } else {
            self.remap_existing_layer(h)
        }
    }

    /// Rewrite an outgoing frame to virtualize surface generations across
    /// capture replicas, underlay, and the residual image cache, replacing
    /// byte-identical recurring root patches with local offscreen copies.
    /// Must only be called on frames that will actually be transmitted.
    pub fn plan(&mut self, frame: &mut Frame) -> Result<CacheStats> {
        let mut stats = CacheStats::default();
        if frame.base == 0 {
            let pixels = frame.size.pixels()?;
            let Some(Op::Patch {
                dst: ROOT,
                rect,
                bgra,
            }) = frame.ops.first()
            else {
                return Err(Error::Reset);
            };
            if *rect != frame.size.full() || bgra.len() != pixels * 4 {
                return Err(Error::Reset);
            }
            if !frame.ops[1..].iter().all(|op| {
                matches!(
                    op,
                    Op::CreateLayer { .. } | Op::UpdateLayer { .. } | Op::SetScene(_)
                )
            }) {
                return Err(Error::Reset);
            }
            stats.reset_entries = self.slots.iter().flatten().count();
            self.reset();
            if frame.ops.len() == 1 {
                return Ok(stats);
            }
        }
        stats.peak_bytes = self.cache_total;
        let ops_start = usize::from(frame.base == 0);

        // Pre-scan inbound handle/generation invariants, frame budgets, and peak
        // external offscreen memory before mutating `self`, guaranteeing atomic
        // rejection even when `--delta` shadow preflight is disabled.
        let mut total_ops = 0usize;
        let mut total_work = 0usize;
        let mut total_allocated = 0usize;
        let mut sim_external = self.external_total;
        let mut peak_external = sim_external;
        let mut sim_sizes = self.external_bytes;
        let mut sim_max_gen = self.source_max_gen;
        let mut sim_source_gen = self.source_gen;
        let mut sim_layers = self.layers.clone();
        let mut remaining_creates = 0u32;
        for op in &frame.ops[ops_start..] {
            total_ops += match op {
                Op::Copy { rects, .. } => rects.len(),
                _ => 1,
            };
            match op {
                Op::Create { dst, size } => {
                    if dst.id == ROOT.id {
                        return Err(Error::Generation);
                    }
                    let idx = dst.id as usize;
                    if idx >= MAX_CAPTURE_SURFACES {
                        return Err(Error::Bounds);
                    }
                    if sim_source_gen[idx] != 0
                        || sim_layers.contains_key(&dst.id)
                        || dst.generation <= sim_max_gen
                    {
                        return Err(Error::Generation);
                    }
                    sim_max_gen = dst.generation;
                    sim_source_gen[idx] = dst.generation;
                    remaining_creates = remaining_creates.checked_add(1).ok_or(Error::Limit)?;
                    let b = size.pixels()?.checked_mul(4).ok_or(Error::Limit)?;
                    total_allocated = total_allocated.checked_add(b).ok_or(Error::Limit)?;
                    sim_sizes[idx] = b;
                    sim_external = sim_external.checked_add(b).ok_or(Error::Limit)?;
                    peak_external = peak_external.max(sim_external);
                }
                Op::Drop(h) => {
                    if h.id == ROOT.id {
                        return Err(Error::Generation);
                    }
                    check_existing(*h, &sim_source_gen)?;
                    let idx = h.id as usize;
                    sim_source_gen[idx] = 0;
                    sim_external = sim_external.saturating_sub(sim_sizes[idx]);
                    sim_sizes[idx] = 0;
                }
                Op::Fill { dst, rect, .. }
                | Op::Logic { dst, rect, .. }
                | Op::Mask { dst, rect, .. } => {
                    check_existing(*dst, &sim_source_gen)?;
                    total_work += rect.size.pixels()?;
                }
                Op::Patch { dst, rect, bgra } => {
                    check_existing(*dst, &sim_source_gen)?;
                    let pixels = if *dst == ROOT {
                        rect.checked(frame.size)?
                    } else {
                        rect.size.pixels()?
                    };
                    if bgra.len() != pixels * 4 {
                        return Err(Error::Length);
                    }
                    total_work += pixels;
                }
                Op::Line { dst, segment, .. } => {
                    check_existing(*dst, &sim_source_gen)?;
                    total_work += segment.count as usize;
                }
                Op::Copy { src, dst, rects } => {
                    check_existing(*src, &sim_source_gen)?;
                    check_existing(*dst, &sim_source_gen)?;
                    for b in rects {
                        total_work += b.to.size.pixels()?;
                    }
                }
                Op::Scroll(s) => {
                    total_work += s.rect().size.pixels()?;
                }
                Op::DefineMask(_) => {}
                Op::DefineAlphaGlyph(glyph) => {
                    glyph.check()?;
                    total_work = total_work.saturating_add(glyph.alpha.len());
                }
                Op::GlyphRun {
                    dst, fg, glyphs, ..
                } => {
                    if *fg > 0xffffff {
                        return Err(Error::Pixels);
                    }
                    if glyphs.is_empty() {
                        return Err(Error::Length);
                    }
                    if glyphs.len() > MAX_GLYPH_RUN {
                        return Err(Error::Limit);
                    }
                    if *dst == ROOT
                        || (dst.id as usize) < MAX_CAPTURE_SURFACES
                            && sim_source_gen[dst.id as usize] != 0
                    {
                        check_existing(*dst, &sim_source_gen)?;
                    } else {
                        check_existing_layer(*dst, &sim_layers)?;
                    }
                    // Conservative upper bound (64x64 per glyph) avoids tracking a shadow glyph
                    // table while guaranteeing optional cache stores never exceed MAX_WORK.
                    total_work = total_work.saturating_add(glyphs.len().saturating_mul(64 * 64));
                }
                Op::CreateLayer { layer, size, .. } => {
                    if layer.id == ROOT.id || layer.generation == 0 {
                        return Err(Error::Generation);
                    }
                    let idx = layer.id as usize;
                    if (MAX_CAPTURE_SURFACES..MAX_SURFACES).contains(&idx) {
                        return Err(Error::Bounds);
                    }
                    if (idx < MAX_CAPTURE_SURFACES && sim_source_gen[idx] != 0)
                        || sim_layers.contains_key(&layer.id)
                        || layer.generation <= sim_max_gen
                    {
                        return Err(Error::Generation);
                    }
                    let pixels = size.pixels()?;
                    if pixels > MAX_PIXELS || sim_layers.len() >= MAX_LAYERS {
                        return Err(Error::Limit);
                    }
                    sim_max_gen = layer.generation;
                    remaining_creates = remaining_creates.checked_add(1).ok_or(Error::Limit)?;
                    let b = pixels.checked_mul(4).ok_or(Error::Limit)?;
                    total_allocated = total_allocated.checked_add(b).ok_or(Error::Limit)?;
                    sim_layers.insert(
                        layer.id,
                        LayerTrack {
                            source_gen: layer.generation,
                            external_gen: 0,
                            bytes: b,
                        },
                    );
                    sim_external = sim_external.checked_add(b).ok_or(Error::Limit)?;
                    if sim_external > MAX_RESOURCES {
                        return Err(Error::Limit);
                    }
                    peak_external = peak_external.max(sim_external);
                }
                Op::CopyLayer { layer, blit } => {
                    check_existing_layer(*layer, &sim_layers)?;
                    total_work = total_work.saturating_add(blit.to.size.pixels()?);
                }
                Op::UpdateLayer { layer, rect, data } => {
                    check_existing_layer(*layer, &sim_layers)?;
                    let pixels = rect.size.pixels()?;
                    if data.len() != pixels * 4 {
                        return Err(Error::Length);
                    }
                    total_work = total_work.saturating_add(pixels);
                }
                Op::DropLayer(layer) => {
                    check_existing_layer(*layer, &sim_layers)?;
                    let removed = sim_layers.remove(&layer.id).expect("checked layer");
                    sim_external = sim_external.saturating_sub(removed.bytes);
                }
                Op::InteractiveMove(_) => return Err(Error::Unsupported),
                Op::SetScene(placements) => {
                    if placements.len() > MAX_LAYERS {
                        return Err(Error::Limit);
                    }
                    let root_pixels = frame.size.pixels()?;
                    for p in placements {
                        check_existing_layer(p.layer, &sim_layers)?;
                        if p.clip.len() > MAX_SCENE_CLIPS {
                            return Err(Error::Limit);
                        }
                        total_work = total_work.saturating_add(root_pixels);
                    }
                }
                Op::PreviewPatch {
                    dst,
                    rect,
                    sample_size,
                    data,
                } => {
                    if *dst == ROOT {
                        rect.checked(frame.size)?;
                    } else {
                        check_existing_layer(*dst, &sim_layers)?;
                    }
                    if sample_size.w != rect.size.w.div_ceil(2)
                        || sample_size.h != rect.size.h.div_ceil(2)
                    {
                        return Err(Error::Bounds);
                    }
                    let bytes = sample_size.pixels()?.checked_mul(4).ok_or(Error::Limit)?;
                    if data.len() != bytes {
                        return Err(Error::Length);
                    }
                    total_work = total_work.saturating_add(rect.size.pixels()?);
                }
            }
        }
        if self.wire_gen.checked_add(remaining_creates).is_none() {
            return Err(Error::Limit);
        }

        let old_ops = std::mem::take(&mut frame.ops);
        let mut out = Vec::with_capacity(old_ops.len() + 8);
        let mut old_iter = old_ops.into_iter();
        if ops_start == 1
            && let Some(first) = old_iter.next()
        {
            out.push(first);
        }
        for op in old_iter {
            match op {
                Op::Create { dst, size } => {
                    let idx = dst.id as usize;
                    if self.external_gen[idx] != 0
                        || self.source_gen[idx] != 0
                        || dst.generation <= self.source_max_gen
                    {
                        return Err(Error::Generation);
                    }
                    remaining_creates -= 1;
                    self.wire_gen = self.wire_gen.checked_add(1).ok_or(Error::Limit)?;
                    let g = self.wire_gen;
                    let b = size.pixels()? * 4;
                    self.source_max_gen = dst.generation;
                    self.source_gen[idx] = dst.generation;
                    self.external_gen[idx] = g;
                    self.external_bytes[idx] = b;
                    self.external_total += b;
                    out.push(Op::Create {
                        dst: Handle {
                            id: dst.id,
                            generation: g,
                        },
                        size,
                    });
                }
                Op::Drop(h) => {
                    let mapped = self.remap_existing(h)?;
                    let idx = h.id as usize;
                    self.source_gen[idx] = 0;
                    self.external_gen[idx] = 0;
                    self.external_total =
                        self.external_total.saturating_sub(self.external_bytes[idx]);
                    self.external_bytes[idx] = 0;
                    out.push(Op::Drop(mapped));
                }
                Op::Copy { src, dst, rects } => {
                    out.push(Op::Copy {
                        src: self.remap_existing(src)?,
                        dst: self.remap_existing(dst)?,
                        rects,
                    });
                }
                Op::Fill { dst, rect, rgb } => {
                    out.push(Op::Fill {
                        dst: self.remap_existing(dst)?,
                        rect,
                        rgb,
                    });
                }
                Op::Logic { dst, rect, logic } => {
                    out.push(Op::Logic {
                        dst: self.remap_existing(dst)?,
                        rect,
                        logic,
                    });
                }
                Op::Line {
                    dst,
                    segment,
                    logic,
                } => {
                    out.push(Op::Line {
                        dst: self.remap_existing(dst)?,
                        segment,
                        logic,
                    });
                }
                Op::Mask {
                    dst,
                    rect,
                    index,
                    fg,
                    bg,
                } => {
                    out.push(Op::Mask {
                        dst: self.remap_existing(dst)?,
                        rect,
                        index,
                        fg,
                        bg,
                    });
                }
                Op::DefineMask(_) | Op::Scroll(_) | Op::DefineAlphaGlyph(_) => out.push(op),
                Op::GlyphRun {
                    dst,
                    clip,
                    fg,
                    glyphs,
                } => out.push(Op::GlyphRun {
                    dst: self.remap_glyph_dst(dst)?,
                    clip,
                    fg,
                    glyphs,
                }),
                Op::CreateLayer {
                    layer,
                    size,
                    opaque,
                } => {
                    let idx = layer.id as usize;
                    if (MAX_CAPTURE_SURFACES..MAX_SURFACES).contains(&idx) {
                        return Err(Error::Bounds);
                    }
                    if (idx < MAX_CAPTURE_SURFACES
                        && (self.external_gen[idx] != 0 || self.source_gen[idx] != 0))
                        || self.layers.contains_key(&layer.id)
                        || layer.generation <= self.source_max_gen
                    {
                        return Err(Error::Generation);
                    }
                    remaining_creates -= 1;
                    self.wire_gen = self.wire_gen.checked_add(1).ok_or(Error::Limit)?;
                    let g = self.wire_gen;
                    let b = size.pixels()?.checked_mul(4).ok_or(Error::Limit)?;
                    self.source_max_gen = layer.generation;
                    self.layers.insert(
                        layer.id,
                        LayerTrack {
                            source_gen: layer.generation,
                            external_gen: g,
                            bytes: b,
                        },
                    );
                    self.external_total = self.external_total.checked_add(b).ok_or(Error::Limit)?;
                    out.push(Op::CreateLayer {
                        layer: Handle {
                            id: layer.id,
                            generation: g,
                        },
                        size,
                        opaque,
                    });
                }
                Op::UpdateLayer { layer, rect, data } => {
                    out.push(Op::UpdateLayer {
                        layer: self.remap_existing_layer(layer)?,
                        rect,
                        data,
                    });
                }
                Op::CopyLayer { layer, blit } => {
                    out.push(Op::CopyLayer {
                        layer: self.remap_existing_layer(layer)?,
                        blit,
                    });
                }
                Op::DropLayer(layer) => {
                    let mapped = self.remap_existing_layer(layer)?;
                    let removed = self.layers.remove(&layer.id).expect("checked layer");
                    self.external_total = self.external_total.saturating_sub(removed.bytes);
                    out.push(Op::DropLayer(mapped));
                }
                Op::InteractiveMove(_) => return Err(Error::Unsupported),
                Op::SetScene(mut placements) => {
                    for p in &mut placements {
                        p.layer = self.remap_existing_layer(p.layer)?;
                    }
                    out.push(Op::SetScene(placements));
                }
                Op::PreviewPatch {
                    dst,
                    rect,
                    sample_size,
                    data,
                } => {
                    let mapped = if dst == ROOT {
                        ROOT
                    } else {
                        self.remap_existing_layer(dst)?
                    };
                    out.push(Op::PreviewPatch {
                        dst: mapped,
                        rect,
                        sample_size,
                        data,
                    });
                }
                Op::Patch {
                    dst: ROOT,
                    rect,
                    bgra,
                } => {
                    let eligible_size =
                        (MIN_CACHE_PATCH_BYTES..=MAX_CACHE_PATCH_BYTES).contains(&bgra.len());
                    if !eligible_size || is_uniform(&bgra) {
                        if eligible_size {
                            stats.skipped_uniform += 1;
                        } else {
                            stats.skipped_size += 1;
                        }
                        out.push(Op::Patch {
                            dst: ROOT,
                            rect,
                            bgra,
                        });
                        continue;
                    }
                    stats.lookups += 1;
                    let hash = hash_patch(rect.size, &bgra);
                    if let Some((slot_idx, generation)) = self.find_exact(rect.size, hash, &bgra) {
                        self.tick += 1;
                        if let Some(entry) = &mut self.slots[slot_idx] {
                            entry.last_used = self.tick;
                        }
                        stats.hits += 1;
                        stats.saved_bytes += bgra.len();
                        out.push(Op::Copy {
                            src: Handle {
                                id: (MAX_CAPTURE_SURFACES + slot_idx) as u32,
                                generation,
                            },
                            dst: ROOT,
                            rects: vec![Blit {
                                sx: 0,
                                sy: 0,
                                to: rect,
                            }],
                        });
                        continue;
                    }

                    // Cache miss: emit the authoritative root patch first, then
                    // optionally populate a cache slot via local ROOT -> slot Copy.
                    // Dedicated 16 MiB cache budget sits above MAX_CAPTURE_RESOURCES,
                    // so prior cached entries never collide with a full 64 MiB capture
                    // allocation even when a 4096-op frame leaves zero Drop headroom.
                    let bytes = bgra.len();
                    let pixels = bytes / 4;
                    let max_cache_here = CACHE_BUDGET_BYTES
                        .min(MAX_RESOURCES.saturating_sub(peak_external.max(self.external_total)));
                    if bytes <= max_cache_here
                        && total_allocated + bytes <= MAX_RESOURCES
                        && total_work + pixels <= MAX_WORK
                        && self.wire_gen.checked_add(remaining_creates + 1).is_some()
                        && let Some(evict_plan) = self.plan_evictions(bytes, max_cache_here)
                        && total_ops + evict_plan.len() + 2 <= MAX_OPS
                    {
                        let snapshot = bgra.clone();
                        out.push(Op::Patch {
                            dst: ROOT,
                            rect,
                            bgra,
                        });
                        for &victim_idx in &evict_plan {
                            let victim = self.slots[victim_idx].take().expect("occupied victim");
                            self.cache_total -= victim.bgra.len();
                            stats.evictions += 1;
                            out.push(Op::Drop(Handle {
                                id: (MAX_CAPTURE_SURFACES + victim_idx) as u32,
                                generation: victim.generation,
                            }));
                        }
                        let slot_idx = self
                            .slots
                            .iter()
                            .position(Option::is_none)
                            .expect("freed or empty cache slot");
                        self.wire_gen += 1;
                        let g = self.wire_gen;
                        self.tick += 1;
                        let handle = Handle {
                            id: (MAX_CAPTURE_SURFACES + slot_idx) as u32,
                            generation: g,
                        };
                        self.slots[slot_idx] = Some(SlotEntry {
                            generation: g,
                            size: rect.size,
                            hash,
                            last_used: self.tick,
                            bgra: snapshot,
                        });
                        self.cache_total += bytes;
                        stats.peak_bytes = stats.peak_bytes.max(self.cache_total);
                        total_ops += evict_plan.len() + 2;
                        total_work += pixels;
                        total_allocated += bytes;
                        stats.stores += 1;
                        out.push(Op::Create {
                            dst: handle,
                            size: rect.size,
                        });
                        out.push(Op::Copy {
                            src: ROOT,
                            dst: handle,
                            rects: vec![Blit {
                                sx: rect.x,
                                sy: rect.y,
                                to: rect.size.full(),
                            }],
                        });
                    } else {
                        stats.skipped_budget += 1;
                        out.push(Op::Patch {
                            dst: ROOT,
                            rect,
                            bgra,
                        });
                    }
                }
                Op::Patch { dst, rect, bgra } => {
                    out.push(Op::Patch {
                        dst: self.remap_existing(dst)?,
                        rect,
                        bgra,
                    });
                }
            }
        }
        frame.ops = out;
        Ok(stats)
    }

    fn find_exact(&self, size: Size, hash: u64, bgra: &[u8]) -> Option<(usize, u32)> {
        for (idx, slot) in self.slots.iter().enumerate() {
            if let Some(entry) = slot
                && entry.size == size
                && entry.hash == hash
                && entry.bgra == bgra
            {
                return Some((idx, entry.generation));
            }
        }
        None
    }

    fn plan_evictions(&self, needed: usize, cap: usize) -> Option<Vec<usize>> {
        let has_free_slot = self.slots.iter().any(Option::is_none);
        if has_free_slot && self.cache_total + needed <= cap {
            return Some(Vec::new());
        }
        let mut occupied: Vec<(u64, usize, usize)> = self
            .slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.as_ref().map(|e| (e.last_used, i, e.bgra.len())))
            .collect();
        occupied.sort_unstable_by_key(|&(used, _, _)| used);
        let mut freed = 0usize;
        let mut victims = Vec::new();
        for (_, idx, len) in occupied {
            victims.push(idx);
            freed += len;
            if self.cache_total - freed + needed <= cap {
                return Some(victims);
            }
        }
        None
    }
}

fn is_uniform(bgra: &[u8]) -> bool {
    let Some(first) = bgra.first_chunk::<4>() else {
        return true;
    };
    // Quick prefix reject before scanning the whole patch.
    let head = bgra.len().min(64);
    if !bgra[..head].as_chunks::<4>().0.iter().all(|p| p == first) {
        return false;
    }
    bgra.as_chunks::<4>().0.iter().all(|p| p == first)
}

fn hash_patch(size: Size, bgra: &[u8]) -> u64 {
    // Fast 64-bit mixing across geometry and 8-byte words; exact bytewise
    // equality is always verified on any hash match before emitting a Copy.
    let mut h = 0x9e37_79b9_7f4a_7c15u64 ^ ((u64::from(size.w) << 32) | u64::from(size.h));
    let (chunks, tail) = bgra.as_chunks::<8>();
    // Stride large patches by prime step for fast rejection while still
    // covering edges and interior; full byte comparison guards correctness.
    let step = (chunks.len() / 512).max(1);
    for word in chunks.iter().step_by(step) {
        let v = u64::from_le_bytes(*word);
        h = (h ^ v).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    }
    if let Some(last) = chunks.last() {
        h = (h ^ u64::from_le_bytes(*last)).wrapping_mul(0x94d0_49bb_1331_11eb);
    }
    for &b in tail {
        h = (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
    }
    h ^ (h >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;
    use xb_protocol::{Rect, Stamp};
    use xb_raster::Desktop;

    fn textured_patch(x: i32, y: i32, w: u32, h: u32, seed: u8) -> Op {
        let mut bgra = Vec::with_capacity((w * h * 4) as usize);
        for py in 0..h {
            for px in 0..w {
                bgra.extend([
                    seed.wrapping_add((px * 7 + py * 3) as u8),
                    seed.wrapping_add(((px * 5) ^ (py * 11)) as u8),
                    seed.wrapping_add((px + py * 13) as u8),
                    255,
                ]);
            }
        }
        Op::Patch {
            dst: ROOT,
            rect: Rect {
                x,
                y,
                size: Size { w, h },
            },
            bgra,
        }
    }

    #[test]
    fn reuses_recurring_patches_and_virtualizes_generations_with_replicas() -> Result<()> {
        let canvas = Size { w: 256, h: 256 };
        let mut cache = ResidualCache::new();
        let mut oracle = Desktop::new(1)?;
        let mut client = Desktop::new(1)?;

        // Frame 1: reset baseline
        let mut f1 = Frame {
            stamp: Stamp { epoch: 1, frame: 1 },
            base: 0,
            size: canvas,
            ops: vec![textured_patch(0, 0, 256, 256, 1)],
        };
        oracle.apply(&f1)?;
        cache.plan(&mut f1)?;
        client.apply(&f1)?;
        assert_eq!(oracle.image(), client.image());

        // Frame 2: popup appears (64x64 patch A) + capture replica id=1 gen=3 created
        let rep1 = Handle {
            id: 1,
            generation: 3,
        };
        let mut f2 = Frame {
            stamp: Stamp { epoch: 1, frame: 2 },
            base: 1,
            size: canvas,
            ops: vec![
                Op::Create {
                    dst: rep1,
                    size: Size { w: 64, h: 64 },
                },
                textured_patch(32, 32, 64, 64, 42),
                Op::Copy {
                    src: ROOT,
                    dst: rep1,
                    rects: vec![Blit {
                        sx: 32,
                        sy: 32,
                        to: Size { w: 64, h: 64 }.full(),
                    }],
                },
            ],
        };
        oracle.apply(&f2)?;
        let s2 = cache.plan(&mut f2)?;
        assert_eq!((s2.hits, s2.stores), (0, 1));
        client.apply(&f2)?;
        assert_eq!(oracle.image(), client.image());

        // Frame 3: popup closes (patch B), then capture creates replica id=2 gen=4
        // (note: raw capture gen=4 would have been <= client's max_generation without virtualization!)
        let rep2 = Handle {
            id: 2,
            generation: 4,
        };
        let mut f3 = Frame {
            stamp: Stamp { epoch: 1, frame: 3 },
            base: 2,
            size: canvas,
            ops: vec![
                textured_patch(32, 32, 64, 64, 99),
                Op::Create {
                    dst: rep2,
                    size: Size { w: 64, h: 64 },
                },
                Op::Copy {
                    src: rep1,
                    dst: ROOT,
                    rects: vec![Blit {
                        sx: 0,
                        sy: 0,
                        to: Rect {
                            x: 100,
                            y: 100,
                            size: Size { w: 64, h: 64 },
                        },
                    }],
                },
                Op::Drop(rep1),
            ],
        };
        oracle.apply(&f3)?;
        let s3 = cache.plan(&mut f3)?;
        assert_eq!((s3.hits, s3.stores), (0, 1));
        client.apply(&f3)?;
        assert_eq!(oracle.image(), client.image());

        // Frame 4: popup re-opens with exact same 64x64 content (seed 42) at a new position!
        let mut f4 = Frame {
            stamp: Stamp { epoch: 1, frame: 4 },
            base: 3,
            size: canvas,
            ops: vec![textured_patch(80, 60, 64, 64, 42)],
        };
        oracle.apply(&f4)?;
        let s4 = cache.plan(&mut f4)?;
        assert_eq!((s4.hits, s4.saved_bytes), (1, 64 * 64 * 4));
        assert!(matches!(f4.ops.as_slice(), [Op::Copy { dst: ROOT, .. }]));
        client.apply(&f4)?;
        assert_eq!(oracle.image(), client.image());
        Ok(())
    }

    #[test]
    fn lru_eviction_and_baseline_reset_stay_within_slot_and_memory_bounds() -> Result<()> {
        let canvas = Size { w: 256, h: 256 };
        let mut cache = ResidualCache::new();
        let mut oracle = Desktop::new(2)?;
        let mut client = Desktop::new(2)?;

        let mut reset = Frame {
            stamp: Stamp { epoch: 2, frame: 1 },
            base: 0,
            size: canvas,
            ops: vec![textured_patch(0, 0, 256, 256, 0)],
        };
        oracle.apply(&reset)?;
        cache.plan(&mut reset)?;
        client.apply(&reset)?;

        // Insert 70 distinct 32x32 patches (exceeding 64 cache slots -> triggers 6 LRU evictions).
        for i in 0..70u8 {
            let mut f = Frame {
                stamp: Stamp {
                    epoch: 2,
                    frame: 2 + u64::from(i),
                },
                base: 1 + u64::from(i),
                size: canvas,
                ops: vec![textured_patch(0, 0, 32, 32, i.wrapping_add(1))],
            };
            oracle.apply(&f)?;
            let s = cache.plan(&mut f)?;
            assert_eq!(s.stores, 1);
            assert_eq!(s.evictions, usize::from(i >= 64));
            assert_eq!(s.peak_bytes, (usize::from(i) + 1).min(64) * 32 * 32 * 4);
            client.apply(&f)?;
        }
        assert_eq!(oracle.image(), client.image());

        // Earliest 6 entries (0..6) were evicted; recent entry 69 hits.
        let mut hit_recent = Frame {
            stamp: Stamp {
                epoch: 2,
                frame: 72,
            },
            base: 71,
            size: canvas,
            ops: vec![textured_patch(64, 64, 32, 32, 70)],
        };
        oracle.apply(&hit_recent)?;
        assert_eq!(cache.plan(&mut hit_recent)?.hits, 1);
        client.apply(&hit_recent)?;
        assert_eq!(oracle.image(), client.image());

        // A baseline reset clears all cache slots without stale references.
        let mut reset2 = Frame {
            stamp: Stamp {
                epoch: 2,
                frame: 73,
            },
            base: 0,
            size: canvas,
            ops: vec![textured_patch(0, 0, 256, 256, 7)],
        };
        oracle.apply(&reset2)?;
        let invalidated = cache.plan(&mut reset2)?;
        assert_eq!(invalidated.reset_entries, 64);
        assert_eq!(invalidated.peak_bytes, 0);
        client.apply(&reset2)?;
        let mut post_reset = Frame {
            stamp: Stamp {
                epoch: 2,
                frame: 74,
            },
            base: 73,
            size: canvas,
            ops: vec![textured_patch(64, 64, 32, 32, 70)],
        };
        oracle.apply(&post_reset)?;
        assert_eq!(cache.plan(&mut post_reset)?.hits, 0);
        client.apply(&post_reset)?;
        assert_eq!(oracle.image(), client.image());
        Ok(())
    }

    #[test]
    fn full_capture_allocation_and_max_ops_succeed_with_warm_cache() -> Result<()> {
        let canvas = Size { w: 1024, h: 1024 };
        let mut cache = ResidualCache::new();
        let mut client = Desktop::new(3)?;

        let mut f1 = Frame {
            stamp: Stamp { epoch: 3, frame: 1 },
            base: 0,
            size: canvas,
            ops: vec![textured_patch(0, 0, 1024, 1024, 1)],
        };
        cache.plan(&mut f1)?;
        client.apply(&f1)?;

        // Warm 16 MiB in the residual cache (four 1024x1024 patches = 4 * 4 MiB = 16 MiB).
        for i in 0..4u8 {
            let mut f = Frame {
                stamp: Stamp {
                    epoch: 3,
                    frame: 2 + u64::from(i),
                },
                base: 1 + u64::from(i),
                size: canvas,
                ops: vec![textured_patch(0, 0, 1024, 1024, 10 + i)],
            };
            assert_eq!(cache.plan(&mut f)?.stores, 1);
            client.apply(&f)?;
        }

        // Next frame creates a full 64 MiB capture pixmap AND fills all 4096 MAX_OPS slots
        // (leaving zero op budget for any preemptive Drop), plus a cache hit!
        let big = Handle {
            id: 1,
            generation: 3,
        };
        let mut ops = Vec::with_capacity(MAX_OPS);
        ops.push(Op::Create {
            dst: big,
            size: Size { w: 4096, h: 4096 },
        });
        ops.push(textured_patch(0, 0, 1024, 1024, 10)); // hits warm cache (1 op)
        while ops.len() < MAX_OPS {
            ops.push(Op::Fill {
                dst: ROOT,
                rect: Rect {
                    x: 0,
                    y: 0,
                    size: Size { w: 1, h: 1 },
                },
                rgb: 0x112233,
            });
        }
        let mut full_frame = Frame {
            stamp: Stamp { epoch: 3, frame: 6 },
            base: 5,
            size: canvas,
            ops,
        };
        let stats = cache.plan(&mut full_frame)?;
        assert_eq!(stats.hits, 1);
        assert_eq!(full_frame.ops.len(), MAX_OPS);
        client.apply(&full_frame)?;
        Ok(())
    }

    #[test]
    fn rejects_stale_or_nonmonotonic_inbound_generations_atomically() -> Result<()> {
        let canvas = Size { w: 256, h: 256 };
        let tile = Size { w: 64, h: 64 };
        let mut cache = ResidualCache::new();
        let mut client = Desktop::new(4)?;

        let mut f1 = Frame {
            stamp: Stamp { epoch: 4, frame: 1 },
            base: 0,
            size: canvas,
            ops: vec![textured_patch(0, 0, 256, 256, 1)],
        };
        cache.plan(&mut f1)?;
        client.apply(&f1)?;

        // Intra-frame Create(1,3) -> Drop(1,3) -> Create(1,4) -> Copy(src=(1,3), dst=ROOT)
        // must fail with Error::Generation without mutating cache state.
        let r1_g3 = Handle {
            id: 1,
            generation: 3,
        };
        let r1_g4 = Handle {
            id: 1,
            generation: 4,
        };
        let mut bad_intra = Frame {
            stamp: Stamp { epoch: 4, frame: 2 },
            base: 1,
            size: canvas,
            ops: vec![
                Op::Create {
                    dst: r1_g3,
                    size: tile,
                },
                Op::Drop(r1_g3),
                Op::Create {
                    dst: r1_g4,
                    size: tile,
                },
                Op::Copy {
                    src: r1_g3,
                    dst: ROOT,
                    rects: vec![Blit {
                        sx: 0,
                        sy: 0,
                        to: Rect {
                            x: 0,
                            y: 0,
                            size: tile,
                        },
                    }],
                },
            ],
        };
        assert_eq!(cache.plan(&mut bad_intra), Err(Error::Generation));
        assert_eq!(bad_intra.ops.len(), 4);

        // Multi-frame F2 -> F3 -> stale F4 without --delta:
        let mut f2 = Frame {
            stamp: Stamp { epoch: 4, frame: 2 },
            base: 1,
            size: canvas,
            ops: vec![
                Op::Create {
                    dst: r1_g3,
                    size: tile,
                },
                textured_patch(0, 0, 64, 64, 21),
                Op::Copy {
                    src: ROOT,
                    dst: r1_g3,
                    rects: vec![Blit {
                        sx: 0,
                        sy: 0,
                        to: tile.full(),
                    }],
                },
            ],
        };
        cache.plan(&mut f2)?;
        client.apply(&f2)?;

        let mut f3 = Frame {
            stamp: Stamp { epoch: 4, frame: 3 },
            base: 2,
            size: canvas,
            ops: vec![
                Op::Drop(r1_g3),
                Op::Create {
                    dst: r1_g4,
                    size: tile,
                },
                textured_patch(0, 0, 64, 64, 55),
                Op::Copy {
                    src: ROOT,
                    dst: r1_g4,
                    rects: vec![Blit {
                        sx: 0,
                        sy: 0,
                        to: tile.full(),
                    }],
                },
            ],
        };
        cache.plan(&mut f3)?;
        client.apply(&f3)?;

        // Stale read of (1,3) must fail atomically with Error::Generation.
        let mut stale_f4 = Frame {
            stamp: Stamp { epoch: 4, frame: 4 },
            base: 3,
            size: canvas,
            ops: vec![Op::Copy {
                src: r1_g3,
                dst: ROOT,
                rects: vec![Blit {
                    sx: 0,
                    sy: 0,
                    to: Rect {
                        x: 16,
                        y: 16,
                        size: tile,
                    },
                }],
            }],
        };
        assert_eq!(cache.plan(&mut stale_f4), Err(Error::Generation));

        // Non-monotonic Create(2, 4) after source_max_gen=4 must also fail.
        let mut non_monotonic = Frame {
            stamp: Stamp { epoch: 4, frame: 4 },
            base: 3,
            size: canvas,
            ops: vec![Op::Create {
                dst: Handle {
                    id: 2,
                    generation: 4,
                },
                size: tile,
            }],
        };
        assert_eq!(cache.plan(&mut non_monotonic), Err(Error::Generation));

        // Valid read of (1,4) still succeeds because prior failures left state intact.
        let mut valid_f4 = Frame {
            stamp: Stamp { epoch: 4, frame: 4 },
            base: 3,
            size: canvas,
            ops: vec![Op::Copy {
                src: r1_g4,
                dst: ROOT,
                rects: vec![Blit {
                    sx: 0,
                    sy: 0,
                    to: Rect {
                        x: 16,
                        y: 16,
                        size: tile,
                    },
                }],
            }],
        };
        cache.plan(&mut valid_f4)?;
        client.apply(&valid_f4)?;
        Ok(())
    }

    #[test]
    fn phase2_layers_and_alpha_glyphs_virtualize_generations_and_reject_collisions() -> Result<()> {
        use xb_protocol::{AlphaGlyph, GlyphPlacement, LayerPlacement};

        let canvas = Size { w: 128, h: 128 };
        let mut cache = ResidualCache::new();
        let mut client = Desktop::new(9)?;

        let mut f1 = Frame {
            stamp: Stamp { epoch: 9, frame: 1 },
            base: 0,
            size: canvas,
            ops: vec![textured_patch(0, 0, 128, 128, 3)],
        };
        cache.plan(&mut f1)?;
        client.apply(&f1)?;

        // Cache store bumps wire_gen past 2 so raw layer gen=2 would collide without remapping.
        let mut f2 = Frame {
            stamp: Stamp { epoch: 9, frame: 2 },
            base: 1,
            size: canvas,
            ops: vec![textured_patch(0, 0, 64, 64, 9)],
        };
        assert_eq!(cache.plan(&mut f2)?.stores, 1);
        client.apply(&f2)?;

        let l1_g2 = Handle {
            id: 1,
            generation: 2,
        };
        let mut f3 = Frame {
            stamp: Stamp { epoch: 9, frame: 3 },
            base: 2,
            size: canvas,
            ops: vec![
                Op::CreateLayer {
                    layer: l1_g2,
                    size: Size { w: 32, h: 32 },
                    opaque: false,
                },
                Op::DefineAlphaGlyph(AlphaGlyph {
                    index: 0,
                    width: 2,
                    height: 2,
                    subpixel: false,
                    alpha: vec![0, 128, 192, 255],
                }),
                Op::GlyphRun {
                    dst: l1_g2,
                    clip: Size { w: 32, h: 32 }.full(),
                    fg: 0x112233,
                    glyphs: vec![GlyphPlacement {
                        index: 0,
                        x: 2,
                        y: 2,
                    }],
                },
                Op::UpdateLayer {
                    layer: l1_g2,
                    rect: Rect {
                        x: 0,
                        y: 0,
                        size: Size { w: 4, h: 4 },
                    },
                    data: vec![64u8; 4 * 4 * 4],
                },
                Op::CopyLayer {
                    layer: l1_g2,
                    blit: xb_protocol::Blit {
                        sx: 0,
                        sy: 0,
                        to: Rect {
                            x: 1,
                            y: 1,
                            size: Size { w: 3, h: 3 },
                        },
                    },
                },
                Op::SetScene(vec![LayerPlacement {
                    layer: l1_g2,
                    x: 10,
                    y: 20,
                    clip: Vec::new(),
                    opacity: 200,
                }]),
            ],
        };
        cache.plan(&mut f3)?;
        let Op::CreateLayer { layer: mapped, .. } = f3.ops[0] else {
            panic!("expected CreateLayer");
        };
        assert!(mapped.generation > 2);
        client.apply(&f3)?;
        assert_eq!(client.scene()[0].layer, mapped);

        // Colliding surface Create with live layer id=1 fails atomically.
        let mut collide = Frame {
            stamp: Stamp { epoch: 9, frame: 4 },
            base: 3,
            size: canvas,
            ops: vec![Op::Create {
                dst: Handle {
                    id: 1,
                    generation: 5,
                },
                size: Size { w: 16, h: 16 },
            }],
        };
        assert_eq!(cache.plan(&mut collide), Err(Error::Generation));

        // Stale layer handle in SetScene fails atomically.
        let mut stale = Frame {
            stamp: Stamp { epoch: 9, frame: 4 },
            base: 3,
            size: canvas,
            ops: vec![Op::SetScene(vec![LayerPlacement {
                layer: Handle {
                    id: 1,
                    generation: 99,
                },
                x: 0,
                y: 0,
                clip: Vec::new(),
                opacity: 255,
            }])],
        };
        assert_eq!(cache.plan(&mut stale), Err(Error::Generation));

        // Valid SetScene-only move still forwards cleanly with remapped handle.
        let mut move_only = Frame {
            stamp: Stamp { epoch: 9, frame: 4 },
            base: 3,
            size: canvas,
            ops: vec![Op::SetScene(vec![LayerPlacement {
                layer: l1_g2,
                x: 40,
                y: 50,
                clip: Vec::new(),
                opacity: 200,
            }])],
        };
        cache.plan(&mut move_only)?;
        client.apply(&move_only)?;
        assert_eq!(client.scene()[0].x, 40);
        assert_eq!(client.scene()[0].y, 50);

        let mut drop_l = Frame {
            stamp: Stamp { epoch: 9, frame: 5 },
            base: 4,
            size: canvas,
            ops: vec![Op::DropLayer(l1_g2)],
        };
        cache.plan(&mut drop_l)?;
        client.apply(&drop_l)?;
        assert!(client.scene().is_empty());
        Ok(())
    }

    #[test]
    fn disjoint_layer_id_base_coexists_with_pixmap_one_reorders_and_reuses_same_frame() -> Result<()>
    {
        use xb_protocol::{LAYER_ID_BASE, LayerPlacement};

        let canvas = Size { w: 128, h: 128 };
        let mut cache = ResidualCache::new();
        let mut client = Desktop::new(15)?;
        let mut oracle = Desktop::new(15)?;

        let mut f1 = Frame {
            stamp: Stamp {
                epoch: 15,
                frame: 1,
            },
            base: 0,
            size: canvas,
            ops: vec![textured_patch(0, 0, 128, 128, 5)],
        };
        oracle.apply(&f1)?;
        cache.plan(&mut f1)?;
        client.apply(&f1)?;

        // Reject layer IDs colliding with ResidualCache offscreen slots (129..193).
        let mut bad_slot = Frame {
            stamp: Stamp {
                epoch: 15,
                frame: 2,
            },
            base: 1,
            size: canvas,
            ops: vec![Op::CreateLayer {
                layer: Handle {
                    id: MAX_CAPTURE_SURFACES as u32,
                    generation: 2,
                },
                size: Size { w: 8, h: 8 },
                opaque: true,
            }],
        };
        assert_eq!(cache.plan(&mut bad_slot), Err(Error::Bounds));

        let p1 = Handle {
            id: 1,
            generation: 2,
        };
        let l1 = Handle {
            id: LAYER_ID_BASE,
            generation: 3,
        };
        let l2 = Handle {
            id: LAYER_ID_BASE + 1,
            generation: 4,
        };
        let mut f2 = Frame {
            stamp: Stamp {
                epoch: 15,
                frame: 2,
            },
            base: 1,
            size: canvas,
            ops: vec![
                Op::Create {
                    dst: p1,
                    size: Size { w: 16, h: 16 },
                },
                Op::CreateLayer {
                    layer: l1,
                    size: Size { w: 16, h: 16 },
                    opaque: true,
                },
                Op::UpdateLayer {
                    layer: l1,
                    rect: Size { w: 16, h: 16 }.full(),
                    data: [0, 200, 0, 255].repeat(256),
                },
                Op::CreateLayer {
                    layer: l2,
                    size: Size { w: 16, h: 16 },
                    opaque: true,
                },
                Op::UpdateLayer {
                    layer: l2,
                    rect: Size { w: 16, h: 16 }.full(),
                    data: [0, 0, 200, 255].repeat(256),
                },
                Op::SetScene(vec![
                    LayerPlacement {
                        layer: l2,
                        x: 8,
                        y: 8,
                        clip: Vec::new(),
                        opacity: 255,
                    },
                    LayerPlacement {
                        layer: l1,
                        x: 8,
                        y: 8,
                        clip: Vec::new(),
                        opacity: 255,
                    },
                ]),
            ],
        };
        oracle.apply(&f2)?;
        cache.plan(&mut f2)?;
        client.apply(&f2)?;
        assert_eq!(
            oracle.composited_bgra().unwrap().1,
            client.composited_bgra().unwrap().1
        );

        // Same-frame DropLayer + CreateLayer reuse of LAYER_ID_BASE while Pixmap 1 remains live.
        let l1_new = Handle {
            id: LAYER_ID_BASE,
            generation: 5,
        };
        let mut f3 = Frame {
            stamp: Stamp {
                epoch: 15,
                frame: 3,
            },
            base: 2,
            size: canvas,
            ops: vec![
                Op::DropLayer(l1),
                Op::CreateLayer {
                    layer: l1_new,
                    size: Size { w: 16, h: 16 },
                    opaque: true,
                },
                Op::UpdateLayer {
                    layer: l1_new,
                    rect: Size { w: 16, h: 16 }.full(),
                    data: [220, 0, 0, 255].repeat(256),
                },
                Op::SetScene(vec![
                    LayerPlacement {
                        layer: l2,
                        x: 8,
                        y: 8,
                        clip: Vec::new(),
                        opacity: 255,
                    },
                    LayerPlacement {
                        layer: l1_new,
                        x: 8,
                        y: 8,
                        clip: Vec::new(),
                        opacity: 255,
                    },
                ]),
                Op::Fill {
                    dst: p1,
                    rect: Size { w: 16, h: 16 }.full(),
                    rgb: 0x334455,
                },
            ],
        };
        oracle.apply(&f3)?;
        cache.plan(&mut f3)?;
        client.apply(&f3)?;
        assert_eq!(
            oracle.composited_bgra().unwrap().1,
            client.composited_bgra().unwrap().1
        );
        Ok(())
    }
}
