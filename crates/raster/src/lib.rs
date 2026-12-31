//! CPU replay of a complete transaction. No UI or transport is required.
#![forbid(unsafe_code)]
use std::borrow::Cow;
use std::collections::BTreeMap;
use xb_protocol::*;
mod delta;
pub use delta::DeltaStats;

const MAX_DIRTY_RECTS: usize = 64;

/// Exact 2x2 box-filter downsample of a tightly packed BGRA patch of size
/// `src_size`. Odd right/bottom edge pixels average only the in-bounds
/// samples (2 pixels on an edge, 1 pixel at the bottom-right corner).
/// Preserves the opaque invariant (`a == 255`) when all input samples are
/// opaque. Returns `(sample_size, data)` where
/// `sample_size == (src_size.w.div_ceil(2), src_size.h.div_ceil(2))`.
pub fn downsample_2x2_box(src_size: Size, src: &[u8]) -> Result<(Size, Vec<u8>)> {
    let pixels = src_size.pixels()?;
    let expected_len = pixels.checked_mul(4).ok_or(Error::Limit)?;
    if src.len() != expected_len {
        return Err(Error::Length);
    }
    let w = src_size.w as usize;
    let h = src_size.h as usize;
    let sw = src_size.w.div_ceil(2);
    let sh = src_size.h.div_ceil(2);
    let sample_size = Size { w: sw, h: sh };
    let out_len = sample_size.pixels()?.checked_mul(4).ok_or(Error::Limit)?;
    let mut out = vec![0u8; out_len];
    let stride = w * 4;
    let sw_usize = sw as usize;
    for sy in 0..sh as usize {
        let y0 = sy * 2;
        let y1 = (y0 + 2).min(h);
        for sx in 0..sw_usize {
            let x0 = sx * 2;
            let x1 = (x0 + 2).min(w);
            let mut sum = [0u32; 4];
            let mut count = 0u32;
            for yy in y0..y1 {
                let row = &src[yy * stride..yy * stride + stride];
                for xx in x0..x1 {
                    let off = xx * 4;
                    sum[0] += u32::from(row[off]);
                    sum[1] += u32::from(row[off + 1]);
                    sum[2] += u32::from(row[off + 2]);
                    sum[3] += u32::from(row[off + 3]);
                    count += 1;
                }
            }
            let half = count / 2;
            let dst_off = (sy * sw_usize + sx) * 4;
            out[dst_off] = ((sum[0] + half) / count) as u8;
            out[dst_off + 1] = ((sum[1] + half) / count) as u8;
            out[dst_off + 2] = ((sum[2] + half) / count) as u8;
            out[dst_off + 3] = ((sum[3] + half) / count) as u8;
        }
    }
    Ok((sample_size, out))
}

fn upsample_2x2_nearest(
    dst: &mut [u8],
    dst_stride: usize,
    rect: Rect,
    sample_size: Size,
    data: &[u8],
) {
    let sw = sample_size.w as usize;
    let sh = sample_size.h as usize;
    let rw = rect.size.w as usize;
    let rh = rect.size.h as usize;
    let dst_x0 = rect.x as usize * 4;
    let dst_y0 = rect.y as usize;
    let row_bytes = rw * 4;
    for sy in 0..sh {
        let srow = &data[sy * sw * 4..(sy + 1) * sw * 4];
        let row0_off = (dst_y0 + sy * 2) * dst_stride + dst_x0;
        let dst_row0 = &mut dst[row0_off..row0_off + row_bytes];
        for sx in 0..sw {
            let px = &srow[sx * 4..sx * 4 + 4];
            let x0 = sx * 2;
            dst_row0[x0 * 4..x0 * 4 + 4].copy_from_slice(px);
            if x0 + 1 < rw {
                dst_row0[(x0 + 1) * 4..(x0 + 1) * 4 + 4].copy_from_slice(px);
            }
        }
        if sy * 2 + 1 < rh {
            let row1_off = (dst_y0 + sy * 2 + 1) * dst_stride + dst_x0;
            dst.copy_within(row0_off..row0_off + row_bytes, row1_off);
        }
    }
}

/// Exact XRender/Pixman `UN8` rounded multiply (`round(a * b / 255)`).
#[inline]
pub fn mul_un8(a: u8, b: u8) -> u8 {
    let t = u32::from(a) * u32::from(b) + 0x80;
    (((t >> 8) + t) >> 8) as u8
}

#[inline]
fn over_channel(src: u8, dst: u8, inv_sa: u8) -> u8 {
    src.saturating_add(mul_un8(dst, inv_sa))
}

#[inline]
fn rect_to_bounds(r: Rect) -> (i64, i64, i64, i64) {
    let x0 = i64::from(r.x);
    let y0 = i64::from(r.y);
    (x0, y0, x0 + i64::from(r.size.w), y0 + i64::from(r.size.h))
}

#[inline]
fn intersect_bounds(
    a: (i64, i64, i64, i64),
    b: (i64, i64, i64, i64),
) -> Option<(i64, i64, i64, i64)> {
    let x0 = a.0.max(b.0);
    let y0 = a.1.max(b.1);
    let x1 = a.2.min(b.2);
    let y1 = a.3.min(b.3);
    (x0 < x1 && y0 < y1).then_some((x0, y0, x1, y1))
}

#[inline]
fn union_bounds(a: (i64, i64, i64, i64), b: (i64, i64, i64, i64)) -> (i64, i64, i64, i64) {
    (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))
}

#[inline]
fn bounds_to_rect(b: (i64, i64, i64, i64)) -> Option<Rect> {
    if b.0 >= b.2 || b.1 >= b.3 {
        return None;
    }
    Some(Rect {
        x: b.0 as i32,
        y: b.1 as i32,
        size: Size {
            w: (b.2 - b.0) as u32,
            h: (b.3 - b.1) as u32,
        },
    })
}

/// Compute the visible `ROOT`-clipped bounding rectangle for a layer placement.
/// Returns `None` if `opacity == 0`, the layer lies completely outside `ROOT`,
/// or none of its clip rectangles intersect the layer inside `ROOT`.
pub fn placement_bounds(
    canvas: Size,
    layer_size: Size,
    placement: &LayerPlacement,
) -> Option<Rect> {
    if placement.opacity == 0 {
        return None;
    }
    let root = (0i64, 0i64, i64::from(canvas.w), i64::from(canvas.h));
    let lx0 = i64::from(placement.x);
    let ly0 = i64::from(placement.y);
    let layer_box = intersect_bounds(
        root,
        (
            lx0,
            ly0,
            lx0 + i64::from(layer_size.w),
            ly0 + i64::from(layer_size.h),
        ),
    )?;
    if placement.clip.is_empty() {
        return bounds_to_rect(layer_box);
    }
    let mut acc: Option<(i64, i64, i64, i64)> = None;
    for &c in &placement.clip {
        if let Some(hit) = intersect_bounds(layer_box, rect_to_bounds(c)) {
            acc = Some(match acc {
                Some(prev) => union_bounds(prev, hit),
                None => hit,
            });
        }
    }
    acc.and_then(bounds_to_rect)
}

fn push_dirty(list: &mut Vec<Rect>, canvas: Size, rect: Rect) {
    let root = (0i64, 0i64, i64::from(canvas.w), i64::from(canvas.h));
    let Some(clipped) = intersect_bounds(root, rect_to_bounds(rect)).and_then(bounds_to_rect)
    else {
        return;
    };
    if clipped == canvas.full() {
        list.clear();
        list.push(clipped);
        return;
    }
    if list.len() == 1 && list[0] == canvas.full() {
        return;
    }
    let cb = rect_to_bounds(clipped);
    for existing in list.iter_mut() {
        let eb = rect_to_bounds(*existing);
        if eb.0 <= cb.0 && eb.1 <= cb.1 && eb.2 >= cb.2 && eb.3 >= cb.3 {
            return;
        }
        if cb.0 <= eb.0 && cb.1 <= eb.1 && cb.2 >= eb.2 && cb.3 >= eb.3 {
            *existing = clipped;
            return;
        }
    }
    if list.len() >= MAX_DIRTY_RECTS {
        let mut union = cb;
        for &existing in list.iter() {
            union = union_bounds(union, rect_to_bounds(existing));
        }
        list.clear();
        if let Some(r) = bounds_to_rect(union) {
            list.push(r);
        }
        return;
    }
    list.push(clipped);
}

fn push_layer_dirty(
    list: &mut Vec<Rect>,
    canvas: Size,
    scene: &[LayerPlacement],
    layer: Handle,
    layer_size: Size,
    local_rect: Rect,
) {
    for p in scene {
        if p.layer == layer
            && let Some(pb) = placement_bounds(canvas, layer_size, p)
        {
            let dst_rect = Rect {
                x: i32::from(p.x) + local_rect.x,
                y: i32::from(p.y) + local_rect.y,
                size: local_rect.size,
            };
            if let Some(hit) = intersect_bounds(rect_to_bounds(pb), rect_to_bounds(dst_rect))
                .and_then(bounds_to_rect)
            {
                push_dirty(list, canvas, hit);
            }
        }
    }
}

