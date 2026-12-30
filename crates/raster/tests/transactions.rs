use xb_protocol::*;
use xb_raster::Desktop;

const SIZE: Size = Size { w: 6, h: 5 };
const P: Handle = Handle {
    id: 17,
    generation: 2,
};

fn frame(n: u64, ops: Vec<Op>) -> Frame {
    Frame {
        stamp: Stamp { epoch: 7, frame: n },
        base: n - 1,
        size: SIZE,
        ops,
    }
}
fn baseline() -> (Desktop, Frame) {
    let bgra = (0..30u8).flat_map(|i| [i, 0, 0, 255]).collect();
    let f = frame(
        1,
        vec![Op::Patch {
            dst: ROOT,
            rect: SIZE.full(),
            bgra,
        }],
    );
    let mut d = Desktop::new(7).unwrap();
    d.apply(&f).unwrap();
    (d, f)
}
fn rect(x: i32, y: i32, w: u32, h: u32) -> Rect {
    Rect {
        x,
        y,
        size: Size { w, h },
    }
}
fn copy(rects: Vec<Blit>) -> Op {
    Op::Copy {
        src: ROOT,
        dst: ROOT,
        rects,
    }
}
fn pixels(d: &Desktop) -> Vec<u8> {
    d.image()
        .unwrap()
        .1
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| p[0])
        .collect()
}

#[test]
fn all_octants_and_endpoint_choices_agree_with_rational_rounding() {
    let size = Size { w: 65, h: 65 };
    for dx in -32i32..=32 {
        for dy in -32i32..=32 {
            for last in [false, true] {
                for bias in [false, true] {
                    let s = Segment {
                        x: 32,
                        y: 32,
                        dx,
                        dy,
                        error: -dx.abs().max(dy.abs()) - i32::from(bias),
                        count: dx.abs().max(dy.abs()) as u32 + u32::from(last),
                    };
                    let points = s.points(size).unwrap();
                    let length = dx.abs().max(dy.abs());
                    assert_eq!(points.len(), length as usize + usize::from(last));
                    for (i, (x, y)) in points.enumerate() {
                        let coord = |delta: i32| {
                            if length == 0 {
                                return 32;
                            }
                            let n = 2 * i as i32 * delta.abs() + length - i32::from(bias);
                            32 + delta.signum() * (n / (2 * length))
                        };
                        assert_eq!((x, y), (coord(dx), coord(dy)), "{s:?}, pixel {i}");
                    }
                }
            }
        }
    }
}

#[test]
fn ordered_xor_and_bad_tail_are_atomic() {
    let (mut d, _) = baseline();
    let origin = pixels(&d);
    let xor = Logic {
        and: 0xffffff,
        xor: 0x1c7ef0,
    };
    let s = Segment {
        x: 0,
        y: 0,
        dx: 4,
        dy: 2,
        error: -4,
        count: 5,
    };
    let line = Op::Line {
        dst: ROOT,
        logic: xor,
        segment: s,
    };
    let inverse = Op::Logic {
        dst: ROOT,
        logic: xor,
        rect: SIZE.full(),
    };
    let f = frame(
        2,
        vec![line.clone(), inverse.clone(), line.clone(), inverse.clone()],
    );
    d.apply(&decode_frame(&encode_frame(&f).unwrap()).unwrap())
        .unwrap();
    assert_eq!(origin, pixels(&d));
    for (tail, error) in [
        (
            Op::Line {
                dst: ROOT,
                logic: xor,
                segment: Segment { dx: i32::MAX, ..s },
            },
            Error::Bounds,
        ),
        (
            Op::Line {
                dst: ROOT,
                logic: xor,
                segment: Segment { y: i32::MIN, ..s },
            },
            Error::Bounds,
        ),
        (
            Op::Line {
                dst: P,
                logic: xor,
                segment: s,
            },
            Error::Missing,
        ),
        (
            Op::Logic {
                dst: ROOT,
                logic: Logic {
                    and: u32::MAX,
                    xor: 1,
                },
                rect: SIZE.full(),
            },
            Error::Pixels,
        ),
    ] {
        let mut bad = d.clone();
        assert_eq!(
            bad.apply(&frame(3, vec![inverse.clone(), line.clone(), tail])),
            Err(error)
        );
        assert_eq!(bad.stamp(), d.stamp());
        assert!(bad.needs_reset());
        assert_eq!(d.image(), bad.image());
    }
}

