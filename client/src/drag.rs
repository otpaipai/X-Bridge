//! Local presentation of server-confirmed moves. Authoritative pixels, dirty
//! history, stamps, hit testing and input always use the unmodified Desktop.
use std::time::{Duration, Instant};
use xb_protocol::{Handle, LayerPlacement, Rect, Size, Stamp};
use xb_raster::Desktop;

const MAX_SHIFT: i32 = 128;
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

    /// Covers both the authoritative layer and every in-range projection.
    /// A later pointer event cannot move pixels outside these bounds as
    /// long as the scene stays unchanged.
    pub fn redraw_bounds(&self, d: &Desktop) -> Option<Rect> {
        let canvas = d.image()?.0;
        let p = d.scene().iter().find(|p| p.layer == self.layer)?;
        if d.layer(self.layer)?.0.size != self.size {
            return None;
        }
        let old = bounds(p, self.size);
        let halo = Rect {
            x: old.x - MAX_SHIFT,
            y: old.y - MAX_SHIFT,
            size: Size {
                w: old.size.w + 2 * MAX_SHIFT as u32,
                h: old.size.h + 2 * MAX_SHIFT as u32,
            },
        };
        crate::damage::clip_rect_i64(halo, canvas.full())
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
            || now.saturating_duration_since(at) >= MAX_AGE
            || d.has_preview_overlay()
            || d.layer(h)?.0.size != self.size
        {
            return None;
        }
        let canvas = d.image()?.0;
        let i = d.scene().iter().position(|p| p.layer == h)?;
        let old = bounds(&d.scene()[i], self.size);
        // A partly offscreen source may not carry the missing shape.
        // Saturate at the prediction limit instead of snapping back.
        old.checked(canvas).ok()?;
        let dx = (i32::from(pointer.0) - self.offset.0 - old.x).clamp(-MAX_SHIFT, MAX_SHIFT);
        let dy = (i32::from(pointer.1) - self.offset.1 - old.y).clamp(-MAX_SHIFT, MAX_SHIFT);
        if dx == 0 && dy == 0 {
            return None;
        }
        let mut scene = d.scene().to_vec();
        // Move only the server-provided shape. Sibling clips never grow
        // locally and higher windows remain above the moved layer.
        let target = &mut scene[i];
        target.x = (old.x + dx).try_into().ok()?;
        target.y = (old.y + dy).try_into().ok()?;
        if !target.clip.is_empty() {
            target.clip.retain_mut(|r| {
                r.x += dx;
                r.y += dy;
                if let Some(hit) = crate::damage::clip_rect_i64(*r, canvas.full()) {
                    *r = hit;
                    true
                } else {
                    false
                }
            });
            // An empty clip denotes the entire layer in the renderer.
            if target.clip.is_empty() {
                return None;
            }
        }
        xb_raster::placement_bounds(canvas, self.size, target)?;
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
        let patch = |size: Size| Op::UpdateLayer {
            layer,
            rect: size.full(),
            data: vec![255; size.pixels().unwrap() * 4],
        };
        let mut mixed = frame(2, vec![patch(tile), Op::SetScene(vec![at(24)])]);
        assert!(mixed.append_move_hint(layer));
        assert!(!mixed.append_move_hint(layer));
        assert_eq!(decode_frame(&encode_frame(&mixed).unwrap()).unwrap(), mixed);
        let mut big = frame(
            2,
            vec![patch(Size { w: 256, h: 257 }), Op::SetScene(vec![at(24)])],
        );
        assert!(!big.append_move_hint(layer));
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
        for (x, expected) in [(154, 151), (155, 152), (156, 152), (300, 152)] {
            let scene = press.project(&d, (x, 62), hint, now).unwrap();
            assert_eq!(
                (scene[0].x, scene[0].clip[0].x),
                (expected, i32::from(expected))
            );
        }
        let edge = press.project(&d, (0, 0), hint, now).unwrap();
        assert_eq!((edge[0].x, edge[0].y), (-3, -2));
        assert_eq!(edge[0].clip, vec![Size { w: 27, h: 18 }.full()]);
        let (_, pixels) = d.present_scene(&edge).unwrap();
        assert_eq!(pixels[offset(0, 0)], 12);
        assert_eq!(pixels[offset(27, 0)], 255);
        assert_eq!(pixels[offset(0, 18)], 255);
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
        damage.committed(&frame(3, vec![patch(tile), Op::SetScene(vec![at(24)])]));
        assert_eq!(
            damage.interactive,
            Some((Stamp { epoch: 3, frame: 3 }, layer, now))
        );
        damage.committed(&frame(4, vec![Op::SetScene(vec![at(31)])]));
        assert!(damage.interactive.is_none());
        // A variable-speed circle crosses both canvas edges and the
        // projection limit. A saturated coordinate must never spring back.
        let mut out = Vec::with_capacity(size.pixels().unwrap() * 4);
        let redraw = press.redraw_bounds(&d).unwrap();
        assert_eq!(redraw, Size { w: 182, h: 168 }.full());
        let addr = out.as_ptr();
        for step in 0..128 {
            let phase = f64::from(step) * std::f64::consts::TAU / 128.0;
            let t = phase + 0.75 * phase.sin();
            let x = (80.0 + 80.0 * t.cos()).round() as u16;
            let y = (80.0 + 80.0 * t.sin()).round() as u16;
            let next = press.project(&d, (x, y), hint, now).unwrap();
            assert_eq!(next[0].x, (x as i16 - 3).min(24 + 128));
            assert_eq!(next[0].y, (y as i16 - 2).min(20 + 128));
            assert_eq!(d.present_scene_into(&next, &mut out), Some(size));
            assert_eq!(out.as_ptr(), addr);
            let clip = next[0].clip[0];
            assert_eq!(crate::damage::clip_rect_i64(redraw, clip), Some(clip));
            let idx = offset(clip.x as usize, clip.y as usize);
            assert_eq!(out[idx], 12);
        }
        assert_eq!(d.scene(), &[at(24)]);
        assert_eq!(d.composited_pixels().unwrap().1[offset(24, 20)], 12);
    }
}
