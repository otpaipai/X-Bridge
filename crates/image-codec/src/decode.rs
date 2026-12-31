use super::*;

struct Input<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> Input<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }

    #[inline]
    fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        let rest_slice = self.data.get(self.offset..).ok_or(Error::Length)?;
        let (value, _) = rest_slice.split_at_checked(n).ok_or(Error::Length)?;
        self.offset += n;
        Ok(value)
    }

    #[inline]
    fn byte(&mut self) -> Result<u8> {
        Ok(self.bytes(1)?[0])
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.offset == self.data.len()
    }
}

#[derive(Clone, Copy)]
struct TileSpan {
    payload_offset: usize,
    payload_len: usize,
    tag: u8,
    const_alpha: u8,
    palette_count: usize,
}

/// Optional per-scratch decoding statistics (disabled by default for zero overhead).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecodeStats {
    pub calls: u32,
    pub tiles: u32,
    pub solid: u32,
    pub mono: u32,
    pub two: u32,
    pub four: u32,
    pub byte: u32,
    pub raw: u32,
    pub planar_rct: u32,
    pub decode_us: u64,
}

impl DecodeStats {
    fn record_tiles(&mut self, spans: &[TileSpan]) {
        self.tiles = self.tiles.saturating_add(spans.len() as u32);
        for span in spans {
            match span.tag & KIND_MASK {
                SOLID => self.solid = self.solid.saturating_add(1),
                MONO => self.mono = self.mono.saturating_add(1),
                TWO => self.two = self.two.saturating_add(1),
                FOUR => self.four = self.four.saturating_add(1),
                BYTE => self.byte = self.byte.saturating_add(1),
                RAW => self.raw = self.raw.saturating_add(1),
                PLANAR_RCT => self.planar_rct = self.planar_rct.saturating_add(1),
                _ => {}
            }
        }
    }
}

/// Reusable scratch buffer for [`decode_into_with_scratch`].
/// Stores validated tile spans from the pre-scan pass so decoding repeated
/// frames avoids reallocating metadata vectors.
#[derive(Default)]
pub struct DecoderScratch {
    tiles: Vec<TileSpan>,
    timing: bool,
    stats: DecodeStats,
}

impl DecoderScratch {
    pub fn new() -> Self {
        Self::default()
    }

    /// Enable or disable accumulating tile-kind counts and wall-clock decode time.
    pub fn set_timing(&mut self, enabled: bool) {
        self.timing = enabled;
    }

    pub fn reset_stats(&mut self) {
        self.stats = DecodeStats::default();
    }

    pub fn stats(&self) -> DecodeStats {
        self.stats
    }
}

/// Validate the entire grid before allocating, including a lower bound of
/// four bytes for every tile (opaque `SOLID`). X-Bridge never uses nested
/// compressed tiles.
pub fn decode(width: u32, height: u32, data: &[u8]) -> Result<Vec<u8>> {
    let mut scratch = DecoderScratch::new();
    decode_with_scratch(width, height, data, &mut scratch)
}

/// Same as [`decode`], validating and pre-scanning into reusable `scratch`
/// before allocating the output image.
pub fn decode_with_scratch(
    width: u32,
    height: u32,
    data: &[u8],
    scratch: &mut DecoderScratch,
) -> Result<Vec<u8>> {
    let start = scratch.timing.then(std::time::Instant::now);
    let g = Geometry::new(width, height)?;
    validate_frame_header(g, data)?;
    prescan_tiles(g, data, &mut scratch.tiles)?;
    let mut bytes = vec![0; g.count() * 4];
    decode_prescanned(g, data, &scratch.tiles, &mut bytes)?;
    if let Some(t0) = start {
        scratch.stats.calls = scratch.stats.calls.saturating_add(1);
        scratch.stats.record_tiles(&scratch.tiles);
        scratch.stats.decode_us = scratch
            .stats
            .decode_us
            .saturating_add(t0.elapsed().as_micros().min(u128::from(u64::MAX)) as u64);
    }
    Ok(bytes)
}

