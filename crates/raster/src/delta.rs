//! Optional sender-side shadow. No tile history, approximate comparison or
//! extra dependency on the wire. A dropped connection drops the whole shadow.
use super::{Desktop, Surface};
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

fn plan(surface: &Surface, rect: Rect, pixels: &[u8], budget: usize) -> Option<Vec<Band>> {
    let stride = rect.size.w as usize * 4;
    let start = surface.at(rect.x, rect.y);
    let mut bands: Vec<Band> = Vec::new();
    let mut area = 0usize;
    for (y, row) in pixels.chunks_exact(stride).enumerate() {
        let first = start + surface.stride() * y;
        let old = &surface.data[first..first + stride];
        // Single-pass 16-pixel (64-byte) block scan avoids reading changed
        // rows twice (`old == row` followed by `blocks.position`).
        let old_blocks = old.chunks(64);
        let new_blocks = row.chunks(64);
        let total_blocks = old_blocks.len();
        let Some(first_idx) = old_blocks.zip(new_blocks).position(|(a, b)| a != b) else {
            continue;
        };
        let left = 64 * first_idx;
        let last_idx = ((first_idx + 1)..total_blocks)
            .rev()
            .find(|&i| {
                let s = i * 64;
                let e = (s + 64).min(stride);
                old[s..e] != row[s..e]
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

impl Desktop {
    /// Apply the authoritative input and reduce root patches to a sequence
    /// with the same result. Call only for the active attachment. The peer
    /// must apply dependencies in order. On rejection discard the chain
    /// and rebuild both sides from a complete image.
    /// If all operations disappear, send Idle and reuse this frame number.
    pub fn compact(&mut self, f: &mut Frame) -> Result<DeltaStats> {
        self.reduce(f, false)
    }

    /// As for compact, with optional lossless translation of root patches.
    /// Each copy group reads from one pre-patch state. Its destinations and
    /// all emitted patches are disjoint and stay within the original patch.
    pub fn compact_motion(&mut self, f: &mut Frame) -> Result<DeltaStats> {
        self.reduce(f, true)
    }

    fn reduce(&mut self, f: &mut Frame, translate: bool) -> Result<DeltaStats> {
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
        let mut replacements = vec![];
        let mut frame_shifts: Vec<(i32, i32)> = Vec::new();
        let mut remaining_2d_steps = motion::BUDGET_2D_STEPS;
        let kept_bytes = |bands: &[Band]| -> usize {
            bands
                .iter()
                .map(|b| (b.bottom - b.top) * (b.right - b.left))
                .sum()
        };
        let record_shift = |shifts: &mut Vec<(i32, i32)>, p: &Plan| {
            let shift = match p {
                Plan::Areas(blits, _) | Plan::Trimmed(_, blits, _, _) => {
                    blits.first().map(|b| (b.sx - b.to.x, b.sy - b.to.y))
                }
                Plan::Sparse(scroll) => Some(scroll.offset()),
            };
            if let Some(s) = shift
                && s != (0, 0)
                && !shifts.contains(&s)
                && shifts.len() < 4
            {
                shifts.push(s);
            }
        };
        self.apply_observing(f, |pos, surface, rect, bgra| {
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
                    for &(dx, dy) in &frame_shifts {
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
                        for &(dx, dy) in &frame_shifts {
                            let saved_translated = stats.translated;
                            if let Some((blits, new_bands)) =
                                motion::reuse_hint(surface, rect, bgra, dx, dy, budget, &mut stats)
                            {
                                if kept_bytes(&new_bands) < raw_kept {
                                    chosen = Some(Plan::Areas(blits, new_bands));
                                    break;
                                }
                                stats.translated = saved_translated;
                            }
                        }
                    }
                    if translate && chosen.is_none() && bands.len() >= 2 && raw_kept >= 16_384 * 4 {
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
                            Plan::Sparse(scroll) => bgra.len() - scroll.inherited() * 4 < raw_kept,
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
                for &(dx, dy) in &frame_shifts {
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
                    return;
                };
                parts
            } else {
                return;
            };
            record_shift(&mut frame_shifts, &replacement);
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
            replacements.push((pos, replacement));
        })?;
        if !replacements.is_empty() {
            let ops = std::mem::take(&mut f.ops);
            f.ops.reserve(ops.len());
            let mut plans = replacements.into_iter().peekable();
            for (index, op) in ops.into_iter().enumerate() {
                if plans.peek().is_some_and(|(i, ..)| *i == index) {
                    let (_, replacement) = plans.next().unwrap();
                    let (src_rect, src_bgra, copies, bands) = match replacement {
                        Plan::Sparse(patch) => {
                            f.ops.push(Op::Scroll(patch));
                            continue;
                        }
                        Plan::Trimmed(sub_rect, copies, sub_bgra, bands) => {
                            (sub_rect, Some(sub_bgra), copies, bands)
                        }
                        Plan::Areas(copies, bands) => (
                            match &op {
                                Op::Patch { rect, .. } => *rect,
                                _ => unreachable!(),
                            },
                            None,
                            copies,
                            bands,
                        ),
                    };
                    let pixels = match src_bgra.as_deref() {
                        Some(p) => p,
                        None => match &op {
                            Op::Patch { bgra, .. } => bgra.as_slice(),
                            _ => unreachable!(),
                        },
                    };
                    if !copies.is_empty() {
                        f.ops.push(Op::Copy {
                            src: ROOT,
                            dst: ROOT,
                            rects: copies,
                        });
                    }
                    f.ops
                        .extend(bands.into_iter().map(|band| crop(src_rect, pixels, band)));
                } else {
                    f.ops.push(op);
                }
            }
        }
        if f.ops.is_empty() {
            self.stamp = previous;
        }
        Ok(stats)
    }
}
