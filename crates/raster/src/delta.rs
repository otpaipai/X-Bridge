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
        self.apply_observing(f, |pos, surface, rect, bgra| {
            stats.inspected += bgra.len() / 4;
            let budget = available + 1;
            let replacement = if let Some(bands) = plan(surface, rect, bgra, budget) {
                Plan::Areas(Vec::new(), bands)
            } else if translate
                && let Some(parts) = motion::plan(surface, rect, bgra, budget, &mut stats)
            {
                parts
            } else {
                return;
            };
            let parts = match &replacement {
                Plan::Areas(copies, bands) => {
                    let kept: usize = bands
                        .iter()
                        .map(|b| (b.bottom - b.top) * (b.right - b.left))
                        .sum();
                    stats.omitted += (bgra.len() - kept) / 4;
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
                    let (copies, bands) = match replacement {
                        Plan::Sparse(patch) => {
                            f.ops.push(Op::Scroll(patch));
                            continue;
                        }
                        Plan::Areas(copies, bands) => (copies, bands),
                    };
                    let Op::Patch { rect, bgra, .. } = op else {
                        unreachable!()
                    };
                    if !copies.is_empty() {
                        f.ops.push(Op::Copy {
                            src: ROOT,
                            dst: ROOT,
                            rects: copies,
                        });
                    }
                    f.ops
                        .extend(bands.into_iter().map(|band| crop(rect, &bgra, band)));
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
