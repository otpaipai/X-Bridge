use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

const PALETTE_SLOTS: usize = 1024;
const PALETTE_PROBES: usize = 16;
const STAMP_MAX: u32 = 0x7f_fffe;

struct Palette {
    // Upper 23 bits hold `stamp`, low 9 bits hold `index` (0..=255).
    // Avoids zeroing 4 KiB of hash slots on every 64x64 tile in a 4K frame.
    slots: [u32; PALETTE_SLOTS],
    stamp: u32,
    table: [u32; 256],
    next: usize,
}

impl Palette {
    fn new() -> Self {
        Self {
            slots: [0; PALETTE_SLOTS],
            stamp: 0,
            table: [0; 256],
            next: 0,
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.next = 0;
        if self.stamp >= STAMP_MAX {
            self.slots.fill(0);
            self.stamp = 1;
        } else {
            self.stamp += 1;
        }
    }

    #[inline]
    fn insert_first(&mut self, pu: u32) {
        let tag = self.stamp << 9;
        let key = pu.wrapping_mul(0x9e37_79b1) >> 22;
        self.table[0] = pu;
        self.next = 1;
        self.slots[key as usize] = tag;
    }

    #[inline]
    fn index(&mut self, pu: u32) -> Option<u8> {
        let tag = self.stamp << 9;
        let key = pu.wrapping_mul(0x9e37_79b1) >> 22;
        for probe in 0..PALETTE_PROBES {
            let slot = &mut self.slots[(key as usize + probe) & (PALETTE_SLOTS - 1)];
            if (*slot & !0x1ff) != tag {
                if self.next == 256 {
                    return None;
                }
                let n = self.next;
                self.table[n] = pu;
                self.next += 1;
                *slot = tag | (n as u32);
                return Some(n as u8);
            }
            let index = (*slot & 0xff) as usize;
            if self.table[index] == pu {
                return Some(index as u8);
            }
        }
        None
    }
}

struct TileScratch {
    palette: Palette,
    indices: [u8; TILE * TILE],
    plane_y: [u8; TILE * TILE],
    plane_u: [u8; TILE * TILE],
    plane_v: [u8; TILE * TILE],
    filters: [u8; TILE / 4],
}

impl TileScratch {
    fn new() -> Self {
        Self {
            palette: Palette::new(),
            indices: [0; TILE * TILE],
            plane_y: [0; TILE * TILE],
            plane_u: [0; TILE * TILE],
            plane_v: [0; TILE * TILE],
            filters: [0; TILE / 4],
        }
    }
}

/// Reusable scratch allocations for [`encode_with_scratch`] and [`encode_into`].
/// Keeps palette hash tables, planar tile buffers, and parallel super-tile
/// output buffers warm across frames without clearing hash tables per tile.
pub struct EncoderScratch {
    tile: Box<TileScratch>,
    workers: Vec<Box<TileScratch>>,
    chunks: Vec<Vec<u8>>,
}

impl Default for EncoderScratch {
    fn default() -> Self {
        Self::new()
    }
}

impl EncoderScratch {
    pub fn new() -> Self {
        Self {
            tile: Box::new(TileScratch::new()),
            workers: Vec::new(),
            chunks: Vec::new(),
        }
    }
}

/// Return a candidate only when the entire image, including its length
/// prefix, is strictly smaller than raw. Never quantize or discard colors.
pub fn encode(width: u32, height: u32, bgra: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut scratch = EncoderScratch::new();
    encode_with_scratch(width, height, bgra, &mut scratch)
}

/// Same as [`encode`], reusing `scratch` across calls.
pub fn encode_with_scratch(
    width: u32,
    height: u32,
    bgra: &[u8],
    scratch: &mut EncoderScratch,
) -> Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    if encode_into(width, height, bgra, scratch, &mut out)? {
        Ok(Some(out))
    } else {
        Ok(None)
    }
}

/// Result of [`encode_append`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeAppend {
    /// Appended `usize` XEDA v3 bytes (`len + 4 < bgra.len()` and `len <= max_payload`).
    Written(usize),
    /// Candidate did not beat raw (`len + 4 >= bgra.len()`); `out` restored to pre-call length.
    NotSmaller,
    /// Candidate beat raw (`len + 4 < bgra.len()`) but `len > max_payload`; `out` restored to pre-call length.
    OverLimit,
}

