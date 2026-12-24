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
