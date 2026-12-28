use xb_capture::{
    layers::Underlay,
    scene::{Identity, Node, Scene},
};
use xb_protocol::*;
use xb_raster::Desktop;

const SIZE: Size = Size { w: 32, h: 32 };
fn scene(x: i32) -> Scene {
    let root = Node {
        id: Identity {
            xid: 21,
            generation: 1,
        },
        parent: None,
        geometry: SIZE.full(),
        border: 0,
        popup: false,
        shaped: false,
        visible: vec![SIZE.full()],
    };
    let child = Node {
        id: Identity {
            xid: 22,
            generation: 2,
        },
        parent: Some(0),
        geometry: Rect {
            x,
            y: 0,
            size: Size { w: 3, h: 4 },
        },
        border: 0,
        popup: false,
        shaped: true,
        visible: vec![],
    };
    Scene {
        nodes: vec![root, child],
    }
}

fn make(n: u64, base: u64, value: u8) -> Frame {
    let mut bgra = vec![value; SIZE.pixels().unwrap() * 4];
    for p in bgra.as_chunks_mut::<4>().0 {
        p[3] = 255;
    }
    Frame {
        stamp: Stamp { epoch: 3, frame: n },
        size: SIZE,
        base,
        ops: vec![Op::Patch {
            dst: ROOT,
            rect: SIZE.full(),
            bgra,
        }],
    }
}

#[test]
fn top_level_without_clips_only_suggests_moves_of_the_same_window() {
    let mut cache = Underlay::default();
    // Redirected top levels expose geometry but no usable border clips.
    let mut update = |i: u64, mut tree: Scene| {
        tree.nodes[0].visible.clear();
        let mut frame = make(i, i - 1, 20);
        let stats = cache.plan(&mut frame, Some(tree)).unwrap();
        assert_eq!(stats.restored, 0);
        stats.movement
    };
    assert_eq!(update(1, scene(-1)), None);
    assert_eq!(update(2, scene(7)), Some((-8, 0)));
    assert_eq!(update(3, scene(2)), Some((5, 0)));
    for (i, x, width) in [(4, 10, 3), (5, 11, 4)] {
        let mut reused = scene(x);
        reused.nodes[1].id.generation += 1;
        reused.nodes[1].geometry.size.w = width;
        assert_eq!(update(i, reused), None);
    }
}

#[test]
fn restore_requires_an_exact_patch_and_a_known_baseline() {
    let mut cache = Underlay::default();
    let mut desktop = Desktop::new(3).unwrap();
    let mut reference = Desktop::new(3).unwrap();
    let mut total = 0;
    for (i, (base, color, change, hit)) in [
        (0, 10, false, false),
        (1, 10, false, true),
        (2, 10, true, false),
        (3, 10, true, true),
        (4, 10, false, false),
        (0, 60, false, false),
        (6, 10, false, false),
        (7, 10, false, true),
    ]
    .into_iter()
    .enumerate()
    {
        let mut f = make(i as u64 + 1, base, color);
        if change && let Op::Patch { bgra, .. } = &mut f.ops[0] {
            let end = bgra.len();
            bgra[end - 2] ^= 1; // one channel of the last pixel
        }
        reference.apply(&f).unwrap();
        let stats = cache.plan(&mut f, Some(scene(i as i32))).unwrap();
        total += stats.restored;
        assert_eq!(stats.restored != 0, hit, "step {i}");
        let delivered = live::decode_live(&live::encode_live(&f).unwrap()).unwrap();
        desktop.apply(&delivered).unwrap();
        assert_eq!(desktop.image(), reference.image());
    }
    assert_eq!(total, 3 * 32 * 32);
}