/// Encode into caller-owned `out`, reusing both `scratch` and `out`.
/// Returns `Ok(true)` when `out` holds a strictly smaller XEDA v3 payload
/// (`out.len() + 4 < bgra.len()`), or `Ok(false)` with `out` cleared.
pub fn encode_into(
    width: u32,
    height: u32,
    bgra: &[u8],
    scratch: &mut EncoderScratch,
    out: &mut Vec<u8>,
) -> Result<bool> {
    out.clear();
    Ok(matches!(
        encode_append(width, height, bgra, scratch, out, usize::MAX)?,
        EncodeAppend::Written(_)
    ))
}

/// Append a strictly smaller XEDA v3 payload directly onto `out` without an
/// intermediate frame copy. Always restores `out` to its pre-call length when
/// returning `Ok(EncodeAppend::NotSmaller)`, `Ok(EncodeAppend::OverLimit)`, or `Err(_)`.
/// `limit` (`len + 4 < bgra.len()`) is checked before `max_payload` so precedence
/// matches calling [`encode_into`] followed by a payload-size check.
pub fn encode_append(
    width: u32,
    height: u32,
    bgra: &[u8],
    scratch: &mut EncoderScratch,
    out: &mut Vec<u8>,
    max_payload: usize,
) -> Result<EncodeAppend> {
    let base = out.len();
    let g = Geometry::new(width, height)?;
    if bgra.len() != g.count() * 4 {
        return Err(Error::Length);
    }
    let input = bgra.as_chunks::<4>().0;
    let total_tiles = g.tile_count();
    let limit = bgra.len().saturating_sub(4);
    if HEADER_LEN >= limit {
        return Ok(EncodeAppend::NotSmaller);
    }

    if g.count() >= PARALLEL_PIXELS && total_tiles >= MIN_PARALLEL_TILES {
        let threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(MAX_THREADS)
            .min(total_tiles / 8);
        if threads >= 2 {
            return encode_parallel(g, input, limit, threads, scratch, out, max_payload);
        }
    }

    out.reserve(
        (bgra.len() / 8)
            .clamp(64, 1024 * 1024)
            .min(max_payload.saturating_add(64)),
    );
    out.extend_from_slice(&g.header());
    for ty in 0..g.tiles_y {
        for tx in 0..g.tiles_x {
            g.tile_at(tx, ty).encode(input, &mut scratch.tile, out);
            if out.len() - base >= limit {
                out.truncate(base);
                return Ok(EncodeAppend::NotSmaller);
            }
        }
    }
    let written = out.len() - base;
    if written > max_payload {
        out.truncate(base);
        return Ok(EncodeAppend::OverLimit);
    }
    Ok(EncodeAppend::Written(written))
}