fn apply_glyph_run<'a>(
    data: &mut [u8],
    stride: usize,
    clip: Rect,
    fg: u32,
    dst_opaque: bool,
    placements: &[GlyphPlacement],
    resolve: impl Fn(u16) -> &'a AlphaGlyph,
) {
    let fg_b = fg as u8;
    let fg_g = (fg >> 8) as u8;
    let fg_r = (fg >> 16) as u8;
    let clip_box = rect_to_bounds(clip);
    for g in placements {
        let glyph = resolve(g.index);
        let gx = i64::from(g.x);
        let gy = i64::from(g.y);
        let glyph_box = (
            gx,
            gy,
            gx + i64::from(glyph.width),
            gy + i64::from(glyph.height),
        );
        let Some((x0, y0, x1, y1)) = intersect_bounds(clip_box, glyph_box) else {
            continue;
        };
        let gw = usize::from(glyph.width);
        let src_x0 = (x0 - gx) as usize;
        let span = (x1 - x0) as usize;
        if glyph.subpixel {
            for y in y0..y1 {
                let src_row = ((y - gy) as usize * gw + src_x0) * 4;
                let dst_row = y as usize * stride + x0 as usize * 4;
                let dst_px = data[dst_row..dst_row + span * 4].as_chunks_mut::<4>().0;
                let src_px = glyph.alpha[src_row..src_row + span * 4].as_chunks::<4>().0;
                for (p, &[cb, cg, cr, ca]) in dst_px.iter_mut().zip(src_px) {
                    if cb == 0 && cg == 0 && cr == 0 && ca == 0 {
                        continue;
                    }
                    p[0] = mul_un8(fg_b, cb).saturating_add(mul_un8(p[0], 255 - cb));
                    p[1] = mul_un8(fg_g, cg).saturating_add(mul_un8(p[1], 255 - cg));
                    p[2] = mul_un8(fg_r, cr).saturating_add(mul_un8(p[2], 255 - cr));
                    p[3] = if dst_opaque {
                        255
                    } else {
                        ca.saturating_add(mul_un8(p[3], 255 - ca))
                    };
                }
            }
        } else {
            for y in y0..y1 {
                let src_row = (y - gy) as usize * gw + src_x0;
                let dst_row = y as usize * stride + x0 as usize * 4;
                let dst_px = data[dst_row..dst_row + span * 4].as_chunks_mut::<4>().0;
                for (p, &cov) in dst_px.iter_mut().zip(&glyph.alpha[src_row..src_row + span]) {
                    if cov == 0 {
                        continue;
                    }
                    if cov == 255 {
                        *p = [fg_b, fg_g, fg_r, 255];
                    } else {
                        let inv = 255 - cov;
                        p[0] = over_channel(mul_un8(fg_b, cov), p[0], inv);
                        p[1] = over_channel(mul_un8(fg_g, cov), p[1], inv);
                        p[2] = over_channel(mul_un8(fg_r, cov), p[2], inv);
                        p[3] = if dst_opaque {
                            255
                        } else {
                            over_channel(cov, p[3], inv)
                        };
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
struct PreviewRegion {
    // Reliable draws through this base predate the preview even when
    // their QUIC stream arrives later. Crops must retain the same fence.
    base: u64,
    rect: Rect,
    bgra: Vec<u8>,
}

impl PreviewRegion {
    fn crop(&self, sub: (i64, i64, i64, i64)) -> Self {
        let rx0 = i64::from(self.rect.x);
        let ry0 = i64::from(self.rect.y);
        let src_stride = self.rect.size.w as usize * 4;
        let x0 = (sub.0 - rx0) as usize * 4;
        let w_bytes = (sub.2 - sub.0) as usize * 4;
        let h = (sub.3 - sub.1) as usize;
        let mut bgra = Vec::with_capacity(w_bytes * h);
        for y in sub.1..sub.3 {
            let off = (y - ry0) as usize * src_stride + x0;
            bgra.extend_from_slice(&self.bgra[off..off + w_bytes]);
        }
        Self {
            base: self.base,
            rect: bounds_to_rect(sub).expect("non-empty remainder"),
            bgra,
        }
    }
}

/// Remove every pixel inside `cut` from `regions`, splitting any partially
/// overlapped region into up to 4 disjoint remainder strips.
fn subtract_preview_rect(regions: &mut Vec<PreviewRegion>, cut: Rect, reliable: Option<u64>) {
    let cb = rect_to_bounds(cut);
    let mut i = 0;
    while i < regions.len() {
        if reliable.is_some_and(|frame| frame <= regions[i].base) {
            i += 1;
            continue;
        }
        let rb = rect_to_bounds(regions[i].rect);
        let Some(hit) = intersect_bounds(rb, cb) else {
            i += 1;
            continue;
        };
        let removed = regions.swap_remove(i);
        // Top strip
        if rb.1 < hit.1 {
            regions.push(removed.crop((rb.0, rb.1, rb.2, hit.1)));
        }
        // Bottom strip
        if hit.3 < rb.3 {
            regions.push(removed.crop((rb.0, hit.3, rb.2, rb.3)));
        }
        // Left strip
        if rb.0 < hit.0 {
            regions.push(removed.crop((rb.0, hit.1, hit.0, hit.3)));
        }
        // Right strip
        if hit.2 < rb.2 {
            regions.push(removed.crop((hit.2, hit.1, rb.2, hit.3)));
        }
    }
}

fn blit_preview_regions(dst: &mut [u8], canvas: Size, regions: &[PreviewRegion], dirty: Rect) {
    let dst_stride = canvas.w as usize * 4;
    let db = rect_to_bounds(dirty);
    for region in regions {
        let rb = rect_to_bounds(region.rect);
        let Some((x0, y0, x1, y1)) = intersect_bounds(rb, db) else {
            continue;
        };
        let src_stride = region.rect.size.w as usize * 4;
        let sx0 = (x0 - rb.0) as usize * 4;
        let w_bytes = (x1 - x0) as usize * 4;
        for y in y0..y1 {
            let s_off = (y - rb.1) as usize * src_stride + sx0;
            let d_off = y as usize * dst_stride + x0 as usize * 4;
            dst[d_off..d_off + w_bytes].copy_from_slice(&region.bgra[s_off..s_off + w_bytes]);
        }
    }
}

fn upsample_to_region(rect: Rect, sample_size: Size, data: &[u8], base: u64) -> PreviewRegion {
    let local = Rect {
        x: 0,
        y: 0,
        size: rect.size,
    };
    let rw = rect.size.w as usize;
    let rh = rect.size.h as usize;
    let mut bgra = vec![0u8; rw * rh * 4];
    upsample_2x2_nearest(&mut bgra, rw * 4, local, sample_size, data);
    PreviewRegion { rect, bgra, base }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerInfo {
    pub handle: Handle,
    pub size: Size,
    pub opaque: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Layer {
    info: LayerInfo,
    data: Vec<u8>,
}

enum PatchTarget<'a> {
    Root(&'a Surface),
    Layer(&'a Layer),
}

fn move_pixels(data: &mut [u8], stride: usize, b: Blit) {
    let src = b.sy as usize * stride + b.sx as usize * 4;
    let dst = b.to.y as usize * stride + b.to.x as usize * 4;
    let w = b.to.size.w as usize * 4;
    let h = b.to.size.h as usize;
    for i in 0..h {
        let y = if b.to.y > b.sy { h - 1 - i } else { i };
        let offset = y * stride;
        data.copy_within(src + offset..src + offset + w, dst + offset);
    }
}

impl Layer {
    fn new(info: LayerInfo) -> Result<Self> {
        let n = info.size.pixels()? * 4;
        let mut data = Vec::new();
        data.try_reserve_exact(n).map_err(|_| Error::Limit)?;
        data.resize(n, 0);
        if info.opaque {
            for p in data.as_chunks_mut::<4>().0 {
                p[3] = 255;
            }
        }
        Ok(Self { info, data })
    }

    fn at(&self, x: i32, y: i32) -> usize {
        (y as usize * self.info.size.w as usize + x as usize) * 4
    }

    fn stride(&self) -> usize {
        self.info.size.w as usize * 4
    }

    fn put(&mut self, rect: Rect, src: &[u8]) {
        let first = self.at(rect.x, rect.y);
        if rect.x == 0 && rect.size.w == self.info.size.w {
            self.data[first..first + src.len()].copy_from_slice(src);
            return;
        }
        let stride = self.stride();
        let width = rect.size.w as usize * 4;
        for (i, line) in src.chunks_exact(width).enumerate() {
            let offset = first + i * stride;
            self.data[offset..offset + width].copy_from_slice(line);
        }
    }

    fn put_preview(&mut self, rect: Rect, sample_size: Size, data: &[u8]) {
        let stride = self.stride();
        upsample_2x2_nearest(&mut self.data, stride, rect, sample_size, data);
    }

    fn glyph_run<'a>(
        &mut self,
        clip: Rect,
        fg: u32,
        placements: &[GlyphPlacement],
        resolve: impl Fn(u16) -> &'a AlphaGlyph,
    ) {
        let stride = self.stride();
        apply_glyph_run(
            &mut self.data,
            stride,
            clip,
            fg,
            self.info.opaque,
            placements,
            resolve,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn composite_span(
    dst: &mut [u8],
    dst_stride: usize,
    src: &[u8],
    src_stride: usize,
    lx0: i64,
    ly0: i64,
    y: i64,
    x0: i64,
    x1: i64,
    opacity: u8,
    opaque_layer: bool,
) {
    let count = (x1 - x0) as usize;
    let dst_off = y as usize * dst_stride + x0 as usize * 4;
    let src_off = (y - ly0) as usize * src_stride + (x0 - lx0) as usize * 4;
    let bytes = count * 4;
    if opacity == 255 && opaque_layer {
        dst[dst_off..dst_off + bytes].copy_from_slice(&src[src_off..src_off + bytes]);
        return;
    }
    let dst_px = dst[dst_off..dst_off + bytes].as_chunks_mut::<4>().0;
    let src_px = src[src_off..src_off + bytes].as_chunks::<4>().0;
    if opacity == 255 {
        for (d, s) in dst_px.iter_mut().zip(src_px.iter()) {
            if s[3] == 255 {
                d.copy_from_slice(s);
            } else if u32::from_ne_bytes(*s) != 0 {
                let inv = 255 - s[3];
                d[0] = over_channel(s[0], d[0], inv);
                d[1] = over_channel(s[1], d[1], inv);
                d[2] = over_channel(s[2], d[2], inv);
                d[3] = over_channel(s[3], d[3], inv);
            }
        }
    } else {
        for (d, s) in dst_px.iter_mut().zip(src_px.iter()) {
            if u32::from_ne_bytes(*s) == 0 {
                continue;
            }
            let sb = mul_un8(s[0], opacity);
            let sg = mul_un8(s[1], opacity);
            let sr = mul_un8(s[2], opacity);
            let sa = mul_un8(s[3], opacity);
            let inv = 255 - sa;
            d[0] = over_channel(sb, d[0], inv);
            d[1] = over_channel(sg, d[1], inv);
            d[2] = over_channel(sr, d[2], inv);
            d[3] = over_channel(sa, d[3], inv);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn composite_span_with_previews(
    dst: &mut [u8],
    dst_stride: usize,
    src: &[u8],
    src_stride: usize,
    lx0: i64,
    ly0: i64,
    y: i64,
    x0: i64,
    x1: i64,
    opacity: u8,
    opaque_layer: bool,
    previews: &[PreviewRegion],
    row_buf: &mut Vec<u8>,
) {
    if previews.is_empty() {
        composite_span(
            dst,
            dst_stride,
            src,
            src_stride,
            lx0,
            ly0,
            y,
            x0,
            x1,
            opacity,
            opaque_layer,
        );
        return;
    }
    let local_y = y - ly0;
    let local_x0 = x0 - lx0;
    let local_x1 = x1 - lx0;
    let span_box = (local_x0, local_y, local_x1, local_y + 1);
    let mut hit_any = false;
    for pr in previews {
        if intersect_bounds(rect_to_bounds(pr.rect), span_box).is_some() {
            hit_any = true;
            break;
        }
    }
    if !hit_any {
        composite_span(
            dst,
            dst_stride,
            src,
            src_stride,
            lx0,
            ly0,
            y,
            x0,
            x1,
            opacity,
            opaque_layer,
        );
        return;
    }
    let bytes = (x1 - x0) as usize * 4;
    let src_off = local_y as usize * src_stride + local_x0 as usize * 4;
    row_buf.clear();
    row_buf.extend_from_slice(&src[src_off..src_off + bytes]);
    for pr in previews {
        let rb = rect_to_bounds(pr.rect);
        if let Some((ix0, _, ix1, _)) = intersect_bounds(rb, span_box) {
            let p_stride = pr.rect.size.w as usize * 4;
            let ps_off = (local_y - rb.1) as usize * p_stride + (ix0 - rb.0) as usize * 4;
            let d_off = (ix0 - local_x0) as usize * 4;
            let w_bytes = (ix1 - ix0) as usize * 4;
            row_buf[d_off..d_off + w_bytes].copy_from_slice(&pr.bgra[ps_off..ps_off + w_bytes]);
        }
    }
    composite_span(
        dst,
        dst_stride,
        row_buf,
        bytes,
        x0,
        y,
        y,
        x0,
        x1,
        opacity,
        opaque_layer,
    );
}

fn composite_placement(
    dst: &mut [u8],
    canvas: Size,
    layer: &Layer,
    placement: &LayerPlacement,
    dirty: Rect,
    previews: &[PreviewRegion],
) {
    if placement.opacity == 0 {
        return;
    }
    let lx0 = i64::from(placement.x);
    let ly0 = i64::from(placement.y);
    let layer_box = (
        lx0,
        ly0,
        lx0 + i64::from(layer.info.size.w),
        ly0 + i64::from(layer.info.size.h),
    );
    let root = (0i64, 0i64, i64::from(canvas.w), i64::from(canvas.h));
    let Some(base) =
        intersect_bounds(root, layer_box).and_then(|b| intersect_bounds(b, rect_to_bounds(dirty)))
    else {
        return;
    };
    let dst_stride = canvas.w as usize * 4;
    let src_stride = layer.info.size.w as usize * 4;
    let opacity = placement.opacity;
    let opaque_layer = layer.info.opaque;
    let mut row_buf = Vec::new();

    if placement.clip.is_empty() {
        for y in base.1..base.3 {
            composite_span_with_previews(
                dst,
                dst_stride,
                &layer.data,
                src_stride,
                lx0,
                ly0,
                y,
                base.0,
                base.2,
                opacity,
                opaque_layer,
                previews,
                &mut row_buf,
            );
        }
        return;
    }

    let mut clips = [(0i64, 0i64, 0i64, 0i64); MAX_SCENE_CLIPS];
    let mut clip_len = 0usize;
    let mut y_min = base.3;
    let mut y_max = base.1;
    for &c in &placement.clip {
        if let Some(hit) = intersect_bounds(base, rect_to_bounds(c)) {
            clips[clip_len] = hit;
            clip_len += 1;
            y_min = y_min.min(hit.1);
            y_max = y_max.max(hit.3);
        }
    }
    if clip_len == 0 {
        return;
    }
    // Merge overlapping clip spans per scanline so translucent pixels are never
    // double-blended even when a caller provides overlapping clip rectangles.
    let mut spans = [(0i64, 0i64); MAX_SCENE_CLIPS];
    for y in y_min..y_max {
        let mut n = 0usize;
        for &(x0, cy0, x1, cy1) in &clips[..clip_len] {
            if y >= cy0 && y < cy1 {
                spans[n] = (x0, x1);
                n += 1;
            }
        }
        if n == 0 {
            continue;
        }
        let active = &mut spans[..n];
        active.sort_unstable_by_key(|&(x0, _)| x0);
        let mut cur = active[0];
        for &(x0, x1) in &active[1..] {
            if x0 <= cur.1 {
                cur.1 = cur.1.max(x1);
            } else {
                composite_span_with_previews(
                    dst,
                    dst_stride,
                    &layer.data,
                    src_stride,
                    lx0,
                    ly0,
                    y,
                    cur.0,
                    cur.1,
                    opacity,
                    opaque_layer,
                    previews,
                    &mut row_buf,
                );
                cur = (x0, x1);
            }
        }
        composite_span_with_previews(
            dst,
            dst_stride,
            &layer.data,
            src_stride,
            lx0,
            ly0,
            y,
            cur.0,
            cur.1,
            opacity,
            opaque_layer,
            previews,
            &mut row_buf,
        );
    }
}

fn copy_rect_bytes(dst: &mut [u8], src: &[u8], canvas: Size, rect: Rect) {
    let stride = canvas.w as usize * 4;
    let width = rect.size.w as usize * 4;
    let start_x = rect.x as usize * 4;
    for row in 0..rect.size.h as usize {
        let off = (rect.y as usize + row) * stride + start_x;
        dst[off..off + width].copy_from_slice(&src[off..off + width]);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Info {
    id: Handle,
    size: Size,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Surface {
    info: Info,
    data: Vec<u8>,
}

/// A Copy group reads from a single pre-operation snapshot. After validation
/// its rectangles can be applied directly if no earlier destination touches
/// any later source. Each individual move handles self-overlap. Bound the
/// quadratic check even for a maximally fragmented peer-supplied group.
fn copy_in_order(rects: &[Blit]) -> bool {
    if rects.len() > 96 {
        return false;
    }
    for (i, item) in rects.iter().enumerate() {
        let d = item.to;
        for b in &rects[i + 1..] {
            if d.x < b.sx + b.to.size.w as i32
                && b.sx < d.x + d.size.w as i32
                && d.y < b.sy + b.to.size.h as i32
                && b.sy < d.y + d.size.h as i32
            {
                return false;
            }
        }
    }
    true
}

impl Surface {
    fn new(info: Info) -> Result<Self> {
        let n = info.size.pixels()? * 4;
        let mut data = Vec::new();
        data.try_reserve_exact(n).map_err(|_| Error::Limit)?;
        data.resize(n, 0);
        for p in data.as_chunks_mut::<4>().0 {
            p[3] = 255;
        }
        Ok(Self { info, data })
    }

    fn at(&self, x: i32, y: i32) -> usize {
        (y as usize * self.info.size.w as usize + x as usize) * 4
    }

    fn stride(&self) -> usize {
        self.info.size.w as usize * 4
    }

    fn put(&mut self, rect: Rect, src: &[u8]) {
        let first = self.at(rect.x, rect.y);
        if rect.x == 0 && rect.size.w == self.info.size.w {
            self.data[first..first + src.len()].copy_from_slice(src);
            return;
        }
        let stride = self.stride();
        let width = rect.size.w as usize * 4;
        for (i, line) in src.chunks_exact(width).enumerate() {
            let offset = first + i * stride;
            self.data[offset..offset + width].copy_from_slice(line);
        }
    }

    fn put_preview(&mut self, rect: Rect, sample_size: Size, data: &[u8]) {
        let stride = self.stride();
        upsample_2x2_nearest(&mut self.data, stride, rect, sample_size, data);
    }

    fn fill(&mut self, rect: Rect, rgb: u32) {
        let pixel = (rgb | 0xff000000).to_le_bytes();
        for row in 0..rect.size.h {
            let first = self.at(rect.x, rect.y + row as i32);
            for p in self.data[first..first + rect.size.w as usize * 4]
                .as_chunks_mut::<4>()
                .0
            {
                p.copy_from_slice(&pixel);
            }
        }
    }

    fn logic(&mut self, rect: Rect, logic: Logic) {
        for row in 0..rect.size.h {
            let first = self.at(rect.x, rect.y + row as i32);
            let end = first + rect.size.w as usize * 4;
            for p in self.data[first..end].as_chunks_mut::<4>().0 {
                *p = logic.transform(u32::from_le_bytes(*p)).to_le_bytes();
            }
        }
    }

    fn mask(&mut self, rect: Rect, bitmap: &Bitmap, fg: u32, bg: Option<u32>) {
        let fg = (fg | 0xff000000).to_le_bytes();
        let bg = bg.map(|v| (v | 0xff000000).to_le_bytes());
        for y in 0..rect.size.h {
            let bits = bitmap.rows[y as usize % bitmap.rows.len()];
            let start = self.at(rect.x, rect.y + y as i32);
            let end = start + rect.size.w as usize * 4;
            let mut flag = 1u32;
            let last = 1u32 << (bitmap.width - 1);
            for pixel in self.data[start..end].as_chunks_mut::<4>().0 {
                if bits & flag != 0 {
                    *pixel = fg;
                } else if let Some(color) = bg {
                    *pixel = color;
                }
                flag = if flag == last { 1 } else { flag << 1 };
            }
        }
    }

    fn line(&mut self, segment: Segment, logic: Logic) {
        for (x, y) in segment.points(self.info.size).expect("validated endpoints") {
            let offset = self.at(x, y);
            let p: &mut [u8; 4] = (&mut self.data[offset..offset + 4]).try_into().unwrap();
            *p = logic.transform(u32::from_le_bytes(*p)).to_le_bytes();
        }
    }

    fn glyph_run<'a>(
        &mut self,
        clip: Rect,
        fg: u32,
        placements: &[GlyphPlacement],
        resolve: impl Fn(u16) -> &'a AlphaGlyph,
    ) {
        let stride = self.stride();
        apply_glyph_run(&mut self.data, stride, clip, fg, true, placements, resolve);
    }

    // Horizontal overlap is handled by memmove. Vertical overlap determines
    // row order. No temporary image is needed for a single translation.
    fn scroll(&mut self, b: Blit) {
        let stride = self.stride();
        move_pixels(&mut self.data, stride, b);
    }

    // Preserve one source row before touching its destination. For
    // vertical motion the traversal order also protects all later rows.
    // The exposed edge has no predecessor, even for a literal key color.
    fn scroll_patch(&mut self, patch: &Scroll, scratch: &mut Vec<u8>) {
        let rect = patch.rect();
        let (dx, dy) = patch.offset();
        let code = (patch.key() | 0xff00_0000).to_le_bytes();
        let width = rect.size.w as usize;
        let height = rect.size.h as usize;
        let left = (-dx).max(0) as usize;
        let right = width - dx.max(0) as usize;
        for row in 0..height {
            let y = if dy < 0 { height - 1 - row } else { row };
            let target = self.at(rect.x, rect.y + y as i32);
            let input = &patch.data()[y * width * 4..][..width * 4];
            let from = y as i32 + dy;
            if !(0..height as i32).contains(&from) {
                self.data[target..][..width * 4].copy_from_slice(input);
                continue;
            }
            let source = self.at(rect.x + left as i32 + dx, rect.y + from);
            scratch.clear();
            scratch.extend_from_slice(&self.data[source..][..(right - left) * 4]);
            let dest = &mut self.data[target..][..width * 4];
            dest[..left * 4].copy_from_slice(&input[..left * 4]);
            dest[right * 4..].copy_from_slice(&input[right * 4..]);
            let middle = left * 4..right * 4;
            for ((out, color), prior) in dest[middle.clone()]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(input[middle].as_chunks::<4>().0)
                .zip(scratch.as_chunks::<4>().0)
            {
                *out = if *color == code { *prior } else { *color };
            }
        }
    }

    fn snapshot(&self, b: Blit, scratch: &mut Vec<u8>) {
        let width = b.to.size.w as usize * 4;
        for i in 0..b.to.size.h {
            let first = self.at(b.sx, b.sy + i as i32);
            scratch.extend_from_slice(&self.data[first..first + width]);
        }
    }
}

#[derive(Debug, Clone)]
pub struct Desktop {
    stamp: Stamp,
    max_generation: u32,
    surfaces: BTreeMap<u32, Surface>,
    masks: MaskHistory,
    /// Lazily sized to `MAX_ALPHA_GLYPHS` on first `DefineAlphaGlyph`, empty otherwise.
    alpha_glyphs: Vec<Option<AlphaGlyph>>,
    layers: BTreeMap<u32, Layer>,
    scene: Vec<LayerPlacement>,
    needs_reset: bool,
    /// Sender-only displacement hint from recent root moves; excluded from state equality.
    last_shift: Option<(i32, i32)>,
    /// Derived compositor cache and dirty tracking; excluded from state equality.
    composited: Vec<u8>,
    composited_valid: bool,
    cache_dirty: Vec<Rect>,
    pending_dirty: Vec<Rect>,
    /// Ephemeral preview overlay (never mutates canonical surfaces, layers, or stamp);
    /// excluded from state equality so dropped `PREVIEW_FRAME`s produce 0% divergence.
    preview_overlay: Vec<PreviewRegion>,
    layer_previews: BTreeMap<u32, (Handle, Vec<PreviewRegion>)>,
    /// Monotonic visible-image revision incremented on every committed frame,
    /// accepted ephemeral preview, and overlay clear; excluded from state equality.
    visible_revision: u64,
}

impl PartialEq for Desktop {
    fn eq(&self, other: &Self) -> bool {
        self.stamp == other.stamp
            && self.max_generation == other.max_generation
            && self.surfaces == other.surfaces
            && self.masks == other.masks
            && self.alpha_glyphs == other.alpha_glyphs
            && self.layers == other.layers
            && self.scene == other.scene
            && self.needs_reset == other.needs_reset
    }
}

impl Eq for Desktop {}

struct Prepared<'a> {
    catalog: BTreeMap<u32, Info>,
    layer_catalog: BTreeMap<u32, LayerInfo>,
    generation: u32,
    new: Vec<Surface>,
    new_layers: Vec<Layer>,
    scratch: Vec<u8>,
    masks: Vec<&'a Bitmap>,
    alpha_glyphs: BTreeMap<u16, &'a AlphaGlyph>,
    touches_scene: bool,
}

impl Prepared<'_> {
    fn lookup(&self, id: Handle) -> Result<Size> {
        let info = self.catalog.get(&id.id).ok_or(Error::Missing)?;
        if info.id != id {
            return Err(Error::Generation);
        }
        Ok(info.size)
    }

    fn lookup_layer(&self, id: Handle) -> Result<LayerInfo> {
        let info = self.layer_catalog.get(&id.id).ok_or(Error::Missing)?;
        if info.handle != id {
            return Err(Error::Generation);
        }
        Ok(*info)
    }
}

fn record_scene_diff(
    canvas: Size,
    old_scene: &[LayerPlacement],
    old_sizes: &BTreeMap<u32, Size>,
    new_scene: &[LayerPlacement],
    new_layers: &BTreeMap<u32, Layer>,
    out: &mut Vec<Rect>,
) {
    let mut prefix = 0usize;
    while prefix < old_scene.len()
        && prefix < new_scene.len()
        && old_scene[prefix] == new_scene[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while prefix + suffix < old_scene.len()
        && prefix + suffix < new_scene.len()
        && old_scene[old_scene.len() - 1 - suffix] == new_scene[new_scene.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let old_mid = &old_scene[prefix..old_scene.len() - suffix];
    let new_mid = &new_scene[prefix..new_scene.len() - suffix];
    let shared = old_mid.len().min(new_mid.len());
    for i in 0..shared {
        let old_p = &old_mid[i];
        let new_p = &new_mid[i];
        let old_b = old_sizes
            .get(&old_p.layer.id)
            .and_then(|&sz| placement_bounds(canvas, sz, old_p))
            .map(rect_to_bounds);
        let new_b = new_layers
            .get(&new_p.layer.id)
            .and_then(|l| placement_bounds(canvas, l.info.size, new_p))
            .map(rect_to_bounds);
        if old_p.layer == new_p.layer {
            match (old_b, new_b) {
                (Some(a), Some(b)) => {
                    if let Some(r) = bounds_to_rect(union_bounds(a, b)) {
                        push_dirty(out, canvas, r);
                    }
                }
                (Some(a), None) | (None, Some(a)) => {
                    if let Some(r) = bounds_to_rect(a) {
                        push_dirty(out, canvas, r);
                    }
                }
                (None, None) => {}
            }
        } else {
            if let Some(r) = old_b.and_then(bounds_to_rect) {
                push_dirty(out, canvas, r);
            }
            if let Some(r) = new_b.and_then(bounds_to_rect) {
                push_dirty(out, canvas, r);
            }
        }
    }
    for old_p in &old_mid[shared..] {
        if let Some(&sz) = old_sizes.get(&old_p.layer.id)
            && let Some(r) = placement_bounds(canvas, sz, old_p)
        {
            push_dirty(out, canvas, r);
        }
    }
    for new_p in &new_mid[shared..] {
        if let Some(l) = new_layers.get(&new_p.layer.id)
            && let Some(r) = placement_bounds(canvas, l.info.size, new_p)
        {
            push_dirty(out, canvas, r);
        }
    }
}

impl Desktop {
    pub fn new(epoch: u64) -> Result<Self> {
        if epoch == 0 {
            return Err(Error::Sequence);
        }
        Ok(Self {
            stamp: Stamp { epoch, frame: 0 },
            max_generation: 1,
            surfaces: BTreeMap::new(),
            masks: MaskHistory::default(),
            alpha_glyphs: Vec::new(),
            layers: BTreeMap::new(),
            scene: Vec::new(),
            needs_reset: true,
            last_shift: None,
            composited: Vec::new(),
            composited_valid: false,
            cache_dirty: Vec::new(),
            pending_dirty: Vec::new(),
            preview_overlay: Vec::new(),
            layer_previews: BTreeMap::new(),
            visible_revision: 0,
        })
    }
    pub fn stamp(&self) -> Stamp {
        self.stamp
    }
    /// Monotonic revision of the visible (composited) image, advancing on every
    /// committed frame, applied ephemeral preview, and preview overlay clear.
    pub fn visible_revision(&self) -> u64 {
        self.visible_revision
    }
    pub fn needs_reset(&self) -> bool {
        self.needs_reset
    }
    pub fn mask_history(&self) -> &MaskHistory {
        &self.masks
    }
    pub fn alpha_glyph(&self, index: u16) -> Option<&AlphaGlyph> {
        self.alpha_glyphs
            .get(usize::from(index))
            .and_then(Option::as_ref)
    }
    pub fn scene(&self) -> &[LayerPlacement] {
        &self.scene
    }
    pub fn layers(&self) -> impl Iterator<Item = LayerInfo> + '_ {
        self.layers.values().map(|l| l.info)
    }
    pub fn layer(&self, handle: Handle) -> Option<(LayerInfo, &[u8])> {
        let layer = self.layers.get(&handle.id)?;
        (layer.info.handle == handle).then_some((layer.info, layer.data.as_slice()))
    }
    pub fn layer_data(&self, handle: Handle) -> Option<&[u8]> {
        self.layer(handle).map(|(_, data)| data)
    }
    /// Dirty rectangles in `ROOT` coordinates accumulated since the last
    /// [`Self::take_dirty_rects`] call (including `SetScene` moves and layer updates).
    pub fn dirty_rects(&self) -> &[Rect] {
        &self.pending_dirty
    }
    pub fn take_dirty_rects(&mut self) -> Vec<Rect> {
        std::mem::take(&mut self.pending_dirty)
    }
    pub fn has_preview_overlay(&self) -> bool {
        !self.preview_overlay.is_empty() || !self.layer_previews.is_empty()
    }

    /// Clear all ephemeral preview regions and mark their screen rects dirty so
    /// the next repaint restores exact canonical pixels.
    pub fn clear_preview_overlay(&mut self) {
        if !self.has_preview_overlay() {
            return;
        }
        if let Some(root) = self.surfaces.get(&0) {
            let canvas = root.info.size;
            let root_previews = std::mem::take(&mut self.preview_overlay);
            for r in root_previews {
                if self.composited_valid {
                    push_dirty(&mut self.cache_dirty, canvas, r.rect);
                }
                push_dirty(&mut self.pending_dirty, canvas, r.rect);
            }
            let layer_previews = std::mem::take(&mut self.layer_previews);
            for (_id, (handle, regions)) in layer_previews {
                if let Some(layer) = self.layers.get(&handle.id)
                    && layer.info.handle == handle
                {
                    for r in regions {
                        if self.composited_valid {
                            push_layer_dirty(
                                &mut self.cache_dirty,
                                canvas,
                                &self.scene,
                                handle,
                                layer.info.size,
                                r.rect,
                            );
                        }
                        push_layer_dirty(
                            &mut self.pending_dirty,
                            canvas,
                            &self.scene,
                            handle,
                            layer.info.size,
                            r.rect,
                        );
                    }
                }
            }
        } else {
            self.preview_overlay.clear();
            self.layer_previews.clear();
        }
        if self.scene.is_empty() {
            self.composited.clear();
            self.composited_valid = false;
            self.cache_dirty.clear();
        }
        self.visible_revision = self.visible_revision.wrapping_add(1);
    }

    /// Apply a droppable ephemeral `PREVIEW_FRAME` strictly into the
    /// compositor's `preview_overlay`.
    ///
    /// Never advances `self.stamp`, never mutates canonical `surfaces[ROOT]` or
    /// `layers` pixel buffers, and silently skips stale layer handles or
    /// out-of-bounds rects from before a resize so dropped/reordered streams
    /// cannot break the session or cause state divergence.
    pub fn apply_ephemeral_preview(&mut self, frame: &Frame) -> Result<()> {
        if !frame
            .ops
            .iter()
            .all(|op| matches!(op, Op::PreviewPatch { .. }))
        {
            return Err(Error::Unsupported);
        }
        let Some(root) = self.surfaces.get(&0) else {
            return Ok(());
        };
        if frame.stamp.epoch != self.stamp.epoch
            || (frame.stamp.frame != 0 && frame.stamp.frame < self.stamp.frame)
        {
            return Ok(());
        }
        let base = frame.base.min(frame.stamp.frame.saturating_sub(1));
        let canvas = root.info.size;
        let mut updated = false;
        for op in &frame.ops {
            let Op::PreviewPatch {
                dst,
                rect,
                sample_size,
                data,
            } = op
            else {
                unreachable!();
            };
            if *dst != ROOT && (dst.id == 0 || dst.generation == 0) {
                return Err(Error::Generation);
            }
            rect.size.pixels()?;
            let expected = Size {
                w: rect.size.w.div_ceil(2),
                h: rect.size.h.div_ceil(2),
            };
            if *sample_size != expected {
                return Err(Error::Bounds);
            }
            let sample_px = sample_size.pixels()?;
            if data.len() != sample_px * 4 {
                return Err(Error::Length);
            }
            if *dst == ROOT {
                if rect.checked(canvas).is_err() {
                    continue;
                }
                if !is_opaque(data.as_chunks::<4>().0) {
                    return Err(Error::Pixels);
                }
                let region = upsample_to_region(*rect, *sample_size, data, base);
                subtract_preview_rect(&mut self.preview_overlay, *rect, None);
                self.preview_overlay.push(region);
                if self.composited_valid {
                    push_dirty(&mut self.cache_dirty, canvas, *rect);
                }
                push_dirty(&mut self.pending_dirty, canvas, *rect);
                updated = true;
            } else {
                let Some(layer) = self.layers.get(&dst.id) else {
                    continue;
                };
                if layer.info.handle != *dst {
                    continue;
                }
                if rect.checked(layer.info.size).is_err() {
                    continue;
                }
                if layer.info.opaque && !is_opaque(data.as_chunks::<4>().0) {
                    return Err(Error::Pixels);
                }
                let layer_size = layer.info.size;
                let region = upsample_to_region(*rect, *sample_size, data, base);
                let entry = self
                    .layer_previews
                    .entry(dst.id)
                    .or_insert_with(|| (*dst, Vec::new()));
                if entry.0 != *dst {
                    entry.0 = *dst;
                    entry.1.clear();
                }
                subtract_preview_rect(&mut entry.1, *rect, None);
                entry.1.push(region);
                if self.composited_valid {
                    push_layer_dirty(
                        &mut self.cache_dirty,
                        canvas,
                        &self.scene,
                        *dst,
                        layer_size,
                        *rect,
                    );
                }
                push_layer_dirty(
                    &mut self.pending_dirty,
                    canvas,
                    &self.scene,
                    *dst,
                    layer_size,
                    *rect,
                );
                updated = true;
            }
        }
        if updated {
            self.visible_revision = self.visible_revision.wrapping_add(1);
        }
        Ok(())
    }

    /// Paint decoded full-resolution `FRAME_SLICE` bands (`Op::Patch` on `ROOT` or
    /// `Op::UpdateLayer` on an active layer) into the non-authoritative preview
    /// overlay so narrowband baselines and giant updates render progressively
    /// before the final `FRAME` commits atomically via [`Self::apply`].
    pub fn apply_progressive_slice(&mut self, slice: &Frame) -> Result<bool> {
        if slice.stamp.epoch != self.stamp.epoch || slice.stamp.frame <= self.stamp.frame {
            return Ok(false);
        }
        let canvas_px = slice.size.pixels()?;
        if canvas_px > MAX_PIXELS {
            return Err(Error::Limit);
        }
        if slice.base == 0 && !self.surfaces.contains_key(&0) {
            let mut dark = vec![0u8; canvas_px * 4];
            for px in dark.as_chunks_mut::<4>().0 {
                *px = [0x22, 0x1e, 0x1b, 0xff];
            }
            self.surfaces.insert(
                0,
                Surface {
                    info: Info {
                        id: ROOT,
                        size: slice.size,
                    },
                    data: dark,
                },
            );
            self.composited_valid = false;
            self.cache_dirty.clear();
        }
        let Some(root) = self.surfaces.get(&0) else {
            return Ok(false);
        };
        let canvas = root.info.size;
        if canvas != slice.size {
            return Ok(false);
        }
        let base = slice.base.min(slice.stamp.frame.saturating_sub(1));
        let mut updated = false;
        for op in &slice.ops {
            match op {
                Op::Patch { dst, rect, bgra } if *dst == ROOT => {
                    let px = rect.checked(canvas)?;
                    if bgra.len() != px * 4 || !is_opaque(bgra.as_chunks::<4>().0) {
                        return Err(Error::Pixels);
                    }
                    subtract_preview_rect(&mut self.preview_overlay, *rect, None);
                    self.preview_overlay.push(PreviewRegion {
                        base,
                        rect: *rect,
                        bgra: bgra.clone(),
                    });
                    if self.composited_valid {
                        push_dirty(&mut self.cache_dirty, canvas, *rect);
                    }
                    push_dirty(&mut self.pending_dirty, canvas, *rect);
                    updated = true;
                }
                Op::UpdateLayer { layer, rect, data } => {
                    let Some(target) = self.layers.get(&layer.id) else {
                        continue;
                    };
                    if target.info.handle != *layer {
                        continue;
                    }
                    let px = rect.checked(target.info.size)?;
                    if data.len() != px * 4
                        || (target.info.opaque && !is_opaque(data.as_chunks::<4>().0))
                    {
                        return Err(Error::Pixels);
                    }
                    let layer_size = target.info.size;
                    let entry = self
                        .layer_previews
                        .entry(layer.id)
                        .or_insert_with(|| (*layer, Vec::new()));
                    if entry.0 != *layer {
                        entry.0 = *layer;
                        entry.1.clear();
                    }
                    subtract_preview_rect(&mut entry.1, *rect, None);
                    entry.1.push(PreviewRegion {
                        base,
                        rect: *rect,
                        bgra: data.clone(),
                    });
                    if self.composited_valid {
                        push_layer_dirty(
                            &mut self.cache_dirty,
                            canvas,
                            &self.scene,
                            *layer,
                            layer_size,
                            *rect,
                        );
                    }
                    push_layer_dirty(
                        &mut self.pending_dirty,
                        canvas,
                        &self.scene,
                        *layer,
                        layer_size,
                        *rect,
                    );
                    updated = true;
                }
                _ => {}
            }
        }
        if updated {
            self.visible_revision = self.visible_revision.wrapping_add(1);
        }
        Ok(updated)
    }

    /// Returns the raw `ROOT` surface pixels (never mutated by `SetScene` or
    /// ephemeral previews).
    pub fn image(&self) -> Option<(Size, &[u8])> {
        self.surfaces
            .get(&0)
            .map(|s| (s.info.size, s.data.as_slice()))
    }
    // A maximized opaque canvas often covers the complete remote desktop.
    // Require an exact stride and a proven full clip. Any dialog, partial
    // coverage, preview or transparency takes the normal compositor path.
    fn covering_layer(&self, canvas: Size) -> Option<u32> {
        let top = self.scene.last()?;
        let info = self.layers.get(&top.layer.id)?.info;
        (info.handle == top.layer
            && info.size == canvas
            && info.opaque
            && top.opacity == 255
            && top.x == 0
            && top.y == 0
            && (top.clip.is_empty() || top.clip.contains(&canvas.full()))
            && !self.has_preview_overlay())
        .then_some(top.layer.id)
    }

    /// Returns the composited desktop pixels (bottom-to-top `scene` over `ROOT`,
    /// with any active ephemeral `preview_overlay` blended on top).
    /// Zero-copy direct borrow of `&root.data` when `scene` and `preview_overlay`
    /// are empty; cached and dirty-rect updated otherwise.
    pub fn composited_bgra(&mut self) -> Option<(Size, &[u8])> {
        let root = self.surfaces.get(&0)?;
        let canvas = root.info.size;
        if self.scene.is_empty() && !self.has_preview_overlay() {
            return Some((canvas, root.data.as_slice()));
        }
        if let Some(id) = self.covering_layer(canvas) {
            // Do not reuse stale underlying pixels when a popup appears.
            self.composited_valid = false;
            self.cache_dirty.clear();
            return Some((canvas, &self.layers[&id].data));
        }
        if !self.composited_valid || self.composited.len() != root.data.len() {
            self.composited.clear();
            self.composited.resize(root.data.len(), 0);
            self.composited.copy_from_slice(&root.data);
            let full = canvas.full();
            blit_preview_regions(&mut self.composited, canvas, &self.preview_overlay, full);
            for p in &self.scene {
                if let Some(layer) = self.layers.get(&p.layer.id)
                    && layer.info.handle == p.layer
                {
                    let previews = self
                        .layer_previews
                        .get(&p.layer.id)
                        .filter(|(h, _)| *h == p.layer)
                        .map_or(&[][..], |(_, v)| v.as_slice());
                    composite_placement(&mut self.composited, canvas, layer, p, full, previews);
                }
            }
            self.composited_valid = true;
            self.cache_dirty.clear();
        } else if !self.cache_dirty.is_empty() {
            let dirty = std::mem::take(&mut self.cache_dirty);
            for rect in dirty {
                copy_rect_bytes(&mut self.composited, &root.data, canvas, rect);
                blit_preview_regions(&mut self.composited, canvas, &self.preview_overlay, rect);
                for p in &self.scene {
                    if let Some(layer) = self.layers.get(&p.layer.id)
                        && layer.info.handle == p.layer
                    {
                        let previews = self
                            .layer_previews
                            .get(&p.layer.id)
                            .filter(|(h, _)| *h == p.layer)
                            .map_or(&[][..], |(_, v)| v.as_slice());
                        composite_placement(&mut self.composited, canvas, layer, p, rect, previews);
                    }
                }
            }
        }
        Some((canvas, self.composited.as_slice()))
    }
    /// Read-only view of composited pixels: zero-copy `Cow::Borrowed` when
    /// `scene` and `preview_overlay` are empty or the composited cache is
    /// already up to date.
    pub fn composited_pixels(&self) -> Option<(Size, Cow<'_, [u8]>)> {
        let root = self.surfaces.get(&0)?;
        let canvas = root.info.size;
        if self.scene.is_empty() && !self.has_preview_overlay() {
            return Some((canvas, Cow::Borrowed(root.data.as_slice())));
        }
        if let Some(id) = self.covering_layer(canvas) {
            return Some((canvas, Cow::Borrowed(&self.layers[&id].data)));
        }
        if self.composited_valid
            && self.cache_dirty.is_empty()
            && self.composited.len() == root.data.len()
        {
            return Some((canvas, Cow::Borrowed(self.composited.as_slice())));
        }
        self.present_scene(&self.scene)
            .map(|(size, pixels)| (size, Cow::Owned(pixels)))
    }

    /// Compose a temporary view without changing the committed scene or caches.
    pub fn present_scene(&self, scene: &[LayerPlacement]) -> Option<(Size, Vec<u8>)> {
        let mut out = Vec::new();
        let size = self.present_scene_into(scene, &mut out)?;
        Some((size, out))
    }

    /// Compose into a caller-owned full-size transfer buffer without
    /// changing the committed scene or its dirty-region cache.
    pub fn present_scene_into(&self, scene: &[LayerPlacement], out: &mut Vec<u8>) -> Option<Size> {
        if scene.len() > MAX_LAYERS || scene.iter().any(|p| p.clip.len() > MAX_SCENE_CLIPS) {
            return None;
        }
        let root = self.surfaces.get(&0)?;
        let canvas = root.info.size;
        out.clear();
        out.extend_from_slice(&root.data);
        let full = canvas.full();
        blit_preview_regions(out, canvas, &self.preview_overlay, full);
        for p in scene {
            if let Some(layer) = self.layers.get(&p.layer.id)
                && layer.info.handle == p.layer
            {
                let previews = self
                    .layer_previews
                    .get(&p.layer.id)
                    .filter(|(h, _)| *h == p.layer)
                    .map_or(&[][..], |(_, v)| v.as_slice());
                composite_placement(out, canvas, layer, p, full, previews);
            }
        }
        Some(canvas)
    }
    /// A diagnostic trace may restore only data previously delivered by this
    /// protocol. Never read an X server's uninitialized or unrelated pixmaps.
    pub fn resource_prefix(&self, budget: usize) -> Option<Vec<Op>> {
        let mut objects: Vec<_> = self
            .surfaces
            .values()
            .filter(|s| s.info.id != ROOT)
            .collect();
        if objects.iter().map(|s| s.data.len()).sum::<usize>() > budget {
            return None;
        }
        objects.sort_unstable_by_key(|s| s.info.id.generation);
        let mut ops = Vec::with_capacity(objects.len() * 2);
        for s in objects {
            let dst = s.info.id;
            let size = s.info.size;
            ops.push(Op::Create { dst, size });
            ops.push(Op::Patch {
                dst,
                rect: size.full(),
                bgra: s.data.clone(),
            });
        }
        Some(ops)
    }

    pub fn invalidate(&mut self) {
        self.needs_reset = true;
        self.last_shift = None;
    }

    // Dry run against metadata only. Check the entire dependency chain, then
    // reserve all image/snapshot allocations before changing the first pixel.
    fn validate<'a>(&self, f: &'a Frame) -> Result<Prepared<'a>> {
        if f.stamp.epoch != self.stamp.epoch || f.stamp.frame <= self.stamp.frame {
            return Err(Error::Sequence);
        }
        if f.ops.len() > MAX_OPS || f.size.pixels()? > MAX_PIXELS {
            return Err(Error::Limit);
        }
        let mut tx = Prepared {
            catalog: BTreeMap::new(),
            layer_catalog: BTreeMap::new(),
            generation: 1,
            new: vec![],
            new_layers: vec![],
            scratch: vec![],
            masks: vec![],
            alpha_glyphs: BTreeMap::new(),
            touches_scene: false,
        };
        let mut ops_start = 0usize;
        if f.base == 0 {
            let Some(Op::Patch {
                dst: ROOT,
                rect,
                bgra,
            }) = f.ops.first()
            else {
                return Err(Error::Reset);
            };
            if *rect != f.size.full() || bgra.len() != f.size.pixels()? * 4 {
                return Err(Error::Reset);
            }
            if !is_opaque(bgra.as_chunks::<4>().0) {
                return Err(Error::Pixels);
            }
            if !f.ops[1..].iter().all(|op| {
                matches!(
                    op,
                    Op::CreateLayer { .. } | Op::UpdateLayer { .. } | Op::SetScene(_)
                )
            }) {
                return Err(Error::Reset);
            }
            tx.catalog.insert(
                0,
                Info {
                    id: ROOT,
                    size: f.size,
                },
            );
            ops_start = 1;
        } else {
            if self.needs_reset {
                return Err(Error::Reset);
            }
            if self.stamp.frame != f.base
                || f.base.checked_add(1) != Some(f.stamp.frame)
                || self.image().map(|(s, _)| s) != Some(f.size)
            {
                return Err(Error::Sequence);
            }
            tx.generation = self.max_generation;
            tx.catalog = self.surfaces.iter().map(|(&k, v)| (k, v.info)).collect();
            tx.layer_catalog = self.layers.iter().map(|(&k, v)| (k, v.info)).collect();
        }
        let mut used = tx
            .catalog
            .values()
            .filter(|i| i.id != ROOT)
            .try_fold(0usize, |n, info| info.size.pixels().map(|p| n + p * 4))?;
        used = tx
            .layer_catalog
            .values()
            .try_fold(used, |n, info| info.size.pixels().map(|p| n + p * 4))?;
        let mut created = vec![];
        let mut created_layers = vec![];
        let mut allocated = 0;
        let mut work = 0;
        let mut scratch = 0;
        let mut ops = f.ops.len();
        let mut rows = 0;
        for op in &f.ops[ops_start..] {
            match op {
                Op::DefineMask(bitmap) => {
                    bitmap.check()?;
                    rows += bitmap.rows.len();
                    if rows > MAX_MASK_ROWS || tx.masks.len() >= MAX_MASKS {
                        return Err(Error::Limit);
                    }
                    tx.masks.push(bitmap);
                }
                Op::Mask {
                    dst,
                    rect,
                    index,
                    fg,
                    bg,
                } => {
                    let bitmap = self
                        .masks
                        .resolve(&tx.masks, *index)
                        .ok_or(Error::Missing)?;
                    if rect.size.w < bitmap.width || (rect.size.h as usize) < bitmap.rows.len() {
                        return Err(Error::Bounds);
                    }
                    if *fg > 0xffffff || bg.is_some_and(|v| v > 0xffffff) {
                        return Err(Error::Pixels);
                    }
                    work += rect.checked(tx.lookup(*dst)?)?;
                }
                Op::Create { dst, size } => {
                    if dst.id == 0
                        || dst.generation <= tx.generation
                        || tx.catalog.contains_key(&dst.id)
                        || tx.layer_catalog.contains_key(&dst.id)
                    {
                        return Err(Error::Generation);
                    }
                    let n = size.pixels()? * 4;
                    allocated += n;
                    used += n;
                    if tx.catalog.len() >= MAX_SURFACES
                        || used > MAX_RESOURCES
                        || allocated > MAX_RESOURCES
                    {
                        return Err(Error::Limit);
                    }
                    let info = Info {
                        id: *dst,
                        size: *size,
                    };
                    tx.generation = dst.generation;
                    tx.catalog.insert(dst.id, info);
                    created.push(info);
                }
                Op::Drop(h) => {
                    if h.id == 0 {
                        return Err(Error::Generation);
                    }
                    used -= tx.lookup(*h)?.pixels()? * 4;
                    tx.catalog.remove(&h.id);
                }
                Op::Fill { dst, rect, rgb } => {
                    if *rgb > 0xffffff {
                        return Err(Error::Pixels);
                    }
                    work += rect.checked(tx.lookup(*dst)?)?;
                }
                Op::Logic { dst, rect, logic } => {
                    logic.checked()?;
                    work += rect.checked(tx.lookup(*dst)?)?;
                }
                Op::Line {
                    dst,
                    segment,
                    logic,
                } => {
                    logic.checked()?;
                    if segment.count == 0 {
                        return Err(Error::Bounds);
                    }
                    work += segment.points(tx.lookup(*dst)?)?.len();
                }
                Op::Copy { src, dst, rects } => {
                    let source = tx.lookup(*src)?;
                    let dest = tx.lookup(*dst)?;
                    if rects.is_empty() || rects.len() > MAX_OPS {
                        return Err(Error::Length);
                    }
                    ops += rects.len() - 1;
                    if ops > MAX_OPS {
                        return Err(Error::Limit);
                    }
                    let mut area = 0;
                    for b in rects {
                        Rect {
                            x: b.sx,
                            y: b.sy,
                            size: b.to.size,
                        }
                        .checked(source)?;
                        let n = b.to.checked(dest)?;
                        area += n;
                        work += n;
                        if work > MAX_WORK {
                            return Err(Error::Limit);
                        }
                    }
                    if src == dst && rects.len() > 1 {
                        if area > MAX_PIXELS {
                            return Err(Error::Limit);
                        }
                        if !copy_in_order(rects) {
                            scratch = scratch.max(area * 4);
                        }
                    }
                }
                Op::Scroll(patch) => {
                    work += patch.rect().checked(tx.lookup(ROOT)?)?;
                    scratch = scratch.max(patch.rect().size.w as usize * 4);
                }
                Op::Patch { dst, rect, bgra } => {
                    let n = rect.checked(tx.lookup(*dst)?)?;
                    work += n;
                    if bgra.len() != n * 4 {
                        return Err(Error::Length);
                    }
                    if !is_opaque(bgra.as_chunks::<4>().0) {
                        return Err(Error::Pixels);
                    }
                }
                Op::DefineAlphaGlyph(glyph) => {
                    glyph.check()?;
                    work += glyph.alpha.len();
                    tx.alpha_glyphs.insert(glyph.index, glyph);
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
                    let target_size = if *dst == ROOT || tx.catalog.contains_key(&dst.id) {
                        tx.lookup(*dst)?
                    } else {
                        tx.touches_scene = true;
                        tx.lookup_layer(*dst)?.size
                    };
                    clip.checked(target_size)?;
                    for g in glyphs {
                        if usize::from(g.index) >= MAX_ALPHA_GLYPHS {
                            return Err(Error::Bounds);
                        }
                        let glyph = tx
                            .alpha_glyphs
                            .get(&g.index)
                            .copied()
                            .or_else(|| self.alpha_glyph(g.index))
                            .ok_or(Error::Missing)?;
                        work += usize::from(glyph.width) * usize::from(glyph.height);
                        if work > MAX_WORK {
                            return Err(Error::Limit);
                        }
                    }
                }
                Op::CreateLayer {
                    layer,
                    size,
                    opaque,
                } => {
                    if layer.id == 0
                        || layer.generation == 0
                        || layer.generation <= tx.generation
                        || tx.catalog.contains_key(&layer.id)
                        || tx.layer_catalog.contains_key(&layer.id)
                    {
                        return Err(Error::Generation);
                    }
                    let pixels = size.pixels()?;
                    if pixels > MAX_PIXELS || tx.layer_catalog.len() >= MAX_LAYERS {
                        return Err(Error::Limit);
                    }
                    let n = pixels * 4;
                    allocated += n;
                    used += n;
                    if used > MAX_RESOURCES || allocated > MAX_RESOURCES {
                        return Err(Error::Limit);
                    }
                    let info = LayerInfo {
                        handle: *layer,
                        size: *size,
                        opaque: *opaque,
                    };
                    tx.generation = layer.generation;
                    tx.layer_catalog.insert(layer.id, info);
                    created_layers.push(info);
                }
                Op::CopyLayer { layer, blit } => {
                    let info = tx.lookup_layer(*layer)?;
                    Rect {
                        x: blit.sx,
                        y: blit.sy,
                        size: blit.to.size,
                    }
                    .checked(info.size)?;
                    work += blit.to.checked(info.size)?;
                    tx.touches_scene = true;
                }
                Op::UpdateLayer { layer, rect, data } => {
                    let info = tx.lookup_layer(*layer)?;
                    let n = rect.checked(info.size)?;
                    work += n;
                    if data.len() != n * 4 {
                        return Err(Error::Length);
                    }
                    if info.opaque && !is_opaque(data.as_chunks::<4>().0) {
                        return Err(Error::Pixels);
                    }
                    tx.touches_scene = true;
                }
                Op::DropLayer(layer) => {
                    if layer.id == 0 || layer.generation == 0 {
                        return Err(Error::Generation);
                    }
                    let info = tx.lookup_layer(*layer)?;
                    used -= info.size.pixels()? * 4;
                    tx.layer_catalog.remove(&layer.id);
                    tx.touches_scene = true;
                }
                Op::InteractiveMove(h) => {
                    if !f.valid_move_hint(*h) {
                        return Err(Error::Sequence);
                    }
                    tx.lookup_layer(*h)?;
                }
                Op::SetScene(placements) => {
                    if placements.len() > MAX_LAYERS {
                        return Err(Error::Limit);
                    }
                    let root_size = tx.lookup(ROOT)?;
                    for p in placements {
                        if p.layer.id == 0 || p.layer.generation == 0 {
                            return Err(Error::Generation);
                        }
                        let info = tx.lookup_layer(p.layer)?;
                        if p.clip.len() > MAX_SCENE_CLIPS {
                            return Err(Error::Limit);
                        }
                        for c in &p.clip {
                            c.checked(root_size)?;
                        }
                        if let Some(bounds) = placement_bounds(root_size, info.size, p) {
                            work += bounds.size.w as usize * bounds.size.h as usize;
                            if work > MAX_WORK {
                                return Err(Error::Limit);
                            }
                        }
                    }
                    tx.touches_scene = true;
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
                    let (target_size, must_opaque) = if *dst == ROOT {
                        (tx.lookup(ROOT)?, true)
                    } else {
                        tx.touches_scene = true;
                        let info = tx.lookup_layer(*dst)?;
                        (info.size, info.opaque)
                    };
                    let n = rect.checked(target_size)?;
                    work += n;
                    let expected = Size {
                        w: rect.size.w.div_ceil(2),
                        h: rect.size.h.div_ceil(2),
                    };
                    if *sample_size != expected {
                        return Err(Error::Bounds);
                    }
                    let sample_px = sample_size.pixels()?;
                    if data.len() != sample_px * 4 {
                        return Err(Error::Length);
                    }
                    if must_opaque && !is_opaque(data.as_chunks::<4>().0) {
                        return Err(Error::Pixels);
                    }
                }
            }
            if work > MAX_WORK {
                return Err(Error::Limit);
            }
        }
        tx.scratch
            .try_reserve_exact(scratch)
            .map_err(|_| Error::Limit)?;
        for info in created {
            tx.new.push(Surface::new(info)?);
        }
        for info in created_layers {
            tx.new_layers.push(Layer::new(info)?);
        }
        Ok(tx)
    }

    pub fn apply(&mut self, f: &Frame) -> Result<Stamp> {
        let tx = match self.validate(f) {
            Ok(tx) => tx,
            Err(e) => {
                // A late message from a revoked connection must not disturb
                // a healthy new owner. Fail closed on current-chain errors.
                if f.stamp.epoch == self.stamp.epoch && f.stamp.frame > self.stamp.frame {
                    self.invalidate();
                }
                return Err(e);
            }
        };
        let Prepared {
            catalog,
            new,
            new_layers,
            mut scratch,
            masks,
            touches_scene,
            ..
        } = tx;
        let ops = f.ops.iter().map(OpRef::Shared);
        self.apply_observing_inner(
            f.stamp,
            f.base,
            f.size,
            &catalog,
            new,
            new_layers,
            &mut scratch,
            &masks,
            touches_scene,
            ops,
            &mut (),
            |_, _, _, _, _| false,
        )
    }

    // The hook sees the validated source exactly at this write in the
    // transaction. This includes all earlier scrolls and overlapping patches.
    // `prepare` runs strictly after `self.validate(f)` succeeds and before `f.ops`
    // is borrowed mutably. Returning `true` lets the caller transfer a full-surface
    // replacement buffer into `self` with an O(1) swap when length and capacity match.
    fn apply_observing_mut<C>(
        &mut self,
        f: &mut Frame,
        prepare: impl FnOnce(&Frame) -> C,
        before_patch: impl FnMut(&mut C, usize, PatchTarget<'_>, Rect, &[u8]) -> bool,
    ) -> Result<Stamp> {
        let (catalog, new, new_layers, mut scratch, owned_masks, touches_scene) = {
            let tx = match self.validate(f) {
                Ok(tx) => tx,
                Err(e) => {
                    if f.stamp.epoch == self.stamp.epoch && f.stamp.frame > self.stamp.frame {
                        self.invalidate();
                    }
                    return Err(e);
                }
            };
            let owned_masks: Vec<Bitmap> = tx.masks.into_iter().cloned().collect();
            (
                tx.catalog,
                tx.new,
                tx.new_layers,
                tx.scratch,
                owned_masks,
                tx.touches_scene,
            )
        };
        let mut ctx = prepare(f);
        let mask_refs: Vec<&Bitmap> = owned_masks.iter().collect();
        let ops = f.ops.iter_mut().map(OpRef::Mut);
        self.apply_observing_inner(
            f.stamp,
            f.base,
            f.size,
            &catalog,
            new,
            new_layers,
            &mut scratch,
            &mask_refs,
            touches_scene,
            ops,
            &mut ctx,
            before_patch,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_observing_inner<'a, C>(
        &mut self,
        stamp: Stamp,
        base: u64,
        canvas: Size,
        catalog: &BTreeMap<u32, Info>,
        new: Vec<Surface>,
        new_layers: Vec<Layer>,
        scratch: &mut Vec<u8>,
        tx_masks: &[&Bitmap],
        touches_scene: bool,
        ops: impl Iterator<Item = OpRef<'a>>,
        ctx: &mut C,
        mut before_patch: impl FnMut(&mut C, usize, PatchTarget<'_>, Rect, &[u8]) -> bool,
    ) -> Result<Stamp> {
        let mut generation = if base == 0 { 1 } else { self.max_generation };
        let mut created = new.into_iter();
        let mut created_layers = new_layers.into_iter();
        let mut ops = ops.enumerate();
        if base == 0 {
            let mut root = Surface::new(catalog[&0])?;
            if let Some((_, first_op)) = ops.next()
                && let Op::Patch { bgra, .. } = first_op.as_ref()
            {
                root.data.copy_from_slice(bgra);
            }
            self.surfaces.clear();
            self.surfaces.insert(0, root);
            self.masks = MaskHistory::default();
            self.alpha_glyphs.clear();
            self.layers.clear();
            self.scene.clear();
            self.composited.clear();
            self.composited_valid = false;
            self.cache_dirty.clear();
            self.pending_dirty.clear();
            self.pending_dirty.push(canvas.full());
            self.preview_overlay.clear();
            self.layer_previews.clear();
            self.last_shift = None;
            for (_, op_ref) in ops {
                match op_ref.as_ref() {
                    Op::CreateLayer { layer, .. } => {
                        generation = layer.generation;
                        self.layers.insert(layer.id, created_layers.next().unwrap());
                    }
                    Op::UpdateLayer { layer, rect, data } => {
                        self.layers.get_mut(&layer.id).unwrap().put(*rect, data);
                    }
                    Op::SetScene(placements) => {
                        self.scene.clone_from(placements);
                    }
                    _ => unreachable!("validated RESET trailing layer ops"),
                }
            }
        } else {
            let mut frame_dirty = Vec::new();
            let old_scene_snapshot = touches_scene.then(|| self.scene.clone());
            let old_layer_sizes: BTreeMap<u32, Size> = if touches_scene {
                self.layers.iter().map(|(&k, l)| (k, l.info.size)).collect()
            } else {
                BTreeMap::new()
            };
            for (position, mut op_ref) in ops {
                match op_ref.as_ref() {
                    Op::DefineMask(_) => {}
                    Op::Mask {
                        dst,
                        rect,
                        index,
                        fg,
                        bg,
                    } => {
                        let bitmap = self.masks.resolve(tx_masks, *index).unwrap();
                        self.surfaces
                            .get_mut(&dst.id)
                            .unwrap()
                            .mask(*rect, bitmap, *fg, *bg);
                        if *dst == ROOT {
                            push_dirty(&mut frame_dirty, canvas, *rect);
                        }
                    }
                    Op::Create { dst, .. } => {
                        generation = dst.generation;
                        self.surfaces.insert(dst.id, created.next().unwrap());
                    }
                    Op::Drop(h) => {
                        self.surfaces.remove(&h.id);
                    }
                    Op::Fill { dst, rect, rgb } => {
                        self.surfaces.get_mut(&dst.id).unwrap().fill(*rect, *rgb);
                        if *dst == ROOT {
                            push_dirty(&mut frame_dirty, canvas, *rect);
                        }
                    }
                    Op::Logic { dst, rect, logic } => {
                        self.surfaces.get_mut(&dst.id).unwrap().logic(*rect, *logic);
                        if *dst == ROOT {
                            push_dirty(&mut frame_dirty, canvas, *rect);
                        }
                    }
                    Op::Line {
                        dst,
                        segment,
                        logic,
                    } => {
                        self.surfaces
                            .get_mut(&dst.id)
                            .unwrap()
                            .line(*segment, *logic);
                        if *dst == ROOT {
                            let mut pts = segment.points(canvas).expect("validated endpoints");
                            if let Some((fx, fy)) = pts.next() {
                                let (lx, ly) = pts.last().unwrap_or((fx, fy));
                                let x0 = fx.min(lx);
                                let y0 = fy.min(ly);
                                let x1 = fx.max(lx);
                                let y1 = fy.max(ly);
                                push_dirty(
                                    &mut frame_dirty,
                                    canvas,
                                    Rect {
                                        x: x0,
                                        y: y0,
                                        size: Size {
                                            w: (x1 - x0 + 1) as u32,
                                            h: (y1 - y0 + 1) as u32,
                                        },
                                    },
                                );
                            }
                        }
                    }
                    Op::Scroll(patch) => {
                        self.surfaces
                            .get_mut(&ROOT.id)
                            .unwrap()
                            .scroll_patch(patch, scratch);
                        push_dirty(&mut frame_dirty, canvas, patch.rect());
                    }
                    Op::Patch { dst, rect, bgra } => {
                        let dst = *dst;
                        let rect = *rect;
                        let surface = self.surfaces.get_mut(&dst.id).unwrap();
                        let adopt = if dst == ROOT {
                            push_dirty(&mut frame_dirty, canvas, rect);
                            before_patch(ctx, position, PatchTarget::Root(surface), rect, bgra)
                        } else {
                            false
                        };
                        if adopt
                            && let OpRef::Mut(Op::Patch { bgra: buf, .. }) = &mut op_ref
                            && rect == surface.info.size.full()
                            && buf.len() == surface.data.len()
                            && buf.capacity() == surface.data.capacity()
                        {
                            std::mem::swap(&mut surface.data, buf);
                        } else if let Op::Patch { bgra, .. } = op_ref.as_ref() {
                            surface.put(rect, bgra);
                        }
                    }
                    Op::Copy { src, dst, rects } => {
                        if src != dst {
                            let mut target = self.surfaces.remove(&dst.id).unwrap();
                            let source = &self.surfaces[&src.id];
                            for b in rects {
                                let w = b.to.size.w as usize * 4;
                                for i in 0..b.to.size.h {
                                    let s = source.at(b.sx, b.sy + i as i32);
                                    let d = target.at(b.to.x, b.to.y + i as i32);
                                    target.data[d..d + w].copy_from_slice(&source.data[s..s + w]);
                                }
                            }
                            self.surfaces.insert(dst.id, target);
                        } else {
                            let image = self.surfaces.get_mut(&dst.id).unwrap();
                            if copy_in_order(rects) {
                                for &b in rects {
                                    image.scroll(b);
                                }
                            } else {
                                scratch.clear();
                                for &b in rects {
                                    image.snapshot(b, scratch);
                                }
                                let mut bytes = scratch.as_slice();
                                for b in rects {
                                    let len = b.to.size.w as usize * b.to.size.h as usize * 4;
                                    image.put(b.to, &bytes[..len]);
                                    bytes = &bytes[len..];
                                }
                            }
                        }
                        if *dst == ROOT {
                            for b in rects {
                                push_dirty(&mut frame_dirty, canvas, b.to);
                            }
                        }
                    }
                    Op::DefineAlphaGlyph(glyph) => {
                        if self.alpha_glyphs.is_empty() {
                            self.alpha_glyphs.resize(MAX_ALPHA_GLYPHS, None);
                        }
                        self.alpha_glyphs[usize::from(glyph.index)] = Some(glyph.clone());
                    }
                    Op::GlyphRun {
                        dst,
                        clip,
                        fg,
                        glyphs,
                    } => {
                        let table = &self.alpha_glyphs;
                        let resolve =
                            |idx| table[usize::from(idx)].as_ref().expect("validated glyph");
                        if let Some(surface) = self.surfaces.get_mut(&dst.id) {
                            surface.glyph_run(*clip, *fg, glyphs, resolve);
                            if *dst == ROOT {
                                push_dirty(&mut frame_dirty, canvas, *clip);
                            }
                        } else {
                            let target = self.layers.get_mut(&dst.id).unwrap();
                            target.glyph_run(*clip, *fg, glyphs, resolve);
                            if let Some((h, regions)) = self.layer_previews.get_mut(&dst.id)
                                && *h == *dst
                            {
                                subtract_preview_rect(regions, *clip, Some(stamp.frame));
                                if regions.is_empty() {
                                    self.layer_previews.remove(&dst.id);
                                }
                            }
                            let layer_size = target.info.size;
                            push_layer_dirty(
                                &mut frame_dirty,
                                canvas,
                                &self.scene,
                                *dst,
                                layer_size,
                                *clip,
                            );
                        }
                    }
                    Op::CreateLayer { layer, .. } => {
                        generation = layer.generation;
                        self.layers.insert(layer.id, created_layers.next().unwrap());
                    }
                    Op::UpdateLayer { layer, rect, .. }
                    | Op::CopyLayer {
                        layer,
                        blit: Blit { to: rect, .. },
                    } => {
                        let layer = *layer;
                        let rect = *rect;
                        let target = self.layers.get_mut(&layer.id).unwrap();
                        let adopt = match op_ref.as_ref() {
                            Op::UpdateLayer { data, .. } => {
                                before_patch(ctx, position, PatchTarget::Layer(target), rect, data)
                            }
                            Op::CopyLayer { blit, .. } => {
                                let stride = target.stride();
                                move_pixels(&mut target.data, stride, *blit);
                                false
                            }
                            _ => unreachable!(),
                        };
                        if adopt
                            && let OpRef::Mut(Op::UpdateLayer { data: buf, .. }) = &mut op_ref
                            && rect == target.info.size.full()
                            && buf.len() == target.data.len()
                            && buf.capacity() == target.data.capacity()
                        {
                            std::mem::swap(&mut target.data, buf);
                        } else if let Op::UpdateLayer { data, .. } = op_ref.as_ref() {
                            target.put(rect, data);
                        }
                        if let Some((h, regions)) = self.layer_previews.get_mut(&layer.id)
                            && *h == layer
                        {
                            subtract_preview_rect(regions, rect, Some(stamp.frame));
                            if regions.is_empty() {
                                self.layer_previews.remove(&layer.id);
                            }
                        }
                        let layer_size = target.info.size;
                        push_layer_dirty(
                            &mut frame_dirty,
                            canvas,
                            &self.scene,
                            layer,
                            layer_size,
                            rect,
                        );
                    }
                    Op::DropLayer(layer) => {
                        self.layer_previews.remove(&layer.id);
                        if let Some(removed) = self.layers.remove(&layer.id) {
                            let sz = removed.info.size;
                            for p in &self.scene {
                                if p.layer == *layer
                                    && let Some(r) = placement_bounds(canvas, sz, p)
                                {
                                    push_dirty(&mut frame_dirty, canvas, r);
                                }
                            }
                            self.scene.retain(|p| p.layer != *layer);
                        }
                    }
                    Op::SetScene(placements) => {
                        self.scene.clone_from(placements);
                    }
                    Op::InteractiveMove(_) => {}
                    Op::PreviewPatch {
                        dst,
                        rect,
                        sample_size,
                        data,
                    } => {
                        if *dst == ROOT {
                            self.surfaces.get_mut(&ROOT.id).unwrap().put_preview(
                                *rect,
                                *sample_size,
                                data,
                            );
                            push_dirty(&mut frame_dirty, canvas, *rect);
                        } else {
                            let target = self.layers.get_mut(&dst.id).unwrap();
                            target.put_preview(*rect, *sample_size, data);
                            if let Some((h, regions)) = self.layer_previews.get_mut(&dst.id)
                                && *h == *dst
                            {
                                subtract_preview_rect(regions, *rect, Some(stamp.frame));
                                if regions.is_empty() {
                                    self.layer_previews.remove(&dst.id);
                                }
                            }
                            let layer_size = target.info.size;
                            push_layer_dirty(
                                &mut frame_dirty,
                                canvas,
                                &self.scene,
                                *dst,
                                layer_size,
                                *rect,
                            );
                        }
                    }
                }
            }
            if !self.preview_overlay.is_empty() {
                for &r in &frame_dirty {
                    subtract_preview_rect(&mut self.preview_overlay, r, Some(stamp.frame));
                }
            }
            if let Some(old_scene) = old_scene_snapshot {
                record_scene_diff(
                    canvas,
                    &old_scene,
                    &old_layer_sizes,
                    &self.scene,
                    &self.layers,
                    &mut frame_dirty,
                );
            }
            if self.scene.is_empty() && !self.has_preview_overlay() {
                self.composited.clear();
                self.composited_valid = false;
                self.cache_dirty.clear();
            } else if self.composited_valid {
                for &r in &frame_dirty {
                    push_dirty(&mut self.cache_dirty, canvas, r);
                }
            }
            for &r in &frame_dirty {
                push_dirty(&mut self.pending_dirty, canvas, r);
            }
        }
        // An old slot can still be read by the last command in this frame.
        // Validation already checked every definition and its row budget.
        for &bitmap in tx_masks {
            self.masks.remember(bitmap).expect("validated bitmap");
        }
        self.max_generation = generation;
        self.needs_reset = false;
        self.stamp = stamp;
        self.visible_revision = self.visible_revision.wrapping_add(1);
        Ok(self.stamp)
    }
}

enum OpRef<'a> {
    Shared(&'a Op),
    Mut(&'a mut Op),
}

impl OpRef<'_> {
    #[inline]
    fn as_ref(&self) -> &Op {
        match self {
            OpRef::Shared(op) => op,
            OpRef::Mut(op) => op,
        }
    }
}
