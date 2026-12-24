use xb_image_codec::{Error, decode, encode};

fn pixels(w: u32, h: u32, n: u32) -> Vec<u8> {
    (0..w * h)
        .flat_map(|i| {
            let value = i % n;
            [value as u8, (value >> 8) as u8, (value * 7) as u8, 255]
        })
        .collect()
}

#[test]
fn bit_order_edges_and_no_growth() {
    for (n, kind) in [
        (1, 0),
        (2, 1),
        (3, 5),
        (4, 5),
        (5, 6),
        (16, 6),
        (17, 2),
        (255, 2),
        (256, 2),
    ] {
        for (w, h) in [
            (64, 64),
            (131, 127),
            (1, 1017),
            (67, 7),
            (63, 65),
            (129, 68),
        ] {
            let input = pixels(w, h, n);
            let b = encode(w, h, &input).unwrap();
            if let Some(b) = b {
                if (w, h) == (64, 64) {
                    assert_eq!(b[14], kind);
                }
                assert!(b.len() + 4 < input.len());
                assert_eq!(decode(w, h, &b).unwrap(), input);
            } else {
                assert!(w < 64 || h < 64);
            }
        }
    }
    let three = encode(17, 13, &pixels(17, 13, 3)).unwrap().unwrap();
    assert_eq!(three[29], 0b00_10_01_00);
    let mono = encode(31, 11, &pixels(31, 11, 2)).unwrap().unwrap();
    assert_eq!(mono[24], 0xaa);
    assert_eq!(encode(128, 128, &pixels(128, 128, 65536)), Ok(None));
    assert_eq!(encode(2, 2, &pixels(2, 2, 1)), Ok(None));
}

#[test]
fn mixed_raw_and_solid_tiles() {
    let mut input = pixels(128, 64, 8192);
    for row in input.chunks_mut(512) {
        row[256..].fill(255);
    }
    let b = encode(128, 64, &input).unwrap().unwrap();
    assert_eq!((b[14], b[15 + 4096 * 4]), (4, 0));
    assert_eq!(decode(128, 64, &b).unwrap(), input);
}

#[test]
fn reject_truncation_nested_compression_palette_overrun_and_padding() {
    let mut b = encode(17, 13, &pixels(17, 13, 3)).unwrap().unwrap();
    for len in 0..b.len() {
        assert!(decode(17, 13, &b[..len]).is_err());
    }
    for (pos, value) in [
        (3, 0),
        (4, 1),
        (5, 10),
        (6, 0),
        (10, 2),
        (14, 3),
        (15, 4),
        (19, 0),
        (28, 1),
        (29, 0xff),
        (b.len() - 1, 0xfc),
    ] {
        let mut bad = b.clone();
        bad[pos] = value;
        assert!(decode(17, 13, &bad).is_err(), "index {pos}");
    }
    assert_eq!(decode(8192, 8192, &b), Err(Error::Geometry));
    assert_eq!(decode(0, 1, &b), Err(Error::Geometry));
    assert!(decode(13, 17, &b).is_err());
    b.push(0);
    assert_eq!(decode(17, 13, &b), Err(Error::Length));
    assert_eq!(encode(13, 17, &b), Err(Error::Length));
    assert_eq!(encode(1, 1, &[1, 2, 3, 0]), Err(Error::Format));
}

#[test]
fn full_width_palette_out_of_range_never_commits() {
    for n in [3, 5, 9, 17, 255] {
        let input = pixels(64, 61, n);
        let data = encode(64, 61, &input).unwrap().unwrap();
        for at in [17 + n as usize * 4, data.len() - 1] {
            let mut bad = data.clone();
            bad[at] = 255;
            assert_eq!(decode(64, 61, &bad), Err(Error::Palette));
        }
        assert_eq!(decode(64, 61, &data).unwrap(), input);
    }
}

#[test]
fn opaque_check_rejects_every_position_and_missing_bit() {
    let mut input = [[2, 7, 9, 255]; 131];
    for i in 0..input.len() {
        assert!(xb_image_codec::is_opaque(&input));
        for bit in 0..8 {
            input[i][3] = 255 ^ (1 << bit);
            assert!(!xb_image_codec::is_opaque(&input));
        }
        input[i][3] = 255;
    }
}