/// Decode directly into caller-allocated `dst` (`width * height * 4` bytes).
/// Header and tile structure are fully validated before writing to `dst`.
pub fn decode_into(width: u32, height: u32, data: &[u8], dst: &mut [u8]) -> Result<()> {
    let mut scratch = DecoderScratch::new();
    decode_into_with_scratch(width, height, data, dst, &mut scratch)
}

/// Same as [`decode_into`], reusing `scratch` across frames.
pub fn decode_into_with_scratch(
    width: u32,
    height: u32,
    data: &[u8],
    dst: &mut [u8],
    scratch: &mut DecoderScratch,
) -> Result<()> {
    let start = scratch.timing.then(std::time::Instant::now);
    let g = Geometry::new(width, height)?;
    let expected = g.count() * 4;
    if dst.len() != expected {
        return Err(Error::Length);
    }
    validate_frame_header(g, data)?;
    prescan_tiles(g, data, &mut scratch.tiles)?;
    decode_prescanned(g, data, &scratch.tiles, dst)?;
    if let Some(t0) = start {
        scratch.stats.calls = scratch.stats.calls.saturating_add(1);
        scratch.stats.record_tiles(&scratch.tiles);
        scratch.stats.decode_us = scratch
            .stats
            .decode_us
            .saturating_add(t0.elapsed().as_micros().min(u128::from(u64::MAX)) as u64);
    }
    Ok(())
}

fn validate_frame_header(g: Geometry, data: &[u8]) -> Result<()> {
    if data.len() < HEADER_LEN {
        return Err(Error::Length);
    }
    if data[..HEADER_LEN] != g.header() {
        return Err(Error::Format);
    }
    let min_body = g
        .tile_count()
        .checked_mul(MIN_TILE_BYTES)
        .ok_or(Error::Length)?;
    if data.len() - HEADER_LEN < min_body || data.len() + 4 >= g.count() * 4 {
        return Err(Error::Length);
    }
    Ok(())
}

fn prescan_tiles(g: Geometry, data: &[u8], out: &mut Vec<TileSpan>) -> Result<()> {
    let tile_count = g.tile_count();
    out.clear();
    out.reserve(tile_count);
    let mut input = Input::new(data);
    input.bytes(HEADER_LEN)?;

    for ty in 0..g.tiles_y {
        for tx in 0..g.tiles_x {
            let tile = g.tile_at(tx, ty);
            let count = tile.w * tile.h;
            let tag = input.byte()?;
            let kind = tag & KIND_MASK;
            let alpha_mode = tag & ALPHA_MASK;
            if alpha_mode == ALPHA_MASK {
                return Err(Error::Format);
            }
            let const_alpha = match alpha_mode {
                ALPHA_NONE => 255,
                ALPHA_CONST => {
                    let a = input.byte()?;
                    if a == 255 {
                        return Err(Error::Format);
                    }
                    a
                }
                _ => 255,
            };
            let px_bytes = if alpha_mode == ALPHA_PLANE { 4 } else { 3 };
            let payload_offset = input.offset;
            let (payload_len, palette_count) = match kind {
                SOLID => {
                    if alpha_mode == ALPHA_PLANE {
                        return Err(Error::Format);
                    }
                    (px_bytes, 0)
                }
                RAW => (count * px_bytes, 0),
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
                        BYTE if (17..=256).contains(&n) => 8,
                        _ => return Err(Error::Palette),
                    };
                    let bit_count = count * bits;
                    let idx_bytes = bit_count.div_ceil(8);
                    let len = n * px_bytes + idx_bytes;
                    let start = input.offset;
                    if !bit_count.is_multiple_of(8) {
                        let last = *data.get(start + len - 1).ok_or(Error::Length)?;
                        if last >> (bit_count % 8) != 0 {
                            return Err(Error::Palette);
                        }
                    }
                    (len, n)
                }
                PLANAR_RCT => {
                    let filter_bytes = tile.h.div_ceil(4);
                    let end = payload_offset
                        .checked_add(filter_bytes)
                        .ok_or(Error::Length)?;
                    let filters = data.get(payload_offset..end).ok_or(Error::Length)?;
                    for dy in 0..tile.h {
                        let f = (filters[dy / 4] >> ((dy % 4) * 2)) & 3;
                        if f == 3 || (dy == 0 && f == FILTER_UP) {
                            return Err(Error::Format);
                        }
                    }
                    if !tile.h.is_multiple_of(4)
                        && filters[filter_bytes - 1] >> ((tile.h % 4) * 2) != 0
                    {
                        return Err(Error::Format);
                    }
                    let channels = if alpha_mode == ALPHA_PLANE { 4 } else { 3 };
                    (filter_bytes + count * channels, 0)
                }
                _ => return Err(Error::Format),
            };
            // Re-sync offset to handle BYTE header byte already read above.
            let payload_offset = input.offset;
            input.bytes(payload_len)?;
            out.push(TileSpan {
                payload_offset,
                payload_len,
                tag,
                const_alpha,
                palette_count,
            });
        }
    }
    if !input.is_empty() {
        return Err(Error::Length);
    }
    Ok(())
}

