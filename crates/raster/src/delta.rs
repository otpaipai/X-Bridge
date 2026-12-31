//! Optional sender-side shadow. No tile history, approximate comparison or
//! extra dependency on the wire. A dropped connection drops the whole shadow.
use super::{Desktop, PatchTarget, Surface};
use xb_protocol::*;
mod motion;

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeltaStats {
    pub inspected: usize,
    pub omitted: usize,
    pub unchanged: usize,
    pub fragments: usize,
    pub searches: usize,
    pub candidates: usize,
    pub translated: usize,
    /// Existing layer handles repositioned by the scene planner.
    pub scene_moves: usize,
    /// Only populated for a single, unambiguous placement change.
    pub moved_layer: Option<Handle>,
    pub predicted: usize,
}

#[derive(Clone, Copy)]
struct Band {
    left: usize,
    right: usize,
    top: usize,
    bottom: usize,
}

enum Plan {
    Areas(Vec<Blit>, Vec<Band>),
    Sparse(Scroll),
    Trimmed(Rect, Vec<Blit>, Vec<u8>, Vec<Band>),
}

#[inline]
fn eq_u8_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

#[inline]
fn eq_u8_16(a: &[u8; 16], b: &[u8; 16]) -> bool {
    let mut diff = 0u8;
    for i in 0..16 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

#[inline]
fn blocks_equal(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let (ac32, ar32) = a.as_chunks::<32>();
    let (bc32, br32) = b.as_chunks::<32>();
    for (x, y) in ac32.iter().zip(bc32) {
        if !eq_u8_32(x, y) {
            return false;
        }
    }
    let (ac16, ar16) = ar32.as_chunks::<16>();
    let (bc16, br16) = br32.as_chunks::<16>();
    for (x, y) in ac16.iter().zip(bc16) {
        if !eq_u8_16(x, y) {
            return false;
        }
    }
    ar16 == br16
}

fn plan(surface: &Surface, rect: Rect, pixels: &[u8], budget: usize) -> Option<Vec<Band>> {
    let stride = rect.size.w as usize * 4;
    let start = surface.at(rect.x, rect.y);
    let mut bands: Vec<Band> = Vec::new();
    let mut area = 0usize;
    for (y, row) in pixels.chunks_exact(stride).enumerate() {
        let first = start + surface.stride() * y;
        let old = &surface.data[first..first + stride];
        // Single-pass 16-pixel (64-byte) block scan using branchless [u8; 32]
        // comparisons avoids reading changed rows twice and auto-vectorizes cleanly.
        let (old64, old_rem) = old.as_chunks::<64>();
        let (row64, row_rem) = row.as_chunks::<64>();
        let total_blocks = old64.len() + usize::from(!old_rem.is_empty());
        let first_idx = if let Some(i) = old64.iter().zip(row64).position(|(a, b)| {
            let (a0, a1) = a.split_at(32);
            let (b0, b1) = b.split_at(32);
            !eq_u8_32(a0.try_into().unwrap(), b0.try_into().unwrap())
                || !eq_u8_32(a1.try_into().unwrap(), b1.try_into().unwrap())
        }) {
            i
        } else if !old_rem.is_empty() && !blocks_equal(old_rem, row_rem) {
            old64.len()
        } else {
            continue;
        };
        let left = 64 * first_idx;
        let last_idx = ((first_idx + 1)..total_blocks)
            .rev()
            .find(|&i| {
                if i < old64.len() {
                    let (a0, a1) = old64[i].split_at(32);
                    let (b0, b1) = row64[i].split_at(32);
                    !eq_u8_32(a0.try_into().unwrap(), b0.try_into().unwrap())
                        || !eq_u8_32(a1.try_into().unwrap(), b1.try_into().unwrap())
                } else {
                    !blocks_equal(old_rem, row_rem)
                }
            })
            .unwrap_or(first_idx);
        let right = ((last_idx + 1) * 64).min(stride);
        area += right - left;
        // A tiny reduction can destroy LZ4's cross-row repetition (grid
        // scroll case). Require at least one quarter of the patch to go.
        if area > pixels.len() - pixels.len() / 4 {
            return None;
        }
        if let Some(prev) = bands.last_mut()
            && prev.left == left
            && prev.right == right
            && prev.bottom == y
        {
            prev.bottom += 1;
        } else if bands.len() < budget.min(64) {
            bands.push(Band {
                left,
                right,
                top: y,
                bottom: y + 1,
            });
        } else {
            return None;
        }
    }
    // The on-wire patch header is 28 bytes. Avoid spending allocations on
    // a handful of pixels, or letting fragmented output grow the raw frame.
    if !bands.is_empty() && area + 28 * (bands.len() - 1) + 64 > pixels.len() {
        return None;
    }
    Some(bands)
}

fn crop(rect: Rect, pixels: &[u8], band: Band) -> Op {
    let stride = 4 * rect.size.w as usize;
    let width = band.right - band.left;
    let height = band.bottom - band.top;
    let mut bgra = Vec::with_capacity(width * height);
    for y in band.top..band.bottom {
        bgra.extend_from_slice(&pixels[y * stride + band.left..y * stride + band.right]);
    }
    Op::Patch {
        dst: ROOT,
        rect: Rect {
            x: rect.x + (band.left / 4) as i32,
            y: rect.y + band.top as i32,
            size: Size {
                w: (width / 4) as u32,
                h: height as u32,
            },
        },
        bgra,
    }
}

const MAX_SHIFTS: usize = 4;

fn push_shift(shifts: &mut Vec<(i32, i32)>, shift: (i32, i32)) {
    if shifts.len() < MAX_SHIFTS && shift != (0, 0) && !shifts.contains(&shift) {
        shifts.push(shift);
    }
}

fn initial_shifts(
    ops: &[Op],
    size: Size,
    window: Option<(i32, i32)>,
    previous: Option<(i32, i32)>,
) -> Vec<(i32, i32)> {
    let mut shifts = Vec::new();
    if let Some((dx, dy)) = window
        && dx.unsigned_abs() < size.w
        && dy.unsigned_abs() < size.h
    {
        push_shift(&mut shifts, (dx, dy));
    }
    for op in ops {
        if let Op::Copy {
            src: ROOT,
            dst: ROOT,
            rects,
        } = op
        {
            for b in rects {
                if let (Some(dx), Some(dy)) = (b.sx.checked_sub(b.to.x), b.sy.checked_sub(b.to.y)) {
                    push_shift(&mut shifts, (dx, dy));
                    if shifts.len() == MAX_SHIFTS {
                        return shifts;
                    }
                }
            }
        }
    }
    if let Some(shift) = previous {
        push_shift(&mut shifts, shift);
    }
    shifts
}

impl Desktop {
    /// Apply the authoritative input and reduce root patches to a sequence
    /// with the same result. Call only for the active attachment. The peer
    /// must apply dependencies in order. On rejection discard the chain
    /// and rebuild both sides from a complete image.
    /// If all operations disappear, send Idle and reuse this frame number.
    pub fn compact(&mut self, f: &mut Frame) -> Result<DeltaStats> {
        self.reduce(f, false, None, false, None)
    }

    /// As for compact, with optional lossless translation of root patches.
    /// Each copy group reads from one pre-patch state. Its destinations and
    /// all emitted patches are disjoint and stay within the original patch.
    pub fn compact_motion(&mut self, f: &mut Frame) -> Result<DeltaStats> {
        self.compact_motion_with_hint(f, None)
    }

    /// As for compact_motion, with an optional source-minus-destination
    /// proposal from the local window tree. Never used to authorize a copy.
    pub fn compact_motion_with_hint(
        &mut self,
        f: &mut Frame,
        shift: Option<(i32, i32)>,
    ) -> Result<DeltaStats> {
        self.reduce(f, true, shift, false, None)
    }

    /// Enable layer-local translations only for viewers that advertised
    /// FEAT_LAYER_COPY. The authoritative replica always sees literal updates.
    pub fn compact_motion_with_layers(
        &mut self,
        f: &mut Frame,
        shift: Option<(i32, i32)>,
        layer_copy: bool,
    ) -> Result<DeltaStats> {
        self.reduce(f, true, shift, layer_copy, None)
    }

    /// Same as [`compact_motion_with_layers`], returning replaced large pixel
    /// buffers (`>= 64 KiB`) in `recycled` so callers can pool them.
    pub fn compact_motion_with_layers_into(
        &mut self,
        f: &mut Frame,
        shift: Option<(i32, i32)>,
        layer_copy: bool,
        recycled: &mut Vec<Vec<u8>>,
    ) -> Result<DeltaStats> {
        self.reduce(f, true, shift, layer_copy, Some(recycled))
    }

    fn reduce(
        &mut self,
        f: &mut Frame,
        translate: bool,
        shift: Option<(i32, i32)>,
        layer_copy: bool,
        mut recycled: Option<&mut Vec<Vec<u8>>>,
    ) -> Result<DeltaStats> {
        let mut stats = DeltaStats::default();
        let previous = self.stamp;
        let mut available = MAX_OPS;
        for op in &f.ops {
            let cost = match op {
                Op::Copy { rects, .. } => rects.len(),
                _ => 1,
            };
            available = available.saturating_sub(cost);
        }
        let mut replacements: Vec<(usize, Vec<Op>)> = vec![];
        let base = f.base;
        let frame_size = f.size;
        let previous_shift = self.last_shift;
        let mut verified_shift: Option<(i32, i32)> = None;
        let mut remaining_2d_steps = motion::BUDGET_2D_STEPS;
        let kept_bytes = |bands: &[Band]| -> usize {
            bands
                .iter()
                .map(|b| (b.bottom - b.top) * (b.right - b.left))
                .sum()
        };
        let mut record_shift = |shifts: &mut Vec<(i32, i32)>, p: &Plan| {
            let shift = match p {
                Plan::Areas(blits, _) | Plan::Trimmed(_, blits, _, _) => {
                    blits.first().map(|b| (b.sx - b.to.x, b.sy - b.to.y))
                }
                Plan::Sparse(scroll) => Some(scroll.offset()),
            };
            if let Some(s) = shift
                && s != (0, 0)
            {
                verified_shift = Some(s);
                push_shift(shifts, s);
            }
        };
        self.apply_observing_mut(
            f,
            |validated| {
                if translate && base != 0 {
                    initial_shifts(&validated.ops, frame_size, shift, previous_shift)
                } else {
                    Vec::new()
                }
            },
            |frame_shifts, pos, target, rect, bgra| {
                let surface = match target {
                    PatchTarget::Root(s) => s,
                    PatchTarget::Layer(_) if !layer_copy || base == 0 => return false,
                    PatchTarget::Layer(layer) => {
                        stats.inspected += bgra.len() / 4;
                        if let Some(Plan::Areas(blits, bands)) = motion::layer_plan(
                            layer,
                            rect,
                            bgra,
                            available + 1,
                            &mut stats,
                            previous_shift,
                            &mut remaining_2d_steps,
                        ) {
                            let parts = blits.len() + bands.len();
                            stats.omitted += (bgra.len() - kept_bytes(&bands)) / 4;
                            stats.fragments += parts;
                            available = available + 1 - parts;
                            let layer_handle = layer.info.handle;
                            let plan = Plan::Areas(blits, bands);
                            record_shift(frame_shifts, &plan);
                            let Plan::Areas(blits, bands) = plan else {
                                unreachable!()
                            };
                            let mut out_ops = Vec::with_capacity(blits.len() + bands.len());
                            out_ops.extend(blits.into_iter().map(|blit| Op::CopyLayer {
                                layer: layer_handle,
                                blit,
                            }));
                            for band in bands {
                                let Op::Patch { rect, bgra, .. } = crop(rect, bgra, band) else {
                                    unreachable!()
                                };
                                out_ops.push(Op::UpdateLayer {
                                    layer: layer_handle,
                                    rect,
                                    data: bgra,
                                });
                            }
                            replacements.push((pos, out_ops));
                            return true;
                        }
                        return false;
                    }
                };
                stats.inspected += bgra.len() / 4;
                let budget = available + 1;
                let replacement = if let Some(bands) = plan(surface, rect, bgra, budget) {
                    let raw_kept = kept_bytes(&bands);
                    if translate
                        && bands.len() == 1
                        && let Op::Patch {
                            rect: sub_rect,
                            bgra: sub_bgra,
                            ..
                        } = crop(rect, bgra, bands[0])
                    {
                        let mut inner = None;
                        for &(dx, dy) in frame_shifts.iter() {
                            let saved_translated = stats.translated;
                            if let Some((blits, sub_bands)) = motion::reuse_hint(
                                surface, sub_rect, &sub_bgra, dx, dy, budget, &mut stats,
                            ) {
                                if kept_bytes(&sub_bands) < raw_kept {
                                    inner = Some(Plan::Areas(blits, sub_bands));
                                    break;
                                }
                                stats.translated = saved_translated;
                            }
                        }
                        match inner.or_else(|| {
                            motion::plan(
                                surface,
                                sub_rect,
                                &sub_bgra,
                                budget,
                                &mut stats,
                                &mut remaining_2d_steps,
                            )
                        }) {
                            Some(Plan::Areas(copies, sub_bands)) => {
                                Plan::Trimmed(sub_rect, copies, sub_bgra, sub_bands)
                            }
                            Some(Plan::Sparse(patch)) => Plan::Sparse(patch),
                            Some(Plan::Trimmed(..)) => unreachable!(),
                            None => Plan::Areas(Vec::new(), bands),
                        }
                    } else {
                        let mut chosen = None;
                        if translate && raw_kept >= 4_096 {
                            for &(dx, dy) in frame_shifts.iter() {
                                let saved_translated = stats.translated;
                                if let Some((blits, new_bands)) = motion::reuse_hint(
                                    surface, rect, bgra, dx, dy, budget, &mut stats,
                                ) {
                                    if kept_bytes(&new_bands) < raw_kept {
                                        chosen = Some(Plan::Areas(blits, new_bands));
                                        break;
                                    }
                                    stats.translated = saved_translated;
                                }
                            }
                        }
                        if translate
                            && chosen.is_none()
                            && bands.len() >= 2
                            && raw_kept >= 16_384 * 4
                        {
                            // Keep ordinary row reduction if the proposed move
                            // leaves at least as many literal pixels to send.
                            let saved = stats.translated;
                            chosen = motion::plan_omitting(
                                surface,
                                rect,
                                bgra,
                                budget,
                                &mut stats,
                                &mut remaining_2d_steps,
                            )
                            .filter(|p| match p {
                                Plan::Areas(_, rest) => kept_bytes(rest) < raw_kept,
                                Plan::Sparse(scroll) => {
                                    bgra.len() - scroll.inherited() * 4 < raw_kept
                                }
                                Plan::Trimmed(..) => unreachable!(),
                            });
                            if chosen.is_none() {
                                stats.translated = saved;
                            }
                        }
                        chosen.unwrap_or_else(|| Plan::Areas(Vec::new(), bands))
                    }
                } else if translate {
                    let mut chosen = None;
                    for &(dx, dy) in frame_shifts.iter() {
                        if let Some((blits, bands)) =
                            motion::reuse_hint(surface, rect, bgra, dx, dy, budget, &mut stats)
                        {
                            chosen = Some(Plan::Areas(blits, bands));
                            break;
                        }
                    }
                    let Some(parts) = chosen.or_else(|| {
                        motion::plan(
                            surface,
                            rect,
                            bgra,
                            budget,
                            &mut stats,
                            &mut remaining_2d_steps,
                        )
                    }) else {
                        return false;
                    };
                    parts
                } else {
                    return false;
                };
                record_shift(frame_shifts, &replacement);
                let parts = match &replacement {
                    Plan::Areas(copies, bands) | Plan::Trimmed(_, copies, _, bands) => {
                        stats.omitted += (bgra.len() - kept_bytes(bands)) / 4;
                        copies.len() + bands.len()
                    }
                    Plan::Sparse(patch) => {
                        stats.predicted += patch.inherited();
                        stats.translated += patch.inherited();
                        stats.omitted += patch.inherited();
                        1
                    }
                };
                stats.unchanged += usize::from(parts == 0);
                stats.fragments += parts;
                available = budget - parts;
                let out_ops = match replacement {
                    Plan::Sparse(patch) => vec![Op::Scroll(patch)],
                    Plan::Trimmed(sub_rect, copies, sub_bgra, bands) => {
                        let mut v =
                            Vec::with_capacity(usize::from(!copies.is_empty()) + bands.len());
                        if !copies.is_empty() {
                            v.push(Op::Copy {
                                src: ROOT,
                                dst: ROOT,
                                rects: copies,
                            });
                        }
                        v.extend(
                            bands
                                .into_iter()
                                .map(|band| crop(sub_rect, &sub_bgra, band)),
                        );
                        v
                    }
                    Plan::Areas(copies, bands) => {
                        let mut v =
                            Vec::with_capacity(usize::from(!copies.is_empty()) + bands.len());
                        if !copies.is_empty() {
                            v.push(Op::Copy {
                                src: ROOT,
                                dst: ROOT,
                                rects: copies,
                            });
                        }
                        v.extend(bands.into_iter().map(|band| crop(rect, bgra, band)));
                        v
                    }
                };
                replacements.push((pos, out_ops));
                true
            },
        )?;
        if !replacements.is_empty() {
            let ops = std::mem::take(&mut f.ops);
            f.ops.reserve(ops.len());
            let mut plans = replacements.into_iter().peekable();
            for (index, op) in ops.into_iter().enumerate() {
                if plans.peek().is_some_and(|(i, ..)| *i == index) {
                    let (_, out_ops) = plans.next().unwrap();
                    match op {
                        Op::UpdateLayer { data, .. } if data.capacity() >= 64 * 1024 => {
                            if let Some(out) = recycled.as_deref_mut() {
                                out.push(data);
                            }
                        }
                        Op::Patch { bgra, .. } if bgra.capacity() >= 64 * 1024 => {
                            if let Some(out) = recycled.as_deref_mut() {
                                out.push(bgra);
                            }
                        }
                        _ => {}
                    }
                    f.ops.extend(out_ops);
                } else {
                    f.ops.push(op);
                }
            }
        }
        if f.base == 0 {
            self.last_shift = None;
        } else if translate && stats.inspected > 0 {
            self.last_shift = verified_shift;
        }
        if f.ops.is_empty() {
            self.stamp = previous;
        }
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_window_pixels(w: u32, h: u32) -> Vec<u8> {
        let mut out = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let bar: u8 = if (y / 16) % 2 == 0 { 40 } else { 200 };
                let tick: u8 = if (x % 19) == 0 || (y % 23) == 0 {
                    180
                } else {
                    0
                };
                out[i] = ((x * 3 + y * 5) & 0xff) as u8;
                out[i + 1] = bar.wrapping_add(tick);
                out[i + 2] = (((x * 7) ^ (y * 11)) & 0xff) as u8;
                out[i + 3] = 255;
            }
        }
        out
    }

    fn blit_patch(buf: &mut [u8], size: Size, rect: Rect, src: &[u8]) {
        let stride = size.w as usize * 4;
        let rw = rect.size.w as usize * 4;
        for y in 0..rect.size.h as usize {
            let d = (rect.y as usize + y) * stride + rect.x as usize * 4;
            let s = y * rw;
            buf[d..d + rw].copy_from_slice(&src[s..s + rw]);
        }
    }

    fn fill_bg(buf: &mut [u8], size: Size, rgb: [u8; 4]) {
        for px in buf.as_chunks_mut::<4>().0 {
            *px = rgb;
        }
        let _ = size;
    }

    fn crop_rect(buf: &[u8], size: Size, rect: Rect) -> Vec<u8> {
        let stride = size.w as usize * 4;
        let rw = rect.size.w as usize * 4;
        let mut out = Vec::with_capacity(rw * rect.size.h as usize);
        for y in 0..rect.size.h as usize {
            let s = (rect.y as usize + y) * stride + rect.x as usize * 4;
            out.extend_from_slice(&buf[s..s + rw]);
        }
        out
    }

    #[test]
    fn preceding_root_copy_seeds_composite_patch_shift_without_2d_search() {
        let size = Size { w: 640, h: 480 };
        let bg = [18u8, 24, 34, 255];
        let win = Rect {
            x: 80,
            y: 80,
            size: Size { w: 240, h: 160 },
        };
        let win_px = test_window_pixels(win.size.w, win.size.h);
        let title_old = Rect {
            x: 80,
            y: 56,
            size: Size { w: 240, h: 24 },
        };
        let title_px = test_window_pixels(title_old.size.w, title_old.size.h);

        let mut base = vec![0u8; size.pixels().unwrap() * 4];
        fill_bg(&mut base, size, bg);
        blit_patch(&mut base, size, title_old, &title_px);
        blit_patch(&mut base, size, win, &win_px);

        let mut sender = Desktop::new(1).unwrap();
        let mut receiver = Desktop::new(1).unwrap();
        let f1 = Frame {
            size,
            stamp: Stamp { epoch: 1, frame: 1 },
            base: 0,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: base.clone(),
            }],
        };
        sender.compact_motion(&mut f1.clone()).unwrap();
        receiver.apply(&f1).unwrap();

        let (mx, my) = (24, 12);
        let title_new = Rect {
            x: title_old.x + mx,
            y: title_old.y + my,
            size: title_old.size,
        };
        let win_new = Rect {
            x: win.x + mx,
            y: win.y + my,
            size: win.size,
        };
        let mut f2 = Frame {
            size,
            stamp: Stamp { epoch: 1, frame: 2 },
            base: 1,
            ops: vec![
                Op::Copy {
                    src: ROOT,
                    dst: ROOT,
                    rects: vec![Blit {
                        sx: title_old.x,
                        sy: title_old.y,
                        to: title_new,
                    }],
                },
                Op::Patch {
                    dst: ROOT,
                    rect: win_new,
                    bgra: win_px.clone(),
                },
            ],
        };
        let mut oracle = receiver.clone();
        oracle.apply(&f2).unwrap();
        let stats = sender.compact_motion(&mut f2).unwrap();
        receiver.apply(&f2).unwrap();
        assert_eq!(receiver.image(), oracle.image());
        assert_eq!(
            stats.searches, 0,
            "expected zero 2D search when root CopyWindow seeds shift: {stats:?}"
        );
        assert!(stats.translated > 0, "expected reuse from hint: {stats:?}");
    }

    #[test]
    fn cross_frame_shift_hint_reuses_steady_csd_drag_without_2d_search() {
        let size = Size { w: 640, h: 480 };
        let bg = [20u8, 28, 40, 255];
        let w = 240u32;
        let h = 160u32;
        let win_px = test_window_pixels(w, h);
        let (dx, dy) = (18i32, 10i32);

        let mut sender = Desktop::new(1).unwrap();
        let mut receiver = Desktop::new(1).unwrap();
        let mut img0 = vec![0u8; size.pixels().unwrap() * 4];
        fill_bg(&mut img0, size, bg);
        blit_patch(
            &mut img0,
            size,
            Rect {
                x: 60,
                y: 60,
                size: Size { w, h },
            },
            &win_px,
        );
        let f1 = Frame {
            size,
            stamp: Stamp { epoch: 1, frame: 1 },
            base: 0,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: img0.clone(),
            }],
        };
        sender.compact_motion(&mut f1.clone()).unwrap();
        receiver.apply(&f1).unwrap();

        let make_step = |frame_no: u64, prev_x: i32, prev_y: i32| {
            let mut next = vec![0u8; size.pixels().unwrap() * 4];
            fill_bg(&mut next, size, bg);
            blit_patch(
                &mut next,
                size,
                Rect {
                    x: prev_x + dx,
                    y: prev_y + dy,
                    size: Size { w, h },
                },
                &win_px,
            );
            let union_rect = Rect {
                x: prev_x,
                y: prev_y,
                size: Size {
                    w: w + dx as u32,
                    h: h + dy as u32,
                },
            };
            Frame {
                size,
                stamp: Stamp {
                    epoch: 1,
                    frame: frame_no,
                },
                base: frame_no - 1,
                ops: vec![Op::Patch {
                    dst: ROOT,
                    rect: union_rect,
                    bgra: crop_rect(&next, size, union_rect),
                }],
            }
        };

        let mut f2 = make_step(2, 60, 60);
        let mut oracle2 = receiver.clone();
        oracle2.apply(&f2).unwrap();
        let _ = sender.compact_motion(&mut f2).unwrap();
        receiver.apply(&f2).unwrap();
        assert_eq!(receiver.image(), oracle2.image());

        let mut f3 = make_step(3, 60 + dx, 60 + dy);
        let mut oracle3 = receiver.clone();
        oracle3.apply(&f3).unwrap();
        let stats3 = sender.compact_motion(&mut f3).unwrap();
        receiver.apply(&f3).unwrap();
        assert_eq!(receiver.image(), oracle3.image());
        assert_eq!(
            stats3.searches, 0,
            "expected cross-frame shift hint to eliminate 2D search on steady drag: {stats3:?}"
        );
        assert!(
            stats3.translated > 0,
            "expected reuse on frame 3: {stats3:?}"
        );

        // Verify `compact_motion_with_layers_into` matches ops and recycles large buffers.
        let mut sender_a = Desktop::new(1).unwrap();
        let mut sender_b = Desktop::new(1).unwrap();
        let mut f1_a = Frame {
            size,
            stamp: Stamp { epoch: 1, frame: 1 },
            base: 0,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: img0.clone(),
            }],
        };
        let mut f1_b = f1_a.clone();
        sender_a
            .compact_motion_with_layers(&mut f1_a, None, true)
            .unwrap();
        let mut recycled = Vec::new();
        sender_b
            .compact_motion_with_layers_into(&mut f1_b, None, true, &mut recycled)
            .unwrap();
        let mut f2_a = make_step(2, 60, 60);
        let mut f2_b = f2_a.clone();
        let orig_ptr = match &f2_b.ops[0] {
            Op::Patch { bgra, .. } if bgra.capacity() >= 64 * 1024 => Some(bgra.as_ptr()),
            _ => None,
        };
        sender_a
            .compact_motion_with_layers(&mut f2_a, None, true)
            .unwrap();
        sender_b
            .compact_motion_with_layers_into(&mut f2_b, None, true, &mut recycled)
            .unwrap();
        assert_eq!(f2_a, f2_b);
        if let Some(ptr) = orig_ptr {
            assert!(recycled.iter().any(|b| b.as_ptr() == ptr));
        }
    }

    #[test]
    fn full_layer_swap_preserves_same_frame_followup_ops_and_layer_capacity() {
        let size = Size { w: 320, h: 240 };
        let layer_size = Size { w: 256, h: 192 };
        let layer = Handle {
            id: 257,
            generation: 2,
        };
        let root_bg = vec![255u8; size.pixels().unwrap() * 4];
        let layer_img0 = test_window_pixels(layer_size.w, layer_size.h);

        // Shift layer contents horizontally by +16px so `layer_plan` replaces full `UpdateLayer`.
        let mut layer_img1 = vec![0u8; layer_img0.len()];
        let stride = layer_size.w as usize * 4;
        for y in 0..layer_size.h as usize {
            let row = y * stride;
            layer_img1[row..row + (layer_size.w as usize - 16) * 4]
                .copy_from_slice(&layer_img0[row + 16 * 4..row + stride]);
            for x in (layer_size.w as usize - 16)..layer_size.w as usize {
                let off = row + x * 4;
                layer_img1[off..off + 4].copy_from_slice(&[33, 66, 99, 255]);
            }
        }
        // Oversized capacity buffer must NOT inflate shadow layer's internal capacity.
        let mut oversized = Vec::with_capacity(layer_img1.len() + 65_536);
        oversized.extend_from_slice(&layer_img1);
        let oversized_ptr = oversized.as_ptr();
        let partial_patch = [11u8, 22, 33, 255].repeat(32 * 32);

        let glyph = AlphaGlyph {
            index: 0,
            width: 4,
            height: 4,
            subpixel: false,
            alpha: vec![200u8; 16],
        };
        let make_frames = |full_buf: Vec<u8>| {
            let f1 = Frame {
                stamp: Stamp { epoch: 1, frame: 1 },
                base: 0,
                size,
                ops: vec![
                    Op::Patch {
                        dst: ROOT,
                        rect: size.full(),
                        bgra: root_bg.clone(),
                    },
                    Op::CreateLayer {
                        layer,
                        size: layer_size,
                        opaque: true,
                    },
                    Op::UpdateLayer {
                        layer,
                        rect: layer_size.full(),
                        data: layer_img0.clone(),
                    },
                    Op::SetScene(vec![LayerPlacement {
                        layer,
                        x: 16,
                        y: 16,
                        clip: vec![],
                        opacity: 255,
                    }]),
                ],
            };
            let f2 = Frame {
                stamp: Stamp { epoch: 1, frame: 2 },
                base: 1,
                size,
                ops: vec![
                    Op::DefineAlphaGlyph(glyph.clone()),
                    Op::UpdateLayer {
                        layer,
                        rect: layer_size.full(),
                        data: full_buf,
                    },
                    Op::CopyLayer {
                        layer,
                        blit: Blit {
                            sx: 0,
                            sy: 0,
                            to: Rect {
                                x: 32,
                                y: 32,
                                size: Size { w: 48, h: 48 },
                            },
                        },
                    },
                    Op::GlyphRun {
                        dst: layer,
                        clip: Rect {
                            x: 0,
                            y: 0,
                            size: layer_size,
                        },
                        fg: 0x00ff00,
                        glyphs: vec![GlyphPlacement {
                            index: 0,
                            x: 10,
                            y: 10,
                        }],
                    },
                    Op::UpdateLayer {
                        layer,
                        rect: Rect {
                            x: 12,
                            y: 12,
                            size: Size { w: 32, h: 32 },
                        },
                        data: partial_patch.clone(),
                    },
                ],
            };
            (f1, f2)
        };

        let mut oracle = Desktop::new(1).unwrap();
        let mut sender = Desktop::new(1).unwrap();
        let mut receiver = Desktop::new(1).unwrap();

        let (of1, of2) = make_frames(layer_img1.clone());
        oracle.apply(&of1).unwrap();
        oracle.apply(&of2).unwrap();

        let (mut sf1, mut sf2) = make_frames(oversized);
        let mut recycled = Vec::new();
        sender
            .compact_motion_with_layers_into(&mut sf1, None, true, &mut recycled)
            .unwrap();
        sender
            .compact_motion_with_layers_into(&mut sf2, None, true, &mut recycled)
            .unwrap();
        receiver.apply(&sf1).unwrap();
        receiver.apply(&sf2).unwrap();
        assert_eq!(receiver.composited_bgra(), oracle.composited_bgra());
        assert_eq!(
            sender.layers.get(&layer.id).unwrap().data.capacity(),
            layer_img0.len()
        );
        assert!(recycled.iter().any(|b| b.as_ptr() == oversized_ptr));

        // Equal-capacity `UpdateLayer` and `ROOT` `Op::Patch` replacements must perform O(1) swap:
        // the incoming pointer is adopted by `shadow` and the old `shadow` pointer is recycled.
        let mut eq_layer = Vec::with_capacity(layer_img1.len());
        eq_layer.extend_from_slice(&layer_img1);
        let eq_layer_ptr = eq_layer.as_ptr();
        let old_shadow_layer_ptr = sender.layers.get(&layer.id).unwrap().data.as_ptr();
        // Reset frame 2 baseline on a fresh equal-capacity sender/receiver/oracle tuple.
        let mut eq_sender = Desktop::new(1).unwrap();
        let mut eq_receiver = Desktop::new(1).unwrap();
        let mut eq_oracle = Desktop::new(1).unwrap();
        let (of1, of2) = make_frames(layer_img1.clone());
        eq_oracle.apply(&of1).unwrap();
        eq_oracle.apply(&of2).unwrap();
        let (mut ef1, mut ef2) = make_frames(eq_layer);
        let mut eq_recycled = Vec::new();
        eq_sender
            .compact_motion_with_layers_into(&mut ef1, None, true, &mut eq_recycled)
            .unwrap();
        let old_eq_layer_ptr = eq_sender.layers.get(&layer.id).unwrap().data.as_ptr();
        assert_ne!(old_eq_layer_ptr, old_shadow_layer_ptr);
        eq_sender
            .compact_motion_with_layers_into(&mut ef2, None, true, &mut eq_recycled)
            .unwrap();
        assert_eq!(
            eq_sender.layers.get(&layer.id).unwrap().data.as_ptr(),
            eq_layer_ptr,
            "expected equal-capacity UpdateLayer buffer swap into shadow layer"
        );
        assert!(
            eq_recycled.iter().any(|b| b.as_ptr() == old_eq_layer_ptr),
            "expected swapped-out shadow layer buffer to be recycled"
        );
        eq_receiver.apply(&ef1).unwrap();
        eq_receiver.apply(&ef2).unwrap();
        assert_eq!(eq_receiver.composited_bgra(), eq_oracle.composited_bgra());

        // Equal-capacity `ROOT` full `Op::Patch` swap assertion.
        let rstride = size.w as usize * 4;
        let mut r_sender = Desktop::new(1).unwrap();
        let mut r_receiver = Desktop::new(1).unwrap();
        let rf1 = Frame {
            stamp: Stamp { epoch: 1, frame: 1 },
            base: 0,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: root_bg,
            }],
        };
        let mut r_recycled = Vec::new();
        let mut rf1_s = rf1.clone();
        r_sender
            .compact_motion_with_layers_into(&mut rf1_s, None, true, &mut r_recycled)
            .unwrap();
        let old_root_ptr = r_sender.surfaces.get(&ROOT.id).unwrap().data.as_ptr();
        // Force a replacement by making frame 2 a valid partial-band diff
        // (left half unchanged, right half changed) so `reduce` returns `adopt = true`.
        let mut half_next = r_sender.surfaces.get(&ROOT.id).unwrap().data.clone();
        for y in 0..size.h as usize {
            for x in (size.w as usize / 2)..size.w as usize {
                let off = y * rstride + x * 4;
                half_next[off..off + 4].copy_from_slice(&[
                    (x * 11) as u8,
                    (y * 13) as u8,
                    ((x ^ y) * 17) as u8,
                    255,
                ]);
            }
        }
        let mut eq_half = Vec::with_capacity(half_next.len());
        eq_half.extend_from_slice(&half_next);
        let eq_half_ptr = eq_half.as_ptr();
        let mut rf2_s = Frame {
            stamp: Stamp { epoch: 1, frame: 2 },
            base: 1,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: eq_half,
            }],
        };
        let rf2_half_o = Frame {
            stamp: Stamp { epoch: 1, frame: 2 },
            base: 1,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: half_next,
            }],
        };
        let mut r_oracle_half = Desktop::new(1).unwrap();
        r_oracle_half.apply(&rf1).unwrap();
        r_oracle_half.apply(&rf2_half_o).unwrap();
        r_sender
            .compact_motion_with_layers_into(&mut rf2_s, None, true, &mut r_recycled)
            .unwrap();
        assert_eq!(
            r_sender.surfaces.get(&ROOT.id).unwrap().data.as_ptr(),
            eq_half_ptr,
            "expected equal-capacity ROOT Op::Patch buffer swap into shadow surface"
        );
        assert!(
            r_recycled.iter().any(|b| b.as_ptr() == old_root_ptr),
            "expected swapped-out shadow ROOT buffer to be recycled"
        );
        r_receiver.apply(&rf1).unwrap();
        r_receiver.apply(&rf2_s).unwrap();
        assert_eq!(r_receiver.image(), r_oracle_half.image());
    }

    #[test]
    fn invalid_extreme_copy_coordinates_return_bounds_without_overflow_panic() {
        let size = Size { w: 64, h: 64 };
        let base_img = vec![255u8; size.pixels().unwrap() * 4];
        for with_trailing_patch in [false, true] {
            for (sx, sy, tx, ty) in [
                (i32::MAX, 0, i32::MIN, 0),
                (i32::MIN, 0, i32::MAX, 0),
                (0, i32::MAX, 0, i32::MIN),
                (0, i32::MIN, 0, i32::MAX),
                (i32::MAX, i32::MAX, -1, -1),
                (i32::MIN, i32::MIN, 1, 1),
            ] {
                let mut sender = Desktop::new(1).unwrap();
                let mut base = Frame {
                    stamp: Stamp { epoch: 1, frame: 1 },
                    base: 0,
                    size,
                    ops: vec![Op::Patch {
                        dst: ROOT,
                        rect: size.full(),
                        bgra: base_img.clone(),
                    }],
                };
                sender
                    .compact_motion_with_layers(&mut base, None, true)
                    .unwrap();
                let mut ops = vec![Op::Copy {
                    src: ROOT,
                    dst: ROOT,
                    rects: vec![Blit {
                        sx,
                        sy,
                        to: Rect {
                            x: tx,
                            y: ty,
                            size: Size { w: 16, h: 16 },
                        },
                    }],
                }];
                if with_trailing_patch {
                    ops.push(Op::Patch {
                        dst: ROOT,
                        rect: Rect {
                            x: 0,
                            y: 0,
                            size: Size { w: 16, h: 16 },
                        },
                        bgra: [11u8, 22, 33, 255].repeat(16 * 16),
                    });
                }
                let mut bad = Frame {
                    stamp: Stamp { epoch: 1, frame: 2 },
                    base: 1,
                    size,
                    ops,
                };
                let expected_bad = bad.clone();
                let err = sender
                    .compact_motion_with_layers(&mut bad, Some((4, -4)), true)
                    .unwrap_err();
                assert_eq!(
                    err,
                    Error::Bounds,
                    "trailing={with_trailing_patch} ({sx},{sy}) -> ({tx},{ty})"
                );
                assert!(
                    sender.needs_reset,
                    "expected needs_reset after invalid frame"
                );
                assert_eq!(bad, expected_bad, "invalid frame must remain untouched");
            }
        }
    }

    #[test]
    fn vertical_pan_diagonal_and_noise_equivalence() {
        let size = Size { w: 640, h: 480 };
        let img0 = test_window_pixels(size.w, size.h);
        let stride = size.w as usize * 4;

        // Vertical pan by +24px.
        let mut v_next = vec![0u8; img0.len()];
        let dy = 24usize;
        for y in 0..(size.h as usize - dy) {
            v_next[y * stride..(y + 1) * stride]
                .copy_from_slice(&img0[(y + dy) * stride..(y + dy + 1) * stride]);
        }
        for y in (size.h as usize - dy)..size.h as usize {
            for x in 0..size.w as usize {
                let off = y * stride + x * 4;
                v_next[off..off + 4].copy_from_slice(&[
                    (x * 13) as u8,
                    (y * 7) as u8,
                    ((x ^ y) * 3) as u8,
                    255,
                ]);
            }
        }

        // Pure noise (no motion match expected).
        let mut s = 0x9e37_79b9_7f4a_7c15_u64;
        let mut noise = vec![0u8; img0.len()];
        for px in noise.as_chunks_mut::<4>().0 {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
            *px = [(s >> 8) as u8, (s >> 16) as u8, (s >> 24) as u8, 255];
        }

        let mut oracle = Desktop::new(1).unwrap();
        let mut sender = Desktop::new(1).unwrap();
        let mut receiver = Desktop::new(1).unwrap();
        let base = Frame {
            stamp: Stamp { epoch: 1, frame: 1 },
            base: 0,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: img0.clone(),
            }],
        };
        oracle.apply(&base).unwrap();
        sender
            .compact_motion_with_layers(&mut base.clone(), None, true)
            .unwrap();
        receiver.apply(&base).unwrap();

        let mut f_v = Frame {
            stamp: Stamp { epoch: 1, frame: 2 },
            base: 1,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: v_next,
            }],
        };
        oracle.apply(&f_v).unwrap();
        let mut recycled = Vec::new();
        let st_v = sender
            .compact_motion_with_layers_into(&mut f_v, None, true, &mut recycled)
            .unwrap();
        assert!(st_v.translated > 0, "expected vertical pan reuse: {st_v:?}");
        receiver.apply(&f_v).unwrap();
        assert_eq!(receiver.image(), oracle.image());

        let mut f_n = Frame {
            stamp: Stamp { epoch: 1, frame: 3 },
            base: 2,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: noise,
            }],
        };
        oracle.apply(&f_n).unwrap();
        let st_n = sender
            .compact_motion_with_layers_into(&mut f_n, None, true, &mut recycled)
            .unwrap();
        assert_eq!(st_n.translated, 0);
        receiver.apply(&f_n).unwrap();
        assert_eq!(receiver.image(), oracle.image());
    }
}
