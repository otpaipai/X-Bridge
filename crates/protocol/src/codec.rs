use super::*;
use std::io::{self, Read, Write};

pub const HEADER: usize = 32;
pub const MAX_BODY: usize = 72 * 1024 * 1024;
const MAGIC: &[u8; 4] = b"XBR1";
pub const FRAME: u16 = 1;
pub const APPLIED: u16 = 2;
pub const INVALIDATE: u16 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub tag: u16,
    pub flags: u32,
    pub stamp: Stamp,
    pub body: Vec<u8>,
}

impl Packet {
    pub fn header(&self) -> io::Result<Vec<u8>> {
        if self.body.len() > MAX_BODY {
            return Err(bad(Error::Limit));
        }
        let mut head = Vec::with_capacity(HEADER);
        head.extend(MAGIC);
        head.extend(VERSION.to_le_bytes());
        head.extend(self.tag.to_le_bytes());
        head.extend((self.body.len() as u32).to_le_bytes());
        head.extend(self.flags.to_le_bytes());
        head.extend(self.stamp.epoch.to_le_bytes());
        head.extend(self.stamp.frame.to_le_bytes());
        Ok(head)
    }
    pub fn write(&self, mut stream: impl Write) -> io::Result<()> {
        stream.write_all(&self.header()?)?;
        stream.write_all(&self.body)?;
        stream.flush()
    }

    /// Callers must supply a smaller limit until admission succeeds.
    pub fn read(mut stream: impl Read, max: usize) -> io::Result<Self> {
        let mut header = [0; HEADER];
        stream.read_exact(&mut header)?;
        let mut packet = Self::from_header(&header, max)?;
        stream.read_exact(&mut packet.body)?;
        Ok(packet)
    }

