//! Translation of a visible, already-authorized root patch. Sampled edges
//! nominate a displacement only. Every emitted copy has a complete bytewise
//! proof against the pre-patch surface, even on repeated grids.
use super::{Band, DeltaStats, Plan, Surface};
use xb_protocol::{Blit, Rect, Scroll, Size};

const SHIFT: usize = 512;
const LINES: usize = 24;
const ALTERNATIVES: usize = 4;
const MIN_AREA: usize = 96 * 96;
const MAX_PARTS: usize = 96;

struct View<'a> {
    old: &'a [[u8; 4]],
    new: &'a [[u8; 4]],
    stride: usize,
    w: usize,
    h: usize,
}

impl View<'_> {
    // Look for a changed, non-flat run in each of a bounded number of
    // scanlines. A pattern with too many possible origins gets no vote.
    fn vote(&self, vertical: bool) -> [(u8, i32); ALTERNATIVES] {
        let (width, height, old_step, new_step) = if vertical {
            (self.h, self.w, self.stride, self.w)
        } else {
            (self.w, self.h, 1, 1)
        };
        let mut votes = [0u8; SHIFT * 2 + 1];
        for i in 0..LINES {
            let line = (2 * i + 1) * height / (2 * LINES);
            let (old_offset, new_offset) = if vertical {
                (line, line)
            } else {
                (line * self.stride, line * self.w)
            };
            let old = &self.old[old_offset..];
            let new = &self.new[new_offset..];
            let length = width - 7;
            let start = length / 6 + (i * 17 % LINES) * (length * 2 / 3) / LINES;
            let Some(pos) = (start..(start + 128).min(length)).find(|&k| {
                new[k * new_step] != new[(k + 1) * new_step]
                    && (new[k * new_step] != old[k * old_step]
                        || new[(k + 1) * new_step] != old[(k + 1) * old_step])
            }) else {
                continue;
            };
            let pattern = &new[pos * new_step..];
            let mut hits = [0; 8];
            let mut n = 0;
            for j in pos.saturating_sub(SHIFT)..(pos + SHIFT + 1).min(length) {
                let p = &old[j * old_step..];
                if p[0] != pattern[0]
                    || p[old_step] != pattern[new_step]
                    || !(2..8).all(|k| p[k * old_step] == pattern[k * new_step])
                {
                    continue;
                }
                if n == hits.len() {
                    n = 0;
                    break;
                }
                hits[n] = j + SHIFT - pos;
                n += 1;
            }
            for &index in &hits[..n] {
                votes[index] += 1;
            }
        }
        let mut best = [(0, 0i32); ALTERNATIVES];
        for (index, count) in votes.into_iter().enumerate() {
            if count < 2 {
                continue;
            }
            let shift = index as i32 - SHIFT as i32;
            if shift == 0 || shift.unsigned_abs() as usize * 5 > width * 2 {
                continue;
            }
            let mut next = (count, shift);
            for place in &mut best {
                if next.0 > place.0 || (next.0 == place.0 && next.1.abs() < place.1.abs()) {
                    std::mem::swap(place, &mut next);
                }
            }
        }
        best
    }

    // Periodic edges can all vote for the wrong pitch. Rank a small fixed
    // number of candidates using samples spread across the interior. A
    // mismatch in the middle tends to fragment a run more than an exposed
    // border. Only the winner proceeds to full comparison and construction.
    fn rank(&self, dx: i32, dy: i32) -> u64 {
        let width = self.w - dx.unsigned_abs() as usize;
        let height = self.h - dy.unsigned_abs() as usize;
        let left = (-dx).max(0) as usize;
        let top = (-dy).max(0) as usize;
        let origin = dy.max(0) as usize * self.stride + dx.max(0) as usize;
        let mut errors = 0_u64;
        const SAMPLES: usize = 512;
        for i in 0..SAMPLES {
            // Low-discrepancy increments in fixed point. Do not sample on
            // the same grid as the scanlines, tiles or repeating patterns.
            let x = (((i * 49472 + 32768) & 65535) * width) >> 16;
            let y = (((i * 37349 + 32768) & 65535) * height) >> 16;
            errors += u64::from(
                self.new[(top + y) * self.w + left + x] != self.old[origin + y * self.stride + x],
            );
            if errors * 4 >= SAMPLES as u64 {
                return 0;
            }
        }
        (width * height) as u64 * (SAMPLES as u64 - 4 * errors)
    }

    fn displacement(&self) -> Option<(i32, i32)> {
        let horizontal = self.vote(false);
        let vertical = self.vote(true);
        if horizontal[0].0.max(vertical[0].0) < 3 {
            return None;
        }
        let mut options = horizontal
            .into_iter()
            .map(|(n, d)| (n, d, 0))
            .chain(vertical.into_iter().map(|(n, d)| (n, 0, d)))
            .filter(|&(n, _, _)| n > 0)
            .peekable();
        let (votes, dx, dy) = options.next()?;
        if options.peek().is_none() {
            return Some((dx, dy));
        }
        let mut best = ((self.rank(dx, dy), votes), dx, dy);
        for (n, x, y) in options {
            let key = (self.rank(x, y), n);
            if key > best.0 {
                best = (key, x, y);
            }
        }
        Some((best.1, best.2))
    }

    fn sparse(&self, rect: Rect, pixels: &[u8], dx: i32, dy: i32) -> Option<Scroll> {
        let width = self.w - dx.unsigned_abs() as usize;
        let height = self.h - dy.unsigned_abs() as usize;
        let overlap = width * height;
        if overlap * 10 < self.w * self.h * 6 || self.w * self.h < 32768 {
            return None;
        }
        let left = (-dx).max(0) as usize;
        let top = (-dy).max(0) as usize;
        let origin = dy.max(0) as usize * self.stride + dx.max(0) as usize;
        // Reject poor candidates before making a second image. Sampling
        // cannot admit a wrong pixel. The loop below compares all of them.
        let mut same = 0;
        for i in 0..256 {
            let x = (i * 271 + 13) % width;
            let y = (i * 107 + 23) % height;
            same += usize::from(
                self.new[(top + y) * self.w + left + x] == self.old[origin + y * self.stride + x],
            );
        }
        if same < 224 {
            return None;
        }
        // A key is never reserved globally. If a real color would collide
        // with all choices, keep the authoritative patch.
        let code = [[17, 205, 113, 255], [200, 39, 11, 255], [222, 73, 198, 255]]
            .into_iter()
            .find(|key| {
                !self.new.iter().fold(false, |used, p| {
                    used | (u32::from_le_bytes(*p) == u32::from_le_bytes(*key))
                })
            })?;
        let mut data = pixels.to_vec();
        let dest = data.as_chunks_mut::<4>().0;
        for y in 0..height {
            let target = &mut dest[(top + y) * self.w + left..][..width];
            let old = &self.old[origin + y * self.stride..][..width];
            for (new, prior) in target.iter_mut().zip(old) {
                let color = u32::from_le_bytes(*new);
                *new = if color == u32::from_le_bytes(*prior) {
                    code
                } else {
                    color.to_le_bytes()
                };
            }
        }
        let key = u32::from_le_bytes(code) & 0xffffff;
        let patch = Scroll::new(rect, dx, dy, key, data).ok()?;
        (patch.inherited() * 10 >= 9 * overlap).then_some(patch)
    }

    fn matches(&self, b: Band, dx: i32, dy: i32) -> bool {
        let x = b.left / 4;
        let w = (b.right - b.left) / 4;
        (b.top..b.bottom).all(|y| {
            let to = y * self.w + x;
            let from = (y as i32 + dy) as usize * self.stride + (x as i32 + dx) as usize;
            self.new[to..to + w] == self.old[from..from + w]
        })
    }
}

