//! High-quality separable image resampler for scaled remote desktop viewing.
//! - Downscaling uses area-integrated Lanczos-2 (`a = 2`) so 1px CAD/EDA wires
//!   and CJK/Latin font strokes never drop scanlines or blur into mush.
//! - Upscaling uses 4-tap Catmull-Rom bicubic (`a = -0.5`) for crisp edges.
//! - Filter weights are precomputed per `(src, dst)` dimension in 14-bit fixed
//!   point (`sum == 16384`) and cached across frames with dirty-rect updates.
use xb_protocol::{Rect, Size};

const FP_SHIFT: i32 = 14;
const FP_ONE: i32 = 1 << FP_SHIFT;
const FP_HALF: i32 = 1 << (FP_SHIFT - 1);

struct FilterTable {
    src_len: usize,
    dst_len: usize,
    /// Starting source index for each destination pixel (`len == dst_len`).
    starts: Vec<usize>,
    /// Number of taps for each destination pixel (`len == dst_len`).
    counts: Vec<u8>,
    /// Offset into `weights` for each destination pixel (`len == dst_len`).
    weight_offsets: Vec<usize>,
    /// Flattened 14-bit signed weights (`sum == FP_ONE` per destination pixel).
    weights: Vec<i16>,
}

fn sinc(x: f64) -> f64 {
    if x.abs() < 1e-8 {
        1.0
    } else {
        let px = std::f64::consts::PI * x;
        px.sin() / px
    }
}

fn lanczos2(x: f64) -> f64 {
    let ax = x.abs();
    if ax >= 2.0 {
        0.0
    } else {
        sinc(ax) * sinc(ax * 0.5)
    }
}

fn catmull_rom(x: f64) -> f64 {
    let ax = x.abs();
    if ax <= 1.0 {
        (1.5 * ax - 2.5) * ax * ax + 1.0
    } else if ax < 2.0 {
        ((-0.5 * ax + 2.5) * ax - 4.0) * ax + 2.0
    } else {
        0.0
    }
}

impl FilterTable {
    fn build(src_len: usize, dst_len: usize) -> Self {
        assert!(src_len > 0 && dst_len > 0);
        let mut starts = Vec::with_capacity(dst_len);
        let mut counts = Vec::with_capacity(dst_len);
        let mut weight_offsets = Vec::with_capacity(dst_len);
        let mut weights = Vec::with_capacity(dst_len * 6);

        if src_len == dst_len {
            for i in 0..dst_len {
                starts.push(i);
                counts.push(1);
                weight_offsets.push(i);
                weights.push(FP_ONE as i16);
            }
            return Self {
                src_len,
                dst_len,
                starts,
                counts,
                weight_offsets,
                weights,
            };
        }

        let ratio = src_len as f64 / dst_len as f64;
        let downscale = dst_len < src_len;
        // Cap filter Stretch at 4x (max 16 taps) so extreme thumbnail sizes remain fast.
        let filter_scale = if downscale { ratio.min(4.0) } else { 1.0 };
        let support = 2.0 * filter_scale;

        let mut raw = Vec::with_capacity(32);
        for dst_i in 0..dst_len {
            let center = (dst_i as f64 + 0.5) * ratio - 0.5;
            let left = (center - support).ceil() as isize;
            let right = (center + support).floor() as isize;
            let max_src = src_len as isize - 1;

            // Accumulate clamped boundary taps into valid [0..src_len) indices.
            let s0 = left.clamp(0, max_src) as usize;
            let s1 = right.clamp(0, max_src) as usize;
            let tap_count = s1 - s0 + 1;
            raw.clear();
            raw.resize(tap_count, 0.0_f64);

            for k in left..=right {
                let d = (k as f64 - center) / filter_scale;
                let w = if downscale {
                    lanczos2(d)
                } else {
                    catmull_rom(d)
                };
                let clamped = k.clamp(0, max_src) as usize;
                raw[clamped - s0] += w;
            }

            let sum: f64 = raw.iter().sum();
            let offset = weights.len();
            let mut int_sum: i32 = 0;
            let mut max_idx = 0;
            let mut max_abs = -1.0_f64;
            for (idx, &w) in raw.iter().enumerate() {
                let norm = if sum.abs() > 1e-9 { w / sum } else { 0.0 };
                if norm.abs() > max_abs {
                    max_abs = norm.abs();
                    max_idx = idx;
                }
                let q = (norm * FP_ONE as f64).round().clamp(-32767.0, 32767.0) as i32;
                int_sum += q;
                weights.push(q as i16);
            }
            // Guarantee exact partition of unity (sum == FP_ONE) to prevent DC drift.
            let diff = FP_ONE - int_sum;
            weights[offset + max_idx] =
                (i32::from(weights[offset + max_idx]) + diff).clamp(-32767, 32767) as i16;

            starts.push(s0);
            counts.push(tap_count as u8);
            weight_offsets.push(offset);
        }

        Self {
            src_len,
            dst_len,
            starts,
            counts,
            weight_offsets,
            weights,
        }
    }
}

