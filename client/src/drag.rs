//! Local presentation of server-confirmed moves. Authoritative pixels, dirty
//! history, stamps, hit testing and input always use the unmodified Desktop.
use std::time::{Duration, Instant};
use xb_protocol::{Handle, LayerPlacement, MAX_SCENE_CLIPS, Rect, Size, Stamp};
use xb_raster::Desktop;

pub const MAX_AGE: Duration = Duration::from_millis(80);
pub type MoveHint = (Stamp, Handle, Instant);

#[derive(Clone, Copy)]
pub struct Anchor {
    down: Stamp,
    layer: Handle,
    size: Size,
    offset: (i32, i32),
}

fn bounds(p: &LayerPlacement, size: Size) -> Rect {
    Rect {
        x: p.x.into(),
        y: p.y.into(),
        size,
    }
}

fn overlaps(a: Rect, b: Rect) -> bool {
    a.x < b.x + b.size.w as i32
        && b.x < a.x + a.size.w as i32
        && a.y < b.y + b.size.h as i32
        && b.y < a.y + a.size.h as i32
}

impl Anchor {
    pub fn press(d: &Desktop, (x, y): (u16, u16)) -> Option<Self> {
        if d.has_preview_overlay() {
            return None;
        }
        let point = Rect {
            x: x.into(),
            y: y.into(),
            size: Size { w: 1, h: 1 },
        };
        for p in d.scene().iter().rev() {
            let (info, _) = d.layer(p.layer)?;
            if p.opacity == 0
                || !overlaps(bounds(p, info.size), point)
                || !(p.clip.is_empty() || p.clip.iter().any(|&r| overlaps(r, point)))
            {
                continue;
            }
            return Some(Self {
                down: d.stamp(),
                layer: p.layer,
                size: info.size,
                offset: (point.x - i32::from(p.x), point.y - i32::from(p.y)),
            });
        }
        None
    }

