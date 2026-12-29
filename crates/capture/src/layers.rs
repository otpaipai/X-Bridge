//! Opt-in single screen-space underlay. Its only source is the visible
//! desktop at a protocol boundary. A window identity or geometry hint can
//! select a candidate, but only equality with the *current* patch permits
//! a restore. No hidden pixmap, readback from a client, or history hash.
use crate::scene::Scene;
use std::collections::BTreeMap;
use xb_protocol::*;

// XBC1 reserves the last replica slot and the first post-reset generation.
// Generations increase across *all* handles, not just within a slot.
const LAYER: Handle = Handle {
    id: MAX_CAPTURE_SURFACES as u32 - 1,
    generation: 2,
};
const MIN_PIXELS: usize = 256;

pub(crate) fn replica(h: Handle, layers: bool) -> bool {
    h.id > 0
        && h.id < MAX_CAPTURE_SURFACES as u32
        && h.generation > ROOT.generation
        && (!layers || (h.id != LAYER.id && h.generation > LAYER.generation))
}

#[derive(Debug, Default)]
pub struct Stats {
    pub tested: usize,
    pub restored: usize,
    pub stored: usize,
    pub moved: usize,
    pub resized: usize,
    pub reparented: usize,
    pub restacked: bool,
    /// Source minus destination of the largest moving top-level window.
    /// Local candidate only. Geometry is never evidence of a pixel match.
    pub movement: Option<(i32, i32)>,
}

#[derive(Default)]
pub struct Underlay {
    image: Vec<u8>,
    last: Option<Scene>,
    active: bool,
    // The next operation must refer to the exact confirmed state.
    baseline: Option<(Stamp, Size)>,
}

fn blit(rect: Rect) -> Blit {
    Blit {
        sx: rect.x,
        sy: rect.y,
        to: rect,
    }
}

fn stationary(prev: &Scene, now: &Scene, stats: &mut Stats) -> Vec<Rect> {
    let by_id = prev
        .nodes
        .iter()
        .map(|w| (w.id, w))
        .collect::<BTreeMap<_, _>>();
    let mut stable = Vec::new();
    let mut changed = prev.nodes.len() != now.nodes.len();
    let order = |s: &Scene| {
        s.nodes
            .iter()
            .filter(|w| w.parent == Some(0))
            .map(|w| w.id)
            .collect::<Vec<_>>()
    };
    stats.restacked = order(prev) != order(now);
    changed |= stats.restacked;
    let mut largest = 0;
    for w in &now.nodes {
        let Some(old) = by_id.get(&w.id) else {
            changed = true;
            continue;
        };
        let parent_changed =
            old.parent.map(|i| prev.nodes[i].id) != w.parent.map(|i| now.nodes[i].id);
        let moved = (old.geometry.x, old.geometry.y) != (w.geometry.x, w.geometry.y);
        let resized = old.geometry.size != w.geometry.size || old.border != w.border;
        stats.reparented += usize::from(parent_changed);
        stats.moved += usize::from(moved);
        stats.resized += usize::from(resized);
        changed |= moved || resized || parent_changed || old.visible != w.visible;
        if moved && !resized && !parent_changed && w.parent == Some(0) {
            let size = w.geometry.size;
            let area = u64::from(size.w) * u64::from(size.h);
            if area > largest {
                largest = area;
                stats.movement =
                    Some((old.geometry.x - w.geometry.x, old.geometry.y - w.geometry.y));
            }
        }
        // xfwm4 frames, including the stationary desktop frame, may have
        // a Shape bounding region. Their actual borderClip already includes
        // that geometry. Never treat a shape bit as proof of pixel content.
        if !parent_changed && !moved && !resized && (w.parent.is_none() || w.parent == Some(0)) {
            stable.extend_from_slice(&w.visible);
        }
    }
    if changed { stable } else { vec![] }
}

fn candidate(rect: Rect, clips: &[Rect], budget: &mut usize) -> bool {
    // Crossing an ownership boundary can reduce hit rate but cannot change
    // results: the entire candidate, including its edges, must match.
    let x = rect.x + (rect.size.w / 2) as i32;
    let y = rect.y + (rect.size.h / 2) as i32;
    clips.iter().take((*budget).min(clips.len())).any(|clip| {
        *budget -= 1;
        x >= clip.x
            && x < clip.x + clip.size.w as i32
            && y >= clip.y
            && y < clip.y + clip.size.h as i32
    })
}

