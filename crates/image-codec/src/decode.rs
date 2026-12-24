use super::*;

struct Input<'a>(&'a [u8]);
impl<'a> Input<'a> {
    fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        let (value, rest) = self.0.split_at_checked(n).ok_or(Error::Length)?;
        self.0 = rest;
        Ok(value)
    }
    fn byte(&mut self) -> Result<u8> {
        Ok(self.bytes(1)?[0])
    }
    fn colors(&mut self, n: usize) -> Result<&'a [Color]> {
        let colors = self.bytes(n * 4)?.as_chunks::<4>().0;
        if !is_opaque(colors) {
            return Err(Error::Format);
        }
        Ok(colors)
    }
}

/// The caller supplies the enclosing patch dimensions and remaining budget.
/// Validate the entire grid before allocating, including a lower bound of
/// five bytes for every tile. X-Bridge never uses nested compressed tiles.
pub fn decode(width: u32, height: u32, data: &[u8]) -> Result<Vec<u8>> {
    let g = Geometry::new(width, height)?;
    let mut input = Input(data);
    if input.bytes(14)? != g.header() {
        return Err(Error::Format);
    }
    if input.0.len() < g.width.div_ceil(TILE) * g.height.div_ceil(TILE) * 5
        || data.len() + 4 >= g.count() * 4
    {
        return Err(Error::Length);
    }
    let mut bytes = vec![0; g.count() * 4];
    let dst = bytes.as_chunks_mut::<4>().0;
    for tile in g.tiles() {
        let kind = input.byte()?;
        match kind {
            SOLID => {
                let value = input.colors(1)?[0];
                for row in tile.rows() {
                    dst[row].fill(value);
                }
            }
            RAW => {
                for row in tile.rows() {
                    dst[row].copy_from_slice(input.colors(tile.w)?);
                }
            }
            MONO | TWO | FOUR | BYTE => {
                let n = if kind == MONO {
                    2
                } else {
                    usize::from(input.byte()?) + 1
                };
                let bits = match kind {
                    MONO => 1,
                    TWO if (3..=4).contains(&n) => 2,
                    FOUR if (5..=16).contains(&n) => 4,
                    BYTE if n >= 3 => 8,
                    _ => return Err(Error::Palette),
                };
                let colors = input.colors(n)?;
                if input.byte()? != 0 {
                    return Err(Error::Format);
                }
                let count = tile.w * tile.h * bits;
                let encoded = input.bytes(count.div_ceil(8))?;
                if count % 8 != 0 && encoded[encoded.len() - 1] >> (count % 8) != 0 {
                    return Err(Error::Palette);
                }
                match bits {
                    1 => tile.unpack::<1>(dst, colors, encoded)?,
                    2 => tile.unpack::<2>(dst, colors, encoded)?,
                    4 => tile.unpack::<4>(dst, colors, encoded)?,
                    _ => tile.unpack::<8>(dst, colors, encoded)?,
                }
            }
            _ => return Err(Error::Format),
        }
    }
    if !input.0.is_empty() {
        return Err(Error::Length);
    }
    Ok(bytes)
}

impl Tile {
    fn unpack<const BITS: usize>(
        self,
        dst: &mut [Color],
        colors: &[Color],
        packed: &[u8],
    ) -> Result<()> {
        let mask = (1usize << BITS) - 1;
        if self.w == TILE {
            // Full rows start on a byte boundary, even for the one-bit
            // palette. Decode complete bytes, checking the largest index
            // before the private result can escape to a caller.
            let mut table = [[0; 4]; 256];
            table[..colors.len()].copy_from_slice(colors);
            let mut largest = 0u8;
            for (row, bytes) in self.rows().zip(packed.chunks_exact(TILE * BITS / 8)) {
                let dst = &mut dst[row];
                for (&b, group) in bytes.iter().zip(dst.chunks_exact_mut(8 / BITS)) {
                    for (offset, p) in group.iter_mut().enumerate() {
                        let ix = (b >> (offset * BITS)) & mask as u8;
                        largest = largest.max(ix);
                        *p = table[usize::from(ix)];
                    }
                }
            }
            return if usize::from(largest) < colors.len() {
                Ok(())
            } else {
                Err(Error::Palette)
            };
        }
        let mut bit = 0;
        for row in self.rows() {
            for p in &mut dst[row] {
                let ix = usize::from(packed[bit / 8] >> (bit % 8)) & mask;
                *p = *colors.get(ix).ok_or(Error::Palette)?;
                bit += BITS;
            }
        }
        Ok(())
    }
}
