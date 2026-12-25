//! Capture first deduplicates visible glyphs and verified patterns locally.
//! Only the final sender can reference the previous ordered frame's masks.
use std::collections::BTreeMap;
use xb_protocol::*;

/// Translate local definition numbers without touching the committed FIFO.
/// Removing a hit also renumbers every later miss. Paint order is unchanged.
pub fn reuse(frame: &mut Frame, history: &MaskHistory) -> Result<usize> {
    if frame.base == 0 {
        return Ok(0);
    }
    let mut indices = Vec::new();
    let mut fresh = 0;
    let mut rows = 0;
    for op in &frame.ops {
        match op {
            Op::DefineMask(bitmap) => {
                bitmap.check()?;
                rows += bitmap.rows.len();
                if indices.len() == MAX_MASKS || rows > MAX_MASK_ROWS {
                    return Err(Error::Limit);
                }
                indices.push(history.index(bitmap).unwrap_or_else(|| {
                    let index = fresh;
                    fresh += 1;
                    index
                }));
            }
            Op::Mask { index, .. } if *index as usize >= indices.len() => {
                return Err(Error::Missing);
            }
            _ => {}
        }
    }
    let hits = indices.len() - fresh as usize;
    if hits != 0 {
        let mut next = 0;
        frame.ops.retain_mut(|op| match op {
            Op::DefineMask(_) => {
                let local = indices[next] < MAX_MASKS as u32;
                next += 1;
                local
            }
            Op::Mask { index, .. } => {
                *index = indices[*index as usize];
                true
            }
            _ => true,
        });
    }
    Ok(hits)
}

/// Commit only the definitions present in the outgoing frame. If compaction
/// turns a frame into Idle there is nothing to publish or roll back.
pub fn commit(history: &mut MaskHistory, frame: &Frame) -> Result<()> {
    if frame.base == 0 {
        *history = MaskHistory::default();
    } else {
        for op in &frame.ops {
            if let Op::DefineMask(bitmap) = op {
                history.remember(bitmap)?;
            }
        }
    }
    Ok(())
}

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
    use xb_raster::Desktop;

    #[test]
    fn cached_and_local_indices_coexist_without_reordering_paints() {
        let mut history = MaskHistory::default();
        let a = Bitmap {
            width: 2,
            rows: vec![1, 2],
        };
        let b = Bitmap {
            width: 3,
            rows: vec![1, 2],
        };
        let c = Bitmap {
            width: 2,
            rows: vec![1, 3],
        };
        history.remember(&a).unwrap();
        history.remember(&c).unwrap();
        let mut f = Frame {
            stamp: Stamp { epoch: 1, frame: 2 },
            base: 1,
            size: Size { w: 12, h: 12 },
            ops: vec![],
        };
        let mut dict = Dictionary::default();
        for (i, bitmap) in [&a, &b, &c, &a, &b].into_iter().enumerate() {
            dict.paint(&mut f.ops, bitmap.clone(), f.size.full(), i as u32, None)
                .unwrap();
        }
        assert_eq!(reuse(&mut f, &history), Ok(2));
        let mut local = Vec::new();
        let mut paints = Vec::new();
        for op in &f.ops {
            match op {
                Op::DefineMask(bitmap) => local.push(bitmap),
                Op::Mask { index, fg, .. } => {
                    assert_eq!(*fg as usize, paints.len());
                    paints.push(history.resolve(&local, *index).unwrap());
                }
                _ => unreachable!(),
            }
        }
        assert_eq!(local, [&b]);
        assert_eq!(paints, [&a, &b, &c, &a, &b]);
        // A planned but unsent definition has no slot.
        assert_eq!(history.index(&b), None);
        commit(&mut history, &f).unwrap();
        assert!(history.index(&b).is_some());
    }

    #[test]
    fn translated_recolored_patterns_survive_idle_but_not_reset() {
        let size = Size { w: 64, h: 16 };
        let mut client = Desktop::new(1).unwrap();
        let mut shadow = client.clone();
        let mut oracle = client.clone();
        let mut history = MaskHistory::default();
        for (n, base, x, color, idle, hit) in [
            (1, 0, 0, 0, false, 0),
            (2, 1, 0, 1, false, 0),
            (3, 2, 0, 0, true, 0),
            (3, 2, 32, 7, false, 1),
            (4, 0, 0, 0, false, 0),
            (5, 4, 0, 1, false, 0),
        ] {
            let (rect, bgra) = if idle {
                let (s, image) = client.image().unwrap();
                (s.full(), image.to_vec())
            } else if base == 0 {
                (size.full(), [0, 0, 0, 255].repeat(size.pixels().unwrap()))
            } else {
                let rect = Rect {
                    x,
                    y: 0,
                    size: Size { w: 32, h: 16 },
                };
                (rect, [0, 0, 0, 255, color, 0, 0, 255].repeat(256))
            };
            let mut f = Frame {
                stamp: Stamp { epoch: 1, frame: n },
                base,
                size,
                ops: vec![Op::Patch {
                    dst: ROOT,
                    rect,
                    bgra,
                }],
            };
            if !idle {
                oracle.apply(&f).unwrap();
            }
            assert_eq!(patterns(&mut f).unwrap(), usize::from(base != 0 && !idle));
            assert_eq!(reuse(&mut f, &history).unwrap(), hit);
            shadow.compact(&mut f).unwrap();
            assert_eq!(f.ops.is_empty(), idle);
            if !idle {
                commit(&mut history, &f).unwrap();
                let wire = live::encode_live(&f).unwrap();
                client.apply(&live::decode_live(&wire).unwrap()).unwrap();
            }
            assert_eq!(client.image(), oracle.image());
            assert_eq!(client.mask_history(), &history);
            assert_eq!(client, shadow);
        }
    }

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
