use xb_protocol::*;
use xb_raster::Desktop;

const SIZE: Size = Size { w: 103, h: 181 };
fn frame(n: u64, ops: Vec<Op>) -> Frame {
    Frame {
        stamp: Stamp { epoch: 2, frame: n },
        base: n - 1,
        size: SIZE,
        ops,
    }
}
fn patch(data: &[u8]) -> Op {
    Op::Patch {
        dst: ROOT,
        rect: SIZE.full(),
        bgra: data.to_vec(),
    }
}
fn base() -> (Desktop, Vec<u8>) {
    let image: Vec<_> = (0..SIZE.w * SIZE.h)
        .flat_map(|i| [i as u8, 7, (i / 64) as u8, 255])
        .collect();
    let mut shadow = Desktop::new(2).unwrap();
    let mut f = frame(1, vec![patch(&image)]);
    let original = f.clone();
    assert_eq!(shadow.compact(&mut f).unwrap(), Default::default());
    assert_eq!(f, original);
    (shadow, image)
}

#[test]
fn scroll_then_partial_undo_then_next_write() {
    let (mut shadow, image) = base();
    let mut receiver = shadow.clone();
    let mut original = shadow.clone();
    let mut top = image.clone();
    let p = |x: usize, y: usize| (y * SIZE.w as usize + x) * 4;
    for (x, y) in [(17, 0), (36, 2), (102, 2), (13, 180), (13, 179)] {
        top[p(x, y)] ^= 31;
    }
    let dst = Handle {
        id: 1,
        generation: 7,
    };
    let mut f = frame(
        2,
        vec![
            Op::Copy {
                src: ROOT,
                dst: ROOT,
                rects: vec![Blit {
                    sx: 1,
                    sy: 0,
                    to: Rect {
                        x: 0,
                        y: 10,
                        size: Size { w: 49, h: 60 },
                    },
                }],
            },
            patch(&image), // equal to the last ACK only before the scroll
            patch(&top),
            Op::Create { dst, size: SIZE },
            Op::Copy {
                src: ROOT,
                dst,
                rects: vec![Blit {
                    sx: 0,
                    sy: 0,
                    to: SIZE.full(),
                }],
            },
            patch(&top),
        ],
    );
    original.apply(&f).unwrap();
    let s = shadow.compact(&mut f).unwrap();
    assert_eq!(s.inspected, image.len() * 3 / 4);
    assert_eq!(s.unchanged, 1);
    assert_eq!(s.fragments, 4);
    assert!(s.omitted > image.len() / 2);
    receiver
        .apply(&decode_frame(&encode_frame(&f).unwrap()).unwrap())
        .unwrap();
    assert_eq!(receiver, original);
    assert_eq!(shadow, receiver);
}

#[test]
fn identical_does_not_advance_or_skip_the_next_frame() {
    let (mut shadow, mut image) = base();
    let mut mirror = shadow.clone();
    let mut f = frame(2, vec![patch(&image)]);
    assert_eq!(shadow.compact(&mut f).unwrap().unchanged, 1);
    assert!(f.ops.is_empty());
    assert_eq!(shadow, mirror);
    for b in image.as_chunks_mut::<4>().0 {
        b[2] ^= 8;
    }
    let mut f = frame(2, vec![patch(&image)]);
    assert_eq!(shadow.compact(&mut f).unwrap().omitted, 0);
    mirror.apply(&f).unwrap();
    assert_eq!(shadow, mirror);
    let mut f = frame(3, vec![patch(&image), Op::Drop(ROOT)]);
    let prior = f.clone();
    assert!(shadow.compact(&mut f).is_err());
    assert_eq!(f, prior);
    assert!(shadow.needs_reset());
    assert_eq!(shadow.image(), mirror.image());
    let mut reset = frame(4, vec![patch(&image)]);
    reset.base = 0;
    shadow.compact(&mut reset).unwrap();
    assert_eq!(reset.ops.len(), 1);
    mirror.apply(&reset).unwrap();
    assert_eq!(shadow, mirror);
}