fn push(bands: &mut Vec<Band>, item: Band) {
    if let Some(previous) = bands
        .iter_mut()
        .rev()
        .find(|b| b.bottom == item.top && b.left == item.left && b.right == item.right)
    {
        previous.bottom = item.bottom;
    } else {
        bands.push(item);
    }
}

pub(super) fn plan(
    surface: &Surface,
    rect: Rect,
    pixels: &[u8],
    budget: usize,
    stats: &mut DeltaStats,
) -> Option<Plan> {
    let w = rect.size.w as usize;
    let h = rect.size.h as usize;
    if budget < 2 || w < 64 || h < 64 || w * h < MIN_AREA || stats.searches >= 8 {
        return None;
    }
    stats.searches += 1;
    let view = View {
        old: surface.data[surface.at(rect.x, rect.y)..]
            .as_chunks::<4>()
            .0,
        new: pixels.as_chunks::<4>().0,
        stride: surface.info.size.w as usize,
        w,
        h,
    };
    let (dx, dy) = view.displacement()?;
    stats.candidates += 1;
    if let Some((blits, bands)) = rectangles(&view, rect, dx, dy, budget, stats) {
        return Some(Plan::Areas(blits, bands));
    }
    // Broken lines, overlays and subpixel rounding can fragment a highly
    // accurate displacement into thousands of rectangles. One lossless
    // patch keeps the exact matches and supplies all remaining colors.
    view.sparse(rect, pixels, dx, dy).map(Plan::Sparse)
}