#[inline]
fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

#[derive(Default)]
pub struct ScaledSurface {
    x_table: Option<FilterTable>,
    y_table: Option<FilterTable>,
    scratch: Vec<u8>,
    row_acc: Vec<i32>,
    output: Vec<u8>,
    vp: (usize, usize, usize, usize),
    sy_base: usize,
    baseline_epoch: Option<u64>,
    full_stamp: Option<(u64, u64)>,
}

impl ScaledSurface {
    pub fn clear(&mut self) {
        self.x_table = None;
        self.y_table = None;
        self.scratch.clear();
        self.scratch.shrink_to_fit();
        self.row_acc.clear();
        self.row_acc.shrink_to_fit();
        self.output.clear();
        self.output.shrink_to_fit();
        self.vp = (0, 0, 0, 0);
        self.sy_base = 0;
        self.baseline_epoch = None;
        self.full_stamp = None;
    }

    /// Total heap bytes owned by the scaler buffers and filter tables.
    pub fn allocated_bytes(&self) -> usize {
        let table_bytes = |t: &Option<FilterTable>| match t {
            None => 0,
            Some(tbl) => {
                tbl.starts.capacity() * std::mem::size_of::<usize>()
                    + tbl.counts.capacity() * std::mem::size_of::<u8>()
                    + tbl.weight_offsets.capacity() * std::mem::size_of::<usize>()
                    + tbl.weights.capacity() * std::mem::size_of::<i16>()
            }
        };
        table_bytes(&self.x_table)
            + table_bytes(&self.y_table)
            + self.scratch.capacity()
            + self.row_acc.capacity() * std::mem::size_of::<i32>()
            + self.output.capacity()
    }

    /// Return the most recently resampled viewport BGRA buffer.
    pub fn output(&self) -> &[u8] {
        &self.output
    }

    /// Resample `src_bgra` (`src_size.w * src_size.h * 4`) to `(dst_w, dst_h)` top-down BGRA.
    /// Reuses cached pixels when `stamp` is unchanged and updates only `dirty_dst` when supplied.
    pub fn resample(
        &mut self,
        src_size: Size,
        src_bgra: &[u8],
        stamp: (u64, u64),
        dst_w: u32,
        dst_h: u32,
        dirty_dst: Option<&[Rect]>,
    ) -> &[u8] {
        self.resample_viewport(
            src_size, src_bgra, stamp, dst_w, dst_h, 0, 0, dst_w, dst_h, dirty_dst,
        )
    }

