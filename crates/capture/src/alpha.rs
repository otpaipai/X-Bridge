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
        let expected = usize::from(self.width) * usize::from(self.height);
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

    /// Returns `(slot_index, inserted_or_replaced)`.
    pub fn insert(&mut self, width: u8, height: u8, alpha: &[u8]) -> Result<(u16, bool)> {
        if !(1..=64).contains(&width) || !(1..=64).contains(&height) {
            return Err(Error::Bounds);
        }
        let expected = usize::from(width) * usize::from(height);
        if alpha.len() != expected {
            return Err(Error::Length);
        }
        let key = GlyphKey {
            width,
            height,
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
        let width = meta[2];
        let height = meta[3];
        if usize::from(index) != expected_idx
            || !(1..=64).contains(&width)
            || !(1..=64).contains(&height)
        {
            return Err(Error::Bounds);
        }
        let len = usize::from(width) * usize::from(height);
        let alpha = r.take(len)?.to_vec();
        defs.push(AlphaGlyphDef {
            index,
            width,
            height,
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