#[test]
fn fragmented_or_full_budget_uses_original_patch() {
    let (shadow, image) = base();
    for full in [true, false] {
        let mut original = shadow.clone();
        let mut data = image.clone();
        for y in (0..if full { 4 } else { 180 }).step_by(2) {
            data[y * SIZE.w as usize * 4] ^= 1;
        }
        let mut ops = vec![];
        if full {
            let b = Blit {
                sx: 0,
                sy: 0,
                to: Size { w: 1, h: 1 }.full(),
            };
            ops.push(Op::Copy {
                src: ROOT,
                dst: ROOT,
                rects: vec![b; MAX_OPS - 1],
            });
        }
        ops.push(patch(&data));
        let mut f = frame(2, ops);
        let prior = f.clone();
        assert_eq!(original.compact(&mut f).unwrap().omitted, 0);
        assert_eq!(f, prior);
        assert_eq!(original.image().unwrap().1, data);
    }
}

#[test]
fn cropped_nonzero_origins_and_irregular_edges_are_exact() {
    let (mut shadow, _) = base();
    let mut receiver = shadow.clone();
    for i in 0..360usize {
        let w = 1 + i * 43 % 100;
        let h = 1 + i * 17 % 143;
        let x = (SIZE.w as usize - w) / 2;
        let y = (SIZE.h as usize - h) / 2;
        let mut bytes = vec![];
        for dy in y..y + h {
            let begin = (dy * SIZE.w as usize + x) * 4;
            bytes.extend_from_slice(&receiver.image().unwrap().1[begin..begin + w * 4]);
        }
        for j in 0..=i % 17 {
            bytes[(j * 17 + i * 173) % (w * h) * 4 + 1] ^= 108;
        }
        let mut f = frame(
            i as u64 + 2,
            vec![Op::Patch {
                dst: ROOT,
                rect: Rect {
                    x: x as i32,
                    y: y as i32,
                    size: Size {
                        w: w as u32,
                        h: h as u32,
                    },
                },
                bgra: bytes,
            }],
        );
        f.base = receiver.stamp().frame;
        f.stamp.frame = f.base + 1;
        let expected = f.clone();
        shadow.compact(&mut f).unwrap();
        let mut truth = receiver.clone();
        truth.apply(&expected).unwrap();
        if !f.ops.is_empty() {
            receiver.apply(&f).unwrap();
        }
        assert_eq!(receiver.image(), truth.image());
        assert_eq!(receiver, shadow);
    }
}

#[test]
fn simd_row_equality_edge_widths_and_tail_bytes_are_exact() {
    for w in [1u32, 7, 8, 9, 15, 16, 17, 23, 24, 31, 32, 33, 63, 64, 65] {
        let size = Size { w, h: 16 };
        let base_img: Vec<u8> = (0..size.pixels().unwrap())
            .flat_map(|i| [(i & 0xff) as u8, 17, ((i * 3) & 0xff) as u8, 255])
            .collect();
        let mut sender = Desktop::new(1).unwrap();
        let mut receiver = Desktop::new(1).unwrap();
        let mut f1 = Frame {
            stamp: Stamp { epoch: 1, frame: 1 },
            base: 0,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: base_img.clone(),
            }],
        };
        sender.compact(&mut f1).unwrap();
        receiver.apply(&f1).unwrap();

        // Test single-byte mutation at start, middle (32-byte boundary), and last pixel.
        for pos in [0usize, (w as usize / 2) * 4, (w as usize - 1) * 4] {
            let mut next = base_img.clone();
            next[8 * w as usize * 4 + pos] ^= 0x5a;
            let mut f2 = Frame {
                stamp: Stamp {
                    epoch: 1,
                    frame: receiver.stamp().frame + 1,
                },
                base: receiver.stamp().frame,
                size,
                ops: vec![Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: next.clone(),
                }],
            };
            let mut truth = receiver.clone();
            truth.apply(&f2).unwrap();
            sender.compact(&mut f2).unwrap();
            receiver.apply(&f2).unwrap();
            assert_eq!(receiver.image(), truth.image(), "w={w} pos={pos}");
            // Reset back to base_img for next probe.
            let mut f3 = Frame {
                stamp: Stamp {
                    epoch: 1,
                    frame: receiver.stamp().frame + 1,
                },
                base: receiver.stamp().frame,
                size,
                ops: vec![Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: base_img.clone(),
                }],
            };
            sender.compact(&mut f3).unwrap();
            receiver.apply(&f3).unwrap();
        }
    }
}