fn encode_parallel(
    g: Geometry,
    input: &[Color],
    limit: usize,
    threads: usize,
    scratch: &mut EncoderScratch,
    out: &mut Vec<u8>,
    max_payload: usize,
) -> Result<EncodeAppend> {
    // Fixed partition order: each tile row `ty` (or flat chunk when `tiles_y == 1`)
    // writes into its own deterministic slot and is concatenated in row-major order.
    // Interleaved worker assignment balances heavy/light bands across cores.
    let use_row_bands = g.tiles_y >= threads;
    let total_tiles = g.tile_count();
    let band_count = if use_row_bands { g.tiles_y } else { threads };
    let worker_count = threads.min(band_count);

    if scratch.workers.len() < worker_count {
        scratch
            .workers
            .resize_with(worker_count, || Box::new(TileScratch::new()));
    }
    if scratch.chunks.len() < band_count {
        scratch.chunks.resize_with(band_count, Vec::new);
    }
    for buf in &mut scratch.chunks[..band_count] {
        buf.clear();
    }

    let used_bytes = AtomicUsize::new(HEADER_LEN);
    let worker_slice = &mut scratch.workers[..worker_count];
    let chunk_slice = &mut scratch.chunks[..band_count];

    let aborted = if use_row_bands {
        // Assign interleaved tile rows to each worker while keeping each band's
        // output slot keyed by `ty` for deterministic row-major assembly.
        let per_worker_bands = band_count.div_ceil(worker_count);
        let mut band_refs: Vec<(usize, &mut Vec<u8>)> =
            chunk_slice.iter_mut().enumerate().collect();
        let mut buckets: Vec<Vec<(usize, &mut Vec<u8>)>> = (0..worker_count)
            .map(|_| Vec::with_capacity(per_worker_bands))
            .collect();
        for item in band_refs.drain(..) {
            let idx = item.0 % worker_count;
            buckets[idx].push(item);
        }
        let mut iter = worker_slice.iter_mut().zip(buckets);
        let (ws0, mut bands0) = iter.next().unwrap();
        let run_bands = |ws: &mut TileScratch, my_bands: &mut [(usize, &mut Vec<u8>)]| {
            for (ty, buf) in my_bands {
                let before = buf.len();
                for tx in 0..g.tiles_x {
                    g.tile_at(tx, *ty).encode(input, ws, buf);
                }
                let added = buf.len() - before;
                let prev = used_bytes.fetch_add(added, Ordering::Relaxed);
                if prev.saturating_add(added) >= limit {
                    return true;
                }
            }
            false
        };
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(worker_count.saturating_sub(1));
            for (ws, mut my_bands) in iter {
                handles.push(scope.spawn(move || run_bands(ws, &mut my_bands)));
            }
            let mut any_aborted = run_bands(ws0, &mut bands0);
            for handle in handles {
                any_aborted |= handle.join().unwrap_or(true);
            }
            any_aborted
        })
    } else {
        let chunk_tiles = total_tiles.div_ceil(worker_count);
        let mut iter = worker_slice
            .iter_mut()
            .zip(chunk_slice.iter_mut())
            .enumerate();
        let (ci0, (ws0, buf0)) = iter.next().unwrap();
        let run_chunk = |ci: usize, ws: &mut TileScratch, buf: &mut Vec<u8>| {
            let start = ci * chunk_tiles;
            let end = (start + chunk_tiles).min(total_tiles);
            for tile_idx in start..end {
                let ty = tile_idx / g.tiles_x;
                let tx = tile_idx % g.tiles_x;
                let before = buf.len();
                g.tile_at(tx, ty).encode(input, ws, buf);
                let added = buf.len() - before;
                let prev = used_bytes.fetch_add(added, Ordering::Relaxed);
                if prev.saturating_add(added) >= limit {
                    return true;
                }
            }
            false
        };
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(worker_count.saturating_sub(1));
            for (ci, (ws, buf)) in iter {
                handles.push(scope.spawn(move || run_chunk(ci, ws, buf)));
            }
            let mut any_aborted = run_chunk(ci0, ws0, buf0);
            for handle in handles {
                any_aborted |= handle.join().unwrap_or(true);
            }
            any_aborted
        })
    };

    if aborted {
        return Ok(EncodeAppend::NotSmaller);
    }
    let total_len = HEADER_LEN + chunk_slice.iter().map(Vec::len).sum::<usize>();
    if total_len >= limit {
        return Ok(EncodeAppend::NotSmaller);
    }
    if total_len > max_payload {
        return Ok(EncodeAppend::OverLimit);
    }
    out.reserve(total_len);
    out.extend_from_slice(&g.header());
    for buf in chunk_slice.iter() {
        out.extend_from_slice(buf);
    }
    Ok(EncodeAppend::Written(total_len))
}

impl Tile {
    fn encode(self, input: &[Color], scratch: &mut TileScratch, out: &mut Vec<u8>) {
        let count = self.w * self.h;
        let first = input[self.first];
        let first_u32 = u32::from_le_bytes(first);
        let first_a = first[3];

        // Single-pass fused scanner (branch-free hot paths):
        // 1. Vectorizable solid prefix scan (skips hashing and planar writes).
        // 2. Tight palette + opacity/const-alpha scan; on overflow (>256 colors),
        //    converts L1-resident tile pixels directly into Y/U/V RCT planes.
        let mut pos = 0usize;
        let mut first_diff = None;
        for (dy, row) in self.rows().enumerate() {
            let slice = &input[row];
            if let Some(dx) = find_first_diff_pixel(slice, first) {
                pos += dx;
                first_diff = Some((dy, dx));
                break;
            }
            pos += slice.len();
        }

        let Some((start_dy, start_dx)) = first_diff else {
            if first_a == 255 {
                out.push(SOLID | ALPHA_NONE);
                out.extend_from_slice(&first[..3]);
            } else {
                out.push(SOLID | ALPHA_CONST);
                out.extend_from_slice(&[first_a, first[0], first[1], first[2]]);
            }
            return;
        };

        scratch.indices[..pos].fill(0);

        let palette = &mut scratch.palette;
        palette.clear();
        palette.insert_first(first_u32);

        let mut palette_ok = true;
        let mut prev_u32 = first_u32;
        let mut prev_idx = 0u8;
        let mut alpha_diff = 0u8;

        let mut cursor = pos;
        'scan: for dy in start_dy..self.h {
            let row_start = self.first + dy * self.stride;
            let dx_start = if dy == start_dy { start_dx } else { 0 };
            for &p in &input[row_start + dx_start..row_start + self.w] {
                let pu = u32::from_le_bytes(p);
                if pu != prev_u32 {
                    alpha_diff |= p[3] ^ first_a;
                    if let Some(ix) = palette.index(pu) {
                        prev_u32 = pu;
                        prev_idx = ix;
                    } else {
                        palette_ok = false;
                        break 'scan;
                    }
                }
                scratch.indices[cursor] = prev_idx;
                cursor += 1;
            }
        }

