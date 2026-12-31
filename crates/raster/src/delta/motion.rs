//! Translation of a visible, already-authorized root patch. Sampled edges
//! nominate a displacement only. Every emitted copy has a complete bytewise
//! proof against the pre-patch surface, even on repeated grids.
use super::{Band, DeltaStats, Plan, Surface};
use xb_protocol::{Blit, Rect, Scroll, Size};

const SHIFT: usize = 512;
const LAYER_SHIFT: usize = 2048;
const LINES: usize = 24;
const ALTERNATIVES: usize = 4;
const MIN_AREA: usize = 96 * 96;
const SAMPLES: usize = 512;
const MAX_PARTS: usize = 96;
const ANCHORS_2D: usize = 12;
const RADIUS_2D_TINY: usize = 32;
const RADIUS_2D_NEAR: usize = 96;
const RADIUS_2D_FAR: usize = 256;
pub(super) const BUDGET_2D_STEPS: usize = 450_000;
const MAX_VOTES_2D: usize = 128;

// Fixed-point low-discrepancy increments avoid sampling on the same grid
// as the scanlines, tiles or repeating patterns.
fn samples(w: usize, h: usize) -> impl Iterator<Item = (usize, usize)> {
    (0..SAMPLES).map(move |i| {
        let x = (((i * 49472 + 32768) & 65535) * w) >> 16;
        let y = (((i * 37349 + 32768) & 65535) * h) >> 16;
        (x, y)
    })
}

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
    // Horizontal scans are row-contiguous; vertical scans collect anchors
    // first and sweep `old` top-to-bottom once to avoid repeated column
    // stride DTLB misses.
    fn vote(&self, vertical: bool, wide: bool) -> [(u8, i32); ALTERNATIVES] {
        let (width, height) = if vertical {
            (self.h, self.w)
        } else {
            (self.w, self.h)
        };
        let radius = if wide {
            LAYER_SHIFT.min(width * 3 / 4)
        } else {
            SHIFT
        };
        let mut storage = [0u8; LAYER_SHIFT * 2 + 1];
        let votes = &mut storage[..radius * 2 + 1];
        let length = width - 7;
        if vertical {
            struct VAnchor {
                col: usize,
                pos: usize,
                j_lo: usize,
                j_hi: usize,
                pat: [[u8; 4]; 8],
                hits: [usize; 8],
                n: u8,
                overflowed: bool,
            }
            let mut anchors: Vec<VAnchor> = Vec::with_capacity(LINES);
            let mut min_j_lo = usize::MAX;
            let mut max_j_hi = 0usize;
            for i in 0..LINES {
                let col = (2 * i + 1) * height / (2 * LINES);
                let start = length / 6 + (i * 17 % LINES) * (length * 2 / 3) / LINES;
                let Some(pos) = (start..(start + 128).min(length)).find(|&k| {
                    let nk0 = self.new[k * self.w + col];
                    let nk1 = self.new[(k + 1) * self.w + col];
                    nk0 != nk1
                        && (nk0 != self.old[k * self.stride + col]
                            || nk1 != self.old[(k + 1) * self.stride + col])
                }) else {
                    continue;
                };
                let pat = [
                    self.new[pos * self.w + col],
                    self.new[(pos + 1) * self.w + col],
                    self.new[(pos + 2) * self.w + col],
                    self.new[(pos + 3) * self.w + col],
                    self.new[(pos + 4) * self.w + col],
                    self.new[(pos + 5) * self.w + col],
                    self.new[(pos + 6) * self.w + col],
                    self.new[(pos + 7) * self.w + col],
                ];
                let j_lo = pos.saturating_sub(radius);
                let j_hi = (pos + radius + 1).min(length);
                min_j_lo = min_j_lo.min(j_lo);
                max_j_hi = max_j_hi.max(j_hi);
                anchors.push(VAnchor {
                    col,
                    pos,
                    j_lo,
                    j_hi,
                    pat,
                    hits: [0; 8],
                    n: 0,
                    overflowed: false,
                });
            }
            if !anchors.is_empty() {
                for j in min_j_lo..max_j_hi {
                    let row0 = &self.old[j * self.stride..];
                    for a in &mut anchors {
                        if a.overflowed || j < a.j_lo || j >= a.j_hi {
                            continue;
                        }
                        if row0[a.col] != a.pat[0] {
                            continue;
                        }
                        if self.old[(j + 1) * self.stride + a.col] != a.pat[1] {
                            continue;
                        }
                        if !(2..8).all(|k| self.old[(j + k) * self.stride + a.col] == a.pat[k]) {
                            continue;
                        }
                        if usize::from(a.n) == a.hits.len() {
                            a.n = 0;
                            a.overflowed = true;
                            continue;
                        }
                        a.hits[usize::from(a.n)] = j + radius - a.pos;
                        a.n += 1;
                    }
                }
                for a in &anchors {
                    if !a.overflowed {
                        for &index in &a.hits[..usize::from(a.n)] {
                            votes[index] += 1;
                        }
                    }
                }
            }
        } else {
            for i in 0..LINES {
                let line = (2 * i + 1) * height / (2 * LINES);
                let old = &self.old[line * self.stride..];
                let new = &self.new[line * self.w..];
                let start = length / 6 + (i * 17 % LINES) * (length * 2 / 3) / LINES;
                let Some(pos) = (start..(start + 128).min(length)).find(|&k| {
                    new[k] != new[k + 1] && (new[k] != old[k] || new[k + 1] != old[k + 1])
                }) else {
                    continue;
                };
                let pat = &new[pos..pos + 8];
                let p0 = pat[0];
                let p1 = pat[1];
                let pat_tail = pat[2..8].as_flattened();
                let mut hits = [0; 8];
                let mut n = 0;
                let j_lo = pos.saturating_sub(radius);
                let j_hi = (pos + radius + 1).min(length);
                let mut cur = j_lo;
                while cur < j_hi {
                    let Some(rel) = old[cur..j_hi].iter().position(|&px| px == p0) else {
                        break;
                    };
                    let j = cur + rel;
                    cur = j + 1;
                    if old[j + 1] != p1 || old[j + 2..j + 8].as_flattened() != pat_tail {
                        continue;
                    }
                    if n == hits.len() {
                        n = 0;
                        break;
                    }
                    hits[n] = j + radius - pos;
                    n += 1;
                }
                for &index in &hits[..n] {
                    votes[index] += 1;
                }
            }
        }
        let mut best = [(0, 0i32); ALTERNATIVES];
        for (index, count) in votes.iter().copied().enumerate() {
            if count < 2 {
                continue;
            }
            let shift = index as i32 - radius as i32;
            if shift == 0 || (!wide && shift.unsigned_abs() as usize * 5 > width * 2) {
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

    fn rank_with(&self, dx: i32, dy: i32, max_err_num: u64, max_err_den: u64) -> u64 {
        if dx == 0 && dy == 0 {
            return 0;
        }
        let ax = dx.unsigned_abs() as usize;
        let ay = dy.unsigned_abs() as usize;
        if ax >= self.w || ay >= self.h {
            return 0;
        }
        let width = self.w - ax;
        let height = self.h - ay;
        let left = (-dx).max(0) as usize;
        let top = (-dy).max(0) as usize;
        let origin = dy.max(0) as usize * self.stride + dx.max(0) as usize;
        let mut errors = 0_u64;
        for (x, y) in samples(width, height) {
            errors += u64::from(
                self.new[(top + y) * self.w + left + x] != self.old[origin + y * self.stride + x],
            );
            if errors * max_err_den >= SAMPLES as u64 * max_err_num {
                return 0;
            }
        }
        (width * height) as u64 * (SAMPLES as u64 * max_err_num - errors * max_err_den)
    }

    fn rank(&self, dx: i32, dy: i32) -> u64 {
        self.rank_with(dx, dy, 1, 4)
    }

    fn displacement(&self, wide: bool) -> Option<(i32, i32)> {
        let horizontal = self.vote(false, wide);
        let vertical = self.vote(true, wide);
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

    // Collect deterministic, changed, non-flat 8-pixel horizontal anchors
    // spread across the interior so partial occlusion still yields hits.
    fn pick_anchors_2d(&self, max_anchors: usize) -> Vec<(usize, usize)> {
        let mut preferred = Vec::with_capacity(max_anchors);
        let mut fallback = Vec::with_capacity(max_anchors);
        let x_lo = self.w / 8;
        let x_hi = (self.w - 8).saturating_sub(self.w / 8);
        let y_lo = self.h / 8;
        let y_hi = self.h.saturating_sub(self.h / 8);
        if x_hi <= x_lo || y_hi <= y_lo {
            return preferred;
        }
        let rows = 6usize;
        let cols = 4usize;
        for ri in 0..rows {
            let y_base = y_lo + (2 * ri + 1) * (y_hi - y_lo) / (2 * rows);
            let y_end = (y_base + 12).min(y_hi);
            for ci in 0..cols {
                let x_base = x_lo + (2 * ci + 1) * (x_hi - x_lo) / (2 * cols);
                let x_end = (x_base + 48).min(x_hi);
                let mut picked = false;
                for y in y_base..y_end {
                    let new_row = &self.new[y * self.w..];
                    let old_row = &self.old[y * self.stride..];
                    for x in (x_base..x_end).step_by(4) {
                        let p = &new_row[x..x + 8];
                        if p.as_flattened() == old_row[x..x + 8].as_flattened() {
                            continue;
                        }
                        let transitions = (0..7).filter(|&k| p[k] != p[k + 1]).count();
                        if transitions < 2 {
                            continue;
                        }
                        let mut distinct = [p[0]; 4];
                        let mut n_distinct = 1usize;
                        for &px in &p[1..] {
                            if !distinct[..n_distinct].contains(&px) {
                                distinct[n_distinct] = px;
                                n_distinct += 1;
                                if n_distinct == 4 {
                                    break;
                                }
                            }
                        }
                        if n_distinct >= 3 {
                            preferred.push((x, y));
                            picked = true;
                            break;
                        } else if fallback.len() < max_anchors {
                            fallback.push((x, y));
                        }
                    }
                    if picked {
                        break;
                    }
                }
                if preferred.len() >= max_anchors {
                    return preferred;
                }
            }
        }
        for a in fallback {
            if preferred.len() >= max_anchors {
                break;
            }
            if !preferred
                .iter()
                .any(|&p| p.1 == a.1 && p.0.abs_diff(a.0) < 16)
            {
                preferred.push(a);
            }
        }
        preferred
    }

    fn search_ring_2d(
        &self,
        anchors: &[(usize, usize)],
        radius: usize,
        skip_inner: usize,
        remaining_steps: &mut usize,
    ) -> Option<(i32, i32)> {
        let max_dx = (self.w * 2 / 5) as i32;
        let max_dy = (self.h * 2 / 5) as i32;
        let mut votes: Vec<((i32, i32), u8)> = Vec::new();
        for &(nx, ny) in anchors {
            if *remaining_steps == 0 {
                break;
            }
            let pat = &self.new[ny * self.w + nx..ny * self.w + nx + 8];
            let p0 = pat[0];
            let p1 = pat[1];
            let pat_tail = pat[2..8].as_flattened();
            let min_oy = ny
                .saturating_sub(radius)
                .max(ny.saturating_sub(max_dy as usize));
            let max_oy = (ny + radius + 1).min(self.h).min(ny + max_dy as usize + 1);
            let xa = nx
                .saturating_sub(radius)
                .max(nx.saturating_sub(max_dx as usize));
            let xb = (nx + radius + 1)
                .min(self.w - 7)
                .min(nx + max_dx as usize + 1);
            // Keep the 8 closest matches by Manhattan distance so repeated terminal
            // lines (e.g. 19px row height) do not discard the true short shift.
            let mut hits = [(0i32, 0i32, i32::MAX); 8];
            let mut n = 0usize;
            let mut exhausted = false;
            for oy in min_oy..max_oy {
                let dy = oy as i32 - ny as i32;
                let row = &self.old[oy * self.stride..];
                let dy_inner = dy.unsigned_abs() as usize <= skip_inner;
                let segs: [(usize, usize); 2] = if dy_inner {
                    [
                        (xa, nx.saturating_sub(skip_inner).min(xb)),
                        ((nx + skip_inner + 1).max(xa), xb),
                    ]
                } else {
                    [(xa, xb), (0, 0)]
                };
                for (s0, s1) in segs {
                    if s0 >= s1 {
                        continue;
                    }
                    if *remaining_steps == 0 {
                        exhausted = true;
                        break;
                    }
                    let take = (s1 - s0).min(*remaining_steps);
                    *remaining_steps -= take;
                    let end = s0 + take;
                    let mut cur = s0;
                    while cur < end {
                        let Some(rel) = row[cur..end].iter().position(|&px| px == p0) else {
                            break;
                        };
                        let ox = cur + rel;
                        cur = ox + 1;
                        if row[ox + 1] != p1 || row[ox + 2..ox + 8].as_flattened() != pat_tail {
                            continue;
                        }
                        let dx = ox as i32 - nx as i32;
                        let dist = dx.abs() + dy.abs();
                        if n < hits.len() {
                            hits[n] = (dx, dy, dist);
                            n += 1;
                        } else if let Some(worst) = (0..hits.len()).max_by_key(|&i| hits[i].2)
                            && dist < hits[worst].2
                        {
                            hits[worst] = (dx, dy, dist);
                        }
                    }
                }
                if exhausted {
                    break;
                }
            }
            if n == 0 {
                continue;
            }
            for &(dx, dy, _) in &hits[..n] {
                let shift = (dx, dy);
                if let Some((_, count)) = votes.iter_mut().find(|(s, _)| *s == shift) {
                    *count = count.saturating_add(1);
                } else if votes.len() < MAX_VOTES_2D {
                    votes.push((shift, 1));
                }
            }
            // Do not early-exit on the first high-vote alias: repeated rows can
            // pass rank(..., 1/8) at +/-1 line height while the true shift has a
            // strictly higher full-interior score and smaller displacement.
        }
        votes.sort_unstable_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| (a.0.0.abs() + a.0.1.abs()).cmp(&(b.0.0.abs() + b.0.1.abs())))
        });
        let mut best = None;
        for ((dx, dy), count) in votes.into_iter().take(ALTERNATIVES * 2) {
            if count < 2 {
                break;
            }
            let score = self.rank_with(dx, dy, 3, 5);
            if score == 0 {
                continue;
            }
            let key = (score, count, std::cmp::Reverse(dx.abs() + dy.abs()));
            if best.is_none_or(|b: (_, i32, i32)| key > b.0) {
                best = Some((key, dx, dy));
            }
        }
        best.map(|(_, dx, dy)| (dx, dy))
    }

    // When a 1D candidate matches a large flat interior (e.g. dark terminal body)
    // but misses shifted text/borders, probe small orthogonal offsets before
    // falling back to the full 2D ring search.
    fn refine_1d(&self, dx: i32, dy: i32) -> Option<(i32, i32)> {
        let base_score = self.rank_with(dx, dy, 1, 4);
        let mut best: Option<(u64, i32, i32)> = None;
        for off in -24..=24 {
            if off == 0 {
                continue;
            }
            let (cx, cy) = if dy == 0 { (dx, off) } else { (off, dy) };
            if cx.unsigned_abs() as usize * 5 > self.w * 2
                || cy.unsigned_abs() as usize * 5 > self.h * 2
            {
                continue;
            }
            let score = self.rank_with(cx, cy, 1, 4);
            if score > base_score && best.is_none_or(|b| score > b.0) {
                best = Some((score, cx, cy));
            }
        }
        best.map(|(_, cx, cy)| (cx, cy))
    }

    fn displacement_2d(&self, remaining_steps: &mut usize) -> Option<(i32, i32)> {
        if *remaining_steps == 0 {
            return None;
        }
        let anchors = self.pick_anchors_2d(ANCHORS_2D);
        if anchors.len() < 2 {
            return None;
        }
        self.search_ring_2d(&anchors, RADIUS_2D_TINY, 0, remaining_steps)
            .or_else(|| {
                self.search_ring_2d(
                    &anchors[..anchors.len().min(8)],
                    RADIUS_2D_NEAR,
                    RADIUS_2D_TINY,
                    remaining_steps,
                )
            })
            .or_else(|| {
                self.search_ring_2d(
                    &anchors[..anchors.len().min(6)],
                    RADIUS_2D_FAR,
                    RADIUS_2D_NEAR,
                    remaining_steps,
                )
            })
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

    // A stationary overlay can be surrounded by changed pixels on both
    // sides. Cropping a row at its outer edges then keeps the whole overlay.
    // Split only residual literals, and only within the existing op budget.
    fn omit_static_tiles(&self, patches: &mut Vec<Band>, origin: (i32, i32), room: usize) {
        const MIN_BYTES: usize = 4096;
        let bytes = |b: &Band| (b.right - b.left) * (b.bottom - b.top);
        if !patches.iter().any(|b| bytes(b) >= MIN_BYTES) {
            return;
        }
        let mut reduced = Vec::with_capacity(patches.len());
        let mut saved = 0;
        for &band in patches.iter() {
            if bytes(&band) < MIN_BYTES {
                reduced.push(band);
                continue;
            }
            for top in (band.top..band.bottom).step_by(8) {
                let bottom = (top + 8).min(band.bottom);
                let mut start = band.left;
                for left in (band.left..band.right).step_by(64) {
                    let right = (left + 64).min(band.right);
                    let tile = Band {
                        left,
                        right,
                        top,
                        bottom,
                    };
                    if self.matches(tile, origin.0, origin.1) {
                        if start < left {
                            push(
                                &mut reduced,
                                Band {
                                    left: start,
                                    right: left,
                                    top,
                                    bottom,
                                },
                            );
                        }
                        saved += bytes(&tile);
                        start = right;
                    }
                    if reduced.len() > room {
                        return;
                    }
                }
                if start < band.right {
                    push(
                        &mut reduced,
                        Band {
                            left: start,
                            top,
                            bottom,
                            ..band
                        },
                    );
                }
            }
        }
        if reduced.len() <= room && saved > 64 + 28 * reduced.len().saturating_sub(patches.len()) {
            *patches = reduced;
        }
    }

    fn matches(&self, b: Band, dx: i32, dy: i32) -> bool {
        let x = b.left / 4;
        let w = (b.right - b.left) / 4;
        (b.top..b.bottom).all(|y| {
            let to = y * self.w + x;
            let from = (y as i32 + dy) as usize * self.stride + (x as i32 + dx) as usize;
            self.new[to..to + w].as_flattened() == self.old[from..from + w].as_flattened()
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
    remaining_2d_steps: &mut usize,
) -> Option<Plan> {
    plan_inner(
        surface,
        rect,
        pixels,
        budget,
        stats,
        false,
        remaining_2d_steps,
    )
}

pub(super) fn plan_omitting(
    surface: &Surface,
    rect: Rect,
    pixels: &[u8],
    budget: usize,
    stats: &mut DeltaStats,
    remaining_2d_steps: &mut usize,
) -> Option<Plan> {
    plan_inner(
        surface,
        rect,
        pixels,
        budget,
        stats,
        true,
        remaining_2d_steps,
    )
}

/// Test a displacement from geometry, a Copy or an earlier patch without
/// searching. Only exact matches on the current root can become copies.
pub(super) fn reuse_hint(
    surface: &Surface,
    rect: Rect,
    pixels: &[u8],
    dx: i32,
    dy: i32,
    budget: usize,
    stats: &mut DeltaStats,
) -> Option<(Vec<Blit>, Vec<Band>)> {
    let w = rect.size.w as usize;
    let h = rect.size.h as usize;
    let root_w = surface.info.size.w as i32;
    let root_h = surface.info.size.h as i32;
    if budget < 2 || w * h < 1024 || (dx == 0 && dy == 0) {
        return None;
    }
    // A same-frame hint may refer to the left of or above a thin strip.
    // Keep old anchored at the full root and pass absolute offsets to matches.
    let view = View {
        old: surface.data.as_chunks::<4>().0,
        new: pixels.as_chunks::<4>().0,
        stride: surface.info.size.w as usize,
        w,
        h,
    };
    let left = (-rect.x - dx).max(0) as usize;
    let right = ((root_w - rect.x - dx).max(0) as usize).min(w);
    let top = (-rect.y - dy).max(0) as usize;
    let bottom = ((root_h - rect.y - dy).max(0) as usize).min(h);
    if left >= right || top >= bottom {
        return None;
    }
    let overlap = (right - left) * (bottom - top);
    if overlap < 1024 || overlap * 4 < w * h {
        return None;
    }
    // A stale direction can still copy most of a plain terminal background.
    // Before letting it suppress a search, sample *changed* pixels. This is
    // only a rejection test; every accepted tile is still compared in full.
    if w >= 64 && h >= 64 && w * h >= MIN_AREA {
        let mut changed = 0;
        let mut matched = 0;
        for (x, y) in samples(right - left, bottom - top) {
            let (x, y) = (x + left, y + top);
            let px = view.new[y * w + x];
            let ox = rect.x + x as i32;
            let oy = rect.y + y as i32;
            if px != view.old[oy as usize * view.stride + ox as usize] {
                changed += 1;
                if px == view.old[(oy + dy) as usize * view.stride + (ox + dx) as usize] {
                    matched += 1;
                }
            }
        }
        if matched == 0 || matched * 4 < changed * 3 {
            return None;
        }
        // A separately damaged client may have moved intact, with its
        // previous edges outside this patch. Preserve the entire copy.
        if overlap == w * h
            && view.matches(
                Band {
                    left: 0,
                    right: w * 4,
                    top: 0,
                    bottom: h,
                },
                rect.x + dx,
                rect.y + dy,
            )
        {
            stats.translated += overlap;
            let blit = Blit {
                sx: rect.x + dx,
                sy: rect.y + dy,
                to: rect,
            };
            return Some((vec![blit], vec![]));
        }
        // On the main window patch, anchor tiles at the translated overlap
        // just as a search would. A tile straddling the exposed edge would
        // otherwise resend moving pixels. Narrow fragments still need the
        // full root as their source, often outside the patch itself.
        let ax = dx.unsigned_abs() as usize;
        let ay = dy.unsigned_abs() as usize;
        if ax < w && ay < h && (w - ax) * (h - ay) * 4 >= w * h * 3 {
            let local = View {
                old: surface.data[surface.at(rect.x, rect.y)..]
                    .as_chunks::<4>()
                    .0,
                ..view
            };
            return rectangles(&local, rect, dx, dy, budget, stats, true);
        }
    }
    let mut patches = Vec::new();
    let mut copies = Vec::new();
    let push_patch = |patches: &mut Vec<Band>, band: Band| {
        if band.left >= band.right || band.top >= band.bottom {
            return;
        }
        if view.matches(band, rect.x, rect.y) {
            return;
        }
        push(patches, band);
    };
    if top > 0 {
        push_patch(
            &mut patches,
            Band {
                left: 0,
                right: w * 4,
                top: 0,
                bottom: top,
            },
        );
    }
    if bottom < h {
        push_patch(
            &mut patches,
            Band {
                left: 0,
                right: w * 4,
                top: bottom,
                bottom: h,
            },
        );
    }
    if left > 0 {
        push_patch(
            &mut patches,
            Band {
                left: 0,
                right: left * 4,
                top,
                bottom,
            },
        );
    }
    if right < w {
        push_patch(
            &mut patches,
            Band {
                left: right * 4,
                right: w * 4,
                top,
                bottom,
            },
        );
    }
    let mut copied = 0usize;
    let step_y = if h < 32 { 4 } else { 8 };
    for y in (top..bottom).step_by(step_y) {
        let mut band = Band {
            left: left * 4,
            right: right * 4,
            top: y,
            bottom: (y + step_y).min(bottom),
        };
        if view.matches(band, rect.x + dx, rect.y + dy) {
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
                let matched = view.matches(tile, rect.x + dx, rect.y + dy);
                if let Some(previous) = last
                    && previous != matched
                {
                    if previous {
                        push(&mut copies, band);
                    } else {
                        push_patch(&mut patches, band);
                    }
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
            if last? {
                push(&mut copies, band);
            } else {
                push_patch(&mut patches, band);
            }
        }
        if copies.len() + patches.len() > budget.min(MAX_PARTS) {
            return None;
        }
    }
    if copied < 1024 || copied * 4 < w * h || copied * 4 < 64 + (copies.len() + patches.len()) * 28
    {
        return None;
    }
    let mut blits: Vec<Blit> = copies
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
    order_blits(&mut blits);
    view.omit_static_tiles(
        &mut patches,
        (rect.x, rect.y),
        budget.min(MAX_PARTS) - blits.len(),
    );
    stats.translated += copied;
    Some((blits, patches))
}

/// Layers have their own coordinate space, stride and alpha. A repeated grid
/// can nominate a false motion, so validate *all* four bytes before copying.
/// Layer commands are sequential, unlike a multi-blit ROOT copy. Do not emit
/// a plan that would require the receiver to snapshot a cycle.
pub(super) fn layer_plan(
    layer: &crate::Layer,
    rect: Rect,
    pixels: &[u8],
    budget: usize,
    stats: &mut DeltaStats,
    previous: Option<(i32, i32)>,
    remaining: &mut usize,
) -> Option<Plan> {
    let w = rect.size.w as usize;
    let h = rect.size.h as usize;
    if budget < 2 || w < 64 || h < 64 || w * h < MIN_AREA || stats.searches >= 8 {
        return None;
    }
    stats.searches += 1;
    let view = View {
        old: layer.data[layer.at(rect.x, rect.y)..].as_chunks::<4>().0,
        new: pixels.as_chunks::<4>().0,
        stride: layer.info.size.w as usize,
        w,
        h,
    };
    let (dx, dy) = previous
        .filter(|&(x, y)| view.rank_with(x, y, 1, 64) != 0)
        .or_else(|| {
            view.displacement(true)
                .filter(|&(x, y)| view.rank(x, y) != 0)
        })
        .or_else(|| view.displacement_2d(remaining))?;
    stats.candidates += 1;
    let saved = stats.translated;
    let (blits, bands) = rectangles(&view, rect, dx, dy, budget, stats, true)?;
    if !crate::copy_in_order(&blits) {
        stats.translated = saved;
        return None;
    }
    Some(Plan::Areas(blits, bands))
}

fn plan_inner(
    surface: &Surface,
    rect: Rect,
    pixels: &[u8],
    budget: usize,
    stats: &mut DeltaStats,
    omit_unchanged: bool,
    remaining_2d_steps: &mut usize,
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
    let mut counted = false;
    if let Some((dx, dy)) = view.displacement(false) {
        stats.candidates += 1;
        counted = true;
        let saved_translated = stats.translated;
        if let Some((blits, bands)) = rectangles(&view, rect, dx, dy, budget, stats, omit_unchanged)
        {
            let copied_1d = stats.translated - saved_translated;
            let overlap = (w - dx.unsigned_abs() as usize) * (h - dy.unsigned_abs() as usize);
            // If >5% of the overlap failed to match 1D (common when a flat terminal
            // body satisfies the 1D threshold while text/titlebar drifted vertically),
            // check whether a 2D displacement reuses substantially more pixels.
            if copied_1d * 100 < overlap * 95
                && let Some((dx2, dy2)) = view
                    .refine_1d(dx, dy)
                    .or_else(|| view.displacement_2d(remaining_2d_steps))
                && (dx2, dy2) != (dx, dy)
            {
                stats.translated = saved_translated;
                if let Some((blits2, bands2)) =
                    rectangles(&view, rect, dx2, dy2, budget, stats, omit_unchanged)
                {
                    let copied_2d = stats.translated - saved_translated;
                    if copied_2d > copied_1d + 1024 {
                        return Some(Plan::Areas(blits2, bands2));
                    }
                }
                stats.translated = saved_translated + copied_1d;
            }
            return Some(Plan::Areas(blits, bands));
        }
        stats.translated = saved_translated;
        // Broken lines, overlays and subpixel rounding can fragment a highly
        // accurate displacement into thousands of rectangles. One lossless
        // patch keeps the exact matches and supplies all remaining colors.
        if let Some(sparse) = view.sparse(rect, pixels, dx, dy) {
            return Some(Plan::Sparse(sparse));
        }
    }
    // 2D diagonal motion fallback (e.g. redirected 32-bit windows under +Composite).
    // Uses Op::Copy + Op::Patch so all existing clients replay losslessly with zero wire change.
    let (dx, dy) = view.displacement_2d(remaining_2d_steps)?;
    if !counted {
        stats.candidates += 1;
    }
    let (blits, bands) = rectangles(&view, rect, dx, dy, budget, stats, true)?;
    Some(Plan::Areas(blits, bands))
}

// Kahn topological order so no earlier destination overlaps any later source.
// Matches `copy_in_order` on the decoder so replay needs no snapshot when acyclic.
fn order_blits(blits: &mut [Blit]) {
    let n = blits.len();
    if n <= 1 || n > MAX_PARTS {
        return;
    }
    let mut indeg = [0u8; MAX_PARTS];
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for i in 0..n {
        let d = blits[i].to;
        for (j, b) in blits.iter().enumerate() {
            if i == j {
                continue;
            }
            if d.x < b.sx + b.to.size.w as i32
                && b.sx < d.x + d.size.w as i32
                && d.y < b.sy + b.to.size.h as i32
                && b.sy < d.y + d.size.h as i32
            {
                // Destination i overwrites source j, so j must run before i.
                adj[j].push(i);
                indeg[i] += 1;
            }
        }
    }
    let mut queue: Vec<usize> = (0..n).filter(|&i| indeg[i] == 0).collect();
    let mut order = Vec::with_capacity(n);
    while let Some(u) = queue.pop() {
        order.push(u);
        for &v in &adj[u] {
            indeg[v] -= 1;
            if indeg[v] == 0 {
                queue.push(v);
            }
        }
    }
    if order.len() == n {
        let old = blits.to_owned();
        for (dst, idx) in blits.iter_mut().zip(order) {
            *dst = old[idx];
        }
    }
}

fn rectangles(
    view: &View<'_>,
    rect: Rect,
    dx: i32,
    dy: i32,
    budget: usize,
    stats: &mut DeltaStats,
    omit_unchanged: bool,
) -> Option<(Vec<Blit>, Vec<Band>)> {
    let (w, h) = (view.w, view.h);
    let diagonal = dx != 0 && dy != 0;
    let skip_static = diagonal || omit_unchanged;
    // Intersect the patch with its translation. Sources never escape
    // the authorized patch, including when it lies at a window edge.
    let left = (-dx).max(0) as usize;
    let right = w - dx.max(0) as usize;
    let top = (-dy).max(0) as usize;
    let bottom = h - dy.max(0) as usize;
    let minimum = if skip_static {
        (w * h / 4).max(MIN_AREA)
    } else {
        w * h * 3 / 5
    };
    if (right - left) * (bottom - top) < minimum {
        return None;
    }
    let mut patches = Vec::new();
    let mut copies = Vec::new();
    let push_patch = |patches: &mut Vec<Band>, band: Band| {
        if band.left >= band.right || band.top >= band.bottom {
            return;
        }
        // In 2D or multi-band mode, skip unchanged static background regions.
        if skip_static && view.matches(band, 0, 0) {
            return;
        }
        push(patches, band);
    };
    if dy < 0 {
        push_patch(
            &mut patches,
            Band {
                left: 0,
                right: w * 4,
                top: 0,
                bottom: top,
            },
        );
    } else if dy > 0 {
        push_patch(
            &mut patches,
            Band {
                left: 0,
                right: w * 4,
                top: bottom,
                bottom: h,
            },
        );
    }
    if dx < 0 {
        push_patch(
            &mut patches,
            Band {
                left: 0,
                right: left * 4,
                top,
                bottom,
            },
        );
    } else if dx > 0 {
        push_patch(
            &mut patches,
            Band {
                left: right * 4,
                right: w * 4,
                top,
                bottom,
            },
        );
    }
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
                    if previous {
                        push(&mut copies, band);
                    } else {
                        push_patch(&mut patches, band);
                    }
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
            if last? {
                push(&mut copies, band);
            } else {
                push_patch(&mut patches, band);
            }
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
    let mut blits: Vec<Blit> = copies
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
    if diagonal {
        order_blits(&mut blits);
    } else {
        blits.sort_unstable_by_key(|b| match (dx.signum(), dy.signum()) {
            (1, _) => b.to.x - rect.x,
            (-1, _) => rect.x + w as i32 - (b.to.x + b.to.size.w as i32),
            (_, 1) => b.to.y - rect.y,
            _ => rect.y + h as i32 - (b.to.y + b.to.size.h as i32),
        });
    }
    view.omit_static_tiles(&mut patches, (0, 0), budget.min(MAX_PARTS) - blits.len());
    stats.translated += copied;
    Some((blits, patches))
}