    pub fn project(
        &self,
        d: &Desktop,
        pointer: (u16, u16),
        (stamp, h, at): MoveHint,
        now: Instant,
    ) -> Option<Vec<LayerPlacement>> {
        if h != self.layer
            || d.stamp() != stamp
            || self.down.epoch != stamp.epoch
            || self.down.frame >= stamp.frame
            || now.checked_duration_since(at)? >= MAX_AGE
            || d.has_preview_overlay()
            || d.layer(h)?.0.size != self.size
        {
            return None;
        }
        let canvas = d.image()?.0;
        let i = d.scene().iter().position(|p| p.layer == h)?;
        let old = bounds(&d.scene()[i], self.size);
        let new = Rect {
            x: i32::from(pointer.0) - self.offset.0,
            y: i32::from(pointer.1) - self.offset.1,
            size: self.size,
        };
        old.checked(canvas).ok()?;
        new.checked(canvas).ok()?;
        let (dx, dy) = (new.x - old.x, new.y - old.y);
        if (dx == 0 && dy == 0) || dx.abs().max(dy.abs()) > 128 {
            return None;
        }
        let mut scene = d.scene().to_vec();
        // XBL1 clips already exclude higher siblings. Never uncover arbitrary
        // shaped windows or translate a hole caused by an overlapping panel.
        for (j, p) in scene.iter_mut().enumerate() {
            if i == j {
                continue;
            }
            let info = d.layer(p.layer)?.0;
            let rect = bounds(p, info.size);
            if j > i {
                if overlaps(rect, old) || overlaps(rect, new) {
                    return None;
                }
            } else if overlaps(rect, old) && !p.clip.is_empty() {
                // Only fill the old footprint in a known opaque desktop plane.
                if j != 0
                    || rect != canvas.full()
                    || p.opacity != 255
                    || !info.opaque
                    || p.clip.len() >= MAX_SCENE_CLIPS
                {
                    return None;
                }
                p.clip.push(old);
            }
        }
        let target = &mut scene[i];
        target.x = new.x.try_into().ok()?;
        target.y = new.y.try_into().ok()?;
        for r in &mut target.clip {
            r.x += dx;
            r.y += dy;
            r.checked(canvas).ok()?;
        }
        Some(scene)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::damage::Damage;
    use xb_protocol::{Frame, Op, ROOT, decode_frame, encode_frame};

    #[test]
    fn confirmed_projection_expires_without_mutating_geometry_or_pixels() {
        let size = Size { w: 320, h: 180 };
        let tile = Size { w: 30, h: 20 };
        let layer = Handle {
            id: 193,
            generation: 7,
        };
        let at = |x: i16| LayerPlacement {
            layer,
            x,
            y: 20,
            opacity: 255,
            clip: vec![Rect {
                x: x.into(),
                y: 20,
                size: tile,
            }],
        };
        let frame = |n, ops| Frame {
            stamp: Stamp { epoch: 3, frame: n },
            base: n - 1,
            size,
            ops,
        };
        let mut d = Desktop::new(3).unwrap();
        d.apply(&frame(
            1,
            vec![
                Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: vec![255; size.pixels().unwrap() * 4],
                },
                Op::CreateLayer {
                    layer,
                    size: tile,
                    opaque: true,
                },
                Op::UpdateLayer {
                    layer,
                    rect: tile.full(),
                    data: [12, 34, 56, 255].repeat(tile.pixels().unwrap()),
                },
                Op::SetScene(vec![at(20)]),
            ],
        ))
        .unwrap();
        let press = Anchor::press(&d, (23, 22)).unwrap();
        assert!(Anchor::press(&d, (0, 0)).is_none());
        let update = frame(
            2,
            vec![Op::SetScene(vec![at(24)]), Op::InteractiveMove(layer)],
        );
        let mut packet = encode_frame(&update).unwrap();
        assert_eq!(decode_frame(&packet).unwrap(), update);
        d.apply(&update).unwrap();
        let mut damage = Damage::default();
        damage.committed(&update);
        damage.take_pending();
        let hint = damage.interactive.unwrap();
        let now = hint.2;
        let scene = press.project(&d, (83, 62), hint, now).unwrap();
        assert_eq!((scene[0].x, scene[0].y), (80, 60));
        assert_eq!((scene[0].clip[0].x, scene[0].clip[0].y), (80, 60));
        let (_, pixels) = d.present_scene(&scene).unwrap();
        let offset = |x: usize, y: usize| 4 * (y * 320 + x);
        assert_eq!(pixels[offset(80, 60)], 12);
        assert_eq!(pixels[offset(24, 20)], 255);
        assert_eq!(d.scene(), &[at(24)]);
        assert_eq!(d.composited_pixels().unwrap().1[offset(24, 20)], 12);
        assert_eq!(d.stamp(), update.stamp);
        assert!(press.project(&d, (83, 62), hint, now + MAX_AGE).is_none());
        assert!(press.project(&d, (300, 62), hint, now).is_none());
        assert!(press.project(&d, (0, 0), hint, now).is_none());
        assert!(
            press
                .project(
                    &d,
                    (83, 62),
                    (
                        hint.0,
                        Handle {
                            generation: 2,
                            ..layer
                        },
                        now
                    ),
                    now
                )
                .is_none()
        );
        assert!(
            Anchor::press(&d, (25, 22))
                .unwrap()
                .project(&d, (83, 62), hint, now)
                .is_none()
        );
        let mut bad = update.clone();
        bad.base = 0;
        assert!(encode_frame(&bad).is_err());
        bad.base = 2;
        bad.stamp.frame = 3;
        bad.ops.push(Op::InteractiveMove(layer));
        assert!(encode_frame(&bad).is_err());
        assert!(d.apply(&bad).is_err());
        assert_eq!(d.stamp(), update.stamp);
        *packet.body.last_mut().unwrap() ^= 1;
        assert!(decode_frame(&packet).is_err());
        damage.committed(&frame(3, vec![Op::SetScene(vec![at(31)])]));
        assert!(damage.interactive.is_none());
    }
}