        if !palette_ok && alpha_diff == 0 {
            // Finish scanning opacity only; skip RCT conversion and row-filter
            // scoring unless the tile passes the fast continuous-tone heuristic.
            let next_c = cursor + 1;
            if next_c < count {
                let rem_dy = next_c / self.w;
                let rem_dx = next_c % self.w;
                for dy in rem_dy..self.h {
                    let row_start = self.first + dy * self.stride;
                    let dx_start = if dy == rem_dy { rem_dx } else { 0 };
                    if alpha_differs(&input[row_start + dx_start..row_start + self.w], first_a) {
                        alpha_diff = 1;
                        break;
                    }
                }
            }
        }

        let alpha_mode = if alpha_diff != 0 {
            ALPHA_PLANE
        } else if first_a != 255 {
            ALPHA_CONST
        } else {
            ALPHA_NONE
        };
        let alpha_hdr = usize::from(alpha_mode == ALPHA_CONST);
        let px_bytes = if alpha_mode == ALPHA_PLANE { 4 } else { 3 };
        let filter_bytes = self.h.div_ceil(4);
        let raw_bgra_bytes = count * 4;
        let planar_size = 1 + alpha_hdr + filter_bytes + count * px_bytes;

        if palette_ok && palette.next >= 2 {
            let n = palette.next;
            let (kind, bits) = match n {
                2 => (MONO, 1),
                3..=4 => (TWO, 2),
                5..=16 => (FOUR, 4),
                _ => (BYTE, 8),
            };
            let count_hdr = usize::from(kind != MONO);
            let packed_bytes = (count * bits).div_ceil(8);
            let pal_size = 1 + alpha_hdr + count_hdr + n * px_bytes + packed_bytes;
            if pal_size < raw_bgra_bytes && pal_size <= planar_size {
                out.reserve(pal_size);
                out.push(kind | alpha_mode);
                if alpha_mode == ALPHA_CONST {
                    out.push(first_a);
                }
                if kind != MONO {
                    out.push((n - 1) as u8);
                }
                if alpha_mode == ALPHA_PLANE {
                    let (chunks, tail) = palette.table[..n].as_chunks::<8>();
                    for c in chunks {
                        let b0 = c[0].to_le_bytes();
                        let b1 = c[1].to_le_bytes();
                        let b2 = c[2].to_le_bytes();
                        let b3 = c[3].to_le_bytes();
                        let b4 = c[4].to_le_bytes();
                        let b5 = c[5].to_le_bytes();
                        let b6 = c[6].to_le_bytes();
                        let b7 = c[7].to_le_bytes();
                        out.extend_from_slice(&[
                            b0[0], b0[1], b0[2], b0[3], b1[0], b1[1], b1[2], b1[3], b2[0], b2[1],
                            b2[2], b2[3], b3[0], b3[1], b3[2], b3[3], b4[0], b4[1], b4[2], b4[3],
                            b5[0], b5[1], b5[2], b5[3], b6[0], b6[1], b6[2], b6[3], b7[0], b7[1],
                            b7[2], b7[3],
                        ]);
                    }
                    for &c in tail {
                        out.extend_from_slice(&c.to_le_bytes());
                    }
                } else {
                    let (chunks, tail) = palette.table[..n].as_chunks::<8>();
                    for c in chunks {
                        let b0 = c[0].to_le_bytes();
                        let b1 = c[1].to_le_bytes();
                        let b2 = c[2].to_le_bytes();
                        let b3 = c[3].to_le_bytes();
                        let b4 = c[4].to_le_bytes();
                        let b5 = c[5].to_le_bytes();
                        let b6 = c[6].to_le_bytes();
                        let b7 = c[7].to_le_bytes();
                        out.extend_from_slice(&[
                            b0[0], b0[1], b0[2], b1[0], b1[1], b1[2], b2[0], b2[1], b2[2], b3[0],
                            b3[1], b3[2], b4[0], b4[1], b4[2], b5[0], b5[1], b5[2], b6[0], b6[1],
                            b6[2], b7[0], b7[1], b7[2],
                        ]);
                    }
                    for &c in tail {
                        let b = c.to_le_bytes();
                        out.extend_from_slice(&[b[0], b[1], b[2]]);
                    }
                }
                let idx = &scratch.indices[..count];
                match bits {
                    8 => out.extend_from_slice(idx),
                    4 => pack_4bpp(idx, out),
                    2 => pack_2bpp(idx, out),
                    _ => pack_1bpp(idx, out),
                }
                return;
            }
        }