#[test]
fn snapshot_swap_differs_from_two_ordered_copies() {
    let a = Blit {
        sx: 0,
        sy: 0,
        to: rect(3, 0, 3, 5),
    };
    let b = Blit {
        sx: 3,
        sy: 0,
        to: rect(0, 0, 3, 5),
    };
    let (mut initial, _) = baseline();
    let mut sequential = initial.clone();
    initial.apply(&frame(2, vec![copy(vec![a, b])])).unwrap();
    sequential
        .apply(&frame(2, vec![copy(vec![a]), copy(vec![b])]))
        .unwrap();
    assert_eq!(&pixels(&initial)[..6], &[3, 4, 5, 0, 1, 2]);
    assert_eq!(&pixels(&sequential)[..6], &[0, 1, 2, 0, 1, 2]);
}

#[test]
fn overlap_all_directions_match_source_snapshot() {
    let (d, _) = baseline();
    for sy in 0..=2 {
        for sx in 0..=2 {
            for y in 0..=2 {
                for x in 0..=2 {
                    let b = Blit {
                        sx,
                        sy,
                        to: rect(x, y, 4, 3),
                    };
                    let mut expected = pixels(&d);
                    for row in 0..3 {
                        for col in 0..4 {
                            expected[((y + row) * 6 + x + col) as usize] =
                                ((sy + row) * 6 + sx + col) as u8;
                        }
                    }
                    let mut actual = d.clone();
                    actual.apply(&frame(2, vec![copy(vec![b])])).unwrap();
                    assert_eq!(pixels(&actual), expected, "{b:?}");
                }
            }
        }
    }
}

#[test]
fn rejected_suffix_never_commits_prefix_and_demands_reset() {
    let (mut d, mut fresh) = baseline();
    let mut prior = d.clone();
    prior.invalidate();
    let fill = Op::Fill {
        dst: ROOT,
        rect: SIZE.full(),
        rgb: 0,
    };
    let missing = Op::Drop(P);
    assert_eq!(
        d.apply(&frame(2, vec![fill.clone(), missing])),
        Err(Error::Missing)
    );
    assert_eq!(d, prior);
    assert_eq!(d.apply(&frame(2, vec![fill])), Err(Error::Reset));
    fresh.stamp.frame = 9;
    assert_eq!(d.apply(&fresh), Ok(fresh.stamp));
    assert!(!d.needs_reset());
}

#[test]
fn generation_is_not_reusable_after_drop() {
    let (mut d, _) = baseline();
    let create = Op::Create { dst: P, size: SIZE };
    d.apply(&frame(2, vec![create.clone(), Op::Drop(P)]))
        .unwrap();
    let mut old = d.clone();
    assert_eq!(old.apply(&frame(3, vec![create])), Err(Error::Generation));
    let p2 = Handle { generation: 3, ..P };
    d.apply(&frame(
        3,
        vec![Op::Create {
            dst: p2,
            size: SIZE,
        }],
    ))
    .unwrap();
    assert_eq!(
        d.apply(&frame(4, vec![Op::Drop(P)])),
        Err(Error::Generation)
    );
}