#[test]
fn interrupted_history_and_noncanonical_geometry_fail_closed() {
    let mut c = Underlay::default();
    c.plan(&mut make(1, 0, 14), Some(scene(0))).unwrap();
    assert_eq!(
        c.plan(&mut make(3, 2, 14), Some(scene(3))).unwrap_err(),
        Error::Sequence
    );
    c.plan(&mut make(4, 0, 15), Some(scene(0))).unwrap();
    let mut f = make(5, 4, 17);
    f.ops.push(f.ops[0].clone());
    assert_eq!(c.plan(&mut f, Some(scene(1))).unwrap_err(), Error::Sequence);
    c.plan(&mut make(6, 0, 14), None).unwrap();
    let mut delta = make(7, 6, 14);
    assert_eq!(c.plan(&mut delta, Some(scene(1))).unwrap().restored, 0);
    assert_eq!(delta, make(7, 6, 14));
}

#[test]
fn no_op_can_reuse_its_number_without_losing_the_layer() {
    let mut layer = Underlay::default();
    let mut shadow = Desktop::new(make(1, 0, 1).stamp.epoch).unwrap();
    for (n, base, val, idle) in [
        (1, 0, 1, false),
        (2, 1, 2, false),
        (3, 2, 2, true),
        (3, 2, 3, false),
    ] {
        let mut f = make(n, base, val);
        layer.plan(&mut f, None).unwrap();
        shadow.compact(&mut f).unwrap();
        assert_eq!(f.ops.is_empty(), idle);
        assert_eq!(layer.unchanged(&f).is_ok(), idle);
        if idle {
            assert!(layer.unchanged(&f).is_err());
        }
    }
}

const REPLICA: Handle = Handle {
    id: 1,
    generation: 3,
};

fn copy(src: Handle, dst: Handle) -> Op {
    Op::Copy {
        src,
        dst,
        rects: vec![Blit {
            sx: 0,
            sy: 0,
            to: SIZE.full(),
        }],
    }
}

fn band(y: i32, h: u32, color: u8) -> Op {
    Op::Patch {
        dst: ROOT,
        rect: Rect {
            x: 0,
            y,
            size: Size { w: SIZE.w, h },
        },
        bgra: [color, color, color, 255].repeat((SIZE.w * h) as usize),
    }
}

#[test]
fn mixed_frames_preserve_read_before_drop_and_save_after_restore() {
    let mut cache = Underlay::default();
    let mut oracle = Desktop::new(3).unwrap();
    let mut client = oracle.clone();
    let mut shadow = oracle.clone();
    let next = Handle {
        generation: 4,
        ..REPLICA
    };
    let clear = Op::Fill {
        dst: ROOT,
        rect: SIZE.full(),
        rgb: 0,
    };
    let mut pattern = band(8, 16, 0);
    if let Op::Patch { bgra, .. } = &mut pattern {
        for px in bgra.as_chunks_mut::<8>().0 {
            px[0] = 1;
        }
    }
    let mut seed = make(2, 1, 0);
    seed.ops = vec![
        clear.clone(),
        Op::Create {
            dst: REPLICA,
            size: SIZE,
        },
        band(0, 8, 9),
        pattern,
        band(24, 8, 17),
        copy(ROOT, REPLICA),
    ];
    let logic = Logic {
        and: 0xffffff,
        xor: 0xff,
    };
    let mut mixed = make(3, 2, 0);
    mixed.ops = vec![
        clear.clone(),
        copy(REPLICA, ROOT),
        Op::Drop(REPLICA),
        Op::Create {
            dst: next,
            size: SIZE,
        },
        Op::Logic {
            dst: ROOT,
            rect: SIZE.full(),
            logic,
        },
        Op::Line {
            dst: ROOT,
            segment: Segment {
                x: 2,
                y: 10,
                dx: 8,
                dy: 0,
                error: -8,
                count: 9,
            },
            logic,
        },
        Op::DefineMask(Bitmap {
            width: 2,
            rows: vec![1, 2],
        }),
        Op::Mask {
            dst: ROOT,
            rect: SIZE.full(),
            index: 0,
            fg: 0xdf,
            bg: None,
        },
        band(0, 8, 21),
        band(24, 8, 17),
        copy(ROOT, next),
    ];
    let mut reuse = make(4, 3, 0);
    reuse.ops = vec![clear, copy(next, ROOT), Op::Drop(next)];
    for mut f in [make(1, 0, 9), seed, mixed, reuse] {
        let n = f.stamp.frame;
        oracle.apply(&f).unwrap();
        assert_eq!(
            xb_capture::masks::patterns(&mut f).unwrap(),
            usize::from(n == 2)
        );
        let before = f.ops.clone();
        let stats = cache.plan(&mut f, Some(scene(n as i32))).unwrap();
        if n == 2 || n == 3 {
            assert_eq!((stats.stored, stats.restored), (256, 256));
            let layer = Handle {
                id: 128,
                generation: 2,
            };
            if n == 2 {
                assert_eq!(
                    f.ops[0],
                    Op::Create {
                        dst: layer,
                        size: SIZE
                    }
                );
                assert_eq!(f.ops[1], copy(ROOT, layer));
            } else {
                assert_eq!(&f.ops[..8], &before[..8]);
            }
            assert_eq!(f.ops[f.ops.len() - 2], *before.last().unwrap());
            assert!(matches!(f.ops.last(), Some(Op::Copy { src: ROOT, dst, .. }) if *dst == layer));
        }
        shadow.compact(&mut f).unwrap();
        let decoded = live::decode_live(&live::encode_live(&f).unwrap()).unwrap();
        client.apply(&decoded).unwrap();
        assert_eq!(client, shadow);
        assert_eq!(client.image(), oracle.image());
    }
}