        // Only pick PLANAR_RCT on opaque/const-alpha tiles that pass the fast
        // continuous-tone heuristic. High-contrast anti-aliased text and noisy
        // tiles keep packed BGR (RAW) so LZ4/Zstd preserve 3-byte match locality
        // without paying RCT conversion or row-filter scoring cost.
        if alpha_mode != ALPHA_PLANE
            && planar_size < raw_bgra_bytes
            && self.is_smooth_for_rct(input)
        {
            self.fill_rct_all(
                input,
                &mut scratch.plane_y,
                &mut scratch.plane_u,
                &mut scratch.plane_v,
            );
            let py = &scratch.plane_y[..count];
            let pu = &scratch.plane_u[..count];
            let pv = &scratch.plane_v[..count];
            let filters = &mut scratch.filters[..filter_bytes];
            filters.fill(0);
            for dy in 0..self.h {
                let f = select_row_filter(self.w, dy, py, pu, pv);
                filters[dy / 4] |= f << ((dy % 4) * 2);
            }
            out.reserve(planar_size);
            out.push(PLANAR_RCT | alpha_mode);
            if alpha_mode == ALPHA_CONST {
                out.push(first_a);
            }
            out.extend_from_slice(filters);
            emit_filtered_plane(self.w, self.h, filters, py, out);
            emit_filtered_plane(self.w, self.h, filters, pu, out);
            emit_filtered_plane(self.w, self.h, filters, pv, out);
            return;
        }