#[test]
fn sequence_epoch_and_reset_boundaries() {
    let (mut d, mut f) = baseline();
    let initial = d.clone();
    f.stamp.epoch = 2;
    f.stamp.frame = 99;
    assert_eq!(d.apply(&f), Err(Error::Sequence));
    assert_eq!(d, initial);
    assert_eq!(d.apply(&frame(3, vec![])), Err(Error::Sequence));
    assert!(d.needs_reset());
    let mut invalid = frame(6, vec![]);
    invalid.base = 0;
    assert_eq!(d.apply(&invalid), Err(Error::Reset));
    assert_eq!(d.stamp().frame, 1);
}

#[test]
fn bounds_and_work_are_checked_before_allocating() {
    let (d, _) = baseline();
    for r in [
        rect(-1, 0, 1, 1),
        rect(0, 1, 0, 1),
        rect(i32::MAX, i32::MIN, u32::MAX, 1),
        rect(6, 0, 1, 1),
    ] {
        assert_eq!(
            d.clone().apply(&frame(
                2,
                vec![Op::Fill {
                    dst: ROOT,
                    rect: r,
                    rgb: 1
                }]
            )),
            Err(Error::Bounds)
        );
    }
    let huge = vec![
        Op::Create {
            dst: P,
            size: Size { w: 8192, h: 8192 },
        },
        Op::Create {
            dst: Handle {
                id: 2,
                generation: 3,
            },
            size: Size { w: 4096, h: 2048 },
        },
    ];
    assert_eq!(d.clone().apply(&frame(2, huge)), Err(Error::Limit));
    let patch = Op::Patch {
        dst: ROOT,
        rect: rect(0, 0, 1, 1),
        bgra: vec![0; 4],
    };
    assert_eq!(d.clone().apply(&frame(2, vec![patch])), Err(Error::Pixels));
    let r = rect(0, 0, 4096, 4096);
    let mut ops = vec![Op::Create {
        dst: P,
        size: r.size,
    }];
    ops.extend(vec![
        Op::Fill {
            dst: P,
            rect: r,
            rgb: 0
        };
        16
    ]);
    assert_eq!(d.clone().apply(&frame(2, ops)), Err(Error::Limit));
}

#[test]
fn local_mask_indices_are_ordered_and_anchored() {
    let (mut desktop, _) = baseline();
    let definition = Op::DefineMask(Bitmap {
        width: 2,
        rows: vec![1, 2],
    });
    let paint = |index, bg| Op::Mask {
        dst: ROOT,
        index,
        fg: 222,
        bg,
        rect: rect(1, 1, 5, 3),
    };
    desktop
        .apply(&frame(2, vec![definition.clone(), paint(0, None)]))
        .unwrap();
    assert_eq!(
        pixels(&desktop),
        [
            0, 1, 2, 3, 4, 5, 6, 222, 8, 222, 10, 222, 12, 13, 222, 15, 222, 17, 18, 222, 20, 222,
            22, 222, 24, 25, 26, 27, 28, 29
        ]
    );
    for ops in [
        vec![paint(0, None)],
        vec![paint(0, Some(1)), definition.clone()],
        vec![definition.clone(), paint(0, None), paint(1, Some(2))],
        vec![definition.clone(), paint(0, Some(0x1000000))],
        vec![
            definition.clone(),
            Op::Mask {
                dst: ROOT,
                index: 0,
                fg: 1,
                bg: None,
                rect: rect(-1, 0, 2, 2),
            },
        ],
        vec![
            definition.clone(),
            Op::Mask {
                dst: ROOT,
                index: 0,
                fg: 1,
                bg: None,
                rect: rect(0, 0, 1, 2),
            },
        ],
        vec![
            Op::DefineMask(Bitmap {
                width: 1,
                rows: vec![1; 64]
            });
            MAX_MASK_ROWS / 64 + 1
        ],
        vec![definition.clone(); MAX_MASKS + 1],
        vec![Op::Line {
            dst: ROOT,
            logic: Logic { and: 0, xor: 1 },
            segment: Segment {
                x: 0,
                y: 0,
                dx: 0,
                dy: 0,
                error: 0,
                count: 0,
            },
        }],
    ] {
        let mut other = desktop.clone();
        assert!(other.apply(&frame(3, ops)).is_err());
        assert!(other.needs_reset());
        assert_eq!(other.image(), desktop.image());
        assert_eq!(other.stamp(), desktop.stamp());
    }
    desktop
        .apply(&frame(3, vec![definition, paint(0, Some(44))]))
        .unwrap();
    assert_eq!(
        &pixels(&desktop)[6..18],
        &[6, 222, 44, 222, 44, 222, 12, 44, 222, 44, 222, 44]
    );
}

