//! Opt-in single screen-space underlay. Its only source is the visible
//! desktop at a protocol boundary. A window identity or geometry hint can
//! select a candidate, but only equality with the *current* patch permits
//! a restore. No hidden pixmap, readback from a client, or history hash.
use crate::scene::Scene;
use std::collections::BTreeMap;
use xb_protocol::*;

const LAYER: Handle = Handle {
    id: 1,
    generation: 2,
};
const MIN_PIXELS: usize = 256;

#[derive(Debug, Default)]
pub struct Stats {
    pub tested: usize,
    pub restored: usize,
    pub stored: usize,
    pub moved: usize,
    pub resized: usize,
    pub reparented: usize,
    pub restacked: bool,
}

#[derive(Default)]
pub struct Underlay {
    image: Vec<u8>,
    last: Option<Scene>,
    active: bool,
    // The next operation must refer to the exact confirmed state.
    stamp: Option<Stamp>,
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

impl Underlay {
    /// If the final patch pass removed every write there is no new client
    /// frame. Resource writes are never elided, so only the stamp rolls back.
    pub fn unchanged(&mut self, frame: &Frame) -> Result<()> {
        if !frame.ops.is_empty()
            || frame.base == 0
            || self.stamp != Some(frame.stamp)
            || frame.base.checked_add(1) != Some(frame.stamp.frame)
        {
            return Err(Error::Sequence);
        }
        self.stamp = Some(Stamp {
            epoch: frame.stamp.epoch,
            frame: frame.base,
        });
        Ok(())
    }

    /// Only call for nonempty root-only frames, after the previous Applied.
    /// A lost acknowledgement discards the connection. Invalidate is followed
    /// by a baseline and replaces both sides' entire resource catalogues.
    pub fn plan(&mut self, frame: &mut Frame, scene: Option<Scene>) -> Result<Stats> {
        let mut stats = Stats::default();
        let size = frame.size;
        let pixels = size.pixels()?;
        if pixels > MAX_PIXELS {
            return Err(Error::Limit);
        }
        let prev = std::mem::replace(&mut self.last, scene);
        let last = self.stamp.replace(frame.stamp);
        if frame.base == 0 {
            self.active = false;
            self.image.clear();
            if !matches!(frame.ops.as_slice(),[Op::Patch{dst:ROOT,rect,bgra}] if *rect==size.full()&&bgra.len()==4*pixels)
            {
                return Err(Error::Reset);
            }
            if self.last.is_some()
                && let Op::Patch { bgra, .. } = &frame.ops[0]
            {
                self.image.extend_from_slice(bgra);
            }
            return Ok(stats);
        }
        if last
            != Some(Stamp {
                epoch: frame.stamp.epoch,
                frame: frame.base,
            })
        {
            return Err(Error::Sequence);
        }
        if self.image.is_empty() {
            return Ok(stats);
        }
        if self.image.len() != 4 * pixels {
            return Err(Error::Bounds);
        }
        // Leave enough room for the two additional copy passes. If the
        // original batch is close to the limit use it unchanged.
        let mut ops = 0;
        let mut work = 0;
        let mut prior: Option<Rect> = None;
        for op in &frame.ops {
            if prior.is_some() && !matches!(op, Op::Patch { .. }) {
                return Err(Error::Sequence);
            }
            match op {
                Op::Copy {
                    src: ROOT,
                    dst: ROOT,
                    rects,
                } => {
                    ops += rects.len();
                    for b in rects {
                        work += b.to.checked(size)?;
                    }
                }
                Op::Fill {
                    dst: ROOT, rect, ..
                } => {
                    ops += 1;
                    work += rect.checked(size)?;
                }
                Op::Patch {
                    dst: ROOT,
                    rect,
                    bgra,
                } => {
                    let n = rect.checked(size)?;
                    if n * 4 != bgra.len() {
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
                    ops += 1;
                    work += n;
                }
                _ => return Err(Error::Unsupported),
            }
        }
        if ops + 2 > MAX_OPS || work + 2 * pixels > MAX_WORK {
            if !self.active {
                self.image.clear();
            }
            return Ok(stats);
        }
        if !self.active {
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
            let Op::Patch { rect, bgra, .. } = op else {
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
            } else if ops + save.len() + 3 <= MAX_OPS && stats.stored + n <= pixels {
                for (y, row) in bgra.chunks_exact(width).enumerate() {
                    let p = start + y * stride;
                    self.image[p..p + width].copy_from_slice(row);
                }
                save.push(copy);
                stats.stored += n;
            }
        }
        // XBC1 patches are the final nonoverlapping root damage rectangles.
        // Save only after every restore has read the old layer.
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