        let raw_size = 1 + alpha_hdr + count * px_bytes;
        out.reserve(raw_size);
        out.push(RAW | alpha_mode);
        if alpha_mode == ALPHA_CONST {
            out.push(first_a);
        }
        if alpha_mode == ALPHA_PLANE {
            for row in self.rows() {
                out.extend_from_slice(input[row].as_flattened());
            }
        } else if self.w == TILE {
            let mut block_bgr = [0u8; TILE * 3 * 4];
            let mut dy = 0usize;
            while dy + 4 <= self.h {
                for r in 0..4 {
                    let row_start = self.first + (dy + r) * self.stride;
                    pack_bgra_to_bgr(
                        &input[row_start..row_start + TILE],
                        &mut block_bgr[r * TILE * 3..(r + 1) * TILE * 3],
                    );
                }
                out.extend_from_slice(&block_bgr);
                dy += 4;
            }
            while dy < self.h {
                let row_start = self.first + dy * self.stride;
                pack_bgra_to_bgr(
                    &input[row_start..row_start + TILE],
                    &mut block_bgr[..TILE * 3],
                );
                out.extend_from_slice(&block_bgr[..TILE * 3]);
                dy += 1;
            }
        } else {
            let out_len = self.w * 3;
            let mut row_bgr = [0u8; TILE * 3];
            for row in self.rows() {
                pack_bgra_to_bgr(&input[row], &mut row_bgr[..out_len]);
                out.extend_from_slice(&row_bgr[..out_len]);
            }
        }
    }

    /// Fast single-pass heuristic checking whether a >256-color tile is
    /// continuous-tone/smooth enough for PLANAR_RCT + Left/Up row filtering to
    /// beat alpha-stripped packed BGR under LZ4/Zstd.
    #[inline]
    fn is_smooth_for_rct(self, input: &[Color]) -> bool {
        if self.w < 4 || self.h < 4 {
            return false;
        }
        let mut total = 0u32;
        let mut smooth_nz = 0u32;
        let mut cliff = 0u32;
        let y_step = if self.h >= 16 { 4 } else { 2 };
        let x_step = if self.w >= 16 { 2 } else { 1 };
        let y_cnt = (self.h - 1).div_ceil(y_step);
        let x_cnt = (self.w - 1).div_ceil(x_step);
        let final_total = (y_cnt * x_cnt) as u32;
        if final_total == 0 {
            return false;
        }
        let max_cliff = final_total / 12;
        let min_smooth_5 = final_total * 2;
        for dy in (1..self.h).step_by(y_step) {
            let row_start = self.first + dy * self.stride;
            let prev_start = row_start - self.stride;
            for dx in (1..self.w).step_by(x_step) {
                let p = input[row_start + dx];
                let left = input[row_start + dx - 1];
                let up = input[prev_start + dx];
                let dl = u32::from(p[0].abs_diff(left[0]))
                    + u32::from(p[1].abs_diff(left[1]))
                    + u32::from(p[2].abs_diff(left[2]));
                let du = u32::from(p[0].abs_diff(up[0]))
                    + u32::from(p[1].abs_diff(up[1]))
                    + u32::from(p[2].abs_diff(up[2]));
                let dmin = dl.min(du);
                total += 1;
                if dmin <= 36 && ((dl > 0 && dl <= 36) || (du > 0 && du <= 36)) {
                    smooth_nz += 1;
                } else if dmin > 48 {
                    cliff += 1;
                }
            }
            let rem = final_total - total;
            if cliff > max_cliff || (smooth_nz + rem) * 5 < min_smooth_5 {
                return false;
            }
        }
        smooth_nz * 5 >= min_smooth_5 && cliff <= max_cliff
    }

    #[inline]
    fn fill_rct_all(
        self,
        input: &[Color],
        py: &mut [u8; TILE * TILE],
        pu: &mut [u8; TILE * TILE],
        pv: &mut [u8; TILE * TILE],
    ) {
        let mut cursor = 0usize;
        let w = self.w;
        for dy in 0..self.h {
            let row_start = self.first + dy * self.stride;
            let src = &input[row_start..row_start + w];
            let ys = &mut py[cursor..cursor + w];
            let us = &mut pu[cursor..cursor + w];
            let vs = &mut pv[cursor..cursor + w];
            for i in 0..w {
                let p = src[i];
                let g = p[1];
                ys[i] = g;
                us[i] = p[0].wrapping_sub(g);
                vs[i] = p[2].wrapping_sub(g);
            }
            cursor += w;
        }
    }
}

/// Branchless 32-byte (8-pixel) chunked solid-prefix scanner.
#[inline]
fn find_first_diff_pixel(slice: &[Color], first: Color) -> Option<usize> {
    let first_u32 = u32::from_le_bytes(first);
    let (chunks, tail) = slice.as_chunks::<8>();
    for (ci, chunk) in chunks.iter().enumerate() {
        let mut diff = 0u32;
        for &p in chunk {
            diff |= u32::from_le_bytes(p) ^ first_u32;
        }
        if diff != 0 {
            let off = chunk
                .iter()
                .position(|&p| u32::from_le_bytes(p) != first_u32)
                .unwrap();
            return Some(ci * 8 + off);
        }
    }
    tail.iter()
        .position(|&p| u32::from_le_bytes(p) != first_u32)
        .map(|i| chunks.len() * 8 + i)
}

/// Branchless 32-byte (8-pixel) chunked check for any alpha byte != `first_a`.
#[inline]
fn alpha_differs(slice: &[Color], first_a: u8) -> bool {
    let mask_a = u32::from(first_a) << 24;
    let (chunks, tail) = slice.as_chunks::<8>();
    for chunk in chunks {
        let mut diff = 0u32;
        for &p in chunk {
            diff |= u32::from_le_bytes(p) ^ mask_a;
        }
        if (diff >> 24) != 0 {
            return true;
        }
    }
    let mut diff = 0u32;
    for &p in tail {
        diff |= u32::from_le_bytes(p) ^ mask_a;
    }
    (diff >> 24) != 0
}

