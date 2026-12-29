//! Host-only XBA1 8-bit alpha glyph payload and bounded 4096-entry dictionary.
//! `xb_capture::parse` translates `XB_ALPHA_GLYPH` (kind 11) slot records into
//! `AlphaGlyphDef` / `AlphaGlyphRun` without modifying `xb_protocol::Op`.
use std::collections::{BTreeMap, VecDeque};
use xb_protocol::{Error, Handle, MAX_OPS, Reader, Rect, Result};

pub const TAG: u32 = u32::from_le_bytes(*b"XBA1");
pub const MAX_ALPHA_GLYPHS: usize = 4096;
pub const MAX_ALPHA_GLYPH_BYTES: usize = 1024 * 1024;
pub const MAX_ALPHA_RUN_GLYPHS: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlphaGlyphDef {
    pub index: u16,
    pub width: u8,
    pub height: u8,
    pub subpixel: bool,
    pub alpha: Vec<u8>,
}

impl AlphaGlyphDef {
    pub fn check(&self) -> Result<()> {
        if usize::from(self.index) >= MAX_ALPHA_GLYPHS
            || !(1..=64).contains(&self.width)
            || !(1..=64).contains(&self.height)
        {
            return Err(Error::Bounds);
        }
        let bpp = if self.subpixel { 4 } else { 1 };
        let expected = usize::from(self.width) * usize::from(self.height) * bpp;
        if self.alpha.len() != expected {
            return Err(Error::Length);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AlphaGlyphPlacement {
    pub index: u16,
    pub x: i16,
    pub y: i16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlphaGlyphRun {
    /// Index in `Capture::frame.ops` before which this run executes.
    pub after_op: usize,
    pub dst: Handle,
    pub clip: Rect,
    pub fg: u32,
    pub glyphs: Vec<AlphaGlyphPlacement>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct GlyphKey {
    width: u8,
    height: u8,
    subpixel: bool,
    alpha: Vec<u8>,
}

/// Bounded 4096-entry host dictionary with deterministic FIFO eviction.
/// Maps unique `(width, height, alpha)` bitmaps to indices `0..4096`.
#[derive(Debug, Default)]
pub struct AlphaGlyphDict {
    by_key: BTreeMap<GlyphKey, u16>,
    slots: Vec<Option<AlphaGlyphDef>>,
    order: VecDeque<u16>,
}

impl AlphaGlyphDict {
    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }

    pub fn clear(&mut self) {
        self.by_key.clear();
        self.slots.clear();
        self.order.clear();
    }

    pub fn get(&self, index: u16) -> Option<&AlphaGlyphDef> {
        self.slots.get(usize::from(index)).and_then(Option::as_ref)
    }

    pub fn lookup(&self, width: u8, height: u8, alpha: &[u8]) -> Option<u16> {
        self.lookup_subpixel(width, height, false, alpha)
    }

    pub fn lookup_subpixel(
        &self,
        width: u8,
        height: u8,
        subpixel: bool,
        alpha: &[u8],
    ) -> Option<u16> {
        let key = GlyphKey {
            width,
            height,
            subpixel,
            alpha: alpha.to_vec(),
        };
        self.by_key.get(&key).copied()
    }

    /// Map a frame-local glyph table onto persistent dictionary slots `0..4096`.
    /// Returns `(remap, newly_defined)` where `remap[i]` is the dictionary slot
    /// for `defs[i]`. Hits in `defs` are pinned so misses within the same frame
    /// never evict another glyph used by the same frame. Leaves `self` unchanged
    /// if `max_new_defs` would be exceeded or any definition is invalid.
    pub(crate) fn insert_frame(
        &mut self,
        defs: &[AlphaGlyphDef],
        max_new_defs: usize,
    ) -> Result<(Vec<u16>, Vec<AlphaGlyphDef>)> {
        if defs.len() > MAX_ALPHA_GLYPHS {
            return Err(Error::Limit);
        }
        let mut keys = Vec::with_capacity(defs.len());
        let mut remap = vec![0u16; defs.len()];
        let mut hits = vec![false; defs.len()];
        let mut keep = vec![false; MAX_ALPHA_GLYPHS];
        let mut pending_keys: BTreeMap<GlyphKey, usize> = BTreeMap::new();
        let mut new_count = 0usize;
        for (i, def) in defs.iter().enumerate() {
            if usize::from(def.index) != i {
                return Err(Error::Bounds);
            }
            def.check()?;
            let key = GlyphKey {
                width: def.width,
                height: def.height,
                subpixel: def.subpixel,
                alpha: def.alpha.clone(),
            };
            if let Some(&slot) = self.by_key.get(&key) {
                remap[i] = slot;
                hits[i] = true;
                keep[usize::from(slot)] = true;
            } else if !pending_keys.contains_key(&key) {
                pending_keys.insert(key.clone(), i);
                new_count += 1;
            }
            keys.push(key);
        }
        if new_count > max_new_defs {
            return Err(Error::Limit);
        }
        let mut inserted_by_key: BTreeMap<GlyphKey, u16> = BTreeMap::new();
        let mut emitted = Vec::with_capacity(new_count);
        for (i, key) in keys.into_iter().enumerate() {
            if hits[i] {
                continue;
            }
            if let Some(&slot) = inserted_by_key.get(&key) {
                remap[i] = slot;
                continue;
            }
            let idx = if self.slots.len() < MAX_ALPHA_GLYPHS {
                let next = self.slots.len() as u16;
                self.slots.push(None);
                next
            } else {
                let mut chosen = None;
                for _ in 0..self.order.len() {
                    let candidate = self.order.pop_front().ok_or(Error::Limit)?;
                    if keep[usize::from(candidate)] {
                        self.order.push_back(candidate);
                    } else {
                        chosen = Some(candidate);
                        break;
                    }
                }
                let victim = chosen.ok_or(Error::Limit)?;
                if let Some(old) = self.slots[usize::from(victim)].take() {
                    let old_key = GlyphKey {
                        width: old.width,
                        height: old.height,
                        subpixel: old.subpixel,
                        alpha: old.alpha,
                    };
                    self.by_key.remove(&old_key);
                }
                victim
            };
            let def = AlphaGlyphDef {
                index: idx,
                width: key.width,
                height: key.height,
                subpixel: key.subpixel,
                alpha: key.alpha.clone(),
            };
            self.by_key.insert(key.clone(), idx);
            self.slots[usize::from(idx)] = Some(def.clone());
            self.order.push_back(idx);
            keep[usize::from(idx)] = true;
            inserted_by_key.insert(key, idx);
            remap[i] = idx;
            emitted.push(def);
        }
        Ok((remap, emitted))
    }

    /// Returns `(slot_index, inserted_or_replaced)`.
    pub fn insert(&mut self, width: u8, height: u8, alpha: &[u8]) -> Result<(u16, bool)> {
        self.insert_subpixel(width, height, false, alpha)
    }

    /// Returns `(slot_index, inserted_or_replaced)`.
    pub fn insert_subpixel(
        &mut self,
        width: u8,
        height: u8,
        subpixel: bool,
        alpha: &[u8],
    ) -> Result<(u16, bool)> {
        if !(1..=64).contains(&width) || !(1..=64).contains(&height) {
            return Err(Error::Bounds);
        }
        let bpp = if subpixel { 4 } else { 1 };
        let expected = usize::from(width) * usize::from(height) * bpp;
        if alpha.len() != expected {
            return Err(Error::Length);
        }
        let key = GlyphKey {
            width,
            height,
            subpixel,
            alpha: alpha.to_vec(),
        };
        if let Some(&idx) = self.by_key.get(&key) {
            return Ok((idx, false));
        }
        let idx = if self.slots.len() < MAX_ALPHA_GLYPHS {
            let next = self.slots.len() as u16;
            self.slots.push(None);
            next
        } else {
            let victim = self.order.pop_front().ok_or(Error::Limit)?;
            if let Some(old) = self.slots[usize::from(victim)].take() {
                let old_key = GlyphKey {
                    width: old.width,
                    height: old.height,
                    subpixel: old.subpixel,
                    alpha: old.alpha,
                };
                self.by_key.remove(&old_key);
            }
            victim
        };
        let def = AlphaGlyphDef {
            index: idx,
            width,
            height,
            subpixel,
            alpha: key.alpha.clone(),
        };
        self.by_key.insert(key, idx);
        self.slots[usize::from(idx)] = Some(def);
        self.order.push_back(idx);
        Ok((idx, true))
    }
}

pub(crate) fn parse_section(
    bytes: &[u8],
    def_count_hdr: usize,
) -> Result<(Vec<AlphaGlyphDef>, Vec<Vec<AlphaGlyphPlacement>>)> {
    if bytes.len() > MAX_ALPHA_GLYPH_BYTES {
        return Err(Error::Limit);
    }
    let mut r = Reader::new(bytes);
    let def_count = r.u32()? as usize;
    let run_count = r.u32()? as usize;
    if def_count != def_count_hdr
        || def_count > MAX_ALPHA_GLYPHS
        || run_count == 0
        || run_count > MAX_OPS
    {
        return Err(Error::Limit);
    }
    let mut defs = Vec::with_capacity(def_count);
    for expected_idx in 0..def_count {
        let meta = r.take(4)?;
        let index = u16::from_le_bytes([meta[0], meta[1]]);
        let raw_width = meta[2];
        let subpixel = (raw_width & 0x80) != 0;
        let width = raw_width & 0x7f;
        let height = meta[3];
        if usize::from(index) != expected_idx
            || !(1..=64).contains(&width)
            || !(1..=64).contains(&height)
        {
            return Err(Error::Bounds);
        }
        let bpp = if subpixel { 4 } else { 1 };
        let len = usize::from(width) * usize::from(height) * bpp;
        let alpha = r.take(len)?.to_vec();
        defs.push(AlphaGlyphDef {
            index,
            width,
            height,
            subpixel,
            alpha,
        });
    }
    let mut runs = Vec::with_capacity(run_count);
    for _ in 0..run_count {
        let count = r.u32()? as usize;
        if count == 0 || count > MAX_ALPHA_RUN_GLYPHS {
            return Err(Error::Limit);
        }
        let mut placements = Vec::with_capacity(count);
        for _ in 0..count {
            let entry = r.take(6)?;
            let index = u16::from_le_bytes([entry[0], entry[1]]);
            let x = i16::from_le_bytes([entry[2], entry[3]]);
            let y = i16::from_le_bytes([entry[4], entry[5]]);
            if usize::from(index) >= def_count {
                return Err(Error::Missing);
            }
            placements.push(AlphaGlyphPlacement { index, x, y });
        }
        runs.push(placements);
    }
    r.end()?;
    Ok((defs, runs))
}