fn decode_prescanned(
    g: Geometry,
    data: &[u8],
    spans: &[TileSpan],
    dst_bytes: &mut [u8],
) -> Result<()> {
    let dst = dst_bytes.as_chunks_mut::<4>().0;
    if g.count() >= PARALLEL_PIXELS && g.tiles_y >= 2 {
        let threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(MAX_DECODE_THREADS)
            .min(g.tiles_y)
            .min(g.tile_count() / DECODE_TILES_PER_THREAD);
        if threads >= 2 {
            // Partition `tiles_y` evenly across `threads` (`base` or `base + 1`
            // rows/band) instead of `div_ceil`, which produced lopsided `[5,5,5,3]`
            // bands on 18-row frames. Give `base + 1` rows to the earliest-spawned
            // workers (`1..=extra_rows`) so the calling thread (`bi == 0`, which
            // starts after spawning) always takes `base_rows` (and trailing bands
            // `(extra_rows + 1)..threads`, when `extra_rows < threads - 1`, also
            // take `base_rows`; when `extra_rows == threads - 1`, the final band
            // takes `base_rows + 1`).
            let base_rows = g.tiles_y / threads;
            let extra_rows = g.tiles_y % threads;
            let mut bands: Vec<(usize, usize, &mut [Color])> = Vec::with_capacity(threads);
            let mut rest = dst;
            let mut ty_start = 0usize;
            for bi in 0..(threads - 1) {
                let rows = base_rows + usize::from((1..=extra_rows).contains(&bi));
                let ty_end = ty_start + rows;
                let px = rows * TILE * g.width;
                let (head, tail) = rest.split_at_mut(px);
                rest = tail;
                bands.push((ty_start, ty_end, head));
                ty_start = ty_end;
            }
            bands.push((ty_start, g.tiles_y, rest));
            let run_band = |ty_start: usize, ty_end: usize, band: &mut [Color]| -> Result<()> {
                let band_h = band.len() / g.width;
                let span_start = ty_start * g.tiles_x;
                let span_end = ty_end * g.tiles_x;
                let band_spans = &spans[span_start..span_end];
                for local_ty in 0..(ty_end - ty_start) {
                    for tx in 0..g.tiles_x {
                        let tile = g.tile_in_band(tx, local_ty, band_h);
                        let span = band_spans[local_ty * g.tiles_x + tx];
                        decode_tile(tile, span, data, band)?;
                    }
                }
                Ok(())
            };
            let mut iter = bands.into_iter();
            let (ty0, ty0_end, band0) = iter.next().unwrap();
            return std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(threads - 1);
                for (tys, tye, band) in iter {
                    handles.push(scope.spawn(move || run_band(tys, tye, band)));
                }
                let mut first_err = run_band(ty0, ty0_end, band0).err();
                for handle in handles {
                    match handle.join() {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            if first_err.is_none() {
                                first_err = Some(e);
                            }
                        }
                        Err(_) => {
                            if first_err.is_none() {
                                first_err = Some(Error::Format);
                            }
                        }
                    }
                }
                match first_err {
                    Some(e) => Err(e),
                    None => Ok(()),
                }
            });
        }
    }

    for ty in 0..g.tiles_y {
        for tx in 0..g.tiles_x {
            let tile = g.tile_at(tx, ty);
            let span = spans[ty * g.tiles_x + tx];
            decode_tile(tile, span, data, dst)?;
        }
    }
    Ok(())
}