    /// Resample only the visible viewport `(vp_x, vp_y, vp_w, vp_h)` within the virtual
    /// scaled canvas `(scaled_w, scaled_h)`. The returned buffer has exact dimensions
    /// `vp_w * vp_h * 4` top-down BGRA.
    #[allow(clippy::too_many_arguments)]
    pub fn resample_viewport(
        &mut self,
        src_size: Size,
        src_bgra: &[u8],
        stamp: (u64, u64),
        scaled_w: u32,
        scaled_h: u32,
        vp_x: u32,
        vp_y: u32,
        vp_w: u32,
        vp_h: u32,
        dirty_dst: Option<&[Rect]>,
    ) -> &[u8] {
        let sw = src_size.w as usize;
        let sh = src_size.h as usize;
        let dw = scaled_w as usize;
        let dh = scaled_h as usize;
        let vx0 = (vp_x as usize).min(dw);
        let vy0 = (vp_y as usize).min(dh);
        let vw = (vp_w as usize).min(dw - vx0);
        let vh = (vp_h as usize).min(dh - vy0);
        if sw == 0
            || sh == 0
            || dw == 0
            || dh == 0
            || vw == 0
            || vh == 0
            || src_bgra.len() < sw * sh * 4
        {
            self.output.clear();
            self.vp = (0, 0, 0, 0);
            self.baseline_epoch = None;
            self.full_stamp = None;
            return &self.output;
        }

        let dims_changed = self
            .x_table
            .as_ref()
            .is_none_or(|t| t.src_len != sw || t.dst_len != dw)
            || self
                .y_table
                .as_ref()
                .is_none_or(|t| t.src_len != sh || t.dst_len != dh);
        let next_vp = (vx0, vy0, vw, vh);
        let vp_changed = self.vp != next_vp;

        if dims_changed {
            self.x_table = Some(FilterTable::build(sw, dw));
            self.y_table = Some(FilterTable::build(sh, dh));
        }

        let xt = self.x_table.as_ref().unwrap();
        let yt = self.y_table.as_ref().unwrap();

        if dims_changed || vp_changed {
            let mut vp_sy0 = sh;
            let mut vp_sy1 = 0usize;
            for dy in vy0..vy0 + vh {
                let st = yt.starts[dy];
                let end = st + usize::from(yt.counts[dy]);
                vp_sy0 = vp_sy0.min(st);
                vp_sy1 = vp_sy1.max(end);
            }
            let vp_sh = vp_sy1.saturating_sub(vp_sy0);
            self.sy_base = vp_sy0;
            self.vp = next_vp;
            self.scratch.resize(vw * vp_sh * 4, 0);
            self.scratch.shrink_to_fit();
            self.row_acc.resize(vw * 3, 0);
            self.row_acc.shrink_to_fit();
            self.output.resize(vw * vh * 4, 0);
            self.output.shrink_to_fit();
            self.baseline_epoch = None;
            self.full_stamp = None;
        }

        let need_full = self.baseline_epoch != Some(stamp.0) || dirty_dst.is_none();
        let full = [Rect {
            x: vx0 as i32,
            y: vy0 as i32,
            size: Size {
                w: vw as u32,
                h: vh as u32,
            },
        }];
        let regions: &[Rect] = if need_full {
            if self.full_stamp == Some(stamp) {
                return &self.output;
            }
            &full
        } else {
            let rects = dirty_dst.unwrap_or(&[]);
            if rects.is_empty() {
                return &self.output;
            }
            rects
        };

        let vx1 = vx0 + vw;
        let vy1 = vy0 + vh;
        let src_stride = sw * 4;
        let scratch_stride = vw * 4;
        let out_stride = vw * 4;
        let sy_base = self.sy_base;

        for r in regions {
            let x0 = (r.x.max(0) as usize).max(vx0);
            let y0 = (r.y.max(0) as usize).max(vy0);
            let x1 = (r.x.saturating_add(r.size.w as i32)).clamp(0, dw as i32) as usize;
            let y1 = (r.y.saturating_add(r.size.h as i32)).clamp(0, dh as i32) as usize;
            let x1 = x1.min(vx1);
            let y1 = y1.min(vy1);
            if x0 >= x1 || y0 >= y1 {
                continue;
            }

            // Determine exact source scanlines needed by vertical filter for [y0..y1).
            let mut sy0 = sh;
            let mut sy1 = 0usize;
            for dy in y0..y1 {
                let st = yt.starts[dy];
                let end = st + usize::from(yt.counts[dy]);
                sy0 = sy0.min(st);
                sy1 = sy1.max(end);
            }
            if sy0 >= sy1 {
                continue;
            }

            // Pass 1: horizontal resample for source rows [sy0..sy1) and dest cols [x0..x1).
            for sy in sy0..sy1 {
                let srow = &src_bgra[sy * src_stride..(sy + 1) * src_stride];
                let mrow = &mut self.scratch
                    [(sy - sy_base) * scratch_stride..(sy - sy_base + 1) * scratch_stride];
                for dx in x0..x1 {
                    let s_start = xt.starts[dx];
                    let taps = usize::from(xt.counts[dx]);
                    let w_off = xt.weight_offsets[dx];
                    let ws = &xt.weights[w_off..w_off + taps];
                    let mut b_acc = FP_HALF;
                    let mut g_acc = FP_HALF;
                    let mut r_acc = FP_HALF;
                    for (k, &w_i16) in ws.iter().enumerate() {
                        let w = i32::from(w_i16);
                        let p = &srow[(s_start + k) * 4..(s_start + k) * 4 + 3];
                        b_acc += i32::from(p[0]) * w;
                        g_acc += i32::from(p[1]) * w;
                        r_acc += i32::from(p[2]) * w;
                    }
                    let out = &mut mrow[(dx - vx0) * 4..(dx - vx0) * 4 + 4];
                    out[0] = clamp_u8(b_acc >> FP_SHIFT);
                    out[1] = clamp_u8(g_acc >> FP_SHIFT);
                    out[2] = clamp_u8(r_acc >> FP_SHIFT);
                    out[3] = 255;
                }
            }

            // Pass 2: vertical resample in row-major cache/SIMD-friendly `for tap { for dx }` order.
            let lx0 = x0 - vx0;
            let row_len = x1 - x0;
            let acc_slice = &mut self.row_acc[..row_len * 3];
            for dy in y0..y1 {
                let s_start = yt.starts[dy];
                let taps = usize::from(yt.counts[dy]);
                let w_off = yt.weight_offsets[dy];
                let ws = &yt.weights[w_off..w_off + taps];
                acc_slice.fill(FP_HALF);
                for (k, &w_i16) in ws.iter().enumerate() {
                    let w = i32::from(w_i16);
                    let row_start = (s_start + k - sy_base) * scratch_stride + lx0 * 4;
                    let srow = &self.scratch[row_start..row_start + row_len * 4];
                    for i in 0..row_len {
                        let p = &srow[i * 4..i * 4 + 3];
                        let acc = &mut acc_slice[i * 3..i * 3 + 3];
                        acc[0] += i32::from(p[0]) * w;
                        acc[1] += i32::from(p[1]) * w;
                        acc[2] += i32::from(p[2]) * w;
                    }
                }
                let drow = &mut self.output[(dy - vy0) * out_stride + lx0 * 4
                    ..(dy - vy0) * out_stride + (lx0 + row_len) * 4];
                for i in 0..row_len {
                    let acc = &acc_slice[i * 3..i * 3 + 3];
                    let out = &mut drow[i * 4..i * 4 + 4];
                    out[0] = clamp_u8(acc[0] >> FP_SHIFT);
                    out[1] = clamp_u8(acc[1] >> FP_SHIFT);
                    out[2] = clamp_u8(acc[2] >> FP_SHIFT);
                    out[3] = 255;
                }
            }
        }

        self.baseline_epoch = Some(stamp.0);
        self.full_stamp = need_full.then_some(stamp);
        &self.output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solid_colors_remain_exact_across_downscale_and_upscale() {
        let src_sz = Size { w: 192, h: 108 };
        let mut src = vec![0u8; (src_sz.w * src_sz.h * 4) as usize];
        for px in src.as_chunks_mut::<4>().0 {
            *px = [37, 142, 219, 255];
        }
        let mut scaler = ScaledSurface::default();
        for (dw, dh) in [(137, 77), (96, 54), (241, 135), (384, 216)] {
            let out = scaler.resample(src_sz, &src, (1, 1), dw, dh, None);
            assert_eq!(out.len(), (dw * dh * 4) as usize);
            for px in out.as_chunks::<4>().0 {
                assert!(
                    (i32::from(px[0]) - 37).abs() <= 1
                        && (i32::from(px[1]) - 142).abs() <= 1
                        && (i32::from(px[2]) - 219).abs() <= 1
                        && px[3] == 255,
                    "unexpected pixel {px:?} at {dw}x{dh}"
                );
            }
        }
    }

    #[test]
    fn thin_1px_cad_lines_never_disappear_when_downscaled() {
        let src_sz = Size { w: 320, h: 180 };
        let mut src = vec![0u8; (src_sz.w * src_sz.h * 4) as usize];
        // Draw 1px horizontal wire at y = 53 and 1px vertical wire at x = 117.
        for x in 0..320usize {
            let i = (53 * 320 + x) * 4;
            src[i..i + 4].copy_from_slice(&[0, 255, 0, 255]);
        }
        for y in 0..180usize {
            let i = (y * 320 + 117) * 4;
            src[i..i + 4].copy_from_slice(&[0, 255, 0, 255]);
        }
        let mut scaler = ScaledSurface::default();
        let (dw, dh) = (211u32, 119u32);
        let out = scaler.resample(src_sz, &src, (1, 2), dw, dh, None);
        // Every column must see the horizontal wire and every row must see the vertical wire!
        for dx in 0..dw as usize {
            let max_g = (0..dh as usize)
                .map(|dy| out[(dy * dw as usize + dx) * 4 + 1])
                .max()
                .unwrap();
            assert!(max_g >= 80, "1px horizontal wire vanished at col {dx}");
        }
        for dy in 0..dh as usize {
            let max_g = (0..dw as usize)
                .map(|dx| out[(dy * dw as usize + dx) * 4 + 1])
                .max()
                .unwrap();
            assert!(max_g >= 80, "1px vertical wire vanished at row {dy}");
        }
    }

    #[test]
    fn dirty_rect_incremental_matches_full_resample() {
        let src_sz = Size { w: 160, h: 120 };
        let mut src = vec![20u8; (src_sz.w * src_sz.h * 4) as usize];
        let mut inc = ScaledSurface::default();
        let _ = inc.resample(src_sz, &src, (1, 1), 110, 83, None);

        // Mutate a 20x16 patch in source at (40..60, 30..46)
        for y in 30..46usize {
            for x in 40..60usize {
                let i = (y * 160 + x) * 4;
                src[i..i + 4].copy_from_slice(&[240, 180, 90, 255]);
            }
        }
        let dirty = [Rect {
            x: 20,
            y: 15,
            size: Size { w: 35, h: 28 },
        }];
        let inc_out = inc
            .resample(src_sz, &src, (1, 2), 110, 83, Some(&dirty))
            .to_vec();

        let mut full = ScaledSurface::default();
        let full_out = full.resample(src_sz, &src, (1, 2), 110, 83, None);
        assert_eq!(inc_out, full_out);
    }

    #[test]
    fn resample_viewport_matches_cropped_full_resample_pixel_for_pixel() {
        let src_sz = Size { w: 180, h: 120 };
        let mut src = vec![0u8; (src_sz.w * src_sz.h * 4) as usize];
        for y in 0..src_sz.h as usize {
            for x in 0..src_sz.w as usize {
                let i = (y * src_sz.w as usize + x) * 4;
                src[i] = ((x * 7 + y * 3) & 0xff) as u8;
                src[i + 1] = ((x * 2 + y * 11) & 0xff) as u8;
                src[i + 2] = ((x * 13 + y * 5) & 0xff) as u8;
                src[i + 3] = 255;
            }
        }
        let (sw, sh) = (360u32, 240u32);
        let mut full = ScaledSurface::default();
        let full_out = full.resample(src_sz, &src, (1, 1), sw, sh, None).to_vec();

        let (vx, vy, vw, vh) = (73u32, 41u32, 137u32, 89u32);
        let mut clipped = ScaledSurface::default();
        let vp_out = clipped
            .resample_viewport(src_sz, &src, (1, 1), sw, sh, vx, vy, vw, vh, None)
            .to_vec();
        assert_eq!(vp_out.len(), (vw * vh * 4) as usize);

        for row in 0..vh as usize {
            let full_start = ((vy as usize + row) * sw as usize + vx as usize) * 4;
            let full_row = &full_out[full_start..full_start + vw as usize * 4];
            let vp_start = row * vw as usize * 4;
            let vp_row = &vp_out[vp_start..vp_start + vw as usize * 4];
            assert_eq!(vp_row, full_row, "row {row} mismatch");
        }

        // Verify incremental dirty-rect update inside viewport also matches full crop.
        for y in 25..45usize {
            for x in 45..80usize {
                let i = (y * src_sz.w as usize + x) * 4;
                src[i..i + 4].copy_from_slice(&[10, 220, 180, 255]);
            }
        }
        let dirty = [Rect {
            x: 80,
            y: 45,
            size: Size { w: 90, h: 60 },
        }];
        let vp_inc = clipped
            .resample_viewport(src_sz, &src, (1, 2), sw, sh, vx, vy, vw, vh, Some(&dirty))
            .to_vec();
        let full_after = full.resample(src_sz, &src, (1, 2), sw, sh, None);
        for row in 0..vh as usize {
            let full_start = ((vy as usize + row) * sw as usize + vx as usize) * 4;
            let full_row = &full_after[full_start..full_start + vw as usize * 4];
            let vp_start = row * vw as usize * 4;
            assert_eq!(&vp_inc[vp_start..vp_start + vw as usize * 4], full_row);
        }

        clipped.clear();
        assert_eq!(clipped.allocated_bytes(), 0);
    }

    #[test]
    fn resample_viewport_7680x2160_at_200pct_stays_under_20_mib() {
        let src_sz = Size { w: 7680, h: 2160 };
        let src = vec![42u8; (src_sz.w * src_sz.h * 4) as usize];
        let mut scaler = ScaledSurface::default();
        let out = scaler.resample_viewport(
            src_sz,
            &src,
            (1, 1),
            15360,
            4320,
            3200,
            1400,
            1920,
            1080,
            None,
        );
        assert_eq!(out.len(), 1920 * 1080 * 4);
        let bytes = scaler.allocated_bytes();
        assert!(
            bytes < 20 * 1024 * 1024,
            "expected < 20 MiB allocated, got {bytes} bytes"
        );
        scaler.clear();
        assert_eq!(scaler.allocated_bytes(), 0);
    }

    #[test]
    fn same_stamp_late_dirty_rects_never_leave_left_edge_ghost_strip() {
        let src_sz = Size { w: 192, h: 108 };
        let (dw, dh) = (144u32, 81u32);
        let bg = [18u8, 28, 42, 255];
        let win = [235u8, 235, 240, 255];
        let paint_window = |buf: &mut [u8], x0: usize, x1: usize| {
            for px in buf.as_chunks_mut::<4>().0 {
                *px = bg;
            }
            for y in 20..80usize {
                for x in x0..x1 {
                    let i = (y * src_sz.w as usize + x) * 4;
                    buf[i..i + 4].copy_from_slice(&win);
                }
            }
        };

        let mut src = vec![0u8; (src_sz.w * src_sz.h * 4) as usize];
        let mut inc = ScaledSurface::default();
        paint_window(&mut src, 20, 100);
        let _ = inc.resample(src_sz, &src, (1, 10), dw, dh, None);

        // Frame 11 moves the window right to x=36..116, restoring x=20..36 to bg.
        // An early WM_PAINT observes stamp (1, 11) with empty dirty rects first.
        paint_window(&mut src, 36, 116);
        let _ = inc.resample(src_sz, &src, (1, 11), dw, dh, Some(&[]));
        // Then FRAME_READY delivers the actual dirty rect for (1, 11).
        let _ = inc.resample(
            src_sz,
            &src,
            (1, 11),
            dw,
            dh,
            Some(&[Rect {
                x: 12,
                y: 12,
                size: Size { w: 96, h: 56 },
            }]),
        );

        // Frame 12 moves further right to x=52..132; its damage only covers x=36..132.
        paint_window(&mut src, 52, 132);
        let got = inc
            .resample(
                src_sz,
                &src,
                (1, 12),
                dw,
                dh,
                Some(&[Rect {
                    x: 24,
                    y: 12,
                    size: Size { w: 84, h: 56 },
                }]),
            )
            .to_vec();

        let mut full = ScaledSurface::default();
        let expected = full.resample(src_sz, &src, (1, 12), dw, dh, None);
        assert_eq!(got, expected);
    }

    #[test]
    fn same_stamp_overflow_to_none_forces_full_resample() {
        let src_sz = Size { w: 160, h: 120 };
        let mut src = vec![20u8; (src_sz.w * src_sz.h * 4) as usize];
        let mut inc = ScaledSurface::default();
        let _ = inc.resample(src_sz, &src, (1, 1), 110, 83, None);

        for y in 20..60usize {
            for x in 30..90usize {
                let i = (y * 160 + x) * 4;
                src[i..i + 4].copy_from_slice(&[220, 90, 60, 255]);
            }
        }
        let _ = inc.resample(src_sz, &src, (1, 2), 110, 83, Some(&[]));
        let got = inc.resample(src_sz, &src, (1, 2), 110, 83, None).to_vec();

        let mut full = ScaledSurface::default();
        let expected = full.resample(src_sz, &src, (1, 2), 110, 83, None);
        assert_eq!(got, expected);
    }
}
