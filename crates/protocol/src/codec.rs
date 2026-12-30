use super::*;
use std::io::{self, Read, Write};

pub const HEADER: usize = 32;
pub const MICRO_HEADER: usize = 12;
pub const MAX_BODY: usize = 192 * 1024 * 1024;
pub const MAGIC: &[u8; 4] = b"XBR2";
pub const MICRO_MAGIC: &[u8; 2] = b"XM";
pub const FRAME: u16 = 1;
pub const APPLIED: u16 = 2;
pub const INVALIDATE: u16 = 3;
pub const PREVIEW_FRAME: u16 = 4;

/// XBR2 Phase 2 opcode IDs (12..=17) and Phase 3 progressive preview opcode (18).
pub const OP_ALPHA_GLYPH_DEF: u32 = 12;
pub const OP_GLYPH_RUN: u32 = 13;
pub const OP_CREATE_LAYER: u32 = 14;
pub const OP_UPDATE_LAYER: u32 = 15;
pub const OP_DROP_LAYER: u32 = 16;
pub const OP_SET_SCENE: u32 = 17;
pub const OP_PREVIEW_PATCH: u32 = 18;
pub const OP_COPY_LAYER: u32 = 19;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub tag: u16,
    pub flags: u32,
    pub stamp: Stamp,
    pub body: Vec<u8>,
}

impl Packet {
    pub fn can_use_micro_header(&self) -> bool {
        self.flags == 0
            && self.tag <= u8::MAX as u16
            && self.body.len() <= u8::MAX as usize
            && self.stamp.epoch <= u32::MAX as u64
            && self.stamp.frame <= u32::MAX as u64
    }

    pub fn micro_header(&self) -> Option<[u8; MICRO_HEADER]> {
        if !self.can_use_micro_header() {
            return None;
        }
        let mut head = [0u8; MICRO_HEADER];
        head[0..2].copy_from_slice(MICRO_MAGIC);
        head[2] = self.tag as u8;
        head[3] = self.body.len() as u8;
        head[4..8].copy_from_slice(&(self.stamp.epoch as u32).to_le_bytes());
        head[8..12].copy_from_slice(&(self.stamp.frame as u32).to_le_bytes());
        Some(head)
    }

    pub fn full_header(&self) -> io::Result<[u8; HEADER]> {
        if self.body.len() > MAX_BODY {
            return Err(bad(Error::Limit));
        }
        Ok(Self::encode_full_header(
            self.tag,
            self.body.len() as u32,
            self.flags,
            self.stamp,
        ))
    }

    pub fn encode_full_header(tag: u16, len_field: u32, flags: u32, stamp: Stamp) -> [u8; HEADER] {
        let mut head = [0u8; HEADER];
        head[0..4].copy_from_slice(MAGIC);
        head[4..6].copy_from_slice(&VERSION.to_le_bytes());
        head[6..8].copy_from_slice(&tag.to_le_bytes());
        head[8..12].copy_from_slice(&len_field.to_le_bytes());
        head[12..16].copy_from_slice(&flags.to_le_bytes());
        head[16..24].copy_from_slice(&stamp.epoch.to_le_bytes());
        head[24..32].copy_from_slice(&stamp.frame.to_le_bytes());
        head
    }

    pub fn header(&self) -> io::Result<Vec<u8>> {
        if let Some(micro) = self.micro_header() {
            return Ok(micro.to_vec());
        }
        Ok(self.full_header()?.to_vec())
    }

    pub fn write(&self, mut stream: impl Write) -> io::Result<()> {
        stream.write_all(&self.header()?)?;
        stream.write_all(&self.body)?;
        stream.flush()
    }

    /// Callers must supply a smaller limit until admission succeeds.
    pub fn read(mut stream: impl Read, max: usize) -> io::Result<Self> {
        let mut prefix = [0u8; 2];
        stream.read_exact(&mut prefix)?;
        let mut packet = if &prefix == MICRO_MAGIC {
            let mut header = [0u8; MICRO_HEADER];
            header[..2].copy_from_slice(&prefix);
            stream.read_exact(&mut header[2..])?;
            Self::from_micro_header(&header, max)?
        } else if prefix == MAGIC[..2] {
            let mut header = [0u8; HEADER];
            header[..2].copy_from_slice(&prefix);
            stream.read_exact(&mut header[2..])?;
            Self::from_header(&header, max)?
        } else {
            return Err(bad(Error::Unsupported));
        };
        stream.read_exact(&mut packet.body)?;
        Ok(packet)
    }

    pub fn from_micro_header(header: &[u8; MICRO_HEADER], max: usize) -> io::Result<Self> {
        if &header[..2] != MICRO_MAGIC {
            return Err(bad(Error::Unsupported));
        }
        let tag = u16::from(header[2]);
        let len = usize::from(header[3]);
        if len > max.min(MAX_BODY) {
            return Err(bad(Error::Limit));
        }
        let epoch = u64::from(u32::from_le_bytes(header[4..8].try_into().unwrap()));
        let frame = u64::from(u32::from_le_bytes(header[8..12].try_into().unwrap()));
        Ok(Self {
            tag,
            flags: 0,
            stamp: Stamp { epoch, frame },
            body: vec![0; len],
        })
    }

