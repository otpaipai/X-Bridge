use xb_protocol::{live::*, *};
const BASE: Stamp = Stamp { epoch: 2, frame: 8 };
const SIZE: Size = Size { w: 64, h: 40 };

#[test]
fn input_batches_are_validated_before_delivery() {
    let events = [
        Input::Motion { x: 63, y: 39 },
        Input::Button {
            button: 1,
            down: true,
        },
        Input::Key {
            code: 255,
            down: false,
        },
        Input::ReleaseAll,
    ];
    let p = poll(BASE, &events).unwrap();
    assert_eq!(parse_poll(&p, BASE, SIZE).unwrap(), events);
    for bad in [Stamp { epoch: 1, ..BASE }, Stamp { frame: 0, ..BASE }] {
        assert_eq!(parse_poll(&p, bad, SIZE), Err(Error::Sequence));
    }
    assert!(poll(BASE, &[Input::ReleaseAll; MAX_INPUT + 1]).is_err());
    assert!(
        poll(
            BASE,
            &[Input::Button {
                button: 10,
                down: true
            }]
        )
        .is_err()
    );
    assert!(
        poll(
            BASE,
            &[Input::Key {
                code: 7,
                down: true
            }]
        )
        .is_err()
    );
    for tail in [
        vec![1, 64, 0, 0, 0],
        vec![1, 0, 0, 40, 0],
        vec![1, 0, 0, 0],
        vec![2, 0, 1],
        vec![2, 10, 1],
        vec![2, 1, 2],
        vec![3, 7, 1],
        vec![3, 8, 3],
        vec![5],
        vec![4; MAX_INPUT],
    ] {
        let mut bad = p.clone();
        bad.body.extend(tail);
        assert!(parse_poll(&bad, BASE, SIZE).is_err());
    }
    assert!(parse_poll(&idle(BASE), BASE, SIZE).is_err());
    assert!(parse_poll(&Packet { flags: 1, ..p }, BASE, SIZE).is_err());
}

#[test]
fn compressed_frames_require_exact_bounded_expansion() {
    let frame = Frame {
        stamp: BASE,
        base: 0,
        size: SIZE,
        ops: vec![Op::Patch {
            dst: ROOT,
            rect: SIZE.full(),
            bgra: vec![255; SIZE.pixels().unwrap() * 4],
        }],
    };
    let p = encode_live(&frame).unwrap();
    assert_eq!(p.flags, 1);
    assert_eq!(decode_live(&p).unwrap(), frame);
    for n in 0..p.body.len() {
        let mut bad = p.clone();
        bad.body.truncate(n);
        assert!(decode_live(&bad).is_err(), "prefix {n}");
    }
    let len = u32::from_le_bytes(p.body[..4].try_into().unwrap());
    for n in [0, 19, len - 1, len + 1, MAX_BODY as u32 + 1, u32::MAX] {
        let mut bad = p.clone();
        bad.body[..4].copy_from_slice(&n.to_le_bytes());
        assert!(decode_live(&bad).is_err());
    }
    assert!(
        decode_live(&Packet {
            tag: POLL,
            ..p.clone()
        })
        .is_err()
    );
    assert!(decode_live(&Packet { flags: 2, ..p }).is_err());
    let small = Frame {
        stamp: BASE,
        base: 7,
        size: SIZE,
        ops: vec![Op::Fill {
            dst: ROOT,
            rect: SIZE.full(),
            rgb: 0xabcdef,
        }],
    };
    let raw = encode_live(&small).unwrap();
    assert_eq!(raw.flags, 0);
    assert_eq!(decode_live(&raw).unwrap(), small);
}

#[test]
fn indexed_patch_roundtrips_and_has_a_cumulative_expansion_bound() {
    let frame = Frame {
        stamp: BASE,
        base: 7,
        size: SIZE,
        ops: vec![Op::Patch {
            dst: ROOT,
            rect: SIZE.full(),
            bgra: vec![255; SIZE.pixels().unwrap() * 4],
        }],
    };
    let p = encode_live_with(&frame, true).unwrap();
    assert_eq!((p.flags, p.body[20]), (0, 10));
    assert_eq!(decode_live(&p).unwrap(), frame);
    for (byte, value) in [(24, 1), (32, 1), (48, 0), (52, 0), (56, 1), (57, 10)] {
        let mut bad = p.clone();
        bad.body[byte] = value;
        assert!(decode_live(&bad).is_err(), "{byte}");
    }
    let mut hostile = p.clone();
    let size = Size { w: 2048, h: 2048 };
    let mut tile = b"XEDA\x02\x02".to_vec();
    for i in [2048u16, 2048, 32, 32] {
        tile.extend(i.to_le_bytes());
    }
    for _ in 0..1024 {
        tile.extend([0, 0, 0, 0, 255]);
    }
    hostile.body.truncate(8);
    for i in [size.w, size.h, 3] {
        hostile.body.extend(i.to_le_bytes());
    }
    for _ in 0..3 {
        for i in [10, 0, 1, 0, 0, size.w, size.h, tile.len() as u32] {
            hostile.body.extend(i.to_le_bytes());
        }
        hostile.body.extend_from_slice(&tile);
    }
    assert_eq!(decode_live(&hostile), Err(Error::Limit));
}

#[test]
fn cursor_hotspot_dimensions_and_epoch_are_bounded() {
    let shape = CursorShape {
        width: 2,
        height: 1,
        xhot: 1,
        yhot: 0,
        argb: vec![0x80317110, 0xff20facd],
    };
    let p = shape.packet(BASE).unwrap();
    assert_eq!(CursorShape::parse(&p, BASE).unwrap(), shape);
    assert_eq!(
        CursorShape::parse(&CursorShape::default().packet(BASE).unwrap(), BASE).unwrap(),
        CursorShape::default()
    );
    assert!(
        CursorShape::parse(
            &p,
            Stamp {
                epoch: BASE.epoch + 1,
                ..BASE
            }
        )
        .is_err()
    );
    for (index, v) in [(0, 0), (0, 129), (2, 0), (4, 2), (6, 1)] {
        let mut bad = p.clone();
        bad.body[index] = v;
        assert!(CursorShape::parse(&bad, BASE).is_err());
    }
    for n in 0..p.body.len() {
        let mut bad = p.clone();
        bad.body.truncate(n);
        assert!(CursorShape::parse(&bad, BASE).is_err());
    }
    let mut bad = p;
    bad.body.push(0);
    assert!(CursorShape::parse(&bad, BASE).is_err());
}