#[derive(Default)]
struct Cost {
    ops: usize,
    work: usize,
    allocated: usize,
}

// Preserve the command prefix verbatim. Only the final damage bands (including
// patches converted to opaque patterns) can feed a deferred underlay save.
// After these bands, XBC1 permits only root-to-replica saves.
fn check_batch(frame: &Frame) -> Result<Cost> {
    let size = frame.size;
    let valid = |h| h == ROOT || replica(h, true);
    let mut cost = Cost::default();
    let mut prior: Option<Rect> = None;
    let mut saving = false;
    for op in &frame.ops {
        cost.ops += 1;
        let save = matches!(op, Op::Copy { src: ROOT, dst, .. } if replica(*dst, true));
        if saving && !save {
            return Err(Error::Sequence);
        }
        match op {
            Op::Patch {
                dst: ROOT, rect, ..
            }
            | Op::Mask {
                dst: ROOT,
                rect,
                bg: Some(_),
                ..
            } => {
                let n = rect.checked(size)?;
                if let Op::Patch { bgra, .. } = op
                    && bgra.len() != n * 4
                {
                    return Err(Error::Length);
                }
                if let Some(last) = prior
                    && rect.y < last.y + last.size.h as i32
                    && !(rect.y == last.y
                        && rect.size.h == last.size.h
                        && rect.x >= last.x + last.size.w as i32)
                {
                    return Err(Error::Sequence);
                }
                prior = Some(*rect);
                cost.work += n;
            }
            Op::DefineMask(_) => {}
            _ if prior.is_some() && !save => return Err(Error::Sequence),
            Op::Copy { src, dst, rects } if valid(*src) && valid(*dst) => {
                saving = prior.is_some();
                if rects.is_empty() || rects.len() > MAX_OPS {
                    return Err(Error::Length);
                }
                cost.ops += rects.len() - 1;
                for b in rects {
                    if *src == ROOT {
                        Rect {
                            x: b.sx,
                            y: b.sy,
                            size: b.to.size,
                        }
                        .checked(size)?;
                    }
                    cost.work += if *dst == ROOT {
                        b.to.checked(size)?
                    } else {
                        b.to.size.pixels()?
                    };
                }
            }
            Op::Create { dst, size } if replica(*dst, true) => {
                cost.allocated += size.pixels()? * 4;
            }
            Op::Drop(dst) if replica(*dst, true) => {}
            Op::Fill {
                dst: ROOT, rect, ..
            }
            | Op::Logic {
                dst: ROOT, rect, ..
            }
            | Op::Mask {
                dst: ROOT, rect, ..
            } => cost.work += rect.checked(size)?,
            Op::Line {
                dst: ROOT, segment, ..
            } => cost.work += segment.points(size)?.len(),
            _ => return Err(Error::Unsupported),
        }
        if cost.ops > MAX_OPS || cost.work > MAX_WORK || cost.allocated > MAX_CAPTURE_RESOURCES {
            return Err(Error::Limit);
        }
    }
    Ok(cost)
}

impl Underlay {
    /// If the final patch pass removed every write there is no new client
    /// frame. Resource writes are never elided, so only the stamp rolls back.
    pub fn unchanged(&mut self, frame: &Frame) -> Result<()> {
        if !frame.ops.is_empty()
            || frame.base == 0
            || self.baseline != Some((frame.stamp, frame.size))
            || frame.base.checked_add(1) != Some(frame.stamp.frame)
        {
            return Err(Error::Sequence);
        }
        self.baseline = Some((
            Stamp {
                frame: frame.base,
                ..frame.stamp
            },
            frame.size,
        ));
        Ok(())
    }

    /// Advance the tracked baseline across a server-emitted lossless
    /// convergence frame containing only `ROOT` `Op::Patch` operations,
    /// preserving any active underlay object and baseline snapshot.
    pub fn advance_convergence(&mut self, conv: &Frame) -> Result<()> {
        if conv.base == 0
            || conv.ops.is_empty()
            || self.baseline
                != Some((
                    Stamp {
                        frame: conv.base,
                        ..conv.stamp
                    },
                    conv.size,
                ))
            || conv.base.checked_add(1) != Some(conv.stamp.frame)
        {
            return Err(Error::Sequence);
        }
        for op in &conv.ops {
            let Op::Patch {
                dst: ROOT,
                rect,
                bgra,
            } = op
            else {
                return Err(Error::Unsupported);
            };
            let pixels = rect.checked(conv.size)?;
            if bgra.len() != pixels * 4 {
                return Err(Error::Length);
            }
        }
        self.baseline = Some((conv.stamp, conv.size));
        Ok(())
    }

