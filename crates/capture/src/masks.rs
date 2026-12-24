//! Frame-local bitmap reuse. The dictionary contains either a clipped,
//! actually drawn X glyph or bits proven equal to a final root patch.
use std::collections::BTreeMap;
use xb_protocol::*;

#[derive(Default)]
pub(crate) struct Dictionary {
    entries: BTreeMap<Bitmap, u32>,
    rows: usize,
}
impl Dictionary {
    fn add(&mut self, mask: &Bitmap) -> Result<u32> {
        mask.check()?;
        if self.entries.len() >= MAX_MASKS || self.rows + mask.rows.len() > MAX_MASK_ROWS {
            return Err(Error::Limit);
        }
        let index = self.entries.len() as u32;
        if self.entries.insert(mask.clone(), index).is_some() {
            return Err(Error::Sequence);
        }
        self.rows += mask.rows.len();
        Ok(index)
    }

    pub(crate) fn paint(
        &mut self,
        ops: &mut Vec<Op>,
        mask: Bitmap,
        rect: Rect,
        fg: u32,
        bg: Option<u32>,
    ) -> Result<()> {
        let index = if let Some(index) = self.entries.get(&mask) {
            *index
        } else {
            let index = self.add(&mask)?;
            ops.push(Op::DefineMask(mask));
            index
        };
        ops.push(Op::Mask {
            dst: ROOT,
            rect,
            index,
            fg,
            bg,
        });
        Ok(())
    }
}

fn repeats<T: PartialEq>(slice: &[T], shift: usize) -> bool {
    slice[shift..] == slice[..slice.len() - shift]
}

/// Select a period using a small prefix. The two full equality checks at
/// the end prove the period over *every* pixel, including partial tiles.
fn pattern(rect: Rect, bgra: &[u8]) -> Option<(Bitmap, u32, u32)> {
    let w = rect.size.w as usize;
    let h = rect.size.h as usize;
    if w < 2 || h < 2 || w * h < 512 || bgra.len() != w * h * 4 {
        return None;
    }
    let stride = 4 * w;
    let color = |px: &[u8]| u32::from_le_bytes([px[0], px[1], px[2], 0]);
    let bg = color(bgra);
    let mut fg = None;
    for row in bgra.chunks_exact(stride).take(128) {
        for p in row.as_chunks::<4>().0.iter().take(64) {
            let value = color(p);
            if value != bg && *fg.get_or_insert(value) != value {
                return None;
            }
        }
    }
    let fg = fg?;
    let pw = (1..=32.min(w / 2)).find(|&p| {
        bgra.chunks_exact(stride)
            .take(64)
            .all(|row| repeats(&row[..stride.min(256)], p * 4))
    })?;
    let ph = (1..=64.min(h / 2)).find(|&p| {
        (p..h.min(128)).all(|y| {
            let i = y * stride;
            let j = (y - p) * stride;
            bgra[i..i + 4 * pw] == bgra[j..j + 4 * pw]
        })
    })?;
    if !repeats(bgra, ph * stride)
        || !bgra
            .chunks_exact(stride)
            .take(ph)
            .all(|row| repeats(row, pw * 4))
    {
        return None;
    }
    let rows = bgra
        .chunks_exact(stride)
        .take(ph)
        .map(|row| {
            row.as_chunks::<4>()
                .0
                .iter()
                .take(pw)
                .enumerate()
                .fold(0, |bits, (x, p)| bits | (u32::from(color(p) == fg) << x))
        })
        .collect();
    Some((
        Bitmap {
            width: pw as u32,
            rows,
        },
        fg,
        bg,
    ))
}

/// A miss or a full dictionary never displaces a mandatory patch. No history
/// lookup is performed and the opaque reset frame always stays intact.
pub fn patterns(frame: &mut Frame) -> Result<usize> {
    if frame.base == 0 {
        return Ok(0);
    }
    let mut dictionary = Dictionary::default();
    let mut patches = false;
    let mut budget = MAX_OPS;
    for op in &frame.ops {
        let n = match op {
            Op::DefineMask(bitmap) => {
                if patches {
                    return Err(Error::Sequence);
                }
                dictionary.add(bitmap)?;
                1
            }
            Op::Patch { .. } => {
                patches = true;
                1
            }
            Op::Copy { rects, .. } => rects.len(),
            _ => 1,
        };
        budget = budget.checked_sub(n).ok_or(Error::Limit)?;
    }
    if !patches || budget == 0 {
        return Ok(0);
    }
    let mut converted = 0;
    let original = std::mem::take(&mut frame.ops);
    frame.ops.reserve(original.len());
    for op in original {
        if budget > 0
            && dictionary.entries.len() < MAX_MASKS
            && dictionary.rows + 64 <= MAX_MASK_ROWS
            && let Op::Patch {
                dst: ROOT,
                rect,
                bgra,
            } = &op
            && let Some((mask, fg, bg)) = pattern(*rect, bgra)
        {
            let before = dictionary.entries.len();
            dictionary.paint(&mut frame.ops, mask, *rect, fg, Some(bg))?;
            budget -= dictionary.entries.len() - before;
            converted += 1;
        } else {
            frame.ops.push(op);
        }
    }
    Ok(converted)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sampled_period_must_hold_at_every_pixel() {
        let size = Size { w: 207, h: 259 };
        let mut bgra = Vec::new();
        for y in 0..size.h {
            for x in 0..size.w {
                bgra.extend([u8::from((x % 5) == (y % 3)), 0, 0, 255]);
            }
        }
        let (bitmap, fg, bg) = pattern(size.full(), &bgra).unwrap();
        assert_eq!((bitmap.width, bitmap.rows.len(), fg, bg), (5, 3, 0, 1));
        let last = bgra.len() - 4;
        bgra[last] ^= 1;
        assert_eq!(pattern(size.full(), &bgra), None);
        bgra[last] = 2;
        assert_eq!(pattern(size.full(), &bgra), None);
        bgra[last] = 0;
        let patch = Op::Patch {
            dst: ROOT,
            rect: size.full(),
            bgra,
        };
        let mut f = Frame {
            stamp: Stamp { epoch: 1, frame: 1 },
            base: 0,
            size,
            ops: vec![patch.clone()],
        };
        assert_eq!(patterns(&mut f), Ok(0));
        f.base = 1;
        f.stamp.frame = 2;
        f.ops.push(patch);
        assert_eq!(patterns(&mut f), Ok(2));
        assert!(matches!(
            &f.ops[..],
            [
                Op::DefineMask(_),
                Op::Mask { index: 0, .. },
                Op::Mask { index: 0, .. }
            ]
        ));
    }
}