    pub fn parse_header_fields(header: &[u8; HEADER]) -> io::Result<(u16, u32, u32, Stamp)> {
        let mut r = Reader::new(header);
        if r.take(4).map_err(bad)? != MAGIC || r.u16().map_err(bad)? != VERSION {
            return Err(bad(Error::Unsupported));
        }
        let tag = r.u16().map_err(bad)?;
        let len_field = r.u32().map_err(bad)?;
        let flags = r.u32().map_err(bad)?;
        let stamp = Stamp {
            epoch: r.u64().map_err(bad)?,
            frame: r.u64().map_err(bad)?,
        };
        Ok((tag, len_field, flags, stamp))
    }

    pub fn from_header(header: &[u8; HEADER], max: usize) -> io::Result<Self> {
        let (tag, raw_len, flags, stamp) = Self::parse_header_fields(header)?;
        let len = raw_len as usize;
        if len > max.min(MAX_BODY) {
            return Err(bad(Error::Limit));
        }
        let body = vec![0; len];
        Ok(Self {
            tag,
            flags,
            stamp,
            body,
        })
    }
}

fn bad(e: Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}

pub struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Self(b)
    }
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (part, rest) = self.0.split_at_checked(n).ok_or(Error::Length)?;
        self.0 = rest;
        Ok(part)
    }
    pub fn end(self) -> Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(Error::Length)
        }
    }
    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn i16(&mut self) -> Result<i16> {
        Ok(i16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn handle(&mut self) -> Result<Handle> {
        Ok(Handle {
            id: self.u32()?,
            generation: self.u32()?,
        })
    }
    pub fn size(&mut self) -> Result<Size> {
        Ok(Size {
            w: self.u32()?,
            h: self.u32()?,
        })
    }
    pub fn rect(&mut self) -> Result<Rect> {
        let x = i32::from(self.i16()?);
        let y = i32::from(self.i16()?);
        let size = Size {
            w: u32::from(self.u16()?),
            h: u32::from(self.u16()?),
        };
        if size.pixels()? > MAX_PIXELS {
            return Err(Error::Bounds);
        }
        Ok(Rect { x, y, size })
    }
}

fn words(v: &mut Vec<u8>, fields: &[u32]) {
    for x in fields {
        v.extend(x.to_le_bytes());
    }
}
fn op_header(v: &mut Vec<u8>, tag: u32, dst: Handle) {
    words(v, &[tag, dst.id, dst.generation]);
}
fn rect(v: &mut Vec<u8>, r: Rect) -> Result<()> {
    let x = i16::try_from(r.x).map_err(|_| Error::Bounds)?;
    let y = i16::try_from(r.y).map_err(|_| Error::Bounds)?;
    let w = u16::try_from(r.size.w).map_err(|_| Error::Bounds)?;
    let h = u16::try_from(r.size.h).map_err(|_| Error::Bounds)?;
    if r.size.pixels()? > MAX_PIXELS {
        return Err(Error::Bounds);
    }
    v.extend(x.to_le_bytes());
    v.extend(y.to_le_bytes());
    v.extend(w.to_le_bytes());
    v.extend(h.to_le_bytes());
    Ok(())
}

/// Conservative exact upper bound on the uncompressed wire body bytes of a
/// single [`Op`], matching [`encode_frame_options_into`] (including op header,
/// metadata, and XEDA length-prefix margin on `Op::Patch`).
pub fn estimate_op_body_bytes(op: &Op) -> Result<usize> {
    let body = match op {
        Op::Create { .. } => 20usize,
        Op::Drop(_) | Op::DropLayer(_) => 12,
        Op::DefineMask(bitmap) => {
            bitmap.check()?;
            20usize
                .checked_add(bitmap.rows.len().checked_mul(4).ok_or(Error::Limit)?)
                .ok_or(Error::Limit)?
        }
        Op::Mask { .. } => 32,
        Op::Fill { .. } => 24,
        Op::Logic { .. } => 28,
        Op::Line { .. } => 44,
        Op::Copy { rects, .. } => 24usize
            .checked_add(rects.len().checked_mul(12).ok_or(Error::Limit)?)
            .ok_or(Error::Limit)?,
        Op::Scroll(patch) => {
            let bytes = patch
                .rect()
                .size
                .pixels()?
                .checked_mul(4)
                .ok_or(Error::Limit)?;
            36usize.checked_add(bytes).ok_or(Error::Limit)?
        }
        Op::Patch { rect, bgra, .. } => {
            let bytes = rect.size.pixels()?.checked_mul(4).ok_or(Error::Limit)?;
            if bgra.len() != bytes {
                return Err(Error::Length);
            }
            // Account for XEDA length word margin (`tag=10` adds 4 bytes over raw `tag=5`).
            24usize.checked_add(bytes).ok_or(Error::Limit)?
        }
        Op::DefineAlphaGlyph(glyph) => {
            glyph.check()?;
            16usize.checked_add(glyph.alpha.len()).ok_or(Error::Limit)?
        }
        Op::GlyphRun { glyphs, .. } => {
            if glyphs.is_empty() {
                return Err(Error::Length);
            }
            if glyphs.len() > MAX_GLYPH_RUN {
                return Err(Error::Limit);
            }
            26usize
                .checked_add(glyphs.len().checked_mul(6).ok_or(Error::Limit)?)
                .ok_or(Error::Limit)?
        }
        Op::CreateLayer { .. } => 17,
        Op::CopyLayer { .. } => 24,
        Op::UpdateLayer { rect, data, .. } => {
            let bytes = rect.size.pixels()?.checked_mul(4).ok_or(Error::Limit)?;
            if data.len() != bytes {
                return Err(Error::Length);
            }
            24usize.checked_add(bytes).ok_or(Error::Limit)?
        }
        Op::SetScene(placements) => {
            if placements.len() > MAX_LAYERS {
                return Err(Error::Limit);
            }
            let mut total = 14usize;
            for p in placements {
                if p.clip.len() > MAX_SCENE_CLIPS {
                    return Err(Error::Limit);
                }
                let entry = 15usize
                    .checked_add(p.clip.len().checked_mul(8).ok_or(Error::Limit)?)
                    .ok_or(Error::Limit)?;
                total = total.checked_add(entry).ok_or(Error::Limit)?;
            }
            total
        }
        Op::PreviewPatch {
            dst,
            rect,
            sample_size,
            data,
        } => {
            if *dst != ROOT && (dst.id == 0 || dst.generation == 0) {
                return Err(Error::Generation);
            }
            rect.size.pixels()?;
            if sample_size.w != rect.size.w.div_ceil(2) || sample_size.h != rect.size.h.div_ceil(2)
            {
                return Err(Error::Bounds);
            }
            let bytes = sample_size.pixels()?.checked_mul(4).ok_or(Error::Limit)?;
            if data.len() != bytes {
                return Err(Error::Length);
            }
            // op_header (12) + rect (8) + sample_size (4) + xeda_len (4) = 28
            28usize.checked_add(bytes).ok_or(Error::Limit)?
        }
    };
    Ok(body)
}

/// Conservative exact upper bound on the expanded uncompressed wire body size
/// of `f`, including the 20-byte frame header and every op header/payload.
pub fn estimate_frame_body_bytes(f: &Frame) -> Result<usize> {
    if f.ops.len() > MAX_OPS {
        return Err(Error::Limit);
    }
    let mut total = 20usize;
    let mut budget = MAX_OPS;
    for op in &f.ops {
        let op_cost = match op {
            Op::Copy { rects, .. } => rects.len().max(1),
            _ => 1,
        };
        budget = budget.checked_sub(op_cost).ok_or(Error::Limit)?;
        total = total
            .checked_add(estimate_op_body_bytes(op)?)
            .ok_or(Error::Limit)?;
    }
    Ok(total)
}

/// Verify that `f`'s expanded body estimate fits within `max_body.min(MAX_BODY)`.
pub fn check_frame_body_limit(f: &Frame, max_body: usize) -> Result<()> {
    let limit = max_body.min(MAX_BODY);
    if estimate_frame_body_bytes(f)? > limit {
        return Err(Error::Limit);
    }
    Ok(())
}

pub fn encode_frame(f: &Frame) -> Result<Packet> {
    let mut body = Vec::new();
    let mut image_enc = None;
    let mut tile_buf = Vec::new();
    encode_frame_options_into(f, false, false, &mut body, &mut image_enc, &mut tile_buf)?;
    Ok(Packet {
        tag: FRAME,
        flags: 0,
        stamp: f.stamp,
        body,
    })
}

pub(crate) fn encode_frame_options_into(
    f: &Frame,
    xeda: bool,
    row_delta: bool,
    v: &mut Vec<u8>,
    image_enc: &mut Option<xb_image_codec::EncoderScratch>,
    tile_buf: &mut Vec<u8>,
) -> Result<bool> {
    if f.ops.len() > MAX_OPS {
        return Err(Error::Limit);
    }
    let mut used_delta = false;
    v.clear();
    v.extend(f.base.to_le_bytes());
    words(v, &[f.size.w, f.size.h, f.ops.len() as u32]);
    let mut budget = MAX_OPS;
    let mut expanded = MAX_BODY;
    for op in &f.ops {
        budget = budget.checked_sub(1).ok_or(Error::Limit)?;
        match op {
            Op::Create { dst, size } => {
                op_header(v, 1, *dst);
                words(v, &[size.w, size.h]);
            }
            Op::Drop(dst) => op_header(v, 2, *dst),
            Op::DefineMask(bitmap) => {
                bitmap.check()?;
                op_header(v, 8, ROOT);
                words(v, &[bitmap.width, bitmap.rows.len() as u32]);
                words(v, &bitmap.rows);
            }
            Op::Mask {
                dst,
                rect: r,
                index,
                fg,
                bg,
            } => {
                if *index as usize >= 2 * MAX_MASKS {
                    return Err(Error::Bounds);
                }
                if *fg > 0xffffff || bg.is_some_and(|value| value > 0xffffff) {
                    return Err(Error::Pixels);
                }
                op_header(v, 9, *dst);
                rect(v, *r)?;
                words(v, &[*index, *fg, bg.unwrap_or(TRANSPARENT)]);
            }
            Op::Fill { dst, rect: r, rgb } => {
                op_header(v, 3, *dst);
                rect(v, *r)?;
                words(v, &[*rgb]);
            }
            Op::Logic {
                dst,
                rect: r,
                logic,
            } => {
                op_header(v, 6, *dst);
                rect(v, *r)?;
                words(v, &[logic.and, logic.xor]);
            }
            Op::Line {
                dst,
                segment: s,
                logic,
            } => {
                op_header(v, 7, *dst);
                words(
                    v,
                    &[
                        s.x as u32,
                        s.y as u32,
                        s.dx as u32,
                        s.dy as u32,
                        s.error as u32,
                        s.count,
                        logic.and,
                        logic.xor,
                    ],
                );
            }
            Op::Copy { src, dst, rects } => {
                budget = budget
                    .checked_sub(rects.len().checked_sub(1).ok_or(Error::Length)?)
                    .ok_or(Error::Limit)?;
                op_header(v, 4, *dst);
                words(v, &[src.id, src.generation, rects.len() as u32]);
                for b in rects {
                    let sx = i16::try_from(b.sx).map_err(|_| Error::Bounds)?;
                    let sy = i16::try_from(b.sy).map_err(|_| Error::Bounds)?;
                    v.extend(sx.to_le_bytes());
                    v.extend(sy.to_le_bytes());
                    rect(v, b.to)?;
                }
            }
            Op::Scroll(patch) => {
                let r = patch.rect();
                if f.base == 0 {
                    return Err(Error::Sequence);
                }
                r.checked(f.size)?;
                let (dx, dy) = patch.offset();
                let bgra = patch.data();
                expanded = expanded.checked_sub(bgra.len()).ok_or(Error::Limit)?;
                op_header(v, 11, ROOT);
                rect(v, r)?;
                words(v, &[dx as u32, dy as u32, patch.key()]);
                if xeda
                    && match xb_image_codec::encode_into(
                        r.size.w,
                        r.size.h,
                        bgra,
                        image_enc.get_or_insert_with(xb_image_codec::EncoderScratch::new),
                        tile_buf,
                    ) {
                        Ok(written) => written,
                        Err(xb_image_codec::Error::Geometry) => false,
                        Err(_) => return Err(Error::Pixels),
                    }
                {
                    if 4 + tile_buf.len() > MAX_BODY.saturating_sub(v.len()) {
                        return Err(Error::Limit);
                    }
                    words(v, &[tile_buf.len() as u32]);
                    v.extend_from_slice(tile_buf);
                } else {
                    words(v, &[0]);
                    if bgra.len() > MAX_BODY.saturating_sub(v.len()) {
                        return Err(Error::Limit);
                    }
                    v.extend_from_slice(bgra);
                }
            }
            Op::Patch { dst, rect: r, bgra } => {
                if bgra.len() != r.size.pixels()? * 4 {
                    return Err(Error::Length);
                }
                expanded = expanded.checked_sub(bgra.len()).ok_or(Error::Limit)?;
                if xeda
                    && *dst == ROOT
                    && bgra.len() >= 4096
                    && match xb_image_codec::encode_into(
                        r.size.w,
                        r.size.h,
                        bgra,
                        image_enc.get_or_insert_with(xb_image_codec::EncoderScratch::new),
                        tile_buf,
                    ) {
                        Ok(written) => written,
                        Err(xb_image_codec::Error::Geometry) => false,
                        Err(_) => return Err(Error::Pixels),
                    }
                {
                    op_header(v, 10, *dst);
                    rect(v, *r)?;
                    if 4 + tile_buf.len() > MAX_BODY.saturating_sub(v.len()) {
                        return Err(Error::Limit);
                    }
                    words(v, &[tile_buf.len() as u32]);
                    v.extend_from_slice(tile_buf);
                    continue;
                }
                op_header(v, 5, *dst);
                rect(v, *r)?;
                if bgra.len() > MAX_BODY.saturating_sub(v.len()) {
                    return Err(Error::Limit);
                }
                if row_delta && r.size.w >= 4 && bgra.len() >= 1024 {
                    used_delta = true;
                    let stride = r.size.w as usize * 4;
                    v.reserve(bgra.len());
                    for row in bgra.chunks_exact(stride) {
                        v.extend_from_slice(&row[..4]);
                        for i in 4..stride {
                            v.push(row[i].wrapping_sub(row[i - 4]));
                        }
                    }
                } else {
                    v.extend(bgra);
                }
            }
            Op::DefineAlphaGlyph(glyph) => {
                glyph.check()?;
                expanded = expanded
                    .checked_sub(glyph.alpha.len())
                    .ok_or(Error::Limit)?;
                op_header(v, OP_ALPHA_GLYPH_DEF, ROOT);
                if 4 + glyph.alpha.len() > MAX_BODY.saturating_sub(v.len()) {
                    return Err(Error::Limit);
                }
                v.extend(glyph.index.to_le_bytes());
                v.push(glyph.width | if glyph.subpixel { 0x80 } else { 0 });
                v.push(glyph.height);
                v.extend_from_slice(&glyph.alpha);
            }
            Op::GlyphRun {
                dst,
                clip,
                fg,
                glyphs,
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
                let needed = 6 + glyphs.len() * 6;
                if 20 + needed > MAX_BODY.saturating_sub(v.len()) {
                    return Err(Error::Limit);
                }
                op_header(v, OP_GLYPH_RUN, *dst);
                rect(v, *clip)?;
                words(v, &[*fg]);
                v.extend((glyphs.len() as u16).to_le_bytes());
                for g in glyphs {
                    if usize::from(g.index) >= MAX_ALPHA_GLYPHS {
                        return Err(Error::Bounds);
                    }
                    v.extend(g.index.to_le_bytes());
                    v.extend(g.x.to_le_bytes());
                    v.extend(g.y.to_le_bytes());
                }
            }
            Op::CreateLayer {
                layer,
                size,
                opaque,
            } => {
                if layer.id == 0 || layer.generation == 0 {
                    return Err(Error::Generation);
                }
                if size.pixels()? > MAX_PIXELS {
                    return Err(Error::Limit);
                }
                let w = u16::try_from(size.w).map_err(|_| Error::Bounds)?;
                let h = u16::try_from(size.h).map_err(|_| Error::Bounds)?;
                op_header(v, OP_CREATE_LAYER, *layer);
                v.extend(w.to_le_bytes());
                v.extend(h.to_le_bytes());
                v.push(u8::from(*opaque));
            }
            Op::UpdateLayer {
                layer,
                rect: r,
                data,
            } => {
                if layer.id == 0 || layer.generation == 0 {
                    return Err(Error::Generation);
                }
                if data.len() != r.size.pixels()? * 4 {
                    return Err(Error::Length);
                }
                expanded = expanded.checked_sub(data.len()).ok_or(Error::Limit)?;
                op_header(v, OP_UPDATE_LAYER, *layer);
                rect(v, *r)?;
                if xeda
                    && match xb_image_codec::encode_into(
                        r.size.w,
                        r.size.h,
                        data,
                        image_enc.get_or_insert_with(xb_image_codec::EncoderScratch::new),
                        tile_buf,
                    ) {
                        Ok(written) => written,
                        Err(xb_image_codec::Error::Geometry) => false,
                        Err(_) => return Err(Error::Pixels),
                    }
                {
                    if 4 + tile_buf.len() > MAX_BODY.saturating_sub(v.len()) {
                        return Err(Error::Limit);
                    }
                    words(v, &[tile_buf.len() as u32]);
                    v.extend_from_slice(tile_buf);
                } else {
                    words(v, &[0]);
                    if data.len() > MAX_BODY.saturating_sub(v.len()) {
                        return Err(Error::Limit);
                    }
                    v.extend_from_slice(data);
                }
            }
            Op::CopyLayer { layer, blit } => {
                if f.base == 0 {
                    return Err(Error::Sequence);
                }
                if layer.id == 0 || layer.generation == 0 {
                    return Err(Error::Generation);
                }
                op_header(v, OP_COPY_LAYER, *layer);
                v.extend(
                    i16::try_from(blit.sx)
                        .map_err(|_| Error::Bounds)?
                        .to_le_bytes(),
                );
                v.extend(
                    i16::try_from(blit.sy)
                        .map_err(|_| Error::Bounds)?
                        .to_le_bytes(),
                );
                rect(v, blit.to)?;
            }
            Op::DropLayer(layer) => {
                if layer.id == 0 || layer.generation == 0 {
                    return Err(Error::Generation);
                }
                op_header(v, OP_DROP_LAYER, *layer);
            }
            Op::SetScene(placements) => {
                if placements.len() > MAX_LAYERS {
                    return Err(Error::Limit);
                }
                op_header(v, OP_SET_SCENE, ROOT);
                v.extend((placements.len() as u16).to_le_bytes());
                for p in placements {
                    if p.layer.id == 0 || p.layer.generation == 0 {
                        return Err(Error::Generation);
                    }
                    if p.clip.len() > MAX_SCENE_CLIPS {
                        return Err(Error::Limit);
                    }
                    words(v, &[p.layer.id, p.layer.generation]);
                    v.extend(p.x.to_le_bytes());
                    v.extend(p.y.to_le_bytes());
                    v.push(p.opacity);
                    v.extend((p.clip.len() as u16).to_le_bytes());
                    for c in &p.clip {
                        rect(v, *c)?;
                    }
                }
            }
            Op::PreviewPatch {
                dst,
                rect: r,
                sample_size,
                data,
            } => {
                if *dst != ROOT && (dst.id == 0 || dst.generation == 0) {
                    return Err(Error::Generation);
                }
                r.size.pixels()?;
                if sample_size.w != r.size.w.div_ceil(2) || sample_size.h != r.size.h.div_ceil(2) {
                    return Err(Error::Bounds);
                }
                let bytes = sample_size.pixels()?.checked_mul(4).ok_or(Error::Limit)?;
                if data.len() != bytes {
                    return Err(Error::Length);
                }
                let sw = u16::try_from(sample_size.w).map_err(|_| Error::Bounds)?;
                let sh = u16::try_from(sample_size.h).map_err(|_| Error::Bounds)?;
                expanded = expanded.checked_sub(bytes).ok_or(Error::Limit)?;
                op_header(v, OP_PREVIEW_PATCH, *dst);
                rect(v, *r)?;
                v.extend(sw.to_le_bytes());
                v.extend(sh.to_le_bytes());
                if xeda
                    && match xb_image_codec::encode_into(
                        sample_size.w,
                        sample_size.h,
                        data,
                        image_enc.get_or_insert_with(xb_image_codec::EncoderScratch::new),
                        tile_buf,
                    ) {
                        Ok(written) => written,
                        Err(xb_image_codec::Error::Geometry) => false,
                        Err(_) => return Err(Error::Pixels),
                    }
                {
                    if 4 + tile_buf.len() > MAX_BODY.saturating_sub(v.len()) {
                        return Err(Error::Limit);
                    }
                    words(v, &[tile_buf.len() as u32]);
                    v.extend_from_slice(tile_buf);
                } else {
                    words(v, &[0]);
                    if data.len() > MAX_BODY.saturating_sub(v.len()) {
                        return Err(Error::Limit);
                    }
                    v.extend_from_slice(data);
                }
            }
        }
    }
    if v.len() > MAX_BODY {
        return Err(Error::Limit);
    }
    Ok(used_delta)
}

pub fn decode_frame(p: &Packet) -> Result<Frame> {
    if p.tag != FRAME || p.flags != 0 {
        return Err(Error::Unsupported);
    }
    let mut image_dec = None;
    let mut image_pool = Vec::new();
    decode_frame_body(p.stamp, &p.body, false, &mut image_dec, &mut image_pool)
}

fn take_reusable_buf(pool: &mut Vec<Vec<u8>>, len: usize) -> Vec<u8> {
    if let Some(pos) = pool.iter().position(|b| b.len() == len) {
        pool.swap_remove(pos)
    } else {
        vec![0; len]
    }
}

fn return_reusable_buf(pool: &mut Vec<Vec<u8>>, buf: Vec<u8>) {
    if pool.len() < 4 && buf.len() >= 4096 {
        pool.push(buf);
    }
}

pub(crate) fn decode_frame_body(
    stamp: Stamp,
    body: &[u8],
    row_delta: bool,
    image_dec: &mut Option<xb_image_codec::DecoderScratch>,
    image_pool: &mut Vec<Vec<u8>>,
) -> Result<Frame> {
    if body.len() > MAX_BODY {
        return Err(Error::Limit);
    }
    let mut restored_delta = false;
    let mut r = Reader::new(body);
    let base = r.u64()?;
    let size = r.size()?;
    let n = r.u32()? as usize;
    let mut budget = MAX_OPS.checked_sub(n).ok_or(Error::Limit)?;
    let mut expanded = MAX_BODY;
    let mut ops = Vec::with_capacity(n);
    for _ in 0..n {
        let tag = r.u32()?;
        let dst = r.handle()?;
        ops.push(match tag {
            1 => Op::Create {
                dst,
                size: r.size()?,
            },
            2 => Op::Drop(dst),
            8 if dst == ROOT => {
                let width = r.u32()?;
                let h = r.u32()?;
                if !(1..=64).contains(&h) {
                    return Err(Error::Bounds);
                }
                let rows = (0..h).map(|_| r.u32()).collect::<Result<_>>()?;
                let bitmap = Bitmap { width, rows };
                bitmap.check()?;
                Op::DefineMask(bitmap)
            }
            9 => {
                let rect = r.rect()?;
                let index = r.u32()?;
                if index as usize >= 2 * MAX_MASKS {
                    return Err(Error::Bounds);
                }
                let fg = r.u32()?;
                let bg = r.u32()?;
                if fg > 0xffffff || (bg > 0xffffff && bg != TRANSPARENT) {
                    return Err(Error::Pixels);
                }
                Op::Mask {
                    dst,
                    rect,
                    index,
                    fg,
                    bg: (bg != TRANSPARENT).then_some(bg),
                }
            }
            3 => Op::Fill {
                dst,
                rect: r.rect()?,
                rgb: r.u32()?,
            },
            4 => {
                let src = r.handle()?;
                let count = r.u32()? as usize;
                budget = budget
                    .checked_sub(count.checked_sub(1).ok_or(Error::Length)?)
                    .ok_or(Error::Limit)?;
                let mut rects = Vec::with_capacity(count);
                for _ in 0..count {
                    rects.push(Blit {
                        sx: i32::from(r.i16()?),
                        sy: i32::from(r.i16()?),
                        to: r.rect()?,
                    });
                }
                Op::Copy { src, dst, rects }
            }
            11 => {
                if dst != ROOT || base == 0 {
                    return Err(Error::Sequence);
                }
                let area = r.rect()?;
                let bytes = area.checked(size)? * 4;
                expanded = expanded.checked_sub(bytes).ok_or(Error::Limit)?;
                let dx = r.u32()? as i32;
                let dy = r.u32()? as i32;
                let key = r.u32()?;
                let len = r.u32()? as usize;
                let data = if len == 0 {
                    let mut out = take_reusable_buf(image_pool, bytes);
                    out.copy_from_slice(r.take(bytes)?);
                    out
                } else {
                    if len >= bytes {
                        return Err(Error::Length);
                    }
                    let dec = image_dec.get_or_insert_with(xb_image_codec::DecoderScratch::new);
                    let mut out = take_reusable_buf(image_pool, bytes);
                    if xb_image_codec::decode_into_with_scratch(
                        area.size.w,
                        area.size.h,
                        r.take(len)?,
                        &mut out,
                        dec,
                    )
                    .is_err()
                    {
                        return_reusable_buf(image_pool, out);
                        return Err(Error::Pixels);
                    }
                    out
                };
                Op::Scroll(Scroll::new(area, dx, dy, key, data)?)
            }
            5 | 10 => {
                let rect = r.rect()?;
                let bytes = rect.size.pixels()? * 4;
                expanded = expanded.checked_sub(bytes).ok_or(Error::Limit)?;
                let bgra = if tag == 10 {
                    if dst != ROOT || size.pixels()? > MAX_PIXELS {
                        return Err(Error::Bounds);
                    }
                    rect.checked(size)?;
                    let len = r.u32()? as usize;
                    let dec = image_dec.get_or_insert_with(xb_image_codec::DecoderScratch::new);
                    let mut out = take_reusable_buf(image_pool, bytes);
                    if xb_image_codec::decode_into_with_scratch(
                        rect.size.w,
                        rect.size.h,
                        r.take(len)?,
                        &mut out,
                        dec,
                    )
                    .is_err()
                    {
                        return_reusable_buf(image_pool, out);
                        return Err(Error::Pixels);
                    }
                    out
                } else {
                    let raw = r.take(bytes)?;
                    if row_delta && rect.size.w >= 4 && bytes >= 1024 {
                        restored_delta = true;
                        let stride = rect.size.w as usize * 4;
                        let mut out = take_reusable_buf(image_pool, bytes);
                        for (src_row, dst_row) in
                            raw.chunks_exact(stride).zip(out.chunks_exact_mut(stride))
                        {
                            dst_row[..4].copy_from_slice(&src_row[..4]);
                            for i in 4..stride {
                                dst_row[i] = src_row[i].wrapping_add(dst_row[i - 4]);
                            }
                        }
                        out
                    } else {
                        let mut out = take_reusable_buf(image_pool, bytes);
                        out.copy_from_slice(raw);
                        out
                    }
                };
                Op::Patch { dst, rect, bgra }
            }
            6 => Op::Logic {
                dst,
                rect: r.rect()?,
                logic: Logic {
                    and: r.u32()?,
                    xor: r.u32()?,
                }
                .checked()?,
            },
            7 => {
                let x = r.u32()? as i32;
                let y = r.u32()? as i32;
                let dx = r.u32()? as i32;
                let dy = r.u32()? as i32;
                let error = r.u32()? as i32;
                let count = r.u32()?;
                if count == 0 || count > MAX_SIDE {
                    return Err(Error::Length);
                }
                Op::Line {
                    dst,
                    segment: Segment {
                        x,
                        y,
                        dx,
                        dy,
                        error,
                        count,
                    },
                    logic: Logic {
                        and: r.u32()?,
                        xor: r.u32()?,
                    }
                    .checked()?,
                }
            }
            OP_ALPHA_GLYPH_DEF if dst == ROOT => {
                let index = r.u16()?;
                let raw_width = r.u8()?;
                let subpixel = raw_width & 0x80 != 0;
                let width = raw_width & 0x7f;
                let height = r.u8()?;
                if usize::from(index) >= MAX_ALPHA_GLYPHS
                    || !(1..=MAX_ALPHA_GLYPH_SIDE).contains(&width)
                    || !(1..=MAX_ALPHA_GLYPH_SIDE).contains(&height)
                {
                    return Err(Error::Bounds);
                }
                let pixels = usize::from(width) * usize::from(height);
                let len = if subpixel { pixels * 4 } else { pixels };
                expanded = expanded.checked_sub(len).ok_or(Error::Limit)?;
                let alpha = r.take(len)?.to_vec();
                Op::DefineAlphaGlyph(AlphaGlyph {
                    index,
                    width,
                    height,
                    subpixel,
                    alpha,
                })
            }
            OP_GLYPH_RUN => {
                let clip = r.rect()?;
                let fg = r.u32()?;
                if fg > 0xffffff {
                    return Err(Error::Pixels);
                }
                let count = usize::from(r.u16()?);
                if count == 0 {
                    return Err(Error::Length);
                }
                if count > MAX_GLYPH_RUN {
                    return Err(Error::Limit);
                }
                let mut glyphs = Vec::with_capacity(count);
                for _ in 0..count {
                    let index = r.u16()?;
                    if usize::from(index) >= MAX_ALPHA_GLYPHS {
                        return Err(Error::Bounds);
                    }
                    let x = r.i16()?;
                    let y = r.i16()?;
                    glyphs.push(GlyphPlacement { index, x, y });
                }
                Op::GlyphRun {
                    dst,
                    clip,
                    fg,
                    glyphs,
                }
            }
            OP_CREATE_LAYER => {
                if dst.id == 0 || dst.generation == 0 {
                    return Err(Error::Generation);
                }
                let size = Size {
                    w: u32::from(r.u16()?),
                    h: u32::from(r.u16()?),
                };
                if size.pixels()? > MAX_PIXELS {
                    return Err(Error::Limit);
                }
                let opaque = match r.u8()? {
                    0 => false,
                    1 => true,
                    _ => return Err(Error::Unsupported),
                };
                Op::CreateLayer {
                    layer: dst,
                    size,
                    opaque,
                }
            }
            OP_UPDATE_LAYER => {
                if dst.id == 0 || dst.generation == 0 {
                    return Err(Error::Generation);
                }
                let rect = r.rect()?;
                let bytes = rect.size.pixels()? * 4;
                expanded = expanded.checked_sub(bytes).ok_or(Error::Limit)?;
                let len = r.u32()? as usize;
                let data = if len == 0 {
                    let raw = r.take(bytes)?;
                    let mut out = take_reusable_buf(image_pool, bytes);
                    out.copy_from_slice(raw);
                    out
                } else {
                    if len >= bytes {
                        return Err(Error::Length);
                    }
                    let payload = r.take(len)?;
                    let dec = image_dec.get_or_insert_with(xb_image_codec::DecoderScratch::new);
                    let mut out = take_reusable_buf(image_pool, bytes);
                    if xb_image_codec::decode_into_with_scratch(
                        rect.size.w,
                        rect.size.h,
                        payload,
                        &mut out,
                        dec,
                    )
                    .is_err()
                    {
                        return_reusable_buf(image_pool, out);
                        return Err(Error::Pixels);
                    }
                    out
                };
                Op::UpdateLayer {
                    layer: dst,
                    rect,
                    data,
                }
            }
            OP_COPY_LAYER => {
                if base == 0 {
                    return Err(Error::Sequence);
                }
                if dst.id == 0 || dst.generation == 0 {
                    return Err(Error::Generation);
                }
                Op::CopyLayer {
                    layer: dst,
                    blit: Blit {
                        sx: i32::from(r.i16()?),
                        sy: i32::from(r.i16()?),
                        to: r.rect()?,
                    },
                }
            }
            OP_DROP_LAYER => {
                if dst.id == 0 || dst.generation == 0 {
                    return Err(Error::Generation);
                }
                Op::DropLayer(dst)
            }
            OP_SET_SCENE if dst == ROOT => {
                let count = usize::from(r.u16()?);
                if count > MAX_LAYERS {
                    return Err(Error::Limit);
                }
                let mut placements = Vec::with_capacity(count);
                for _ in 0..count {
                    let layer = r.handle()?;
                    if layer.id == 0 || layer.generation == 0 {
                        return Err(Error::Generation);
                    }
                    let x = r.i16()?;
                    let y = r.i16()?;
                    let opacity = r.u8()?;
                    let clip_count = usize::from(r.u16()?);
                    if clip_count > MAX_SCENE_CLIPS {
                        return Err(Error::Limit);
                    }
                    let mut clip = Vec::with_capacity(clip_count);
                    for _ in 0..clip_count {
                        clip.push(r.rect()?);
                    }
                    placements.push(LayerPlacement {
                        layer,
                        x,
                        y,
                        clip,
                        opacity,
                    });
                }
                Op::SetScene(placements)
            }
            OP_PREVIEW_PATCH => {
                if dst != ROOT && (dst.id == 0 || dst.generation == 0) {
                    return Err(Error::Generation);
                }
                let rect = r.rect()?;
                if dst == ROOT {
                    rect.checked(size)?;
                }
                let sample_size = Size {
                    w: u32::from(r.u16()?),
                    h: u32::from(r.u16()?),
                };
                if sample_size.w != rect.size.w.div_ceil(2)
                    || sample_size.h != rect.size.h.div_ceil(2)
                {
                    return Err(Error::Bounds);
                }
                let bytes = sample_size.pixels()?.checked_mul(4).ok_or(Error::Limit)?;
                expanded = expanded.checked_sub(bytes).ok_or(Error::Limit)?;
                let len = r.u32()? as usize;
                let data = if len == 0 {
                    let raw = r.take(bytes)?;
                    let mut out = take_reusable_buf(image_pool, bytes);
                    out.copy_from_slice(raw);
                    out
                } else {
                    if len >= bytes {
                        return Err(Error::Length);
                    }
                    let payload = r.take(len)?;
                    let dec = image_dec.get_or_insert_with(xb_image_codec::DecoderScratch::new);
                    let mut out = take_reusable_buf(image_pool, bytes);
                    if xb_image_codec::decode_into_with_scratch(
                        sample_size.w,
                        sample_size.h,
                        payload,
                        &mut out,
                        dec,
                    )
                    .is_err()
                    {
                        return_reusable_buf(image_pool, out);
                        return Err(Error::Pixels);
                    }
                    out
                };
                Op::PreviewPatch {
                    dst,
                    rect,
                    sample_size,
                    data,
                }
            }
            _ => return Err(Error::Unsupported),
        });
    }
    r.end()?;
    if row_delta && !restored_delta {
        return Err(Error::Unsupported);
    }
    Ok(Frame {
        stamp,
        base,
        size,
        ops,
    })
}

pub fn applied(stamp: Stamp, success: bool) -> Packet {
    Packet {
        tag: if success { APPLIED } else { INVALIDATE },
        flags: 0,
        stamp,
        body: Vec::new(),
    }
}

pub fn parse_applied(p: &Packet) -> Result<(Stamp, bool)> {
    if p.flags != 0 || !p.body.is_empty() || !matches!(p.tag, APPLIED | INVALIDATE) {
        return Err(Error::Ack);
    }
    Ok((p.stamp, p.tag == APPLIED))
}