fn read_colors(raw: &[u8], n: usize, alpha_mode: u8, const_alpha: u8, table: &mut [Color]) {
    if alpha_mode == ALPHA_PLANE {
        for (slot, chunk) in table[..n].iter_mut().zip(raw.as_chunks::<4>().0) {
            *slot = *chunk;
        }
    } else {
        for (slot, chunk) in table[..n].iter_mut().zip(raw.as_chunks::<3>().0) {
            *slot = [chunk[0], chunk[1], chunk[2], const_alpha];
        }
    }
}

fn decode_tile(tile: Tile, span: TileSpan, data: &[u8], dst: &mut [Color]) -> Result<()> {
    let payload = &data[span.payload_offset..span.payload_offset + span.payload_len];
    let kind = span.tag & KIND_MASK;
    let alpha_mode = span.tag & ALPHA_MASK;
    let const_alpha = span.const_alpha;

    match kind {
        SOLID => {
            let value = [payload[0], payload[1], payload[2], const_alpha];
            for row in tile.rows() {
                dst[row].fill(value);
            }
            Ok(())
        }
        RAW => {
            if alpha_mode == ALPHA_PLANE {
                let mut src = payload.as_chunks::<4>().0;
                for row in tile.rows() {
                    let (line, rest) = src.split_at(tile.w);
                    dst[row].copy_from_slice(line);
                    src = rest;
                }
            } else {
                let mut src = payload.as_chunks::<3>().0;
                for row in tile.rows() {
                    let (line, rest) = src.split_at(tile.w);
                    let (in_chunks, in_tail) = line.as_chunks::<8>();
                    let (out_chunks, out_tail) = dst[row].as_chunks_mut::<8>();
                    for (ic, oc) in in_chunks.iter().zip(out_chunks) {
                        *oc = [
                            [ic[0][0], ic[0][1], ic[0][2], const_alpha],
                            [ic[1][0], ic[1][1], ic[1][2], const_alpha],
                            [ic[2][0], ic[2][1], ic[2][2], const_alpha],
                            [ic[3][0], ic[3][1], ic[3][2], const_alpha],
                            [ic[4][0], ic[4][1], ic[4][2], const_alpha],
                            [ic[5][0], ic[5][1], ic[5][2], const_alpha],
                            [ic[6][0], ic[6][1], ic[6][2], const_alpha],
                            [ic[7][0], ic[7][1], ic[7][2], const_alpha],
                        ];
                    }
                    for (p, &c) in out_tail.iter_mut().zip(in_tail) {
                        *p = [c[0], c[1], c[2], const_alpha];
                    }
                    src = rest;
                }
            }
            Ok(())
        }
        MONO | TWO | FOUR | BYTE => {
            let n = span.palette_count;
            let px_bytes = if alpha_mode == ALPHA_PLANE { 4 } else { 3 };
            let pal_bytes = n * px_bytes;
            let (pal_raw, packed) = payload.split_at(pal_bytes);
            match kind {
                MONO => {
                    let mut table = [[0; 4]; 2];
                    read_colors(pal_raw, 2, alpha_mode, const_alpha, &mut table);
                    tile.unpack_1bpp(dst, &table, packed);
                    Ok(())
                }
                TWO => {
                    let mut table = [[0; 4]; 4];
                    read_colors(pal_raw, n, alpha_mode, const_alpha, &mut table);
                    tile.unpack_2bpp(dst, &table, n, packed)
                }
                FOUR => {
                    let mut table = [[0; 4]; 16];
                    read_colors(pal_raw, n, alpha_mode, const_alpha, &mut table);
                    tile.unpack_4bpp(dst, &table, n, packed)
                }
                _ => {
                    let mut table = [[0; 4]; 256];
                    read_colors(pal_raw, n, alpha_mode, const_alpha, &mut table);
                    tile.unpack_8bpp(dst, &table, n, packed)
                }
            }
        }
        PLANAR_RCT => {
            decode_planar_rct(tile, payload, alpha_mode, const_alpha, dst);
            Ok(())
        }
        _ => Err(Error::Format),
    }
}

