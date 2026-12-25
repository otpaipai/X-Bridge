use super::*;

struct Palette {
    // Upper 23 bits hold `stamp`, low 9 bits hold `index` (0..=255).
    // Avoids zeroing 2–4 KiB of hash slots on every 64x64 tile in a 4K frame.
    slots: [u32; 1024],
    stamp: u32,
    table: [Color; 256],
    next: usize,
}
impl Palette {
    #[inline]
    fn clear(&mut self) {
        self.next = 0;
        if self.stamp >= 0x7f_fffe {
            self.slots.fill(0);
            self.stamp = 1;
        } else {
            self.stamp += 1;
        }
    }

    #[inline]
    fn index(&mut self, pixel: Color) -> Option<u8> {
        let tag = self.stamp << 9;
        let key = u32::from_le_bytes(pixel).wrapping_mul(0x9e3779b1) >> 22;
        for probe in 0..16 {
            let slot = &mut self.slots[(key as usize + probe) & 1023];
            if (*slot & !0x1ff) != tag {
                if self.next == 256 {
                    return None;
                }
                let n = self.next;
                self.table[n] = pixel;
                self.next += 1;
                *slot = tag | (n as u32);
                return Some(n as u8);
            }
            let index = (*slot & 0xff) as usize;
            if self.table[index] == pixel {
                return Some(index as u8);
            }
        }
        None
    }
}

/// Return a candidate only when the entire image, including its length
/// prefix, is strictly smaller than raw. Never quantize or discard colors.
pub fn encode(width: u32, height: u32, bgra: &[u8]) -> Result<Option<Vec<u8>>> {
    let g = Geometry::new(width, height)?;
    if bgra.len() != g.count() * 4 {
        return Err(Error::Length);
    }
    let input = bgra.as_chunks::<4>().0;
    if !is_opaque(input) {
        return Err(Error::Format);
    }
    let mut out = Vec::with_capacity((bgra.len() / 8).clamp(64, 1024 * 1024));
    out.extend(g.header());
    let mut palette = Palette {
        slots: [0; 1024],
        stamp: 0,
        table: [[0; 4]; 256],
        next: 0,
    };
    let mut indices = [0u8; TILE * TILE];
    for tile in g.tiles() {
        let count = tile.w * tile.h;
        if !tile.pack(input, &mut palette, &mut indices[..count], &mut out) {
            out.push(RAW);
            for row in tile.rows() {
                out.extend_from_slice(&bgra[4 * row.start..4 * row.end]);
            }
        }
        if out.len() + 4 >= bgra.len() {
            return Ok(None);
        }
    }
    Ok(Some(out))
}

impl Tile {
    fn pack(
        self,
        input: &[Color],
        palette: &mut Palette,
        indices: &mut [u8],
        out: &mut Vec<u8>,
    ) -> bool {
        let first = input[self.first];
        if self
            .rows()
            .all(|row| input[row].iter().all(|p| *p == first))
        {
            out.push(SOLID);
            out.extend(first);
            return true;
        }
        palette.clear();
        let mut previous = [0; 4];
        let mut index = 0;
        for (row, dst) in self.rows().zip(indices.chunks_exact_mut(self.w)) {
            for (slot, &p) in dst.iter_mut().zip(&input[row]) {
                if p != previous {
                    let Some(value) = palette.index(p) else {
                        return false;
                    };
                    index = value;
                    previous = p;
                }
                *slot = index;
            }
        }
        let (kind, bits) = match palette.next {
            2 => (MONO, 1),
            3..=4 => (TWO, 2),
            5..=16 => (FOUR, 4),
            _ => (BYTE, 8),
        };
        let bytes = (indices.len() * bits).div_ceil(8);
        if 3 + palette.next * 4 + bytes > indices.len() * 4 {
            return false;
        }
        out.push(kind);
        if kind != MONO {
            out.push((palette.next - 1) as u8);
        }
        out.extend_from_slice(palette.table[..palette.next].as_flattened());
        out.push(0); // unpacked by the frame's single LZ4 stage
        match bits {
            8 => out.extend_from_slice(indices),
            4 => pack::<2>(indices, out),
            2 => pack::<4>(indices, out),
            _ => pack::<8>(indices, out),
        }
        true
    }
}

fn pack<const GROUP: usize>(input: &[u8], out: &mut Vec<u8>) {
    let bits = 8 / GROUP;
    let (chunks, tail) = input.as_chunks::<GROUP>();
    out.extend(chunks.iter().map(|chunk| {
        chunk
            .iter()
            .enumerate()
            .fold(0u8, |acc, (i, &p)| acc | (p << (i * bits)))
    }));
    if !tail.is_empty() {
        out.push(
            tail.iter()
                .enumerate()
                .fold(0u8, |acc, (i, &p)| acc | (p << (i * bits))),
        );
    }
}
