use xb_protocol::{
    live::{decode_live, encode_live_with},
    *,
};

const SIZE: Size = Size { w: 128, h: 96 };

fn frame() -> Frame {
    let patch = Scroll::new(
        SIZE.full(),
        -5,
        0,
        0x3d2813,
        [19, 40, 61, 255].repeat(128 * 96),
    )
    .unwrap();
    assert_eq!(patch.inherited(), 123 * 96);
    Frame {
        stamp: Stamp { epoch: 1, frame: 2 },
        base: 1,
        size: SIZE,
        ops: vec![Op::Scroll(patch)],
    }
}

#[test]
fn opaque_xeda_and_raw_forms_round_trip() {
    let f = frame();
    let packet = encode_frame(&f).unwrap();
    assert_eq!(decode_frame(&packet).unwrap(), f);
    for xeda in [false, true] {
        let packet = encode_live_with(&f, xeda).unwrap();
        assert_eq!(decode_live(&packet).unwrap(), f);
    }
    let mut reset = f;
    reset.base = 0;
    assert!(encode_frame(&reset).is_err());
}

#[test]
fn malformed_offsets_color_and_length_are_rejected() {
    let valid = encode_frame(&frame()).unwrap();
    // Frame prefix (20), op header (12), compact rectangle (8), dx, dy, RGB key,
    // compressed byte count (zero for raw), then the pixel payload.
    assert_eq!(valid.body.len(), 56 + 128 * 96 * 4);
    for (at, bad) in [
        (0, 0u32),
        (24, 1),
        (28, 0),
        (40, 0),
        (40, 128),
        (40, i32::MIN as u32),
        (44, 1),
        (48, 1 << 24),
        (48, 0x123456),
        (52, 1),
        (52, 128 * 96 * 4),
        (52, u32::MAX),
        (56, 1),
    ] {
        let mut p = valid.clone();
        p.body[at..at + 4].copy_from_slice(&bad.to_le_bytes());
        assert!(decode_frame(&p).is_err(), "offset {at} payload {bad}");
    }
    for (at, bad) in [(32, 1u16), (34, u16::MAX), (36, 0), (38, 0)] {
        let mut p = valid.clone();
        p.body[at..at + 2].copy_from_slice(&bad.to_le_bytes());
        assert!(decode_frame(&p).is_err(), "offset {at} rect {bad}");
    }
    for len in [0, 20, 32, 43, 48, 54, 56, valid.body.len() - 1] {
        let mut p = valid.clone();
        p.body.truncate(len);
        assert!(decode_frame(&p).is_err());
    }
    let mut extra = valid;
    extra.body.push(1);
    assert!(decode_frame(&extra).is_err());
}