/// Branchless 32-byte-in (8 BGRA pixels) -> 24-byte-out packed BGR conversion.
#[inline]
fn pack_bgra_to_bgr(src: &[Color], dst: &mut [u8]) {
    let (in_chunks, in_tail) = src.as_chunks::<8>();
    let (out_chunks, out_tail) = dst.as_chunks_mut::<24>();
    for (ic, oc) in in_chunks.iter().zip(out_chunks) {
        *oc = [
            ic[0][0], ic[0][1], ic[0][2], ic[1][0], ic[1][1], ic[1][2], ic[2][0], ic[2][1],
            ic[2][2], ic[3][0], ic[3][1], ic[3][2], ic[4][0], ic[4][1], ic[4][2], ic[5][0],
            ic[5][1], ic[5][2], ic[6][0], ic[6][1], ic[6][2], ic[7][0], ic[7][1], ic[7][2],
        ];
    }
    for (p, o) in in_tail.iter().zip(out_tail.as_chunks_mut::<3>().0) {
        *o = [p[0], p[1], p[2]];
    }
}

#[inline]
fn abs_sum_u64(d: u64) -> u32 {
    let sign = ((d & 0x8080_8080_8080_8080) >> 7) * 0xff;
    let abs = swar_add_u8(d ^ sign, sign & 0x0101_0101_0101_0101);
    let lo = abs & 0x00ff_00ff_00ff_00ff;
    let hi = (abs >> 8) & 0x00ff_00ff_00ff_00ff;
    let sum = lo + hi;
    let sum = (sum & 0x0000_ffff_0000_ffff) + ((sum >> 16) & 0x0000_ffff_0000_ffff);
    ((sum + (sum >> 32)) & 0xffff) as u32
}

fn plane_row_scores(row: &[u8], prev_row: Option<&[u8]>) -> (u32, u32, u32) {
    let mut none = 0u32;
    let mut left = 0u32;
    let mut up = 0u32;

    let (chunks, tail) = row.as_chunks::<8>();
    let mut last_byte = 0u8;
    if let Some(prev) = prev_row {
        let (pchunks, ptail) = prev.as_chunks::<8>();
        for (&c, &pc) in chunks.iter().zip(pchunks) {
            let cur = u64::from_le_bytes(c);
            let left_src = (cur << 8) | u64::from(last_byte);
            last_byte = c[7];
            none += abs_sum_u64(cur);
            left += abs_sum_u64(swar_sub_u8(cur, left_src));
            up += abs_sum_u64(swar_sub_u8(cur, u64::from_le_bytes(pc)));
        }
        for (&b, &pb) in tail.iter().zip(ptail) {
            none += u32::from((b as i8).unsigned_abs());
            left += u32::from((b.wrapping_sub(last_byte) as i8).unsigned_abs());
            up += u32::from((b.wrapping_sub(pb) as i8).unsigned_abs());
            last_byte = b;
        }
    } else {
        for &c in chunks {
            let cur = u64::from_le_bytes(c);
            let left_src = (cur << 8) | u64::from(last_byte);
            last_byte = c[7];
            none += abs_sum_u64(cur);
            left += abs_sum_u64(swar_sub_u8(cur, left_src));
        }
        for &b in tail {
            none += u32::from((b as i8).unsigned_abs());
            left += u32::from((b.wrapping_sub(last_byte) as i8).unsigned_abs());
            last_byte = b;
        }
    }
    (none, left, up)
}

fn select_row_filter(w: usize, dy: usize, py: &[u8], pu: &[u8], pv: &[u8]) -> u8 {
    let start = dy * w;
    let end = start + w;
    let (py_prev, pu_prev, pv_prev) = if dy > 0 {
        let pstart = start - w;
        (
            Some(&py[pstart..start]),
            Some(&pu[pstart..start]),
            Some(&pv[pstart..start]),
        )
    } else {
        (None, None, None)
    };
    let (ny, ly, uy) = plane_row_scores(&py[start..end], py_prev);
    let (nu, lu, uu) = plane_row_scores(&pu[start..end], pu_prev);
    let (nv, lv, uv) = plane_row_scores(&pv[start..end], pv_prev);
    let score_none = ny + nu + nv;
    let score_left = ly + lu + lv;
    if dy > 0 {
        let score_up = uy + uu + uv;
        if score_up <= score_left && score_up <= score_none {
            return FILTER_UP;
        }
    }
    if score_left < score_none {
        FILTER_LEFT
    } else {
        FILTER_NONE
    }
}