    pub fn from_header(header: &[u8; HEADER], max: usize) -> io::Result<Self> {
        let mut r = Reader::new(header);
        if r.take(4).map_err(bad)? != MAGIC || r.u16().map_err(bad)? != VERSION {
            return Err(bad(Error::Unsupported));
        }
        let tag = r.u16().map_err(bad)?;
        let len = r.u32().map_err(bad)? as usize;
        if len > max.min(MAX_BODY) {
            return Err(bad(Error::Limit));
        }
        let flags = r.u32().map_err(bad)?;
        let stamp = Stamp {
            epoch: r.u64().map_err(bad)?,
            frame: r.u64().map_err(bad)?,
        };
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
        Ok(Rect {
            x: self.u32()? as i32,
            y: self.u32()? as i32,
            size: self.size()?,
        })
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
fn rect(v: &mut Vec<u8>, r: Rect) {
    words(v, &[r.x as u32, r.y as u32, r.size.w, r.size.h]);
}

pub fn encode_frame(f: &Frame) -> Result<Packet> {
    encode_frame_with(f, false)
}

pub(crate) fn encode_frame_with(f: &Frame, xeda: bool) -> Result<Packet> {
    Ok(encode_frame_options(f, xeda, false)?.0)
}

pub(crate) fn encode_frame_options(
    f: &Frame,
    xeda: bool,
    row_delta: bool,
) -> Result<(Packet, bool)> {
    if f.ops.len() > MAX_OPS {
        return Err(Error::Limit);
    }
    let mut used_delta = false;
    let mut v = Vec::new();
    v.extend(f.base.to_le_bytes());
    words(&mut v, &[f.size.w, f.size.h, f.ops.len() as u32]);
    let mut budget = MAX_OPS;
    let mut expanded = MAX_BODY;
    for op in &f.ops {
        budget = budget.checked_sub(1).ok_or(Error::Limit)?;
        match op {
            Op::Create { dst, size } => {
                op_header(&mut v, 1, *dst);
                words(&mut v, &[size.w, size.h]);
            }
            Op::Drop(dst) => op_header(&mut v, 2, *dst),
            Op::DefineMask(bitmap) => {
                bitmap.check()?;
                op_header(&mut v, 8, ROOT);
                words(&mut v, &[bitmap.width, bitmap.rows.len() as u32]);
                words(&mut v, &bitmap.rows);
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
                op_header(&mut v, 9, *dst);
                rect(&mut v, *r);
                words(&mut v, &[*index, *fg, bg.unwrap_or(TRANSPARENT)]);
            }
            Op::Fill { dst, rect: r, rgb } => {
                op_header(&mut v, 3, *dst);
                rect(&mut v, *r);
                words(&mut v, &[*rgb]);
            }
            Op::Logic {
                dst,
                rect: r,
                logic,
            } => {
                op_header(&mut v, 6, *dst);
                rect(&mut v, *r);
                words(&mut v, &[logic.and, logic.xor]);
            }
            Op::Line {
                dst,
                segment: s,
                logic,
            } => {
                op_header(&mut v, 7, *dst);
                words(
                    &mut v,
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
                op_header(&mut v, 4, *dst);
                words(&mut v, &[src.id, src.generation, rects.len() as u32]);
                for b in rects {
                    words(&mut v, &[b.sx as u32, b.sy as u32]);
                    rect(&mut v, b.to);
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
                op_header(&mut v, 11, ROOT);
                rect(&mut v, r);
                words(&mut v, &[dx as u32, dy as u32, patch.key()]);
                if xeda
                    && let Some(image) = match xb_image_codec::encode(r.size.w, r.size.h, bgra) {
                        Ok(img) => img,
                        Err(xb_image_codec::Error::Geometry) => None,
                        Err(_) => return Err(Error::Pixels),
                    }
                {
                    words(&mut v, &[image.len() as u32]);
                    v.extend_from_slice(&image);
                } else {
                    words(&mut v, &[0]);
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
                    && let Some(image) = match xb_image_codec::encode(r.size.w, r.size.h, bgra) {
                        Ok(img) => img,
                        Err(xb_image_codec::Error::Geometry) => None,
                        Err(_) => return Err(Error::Pixels),
                    }
                {
                    op_header(&mut v, 10, *dst);
                    rect(&mut v, *r);
                    words(&mut v, &[image.len() as u32]);
                    v.extend_from_slice(&image);
                    continue;
                }
                op_header(&mut v, 5, *dst);
                rect(&mut v, *r);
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
        }
    }
    if v.len() > MAX_BODY {
        return Err(Error::Limit);
    }
    Ok((
        Packet {
            tag: FRAME,
            flags: 0,
            stamp: f.stamp,
            body: v,
        },
        used_delta,
    ))
}

pub fn decode_frame(p: &Packet) -> Result<Frame> {
    decode_frame_options(p, false)
}

pub(crate) fn decode_frame_options(p: &Packet, row_delta: bool) -> Result<Frame> {
    if p.tag != FRAME || p.flags != 0 {
        return Err(Error::Unsupported);
    }
    if p.body.len() > MAX_BODY {
        return Err(Error::Limit);
    }
    let mut restored_delta = false;
    let mut r = Reader::new(&p.body);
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
                        sx: r.u32()? as i32,
                        sy: r.u32()? as i32,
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
                    r.take(bytes)?.to_vec()
                } else {
                    if len >= bytes {
                        return Err(Error::Length);
                    }
                    xb_image_codec::decode(area.size.w, area.size.h, r.take(len)?)
                        .map_err(|_| Error::Pixels)?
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
                    xb_image_codec::decode(rect.size.w, rect.size.h, r.take(len)?)
                        .map_err(|_| Error::Pixels)?
                } else {
                    let raw = r.take(bytes)?;
                    if row_delta && rect.size.w >= 4 && bytes >= 1024 {
                        restored_delta = true;
                        let stride = rect.size.w as usize * 4;
                        let mut out = Vec::with_capacity(bytes);
                        for row in raw.chunks_exact(stride) {
                            let start = out.len();
                            out.extend_from_slice(&row[..4]);
                            for i in 4..stride {
                                let prev = out[start + i - 4];
                                out.push(row[i].wrapping_add(prev));
                            }
                        }
                        out
                    } else {
                        raw.to_vec()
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
            _ => return Err(Error::Unsupported),
        });
    }
    r.end()?;
    if row_delta && !restored_delta {
        return Err(Error::Unsupported);
    }
    Ok(Frame {
        stamp: p.stamp,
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