impl Tile {
    fn unpack_1bpp(self, dst: &mut [Color], table: &[Color; 2], packed: &[u8]) {
        if self.w == TILE {
            let c0 = table[0];
            let c1 = table[1];
            for (row, row_bytes) in self.rows().zip(packed.as_chunks::<{ TILE / 8 }>().0) {
                let out = &mut dst[row];
                for (&b, group) in row_bytes.iter().zip(out.as_chunks_mut::<8>().0) {
                    group[0] = if b & 1 != 0 { c1 } else { c0 };
                    group[1] = if b & 2 != 0 { c1 } else { c0 };
                    group[2] = if b & 4 != 0 { c1 } else { c0 };
                    group[3] = if b & 8 != 0 { c1 } else { c0 };
                    group[4] = if b & 16 != 0 { c1 } else { c0 };
                    group[5] = if b & 32 != 0 { c1 } else { c0 };
                    group[6] = if b & 64 != 0 { c1 } else { c0 };
                    group[7] = if b & 128 != 0 { c1 } else { c0 };
                }
            }
            return;
        }
        let mut bit = 0usize;
        for row in self.rows() {
            for p in &mut dst[row] {
                let ix = usize::from(packed[bit / 8] >> (bit % 8)) & 1;
                *p = table[ix];
                bit += 1;
            }
        }
    }

    fn unpack_2bpp(
        self,
        dst: &mut [Color],
        table: &[Color; 4],
        n: usize,
        packed: &[u8],
    ) -> Result<()> {
        if self.w == TILE {
            let t = *table;
            if n == 4 {
                for (row, row_bytes) in self.rows().zip(packed.as_chunks::<{ TILE / 4 }>().0) {
                    let out = &mut dst[row];
                    for (pair, oct) in row_bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .zip(out.as_chunks_mut::<8>().0)
                    {
                        let w = usize::from(u16::from_le_bytes(*pair));
                        *oct = [
                            t[w & 3],
                            t[(w >> 2) & 3],
                            t[(w >> 4) & 3],
                            t[(w >> 6) & 3],
                            t[(w >> 8) & 3],
                            t[(w >> 10) & 3],
                            t[(w >> 12) & 3],
                            t[w >> 14],
                        ];
                    }
                }
                return Ok(());
            }
            let mut bad = 0u16;
            for (row, row_bytes) in self.rows().zip(packed.as_chunks::<{ TILE / 4 }>().0) {
                let out = &mut dst[row];
                for (pair, oct) in row_bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .zip(out.as_chunks_mut::<8>().0)
                {
                    let raw = u16::from_le_bytes(*pair);
                    bad |= raw & (raw >> 1) & 0x5555;
                    let w = usize::from(raw);
                    *oct = [
                        t[w & 3],
                        t[(w >> 2) & 3],
                        t[(w >> 4) & 3],
                        t[(w >> 6) & 3],
                        t[(w >> 8) & 3],
                        t[(w >> 10) & 3],
                        t[(w >> 12) & 3],
                        t[w >> 14],
                    ];
                }
            }
            return if bad == 0 {
                Ok(())
            } else {
                Err(Error::Palette)
            };
        }
        let mut bit = 0usize;
        for row in self.rows() {
            for p in &mut dst[row] {
                let ix = usize::from(packed[bit / 8] >> (bit % 8)) & 3;
                if ix >= n {
                    return Err(Error::Palette);
                }
                *p = table[ix];
                bit += 2;
            }
        }
        Ok(())
    }