fn rectangles(
    view: &View<'_>,
    rect: Rect,
    dx: i32,
    dy: i32,
    budget: usize,
    stats: &mut DeltaStats,
) -> Option<(Vec<Blit>, Vec<Band>)> {
    let (w, h) = (view.w, view.h);
    // Intersect the patch with its translation. Sources never escape
    // the authorized patch, including when it lies at a window edge.
    let left = (-dx).max(0) as usize;
    let right = w - dx.max(0) as usize;
    let top = (-dy).max(0) as usize;
    let bottom = h - dy.max(0) as usize;
    let minimum = w * h * 3 / 5;
    if (right - left) * (bottom - top) < minimum {
        return None;
    }
    let mut patches = Vec::new();
    let mut copies = Vec::new();
    // Only one axis can move. There is exactly one newly exposed edge.
    patches.push(if dy == 0 {
        Band {
            left: if dx < 0 { 0 } else { right * 4 },
            right: if dx < 0 { left * 4 } else { w * 4 },
            top: 0,
            bottom: h,
        }
    } else {
        Band {
            top: if dy < 0 { 0 } else { bottom },
            bottom: if dy < 0 { top } else { h },
            left: 0,
            right: w * 4,
        }
    });
    let mut copied = 0;
    for y in (top..bottom).step_by(8) {
        let mut band = Band {
            left: left * 4,
            right: right * 4,
            top: y,
            bottom: (y + 8).min(bottom),
        };
        if view.matches(band, dx, dy) {
            copied += (right - left) * (band.bottom - y);
            push(&mut copies, band);
        } else {
            let mut last = None;
            for x in (left..right).step_by(16) {
                let end = (x + 16).min(right);
                let tile = Band {
                    left: x * 4,
                    right: end * 4,
                    ..band
                };
                let matched = view.matches(tile, dx, dy);
                if let Some(previous) = last
                    && previous != matched
                {
                    push(if previous { &mut copies } else { &mut patches }, band);
                    if copies.len() + patches.len() >= budget.min(MAX_PARTS) {
                        return None;
                    }
                    band.left = x * 4;
                }
                if matched {
                    copied += (end - x) * (band.bottom - y);
                }
                band.right = end * 4;
                last = Some(matched);
            }
            push(if last? { &mut copies } else { &mut patches }, band);
        }
        if copies.len() + patches.len() > budget.min(MAX_PARTS) {
            return None;
        }
    }
    if copied < minimum || copied * 4 < 64 + (copies.len() + patches.len()) * 28 {
        return None;
    }
    // The disjoint destinations of a single translation can be visited from
    // the leading edge. The decoder checks the actual dependency order before
    // skipping its snapshot, regardless of how the group was constructed.
    copies.sort_unstable_by_key(|b| match (dx.signum(), dy.signum()) {
        (1, _) => b.left,
        (-1, _) => w * 4 - b.right,
        (_, 1) => b.top,
        _ => h - b.bottom,
    });
    let blits = copies
        .into_iter()
        .map(|b| {
            let x = rect.x + (b.left / 4) as i32;
            let y = rect.y + b.top as i32;
            Blit {
                sx: x + dx,
                sy: y + dy,
                to: Rect {
                    x,
                    y,
                    size: Size {
                        w: ((b.right - b.left) / 4) as u32,
                        h: (b.bottom - b.top) as u32,
                    },
                },
            }
        })
        .collect();
    stats.translated += copied;
    Some((blits, patches))
}