#[test]
fn history_reads_the_base_until_commit_and_clears_on_reset() {
    let (mut desktop, mut reset) = baseline();
    let glyph = |bits| Bitmap {
        width: 2,
        rows: vec![bits],
    };
    let first = glyph(1);
    let mut definitions = vec![Op::DefineMask(first.clone())];
    for i in 1..MAX_MASKS {
        definitions.push(Op::DefineMask(Bitmap {
            width: 12,
            rows: vec![i as u32],
        }));
    }
    desktop.apply(&frame(2, definitions)).unwrap();
    let slot = desktop.mask_history().index(&first).unwrap();
    let draw = |index| Op::Mask {
        dst: ROOT,
        index,
        rect: rect(0, 0, 2, 1),
        fg: 9,
        bg: Some(0),
    };
    let mut replace = frame(3, vec![Op::DefineMask(glyph(2)), draw(slot)]);
    let mut rejected = desktop.clone();
    replace.ops.push(draw(1));
    assert_eq!(rejected.apply(&replace), Err(Error::Missing));
    assert_eq!(rejected.mask_history(), desktop.mask_history());
    assert_eq!(rejected.image(), desktop.image());
    replace.ops.pop();
    desktop.apply(&replace).unwrap();
    assert_eq!(&pixels(&desktop)[..2], &[9, 0]);
    assert_eq!(desktop.mask_history().index(&glyph(2)), Some(slot));
    desktop.apply(&frame(4, vec![draw(slot)])).unwrap();
    assert_eq!(&pixels(&desktop)[..2], &[0, 9]);
    reset.stamp.frame = 5;
    desktop.apply(&reset).unwrap();
    assert_eq!(desktop.mask_history(), &MaskHistory::default());
    assert_eq!(
        desktop.apply(&frame(6, vec![draw(slot)])),
        Err(Error::Missing)
    );
}

#[test]
fn grouped_copies_match_snapshot_with_ordered_and_crossed_dependencies() {
    let (desktop, _) = baseline();
    let original = pixels(&desktop);
    // Include edge contact, shared destinations, swaps, one-pixel shifts and
    // later reads across several intervening operations. Cover the fast path
    // and the full fallback on both sides of the comparison budget.
    let mut seed = 73u32;
    let mut next = |n: u32| {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        ((seed >> 8) % n) as i32
    };
    for count in [2, 3, 4, 7, 96, 97] {
        for _ in 0..256 {
            let mut expected = original.clone();
            let mut moves = Vec::new();
            for _ in 0..count {
                let w = 1 + next(6) as u32;
                let h = 1 + next(5) as u32;
                let sx = next(7 - w);
                let sy = next(6 - h);
                let x = next(7 - w);
                let y = next(6 - h);
                moves.push(Blit {
                    sx,
                    sy,
                    to: rect(x, y, w, h),
                });
                for row in 0..h as i32 {
                    for col in 0..w as i32 {
                        expected[((y + row) * 6 + x + col) as usize] =
                            original[((sy + row) * 6 + sx + col) as usize];
                    }
                }
            }
            let mut applied = desktop.clone();
            applied.apply(&frame(2, vec![copy(moves)])).unwrap();
            assert_eq!(pixels(&applied), expected);
        }
    }
}