    fn unpack_4bpp(
        self,
        dst: &mut [Color],
        table: &[Color; 16],
        n: usize,
        packed: &[u8],
    ) -> Result<()> {
        if self.w == TILE {
            let t = *table;
            if n == 16 {
                for (row, row_bytes) in self.rows().zip(packed.as_chunks::<{ TILE / 2 }>().0) {
                    let out = &mut dst[row];
                    for (quad, oct) in row_bytes
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .zip(out.as_chunks_mut::<8>().0)
                    {
                        let w = u32::from_le_bytes(*quad);
                        *oct = [
                            t[(w & 0xf) as usize],
                            t[((w >> 4) & 0xf) as usize],
                            t[((w >> 8) & 0xf) as usize],
                            t[((w >> 12) & 0xf) as usize],
                            t[((w >> 16) & 0xf) as usize],
                            t[((w >> 20) & 0xf) as usize],
                            t[((w >> 24) & 0xf) as usize],
                            t[(w >> 28) as usize],
                        ];
                    }
                }
                return Ok(());
            }
            let mut largest = 0usize;
            for (row, row_bytes) in self.rows().zip(packed.as_chunks::<{ TILE / 2 }>().0) {
                let out = &mut dst[row];
                for (quad, oct) in row_bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(out.as_chunks_mut::<8>().0)
                {
                    let w = u32::from_le_bytes(*quad);
                    let i0 = (w & 0xf) as usize;
                    let i1 = ((w >> 4) & 0xf) as usize;
                    let i2 = ((w >> 8) & 0xf) as usize;
                    let i3 = ((w >> 12) & 0xf) as usize;
                    let i4 = ((w >> 16) & 0xf) as usize;
                    let i5 = ((w >> 20) & 0xf) as usize;
                    let i6 = ((w >> 24) & 0xf) as usize;
                    let i7 = (w >> 28) as usize;
                    let m0 = i0.max(i1).max(i2.max(i3));
                    let m1 = i4.max(i5).max(i6.max(i7));
                    largest = largest.max(m0.max(m1));
                    *oct = [t[i0], t[i1], t[i2], t[i3], t[i4], t[i5], t[i6], t[i7]];
                }
            }
            return if largest < n {
                Ok(())
            } else {
                Err(Error::Palette)
            };
        }
        let mut bit = 0usize;
        for row in self.rows() {
            for p in &mut dst[row] {
                let ix = usize::from(packed[bit / 8] >> (bit % 8)) & 15;
                if ix >= n {
                    return Err(Error::Palette);
                }
                *p = table[ix];
                bit += 4;
            }
        }
        Ok(())
    }

    fn unpack_8bpp(
        self,
        dst: &mut [Color],
        table: &[Color; 256],
        n: usize,
        packed: &[u8],
    ) -> Result<()> {
        if n == 256 {
            for (row, bytes) in self.rows().zip(packed.chunks_exact(self.w)) {
                let (chunks, tail) = bytes.as_chunks::<8>();
                let (dst_chunks, dst_tail) = dst[row].as_chunks_mut::<8>();
                for (&c, out) in chunks.iter().zip(dst_chunks) {
                    *out = [
                        table[usize::from(c[0])],
                        table[usize::from(c[1])],
                        table[usize::from(c[2])],
                        table[usize::from(c[3])],
                        table[usize::from(c[4])],
                        table[usize::from(c[5])],
                        table[usize::from(c[6])],
                        table[usize::from(c[7])],
                    ];
                }
                for (&b, p) in tail.iter().zip(dst_tail) {
                    *p = table[usize::from(b)];
                }
            }
            return Ok(());
        }
        let mut largest = 0u8;
        for (row, bytes) in self.rows().zip(packed.chunks_exact(self.w)) {
            let (chunks, tail) = bytes.as_chunks::<8>();
            let (dst_chunks, dst_tail) = dst[row].as_chunks_mut::<8>();
            for (&c, out) in chunks.iter().zip(dst_chunks) {
                let m0 = c[0].max(c[1]).max(c[2].max(c[3]));
                let m1 = c[4].max(c[5]).max(c[6].max(c[7]));
                largest = largest.max(m0.max(m1));
                *out = [
                    table[usize::from(c[0])],
                    table[usize::from(c[1])],
                    table[usize::from(c[2])],
                    table[usize::from(c[3])],
                    table[usize::from(c[4])],
                    table[usize::from(c[5])],
                    table[usize::from(c[6])],
                    table[usize::from(c[7])],
                ];
            }
            for (&b, p) in tail.iter().zip(dst_tail) {
                largest = largest.max(b);
                *p = table[usize::from(b)];
            }
        }
        if usize::from(largest) < n {
            Ok(())
        } else {
            Err(Error::Palette)
        }
    }
}