    /// Only call for ordered live frames, before optional delta compaction.
    /// A lost acknowledgement discards the connection. Invalidate is followed
    /// by a baseline and replaces both sides' entire resource catalogues.
    pub fn plan(&mut self, frame: &mut Frame, scene: Option<Scene>) -> Result<Stats> {
        let mut stats = Stats::default();
        let size = frame.size;
        let pixels = size.pixels()?;
        if pixels > MAX_PIXELS {
            return Err(Error::Limit);
        }
        if frame.base == 0 {
            if !matches!(frame.ops.as_slice(),[Op::Patch{dst:ROOT,rect,bgra}] if *rect==size.full()&&bgra.len()==4*pixels)
            {
                return Err(Error::Reset);
            }
            self.active = false;
            self.image.clear();
            self.last = scene;
            self.baseline = Some((frame.stamp, size));
            if self.last.is_some()
                && let Op::Patch { bgra, .. } = &frame.ops[0]
            {
                self.image.extend_from_slice(bgra);
            }
            return Ok(stats);
        }
        let predecessor = Stamp {
            frame: frame.base,
            ..frame.stamp
        };
        if self.baseline != Some((predecessor, size))
            || frame.base.checked_add(1) != Some(frame.stamp.frame)
        {
            return Err(Error::Sequence);
        }
        let mut cost = check_batch(frame)?;
        let prev = std::mem::replace(&mut self.last, scene);
        self.baseline = Some((frame.stamp, size));
        if self.image.is_empty() {
            return Ok(stats);
        }
        if !self.active {
            // The baseline snapshot must precede both the first root write
            // and any higher-generation Create. Never defer it to a later frame.
            if cost.ops + 2 > MAX_OPS
                || cost.work + pixels > MAX_WORK
                || cost.allocated + pixels * 4 > MAX_CAPTURE_RESOURCES
            {
                self.image.clear();
                return Ok(stats);
            }
            cost.ops += 2;
            cost.work += pixels;
            frame.ops.splice(
                ..0,
                [
                    Op::Create { dst: LAYER, size },
                    Op::Copy {
                        src: ROOT,
                        dst: LAYER,
                        rects: vec![blit(size.full())],
                    },
                ],
            );
            self.active = true;
        }
        let (Some(previous), Some(current)) = (prev, self.last.as_ref()) else {
            return Ok(stats);
        };
        let clips = stationary(&previous, current, &mut stats);
        if clips.is_empty() {
            return Ok(stats);
        }
        let mut budget = 65536usize;
        let mut save = Vec::new();
        let stride = size.w as usize * 4;
        for op in &mut frame.ops {
            let Op::Patch {
                dst: ROOT,
                rect,
                bgra,
            } = op
            else {
                continue;
            };
            let n = bgra.len() / 4;
            if n < MIN_PIXELS || !candidate(*rect, &clips, &mut budget) {
                continue;
            }
            let width = rect.size.w as usize * 4;
            let start = rect.y as usize * stride + rect.x as usize * 4;
            stats.tested += n;
            let copy = blit(*rect);
            if bgra.chunks_exact(width).enumerate().all(|(y, row)| {
                let p = start + y * stride;
                self.image[p..p + width] == *row
            }) {
                *op = Op::Copy {
                    src: LAYER,
                    dst: ROOT,
                    rects: vec![copy],
                };
                stats.restored += n;
            } else if cost.ops + save.len() < MAX_OPS && cost.work + stats.stored + n <= MAX_WORK {
                for (y, row) in bgra.chunks_exact(width).enumerate() {
                    let p = start + y * stride;
                    self.image[p..p + width].copy_from_slice(row);
                }
                save.push(copy);
                stats.stored += n;
            }
        }
        // All restores have read the old layer and all original pixmap saves
        // have read the completed root. No root writer can intervene.
        if !save.is_empty() {
            frame.ops.push(Op::Copy {
                src: ROOT,
                dst: LAYER,
                rects: save,
            });
        }
        Ok(stats)
    }
}