fn emit_filtered_plane(w: usize, h: usize, filters: &[u8], plane: &[u8], out: &mut Vec<u8>) {
    let mut drow_buf = [0u8; TILE];
    for dy in 0..h {
        let start = dy * w;
        let row = &plane[start..start + w];
        let filter = (filters[dy / 4] >> ((dy % 4) * 2)) & 3;
        match filter {
            FILTER_NONE => out.extend_from_slice(row),
            FILTER_LEFT => {
                let drow = &mut drow_buf[..w];
                let (chunks, tail) = row.as_chunks::<8>();
                let (dchunks, dtail) = drow.as_chunks_mut::<8>();
                let mut last_byte = 0u8;
                for (&c, dc) in chunks.iter().zip(dchunks) {
                    let cur = u64::from_le_bytes(c);
                    let left = (cur << 8) | u64::from(last_byte);
                    last_byte = c[7];
                    *dc = swar_sub_u8(cur, left).to_le_bytes();
                }
                for (&b, db) in tail.iter().zip(dtail) {
                    *db = b.wrapping_sub(last_byte);
                    last_byte = b;
                }
                out.extend_from_slice(drow);
            }
            _ => {
                let drow = &mut drow_buf[..w];
                let prev = &plane[start - w..start];
                let (chunks, tail) = row.as_chunks::<8>();
                let (pchunks, ptail) = prev.as_chunks::<8>();
                let (dchunks, dtail) = drow.as_chunks_mut::<8>();
                for ((&c, &pc), dc) in chunks.iter().zip(pchunks).zip(dchunks) {
                    let diff = swar_sub_u8(u64::from_le_bytes(c), u64::from_le_bytes(pc));
                    *dc = diff.to_le_bytes();
                }
                for ((&b, &pb), db) in tail.iter().zip(ptail).zip(dtail) {
                    *db = b.wrapping_sub(pb);
                }
                out.extend_from_slice(drow);
            }
        }
    }
}

fn pack_1bpp(indices: &[u8], out: &mut Vec<u8>) {
    let (chunks, tail) = indices.as_chunks::<8>();
    let (row_chunks, byte_tail) = chunks.as_chunks::<8>();
    for eight in row_chunks {
        let mut word = 0u64;
        for (i, &c) in eight.iter().enumerate() {
            let byte = (u64::from_le_bytes(c).wrapping_mul(0x0102_0408_1020_4080)) >> 56;
            word |= byte << (i * 8);
        }
        out.extend_from_slice(&word.to_le_bytes());
    }
    for &c in byte_tail {
        let byte = ((u64::from_le_bytes(c).wrapping_mul(0x0102_0408_1020_4080)) >> 56) as u8;
        out.push(byte);
    }
    if !tail.is_empty() {
        out.push(
            tail.iter()
                .enumerate()
                .fold(0u8, |acc, (i, &p)| acc | (p << i)),
        );
    }
}

fn pack_2bpp(indices: &[u8], out: &mut Vec<u8>) {
    let (chunks, tail) = indices.as_chunks::<8>();
    for &c in chunks {
        let mut x = u64::from_le_bytes(c);
        x = (x | (x >> 6)) & 0x000f_000f_000f_000f;
        x |= x >> 12;
        let packed = ((x & 0xff) | ((x >> 24) & 0xff00)) as u16;
        out.extend_from_slice(&packed.to_le_bytes());
    }
    let (t4, rem) = tail.as_chunks::<4>();
    for &c in t4 {
        let mut x = u32::from_le_bytes(c);
        x = (x | (x >> 6)) & 0x000f_000f;
        x |= x >> 12;
        out.push(x as u8);
    }
    if !rem.is_empty() {
        out.push(
            rem.iter()
                .enumerate()
                .fold(0u8, |acc, (i, &p)| acc | (p << (i * 2))),
        );
    }
}

fn pack_4bpp(indices: &[u8], out: &mut Vec<u8>) {
    let (chunks, tail) = indices.as_chunks::<8>();
    for &c in chunks {
        let mut x = u64::from_le_bytes(c);
        x = (x | (x >> 4)) & 0x00ff_00ff_00ff_00ff;
        x = (x | (x >> 8)) & 0x0000_ffff_0000_ffff;
        let packed = (x | (x >> 16)) as u32;
        out.extend_from_slice(&packed.to_le_bytes());
    }
    for pair in tail.chunks(2) {
        let b = pair[0] | (pair.get(1).copied().unwrap_or(0) << 4);
        out.push(b);
    }
}