#[test]
fn missing_tree_cannot_authorize_an_alias_or_late_root_write() {
    let mut cache = Underlay::default();
    cache.plan(&mut make(1, 0, 9), Some(scene(0))).unwrap();
    for invalid in [
        vec![Op::Drop(Handle {
            id: 128,
            generation: 8,
        })],
        vec![copy(
            Handle {
                id: 1,
                generation: 2,
            },
            ROOT,
        )],
        vec![band(0, 8, 0), copy(REPLICA, ROOT)],
        vec![band(0, 8, 0), copy(ROOT, REPLICA), band(8, 8, 1)],
        vec![
            band(0, 8, 0),
            Op::Mask {
                dst: ROOT,
                rect: SIZE.full(),
                index: 0,
                fg: 1,
                bg: Some(0),
            },
        ],
    ] {
        let mut f = make(2, 1, 0);
        f.ops = invalid;
        let original = f.clone();
        assert!(cache.plan(&mut f, None).is_err());
        assert_eq!(f, original);
    }
    // Failures never advance the stamp or invalidate the previous scene.
    assert_eq!(
        cache
            .plan(&mut make(2, 1, 9), Some(scene(1)))
            .unwrap()
            .restored,
        1024
    );
    for n in 3..=5 {
        let scene = (n != 3).then(|| scene(n as i32));
        let stats = cache.plan(&mut make(n, n - 1, 9), scene).unwrap();
        assert_eq!(stats.restored != 0, n == 5);
    }
}

#[test]
fn crowded_initial_batch_never_defers_a_stale_snapshot() {
    let pixel = Size { w: 1, h: 1 }.full();
    for op in [
        Op::Copy {
            src: ROOT,
            dst: ROOT,
            rects: vec![
                Blit {
                    sx: 0,
                    sy: 0,
                    to: pixel
                };
                MAX_OPS - 1
            ],
        },
        Op::Create {
            dst: REPLICA,
            size: Size { w: 8192, h: 4096 },
        },
    ] {
        let mut cache = Underlay::default();
        cache.plan(&mut make(1, 0, 0), Some(scene(0))).unwrap();
        let mut crowded = make(2, 1, 0);
        crowded.ops = vec![op];
        let original = crowded.clone();
        cache.plan(&mut crowded, Some(scene(1))).unwrap();
        assert_eq!(crowded, original);
        let mut later = make(3, 2, 0);
        cache.plan(&mut later, Some(scene(2))).unwrap();
        assert_eq!(later, make(3, 2, 0));
    }
}