fn unfilter_row_in_place(filter: u8, src: &[u8], state: &mut [u8]) {
    match filter {
        FILTER_NONE => state.copy_from_slice(src),
        FILTER_LEFT => {
            let mut acc = 0u8;
            for (&s, o) in src.iter().zip(state.iter_mut()) {
                acc = acc.wrapping_add(s);
                *o = acc;
            }
        }
        _ => {
            let (schunks, stail) = src.as_chunks::<8>();
            let (ochunks, otail) = state.as_chunks_mut::<8>();
            for (&sc, oc) in schunks.iter().zip(ochunks) {
                let sum = swar_add_u8(u64::from_le_bytes(sc), u64::from_le_bytes(*oc));
                *oc = sum.to_le_bytes();
            }
            for (&s, o) in stail.iter().zip(otail) {
                *o = o.wrapping_add(s);
            }
        }
    }
}

fn decode_planar_rct(
    tile: Tile,
    payload: &[u8],
    alpha_mode: u8,
    const_alpha: u8,
    dst: &mut [Color],
) {
    let count = tile.w * tile.h;
    let filter_bytes = tile.h.div_ceil(4);
    let (filters, planes) = payload.split_at(filter_bytes);
    let (y_plane, rest) = planes.split_at(count);
    let (u_plane, rest) = rest.split_at(count);
    let (v_plane, a_plane) = rest.split_at(count);

    let mut row_y = [0u8; TILE];
    let mut row_u = [0u8; TILE];
    let mut row_v = [0u8; TILE];
    let mut row_a = [0u8; TILE];

    let has_alpha_plane = alpha_mode == ALPHA_PLANE;
    for (dy, row) in tile.rows().enumerate() {
        let start = dy * tile.w;
        let end = start + tile.w;
        let filter = (filters[dy / 4] >> ((dy % 4) * 2)) & 3;
        let ys = &mut row_y[..tile.w];
        let us = &mut row_u[..tile.w];
        let vs = &mut row_v[..tile.w];
        unfilter_row_in_place(filter, &y_plane[start..end], ys);
        unfilter_row_in_place(filter, &u_plane[start..end], us);
        unfilter_row_in_place(filter, &v_plane[start..end], vs);

        if has_alpha_plane {
            let as_ = &mut row_a[..tile.w];
            unfilter_row_in_place(filter, &a_plane[start..end], as_);
            let (yc, yt) = ys.as_chunks::<8>();
            let (uc, ut) = us.as_chunks::<8>();
            let (vc, vt) = vs.as_chunks::<8>();
            let (ac, at) = as_.as_chunks::<8>();
            let (dc, dt) = dst[row].as_chunks_mut::<8>();
            for ((((&y, &u), &v), &a), out) in yc.iter().zip(uc).zip(vc).zip(ac).zip(dc) {
                *out = [
                    [u[0].wrapping_add(y[0]), y[0], v[0].wrapping_add(y[0]), a[0]],
                    [u[1].wrapping_add(y[1]), y[1], v[1].wrapping_add(y[1]), a[1]],
                    [u[2].wrapping_add(y[2]), y[2], v[2].wrapping_add(y[2]), a[2]],
                    [u[3].wrapping_add(y[3]), y[3], v[3].wrapping_add(y[3]), a[3]],
                    [u[4].wrapping_add(y[4]), y[4], v[4].wrapping_add(y[4]), a[4]],
                    [u[5].wrapping_add(y[5]), y[5], v[5].wrapping_add(y[5]), a[5]],
                    [u[6].wrapping_add(y[6]), y[6], v[6].wrapping_add(y[6]), a[6]],
                    [u[7].wrapping_add(y[7]), y[7], v[7].wrapping_add(y[7]), a[7]],
                ];
            }
            for ((((&y, &u), &v), &a), p) in yt.iter().zip(ut).zip(vt).zip(at).zip(dt) {
                *p = [u.wrapping_add(y), y, v.wrapping_add(y), a];
            }
        } else {
            let (yc, yt) = ys.as_chunks::<8>();
            let (uc, ut) = us.as_chunks::<8>();
            let (vc, vt) = vs.as_chunks::<8>();
            let (dc, dt) = dst[row].as_chunks_mut::<8>();
            for (((&y, &u), &v), out) in yc.iter().zip(uc).zip(vc).zip(dc) {
                *out = [
                    [
                        u[0].wrapping_add(y[0]),
                        y[0],
                        v[0].wrapping_add(y[0]),
                        const_alpha,
                    ],
                    [
                        u[1].wrapping_add(y[1]),
                        y[1],
                        v[1].wrapping_add(y[1]),
                        const_alpha,
                    ],
                    [
                        u[2].wrapping_add(y[2]),
                        y[2],
                        v[2].wrapping_add(y[2]),
                        const_alpha,
                    ],
                    [
                        u[3].wrapping_add(y[3]),
                        y[3],
                        v[3].wrapping_add(y[3]),
                        const_alpha,
                    ],
                    [
                        u[4].wrapping_add(y[4]),
                        y[4],
                        v[4].wrapping_add(y[4]),
                        const_alpha,
                    ],
                    [
                        u[5].wrapping_add(y[5]),
                        y[5],
                        v[5].wrapping_add(y[5]),
                        const_alpha,
                    ],
                    [
                        u[6].wrapping_add(y[6]),
                        y[6],
                        v[6].wrapping_add(y[6]),
                        const_alpha,
                    ],
                    [
                        u[7].wrapping_add(y[7]),
                        y[7],
                        v[7].wrapping_add(y[7]),
                        const_alpha,
                    ],
                ];
            }
            for (((&y, &u), &v), p) in yt.iter().zip(ut).zip(vt).zip(dt) {
                *p = [u.wrapping_add(y), y, v.wrapping_add(y), const_alpha];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_stats_off_by_default_and_counts_tiles_when_enabled() {
        let (w, h) = (128u32, 64u32);
        let mut bgra = vec![255u8; (w * h * 4) as usize];
        // Left tile: solid color. Right tile: 2-color stripe (MONO).
        for y in 0..h as usize {
            for x in 64..w as usize {
                let off = (y * w as usize + x) * 4;
                if (x + y) % 2 == 0 {
                    bgra[off..off + 4].copy_from_slice(&[10, 20, 30, 255]);
                } else {
                    bgra[off..off + 4].copy_from_slice(&[200, 150, 100, 255]);
                }
            }
        }
        let encoded = encode(w, h, &bgra).unwrap().expect("should compress");
        let mut out = vec![0u8; bgra.len()];
        let mut scratch = DecoderScratch::new();
        decode_into_with_scratch(w, h, &encoded, &mut out, &mut scratch).unwrap();
        assert_eq!(out, bgra);
        assert_eq!(scratch.stats(), DecodeStats::default());

        scratch.set_timing(true);
        decode_into_with_scratch(w, h, &encoded, &mut out, &mut scratch).unwrap();
        let st = scratch.stats();
        assert_eq!(st.calls, 1);
        assert_eq!(st.tiles, 2);
        assert_eq!(st.solid, 1);
        assert_eq!(st.mono, 1);

        scratch.reset_stats();
        assert_eq!(scratch.stats(), DecodeStats::default());
    }
}
