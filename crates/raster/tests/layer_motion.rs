//! Synthetic high-detail pans. No application screenshots are required.
use xb_protocol::*;
use xb_raster::Desktop;

const L: Handle = Handle {
    id: 3,
    generation: 7,
};
const RECT: Rect = Rect {
    x: 7,
    y: 9,
    size: Size { w: 1479, h: 193 },
};
const SIZE: Size = Size { w: 1512, h: 224 };

fn frame(n: u64, ops: Vec<Op>) -> Frame {
    Frame {
        stamp: Stamp { epoch: 2, frame: n },
        base: n - 1,
        size: SIZE,
        ops,
    }
}

fn layer(dx: i32, dy: i32, opaque: bool) -> Op {
    let mut data = Vec::new();
    for y in 0..RECT.size.h as i32 {
        for x in 0..RECT.size.w as i32 {
            let v = ((x + dx) as u32).wrapping_mul(23377) ^ ((y + dy) as u32).wrapping_mul(102221);
            let a = if opaque { 255 } else { 128 + (v % 128) as u8 };
            data.extend_from_slice(&[
                (v & 127) as u8,
                ((v >> 8) & 127) as u8,
                ((v >> 16) & 127) as u8,
                a,
            ]);
        }
    }
    Op::UpdateLayer {
        layer: L,
        rect: RECT,
        data,
    }
}

fn baseline(opaque: bool) -> Desktop {
    let mut d = Desktop::new(2).unwrap();
    d.apply(&frame(
        1,
        vec![
            Op::Patch {
                dst: ROOT,
                rect: SIZE.full(),
                bgra: vec![255; SIZE.pixels().unwrap() * 4],
            },
            Op::CreateLayer {
                layer: L,
                size: SIZE,
                opaque,
            },
            layer(0, 0, opaque),
            Op::SetScene(vec![LayerPlacement {
                layer: L,
                x: -4,
                y: 1,
                clip: vec![],
                opacity: 255,
            }]),
        ],
    ))
    .unwrap();
    d
}

#[test]
fn exact_layer_pans_across_large_steps_and_overlapping_updates() {
    for opaque in [true, false] {
        let mut encoder = baseline(opaque);
        let mut receiver = encoder.clone();
        let mut expected = encoder.clone();
        for (i, (x, y)) in [(16, 0), (656, 0), (16, 0), (16, 50), (16, 0), (37, 16)]
            .into_iter()
            .enumerate()
        {
            let mut f = frame(i as u64 + 2, vec![layer(x, y, opaque)]);
            if i == 1 {
                // A local change on a translated background must not be lost.
                let Op::UpdateLayer { data, .. } = &mut f.ops[0] else {
                    unreachable!()
                };
                data[5000 + 4 * 1479 * 32 + usize::from(!opaque) * 3] ^= 1;
            }
            if i == 4 {
                f.ops.push(layer(26, 0, opaque));
            }
            expected.apply(&f).unwrap();
            let original = estimate_frame_body_bytes(&f).unwrap();
            let stats = encoder
                .compact_motion_with_layers(&mut f, None, true)
                .unwrap();
            assert!(stats.translated > 0, "{i} {stats:?}");
            assert!(f.ops.iter().any(|op| matches!(op, Op::CopyLayer { .. })));
            assert!(estimate_frame_body_bytes(&f).unwrap() < original);
            let pkt = live::encode_live_with(&f, true).unwrap();
            let decoded = live::decode_live(&pkt).unwrap();
            assert_eq!(decoded, f);
            receiver.apply(&decoded).unwrap();
            assert!(expected.layer_data(L) == receiver.layer_data(L));
            assert!(expected.composited_bgra() == receiver.composited_bgra());
            assert!(expected.layer_data(L) == encoder.layer_data(L));
        }
    }
}

#[test]
fn old_peer_and_exhausted_budget_keep_literal_layer_updates() {
    for enabled in [false, true] {
        let mut encoder = baseline(true);
        let mut ops = vec![];
        if enabled {
            ops.resize(
                MAX_OPS - 1,
                Op::Fill {
                    dst: ROOT,
                    rect: Size { w: 1, h: 1 }.full(),
                    rgb: 0,
                },
            );
        }
        ops.push(layer(32, 0, true));
        let mut f = frame(2, ops);
        encoder
            .compact_motion_with_layers(&mut f, None, enabled)
            .unwrap();
        assert!(matches!(
            f.ops.last(),
            Some(Op::UpdateLayer { rect: RECT, .. })
        ));
    }
}

#[test]
fn layer_copy_rejects_stale_and_out_of_bounds_and_reset() {
    let b = Blit {
        sx: 1,
        sy: 1,
        to: Rect {
            x: 1,
            y: 1,
            size: Size { w: 20, h: 20 },
        },
    };
    let op = |layer, blit| Op::CopyLayer { layer, blit };
    let mut reset = frame(
        1,
        vec![
            Op::Patch {
                dst: ROOT,
                rect: SIZE.full(),
                bgra: vec![255; SIZE.pixels().unwrap() * 4],
            },
            op(L, b),
        ],
    );
    assert!(encode_frame(&reset).is_err());
    assert!(baseline(true).apply(&reset).is_err());
    for bad in [
        op(Handle { generation: 4, ..L }, b),
        op(L, Blit { sx: -1, ..b }),
        op(L, Blit { sy: 220, ..b }),
        op(
            L,
            Blit {
                to: Rect { x: 1500, ..b.to },
                ..b
            },
        ),
    ] {
        reset = frame(2, vec![bad]);
        assert!(baseline(true).apply(&reset).is_err());
    }
}

#[test]
fn covering_opaque_layer_can_be_borrowed_until_clipped_or_translucent() {
    let mut d = baseline(true);
    let full = SIZE.full();
    let scene = |clip, opacity| {
        Op::SetScene(vec![LayerPlacement {
            layer: L,
            x: 0,
            y: 0,
            clip,
            opacity,
        }])
    };
    let _ = d.composited_bgra().unwrap();
    d.apply(&frame(2, vec![scene(vec![full], 255)])).unwrap();
    let ptr = d.layer_data(L).unwrap().as_ptr();
    assert_eq!(d.composited_pixels().unwrap().1.as_ptr(), ptr);
    assert_eq!(d.composited_bgra().unwrap().1.as_ptr(), ptr);
    d.apply(&frame(
        3,
        vec![Op::Fill {
            dst: ROOT,
            rect: full,
            rgb: 0x112233,
        }],
    ))
    .unwrap();
    assert_eq!(d.composited_bgra().unwrap().1.as_ptr(), ptr);
    d.apply(&frame(4, vec![scene(vec![RECT], 255)])).unwrap();
    assert_eq!(
        &d.composited_bgra().unwrap().1[..4],
        &[0x33, 0x22, 0x11, 255]
    );
    d.apply(&frame(5, vec![scene(vec![], 0)])).unwrap();
    assert_eq!(
        &d.composited_bgra().unwrap().1[..4],
        &[0x33, 0x22, 0x11, 255]
    );
}
