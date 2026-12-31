use xb_image_codec::{
    DecoderScratch, EncodeAppend, EncoderScratch, Error, decode, decode_into,
    decode_into_with_scratch, encode, encode_append, encode_into, encode_with_scratch,
};

const MAGIC_V3: &[u8] = b"XEDA\x03\x00";

fn pixels(w: u32, h: u32, n: u32) -> Vec<u8> {
    (0..w * h)
        .flat_map(|i| {
            let value = i % n;
            [value as u8, (value >> 8) as u8, (value * 7) as u8, 255]
        })
        .collect()
}

fn pixels_with_alpha(w: u32, h: u32, n: u32, alpha: u8) -> Vec<u8> {
    (0..w * h)
        .flat_map(|i| {
            let value = i % n;
            [value as u8, (value >> 8) as u8, (value * 7) as u8, alpha]
        })
        .collect()
}

fn pixels_varying_alpha(w: u32, h: u32, n: u32) -> Vec<u8> {
    (0..w * h)
        .flat_map(|i| {
            let value = i % n;
            let a = if value.is_multiple_of(3) {
                255
            } else {
                (32 + (value * 37) % 200) as u8
            };
            [value as u8, (value >> 8) as u8, (value * 7) as u8, a]
        })
        .collect()
}

fn gradient(w: u32, h: u32, alpha_fn: impl Fn(u32, u32) -> u8) -> Vec<u8> {
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let b = ((x * 255) / w.max(1)) as u8;
            let g = ((y * 255) / h.max(1)) as u8;
            let r = (((x + y) * 199) / (w + h).max(1)) as u8;
            out.extend_from_slice(&[b, g, r, alpha_fn(x, y)]);
        }
    }
    out
}

fn noisy(w: u32, h: u32, seed: u64, alpha_fn: impl Fn(u32, u32, u64) -> u8) -> Vec<u8> {
    let mut s = seed;
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let b = (s >> 16) as u8;
            let g = (s >> 24) as u8;
            let r = (s >> 32) as u8;
            out.extend_from_slice(&[b, g, r, alpha_fn(x, y, s)]);
        }
    }
    out
}

fn ui_text_like(w: u32, h: u32) -> Vec<u8> {
    let mut out = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            let p = if y < 32 {
                // Titlebar horizontal gradient (>256 colors across width)
                [
                    (40 + (x * 160 / w.max(1))) as u8,
                    (50 + (x * 80 / w.max(1))) as u8,
                    (70 + (y * 2)) as u8,
                    255,
                ]
            } else if x < 240 && y < 480 {
                // Sidebar flat panel with subtle text strokes
                if y % 20 >= 6 && y % 20 < 12 && (16..180).contains(&x) && (x % 7 != 0) {
                    [230, 232, 236, 255]
                } else {
                    [36, 38, 42, 255]
                }
            } else if y % 18 >= 4 && y % 18 < 14 && x % 9 != 0 && x % 9 < 6 {
                // Anti-aliased-like text runs with >256 colors
                let shade = (20 + ((x * 3 + y * 5) % 210)) as u8;
                [shade, shade.wrapping_add(1), shade, 255]
            } else {
                [248, 248, 250, 255]
            };
            out[idx..idx + 4].copy_from_slice(&p);
        }
    }
    out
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
                assert_eq!(&b[..6], MAGIC_V3);
                if (w, h) == (64, 64) {
                    assert_eq!(b[14], kind, "n={n}");
                }
                assert!(b.len() + 4 < input.len());
                assert_eq!(decode(w, h, &b).unwrap(), input);
            } else {
                assert!(w < 64 || h < 64);
            }
        }
    }
    // Verify alpha byte dropped on opaque SOLID (14 header + 1 tag + 3 BGR = 18 bytes).
    let solid_1x6 = pixels(1, 6, 1);
    let enc_solid = encode(1, 6, &solid_1x6).unwrap().unwrap();
    assert_eq!(enc_solid.len(), 18);
    assert_eq!(enc_solid[14], 0x00);
    assert_eq!(decode(1, 6, &enc_solid).unwrap(), solid_1x6);

    // 1x5 opaque solid: 18 + 4 >= 20 -> Ok(None).
    assert_eq!(encode(1, 5, &pixels(1, 5, 1)), Ok(None));

    // Verify LSB-first bit order for 2-bpp (no dead compression byte in v3).
    let three = encode(17, 13, &pixels(17, 13, 3)).unwrap().unwrap();
    assert_eq!(three[14], 5); // TWO | ALPHA_NONE
    assert_eq!(three[15], 2); // 3 - 1
    // 3 colors * 3 bytes = 9 bytes at offsets 16..25; packed indices start at 25.
    assert_eq!(three[25], 0b00_10_01_00);
    assert_eq!(decode(17, 13, &three).unwrap(), pixels(17, 13, 3));

    // Verify LSB-first bit order for 1-bpp (MONO).
    let mono = encode(31, 11, &pixels(31, 11, 2)).unwrap().unwrap();
    assert_eq!(mono[14], 1); // MONO | ALPHA_NONE
    // 2 colors * 3 bytes = 6 bytes at offsets 15..21; packed indices start at 21.
    assert_eq!(mono[21], 0xaa);
    assert_eq!(decode(31, 11, &mono).unwrap(), pixels(31, 11, 2));

    // Verify 4-bpp (FOUR) round-trip and exact byte count.
    let sixteen = pixels(64, 64, 16);
    let enc16 = encode(64, 64, &sixteen).unwrap().unwrap();
    assert_eq!(enc16[14], 6);
    assert_eq!(enc16.len(), 14 + 1 + 1 + 16 * 3 + 64 * 64 / 2);
    assert_eq!(decode(64, 64, &enc16).unwrap(), sixteen);

    // 256-color opaque tile drops 256 alpha bytes + 1 dead compression byte vs v2.
    let pal256 = pixels(64, 64, 256);
    let enc256 = encode(64, 64, &pal256).unwrap().unwrap();
    assert_eq!(enc256[14], 2);
    assert_eq!(enc256.len(), 14 + 1 + 1 + 256 * 3 + 64 * 64);
    assert_eq!(decode(64, 64, &enc256).unwrap(), pal256);

    assert_eq!(encode(2, 2, &pixels(2, 2, 1)), Ok(None));
    assert_eq!(encode(1, 1, &[1, 2, 3, 255]), Ok(None));
    assert_eq!(encode(1, 1, &[1, 2, 3, 0]), Ok(None));
}

#[test]
fn planar_rct_opaque_const_alpha_and_noisy() {
    // Opaque gradient -> PLANAR_RCT | ALPHA_NONE (0x07), ~25% smaller than BGRA.
    let grad = gradient(64, 64, |_, _| 255);
    let enc = encode(64, 64, &grad).unwrap().unwrap();
    assert_eq!(enc[14], 7);
    assert_eq!(enc.len(), 14 + 1 + 16 + 64 * 64 * 3);
    assert_eq!(decode(64, 64, &enc).unwrap(), grad);

    // Uniform translucent gradient -> PLANAR_RCT | ALPHA_CONST (0x47).
    let grad_const = gradient(64, 64, |_, _| 128);
    let enc_const = encode(64, 64, &grad_const).unwrap().unwrap();
    assert_eq!(enc_const[14], 0x40 | 7);
    assert_eq!(enc_const[15], 128);
    assert_eq!(enc_const.len(), 14 + 1 + 1 + 16 + 64 * 64 * 3);
    assert_eq!(decode(64, 64, &enc_const).unwrap(), grad_const);

    // Opaque pure noise skips PLANAR_RCT (emits alpha-stripped RAW | ALPHA_NONE),
    // still saving ~25% by dropping constant 0xFF alpha without row-filter churn.
    let noise = noisy(128, 128, 0x1234_5678, |_, _, _| 255);
    let enc_noise = encode(128, 128, &noise).unwrap().unwrap();
    assert_eq!(enc_noise[14], 4);
    assert!(enc_noise.len() < noise.len() * 76 / 100);
    assert_eq!(decode(128, 128, &enc_noise).unwrap(), noise);

    // Pure horizontal and vertical gradients trigger both Left-Sub and Up-Sub.
    let hgrad = gradient(64, 64, |_, _| 255);
    let enc_h = encode(64, 64, &hgrad).unwrap().unwrap();
    assert_eq!(decode(64, 64, &enc_h).unwrap(), hgrad);
    let mut vgrad = Vec::with_capacity(64 * 64 * 4);
    for y in 0..64u32 {
        for x in 0..64u32 {
            // Distinct x colors on row 0, repeated down every row -> Up-Sub wins!
            vgrad.extend_from_slice(&[
                (x * 4) as u8,
                (x * 3 + y / 4) as u8,
                (x.wrapping_mul(7) + y) as u8,
                255,
            ]);
        }
    }
    let enc_v = encode(64, 64, &vgrad).unwrap().unwrap();
    assert_eq!(enc_v[14], 7);
    assert_eq!(decode(64, 64, &enc_v).unwrap(), vgrad);
    // At least one row filter byte should carry FILTER_UP (0b10).
    assert!(
        enc_v[15..31]
            .iter()
            .any(|&fb| { (0..4).any(|k| ((fb >> (k * 2)) & 3) == 2) })
    );
}

#[test]
fn crafted_planar_rct_with_varying_alpha_plane_round_trips() {
    // Craft a valid 64x64 PLANAR_RCT | ALPHA_PLANE tile inside a 128x64 image
    // (paired with a SOLID tile so total encoded len + 4 < raw len).
    let w = 128u32;
    let h = 64u32;
    let mut expected = vec![0u8; (w * h * 4) as usize];
    let mut y_plane = vec![0u8; 64 * 64];
    let mut u_plane = vec![0u8; 64 * 64];
    let mut v_plane = vec![0u8; 64 * 64];
    let mut a_plane = vec![0u8; 64 * 64];
    for dy in 0..64usize {
        for dx in 0..64usize {
            let b = (dx * 4) as u8;
            let g = (dy * 4) as u8;
            let r = (dx.wrapping_mul(5).wrapping_add(dy.wrapping_mul(3))) as u8;
            let a = (dx + dy * 2) as u8;
            let idx = ((dy * w as usize) + dx) * 4;
            expected[idx..idx + 4].copy_from_slice(&[b, g, r, a]);
            let p = dy * 64 + dx;
            y_plane[p] = g;
            u_plane[p] = b.wrapping_sub(g);
            v_plane[p] = r.wrapping_sub(g);
            a_plane[p] = a;
        }
    }
    // Second tile (x=64..128) is opaque solid [10, 20, 30, 255].
    for dy in 0..64 {
        for dx in 64..128 {
            let idx = ((dy * w as usize) + dx) * 4;
            expected[idx..idx + 4].copy_from_slice(&[10, 20, 30, 255]);
        }
    }

    let mut stream = Vec::new();
    stream.extend_from_slice(MAGIC_V3);
    stream.extend_from_slice(&(w as u16).to_le_bytes());
    stream.extend_from_slice(&(h as u16).to_le_bytes());
    stream.extend_from_slice(&2u16.to_le_bytes());
    stream.extend_from_slice(&1u16.to_le_bytes());
    // Tile 0: PLANAR_RCT | ALPHA_PLANE
    stream.push(0x80 | 7);
    // Mix NONE (0), LEFT (1), UP (2) across rows.
    let mut filters = [0u8; 16];
    for dy in 0..64usize {
        let f = if dy == 0 { dy % 2 } else { dy % 3 } as u8;
        filters[dy / 4] |= f << ((dy % 4) * 2);
    }
    stream.extend_from_slice(&filters);
    for plane in [&y_plane, &u_plane, &v_plane, &a_plane] {
        for dy in 0..64usize {
            let f = (filters[dy / 4] >> ((dy % 4) * 2)) & 3;
            let row = &plane[dy * 64..(dy + 1) * 64];
            match f {
                0 => stream.extend_from_slice(row),
                1 => {
                    let mut prev = 0u8;
                    for &b in row {
                        stream.push(b.wrapping_sub(prev));
                        prev = b;
                    }
                }
                _ => {
                    let prev_row = &plane[(dy - 1) * 64..dy * 64];
                    for (&b, &pb) in row.iter().zip(prev_row) {
                        stream.push(b.wrapping_sub(pb));
                    }
                }
            }
        }
    }
    // Tile 1: SOLID | ALPHA_NONE
    stream.extend_from_slice(&[0x00, 10, 20, 30]);

    assert_eq!(decode(w, h, &stream).unwrap(), expected);

    // Invalid filter (3) must be rejected.
    let mut bad_f3 = stream.clone();
    bad_f3[15] |= 0b11;
    assert_eq!(decode(w, h, &bad_f3), Err(Error::Format));

    // UP (2) on row 0 must be rejected.
    let mut bad_up0 = stream.clone();
    bad_up0[15] = (bad_up0[15] & !0b11) | 0b10;
    assert_eq!(decode(w, h, &bad_up0), Err(Error::Format));
}

#[test]
fn translucent_solid_palette_and_mixed_tiles() {
    for n in [1, 2, 3, 4, 5, 16, 17, 256] {
        let const_a = pixels_with_alpha(129, 67, n, 127);
        let enc_c = encode(129, 67, &const_a).unwrap().unwrap();
        assert_eq!(enc_c[14] & 0xC0, 0x40);
        assert_eq!(decode(129, 67, &enc_c).unwrap(), const_a);

        if n >= 2 {
            let vary_a = pixels_varying_alpha(129, 67, n);
            let enc_v = encode(129, 67, &vary_a).unwrap().unwrap();
            assert_eq!(decode(129, 67, &enc_v).unwrap(), vary_a);
        }
    }

    // Tile 0: varying-alpha >256 colors (RAW | ALPHA_PLANE), Tile 1: opaque SOLID.
    let mut mixed = noisy(128, 64, 0xfeed_face, |x, y, s| {
        if x < 64 {
            ((s >> 8) ^ x as u64 ^ y as u64) as u8
        } else {
            255
        }
    });
    for row in mixed.chunks_mut(512) {
        row[256..].fill(255);
    }
    let enc = encode(128, 64, &mixed).unwrap().unwrap();
    assert_eq!(enc[14], 0x80 | 4); // RAW | ALPHA_PLANE
    assert_eq!(enc[15 + 4096 * 4], 0x00); // SOLID | ALPHA_NONE
    assert_eq!(decode(128, 64, &enc).unwrap(), mixed);

    // Pure varying-alpha noise where even RAW | ALPHA_PLANE cannot beat raw len.
    let vary_noise = noisy(64, 64, 42, |_, _, s| (s >> 40) as u8);
    assert_eq!(encode(64, 64, &vary_noise), Ok(None));
}

#[test]
fn scratch_apis_parallel_super_tiles_and_determinism() {
    let mut enc_scratch = EncoderScratch::new();
    let mut dec_scratch = DecoderScratch::new();
    let mut buf = Vec::new();
    let mut out_img = Vec::new();

    for (w, h, frame) in [
        (63, 65, ui_text_like(63, 65)),
        (512, 512, ui_text_like(512, 512)),
        (512, 512, gradient(512, 512, |_, _| 255)),
        (512, 512, pixels_varying_alpha(512, 512, 256)),
        (1920, 1080, ui_text_like(1920, 1080)),
        (8192, 32, ui_text_like(8192, 32)),
    ] {
        let a = encode(w, h, &frame).unwrap().unwrap();
        let b = encode_with_scratch(w, h, &frame, &mut enc_scratch)
            .unwrap()
            .unwrap();
        assert_eq!(a, b, "non-deterministic output for {w}x{h}");
        assert!(encode_into(w, h, &frame, &mut enc_scratch, &mut buf).unwrap());
        assert_eq!(a, buf, "encode_into mismatch for {w}x{h}");

        out_img.clear();
        out_img.resize(frame.len(), 0x5a);
        decode_into(w, h, &a, &mut out_img).unwrap();
        assert_eq!(out_img, frame, "decode_into mismatch for {w}x{h}");

        out_img.fill(0xa5);
        decode_into_with_scratch(w, h, &a, &mut out_img, &mut dec_scratch).unwrap();
        assert_eq!(
            out_img, frame,
            "decode_into_with_scratch mismatch for {w}x{h}"
        );
    }

    // Incompressible varying-alpha frame >= 512x512 returns Ok(false) cleanly.
    let inc = noisy(512, 512, 999, |_, _, s| (s >> 48) as u8);
    assert!(!encode_into(512, 512, &inc, &mut enc_scratch, &mut buf).unwrap());
    assert!(buf.is_empty());

    // Edge widths around 32-byte (8-pixel) micro-kernel chunks for solid prefix,
    // mixed alpha, and opaque RAW BGR packing.
    for w in [1u32, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 65] {
        let h = 32u32;
        let mut solid_prefix = vec![0u8; (w * h * 4) as usize];
        for px in solid_prefix.as_chunks_mut::<4>().0 {
            *px = [10, 20, 30, 255];
        }
        // Flip the final pixel so the solid-prefix scanner hits the exact tail.
        let last = solid_prefix.len() - 4;
        solid_prefix[last..].copy_from_slice(&[200, 100, 50, 255]);
        if let Some(enc) = encode(w, h, &solid_prefix).unwrap() {
            assert_eq!(decode(w, h, &enc).unwrap(), solid_prefix, "solid w={w}");
        }

        let opaque_noise = noisy(w, h, 0xabcd_0000 + u64::from(w), |_, _, _| 255);
        if let Some(enc) = encode(w, h, &opaque_noise).unwrap() {
            assert_eq!(decode(w, h, &enc).unwrap(), opaque_noise, "noise w={w}");
        }

        let mut alpha_tail = noisy(w, h, 0x5555_0000 + u64::from(w), |_, _, _| 255);
        let alpha_last = alpha_tail.len() - 1;
        alpha_tail[alpha_last] = 128;
        if let Some(enc) = encode(w, h, &alpha_tail).unwrap() {
            assert_eq!(decode(w, h, &enc).unwrap(), alpha_tail, "alpha w={w}");
        }
    }

    // Wrong dst buffer length returns Error::Length.
    let small = pixels(64, 64, 4);
    let enc_small = encode(64, 64, &small).unwrap().unwrap();
    let mut wrong_dst = vec![0u8; small.len() - 4];
    assert_eq!(
        decode_into(64, 64, &enc_small, &mut wrong_dst),
        Err(Error::Length)
    );
}

#[test]
fn reject_truncation_corrupt_headers_alpha_flags_palette_overrun_and_padding() {
    let mut b = encode(17, 13, &pixels(17, 13, 3)).unwrap().unwrap();
    for len in 0..b.len() {
        assert!(decode(17, 13, &b[..len]).is_err(), "truncated len {len}");
    }
    for (pos, value) in [
        (3, 0),              // bad magic
        (4, 2),              // reject v2 magic
        (5, 1),              // reject bad minor
        (6, 0),              // wrong width
        (10, 2),             // wrong tiles_x
        (14, 3),             // unknown tile kind
        (14, 0xc5),          // invalid alpha mode 0xC0
        (14, 0x80),          // ALPHA_PLANE forbidden on SOLID
        (15, 4),             // TWO with n=5 out of range
        (15, 1),             // TWO with n=2 out of range
        (25, 0xff),          // palette index out of range
        (b.len() - 1, 0xfc), // non-zero trailing padding bits
    ] {
        let mut bad = b.clone();
        bad[pos] = value;
        assert!(decode(17, 13, &bad).is_err(), "index {pos} value {value}");
    }

    // ALPHA_CONST with alpha == 255 must be rejected as non-canonical.
    let mut bad_ca = encode(64, 64, &pixels_with_alpha(64, 64, 1, 128))
        .unwrap()
        .unwrap();
    bad_ca[15] = 255;
    assert_eq!(decode(64, 64, &bad_ca), Err(Error::Format));

    // Geometry / length errors.
    assert_eq!(decode(8192, 8192, &b), Err(Error::Geometry));
    assert_eq!(decode(0, 1, &b), Err(Error::Geometry));
    assert!(decode(13, 17, &b).is_err());
    b.push(0);
    assert_eq!(decode(17, 13, &b), Err(Error::Length));
    assert_eq!(encode(13, 17, &b), Err(Error::Length));

    // decode_into leaves dst untouched on structural header/filter error.
    let grad = gradient(64, 64, |_, _| 255);
    let mut bad_rct = encode(64, 64, &grad).unwrap().unwrap();
    bad_rct[15] = 0xff; // invalid filter 3
    let sentinel = vec![0x77u8; grad.len()];
    let mut dst = sentinel.clone();
    assert_eq!(decode_into(64, 64, &bad_rct, &mut dst), Err(Error::Format));
    assert_eq!(dst, sentinel);

    // Non-zero filter padding bits on partial height PLANAR_RCT tile (h=69 -> last tile h=5, filter_bytes=2).
    let g69 = gradient(64, 69, |_, _| 255);
    let enc69 = encode(64, 69, &g69).unwrap().unwrap();
    assert_eq!(decode(64, 69, &enc69).unwrap(), g69);
    // Find tile 1 header right after tile 0 (1 + 16 + 64*64*3 = 12305 bytes).
    let tile1 = 14 + 1 + 16 + 64 * 64 * 3;
    assert_eq!(enc69[tile1], 7);
    let mut bad_pad = enc69.clone();
    bad_pad[tile1 + 2] |= 0b0100;
    assert_eq!(decode(64, 69, &bad_pad), Err(Error::Format));
}

#[test]
fn full_width_palette_out_of_range_never_commits() {
    for n in [3, 5, 9, 17, 255] {
        let input = pixels(64, 61, n);
        let data = encode(64, 61, &input).unwrap().unwrap();
        let header_off = 14 + 1 + 1 + n as usize * 3;
        for at in [header_off, data.len() - 1] {
            let mut bad = data.clone();
            bad[at] = 255;
            assert_eq!(decode(64, 61, &bad), Err(Error::Palette), "n={n} at={at}");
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

#[test]
fn batch_2bpp_4bpp_raw_and_mru_alternation_exact_and_reject_every_lane() {
    let make_stipple = |w: u32, h: u32, colors: u32| -> Vec<u8> {
        let mut out = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                let c = if colors == 2 {
                    (x + y) % 2
                } else {
                    (x % 2) * (colors / 2) + ((x / 2 + y * 3) % colors)
                } % colors;
                let p = [
                    (c * 29 + 11) as u8,
                    (c * 53 + 23) as u8,
                    (c * 71 + 41) as u8,
                    255,
                ];
                out[idx..idx + 4].copy_from_slice(&p);
            }
        }
        out
    };

    let mut enc = EncoderScratch::new();
    let mut dec = DecoderScratch::new();
    let mut buf = Vec::new();
    let mut dst = Vec::new();

    for (w, h) in [
        (64u32, 64u32),
        (65, 33),
        (640, 1125),
        (1280, 1024),
        (3250, 1125),
    ] {
        for colors in [2u32, 3, 4, 9, 15, 16] {
            let input = make_stipple(w, h, colors);
            assert!(encode_into(w, h, &input, &mut enc, &mut buf).unwrap());
            dst.resize(input.len(), 0);
            dst.fill(0x55);
            decode_into_with_scratch(w, h, &buf, &mut dst, &mut dec).unwrap();
            assert_eq!(dst, input, "mismatch {w}x{h} colors={colors}");
        }
        // >256-color opaque RAW BGR path.
        if w <= 1280 {
            let input = ui_text_like(w, h);
            if encode_into(w, h, &input, &mut enc, &mut buf).unwrap() {
                dst.resize(input.len(), 0);
                dst.fill(0xaa);
                decode_into_with_scratch(w, h, &buf, &mut dst, &mut dec).unwrap();
                assert_eq!(dst, input, "ui_text_like mismatch {w}x{h}");
            }
        }
    }

    // Reject out-of-range palette indices in every single lane (0..8) of 2bpp and 4bpp batches.
    let two_img = make_stipple(64, 64, 3);
    let two_enc = encode(64, 64, &two_img).unwrap().unwrap();
    let two_idx_off = 14 + 1 + 1 + 3 * 3;
    for lane in 0..8usize {
        let byte_off = two_idx_off + lane / 4;
        let shift = (lane % 4) * 2;
        let mut bad = two_enc.clone();
        bad[byte_off] = (bad[byte_off] & !(0x03 << shift)) | (0x03 << shift);
        assert_eq!(decode(64, 64, &bad), Err(Error::Palette), "TWO lane={lane}");
    }

    for n in [5u32, 9, 15] {
        let four_img = make_stipple(64, 64, n);
        let four_enc = encode(64, 64, &four_img).unwrap().unwrap();
        let four_idx_off = 14 + 1 + 1 + n as usize * 3;
        for lane in 0..8usize {
            let byte_off = four_idx_off + lane / 2;
            let shift = (lane % 2) * 4;
            for bad_val in [n as u8, 15u8] {
                let mut bad = four_enc.clone();
                bad[byte_off] = (bad[byte_off] & !(0x0f << shift)) | (bad_val << shift);
                assert_eq!(
                    decode(64, 64, &bad),
                    Err(Error::Palette),
                    "FOUR n={n} lane={lane} bad_val={bad_val}"
                );
            }
        }
    }

    // Reject out-of-range palette indices in every lane (0..8) and actual row tails
    // (`(tile_w / 8) * 8 .. tile_w`) of 8bpp BYTE tiles, and verify full 256-color
    // fast path across full and partial widths.
    for w in [59u32, 61, 64, 67, 75] {
        let tile0_w = w.min(64) as usize;
        let tail_start = (tile0_w / 8) * 8;
        for n in [17u32, 120, 255] {
            let byte_img = pixels(w, 64, n);
            let byte_enc = encode(w, 64, &byte_img).unwrap().unwrap();
            assert_eq!(decode(w, 64, &byte_enc).unwrap(), byte_img);
            let byte_idx_off = 14 + 1 + 1 + n as usize * 3;
            for pos in (0..8usize)
                .chain(tail_start..tile0_w)
                .chain((63 * tile0_w + tail_start)..(64 * tile0_w))
            {
                for bad_val in [n as u8, 255u8] {
                    let mut bad = byte_enc.clone();
                    bad[byte_idx_off + pos] = bad_val;
                    assert_eq!(
                        decode(w, 64, &bad),
                        Err(Error::Palette),
                        "BYTE w={w} n={n} pos={pos} bad_val={bad_val}"
                    );
                }
            }
            if w > 64 {
                let tile1_w = (w - 64) as usize;
                let tile1_tail = (tile1_w / 8) * 8;
                let tile1_off = byte_idx_off + 64 * 64;
                if w >= 75 || n <= 120 {
                    assert_eq!(byte_enc[tile1_off], 2, "w={w} n={n}"); // BYTE | ALPHA_NONE
                }
                if byte_enc[tile1_off] == 2 {
                    let tile1_n = usize::from(byte_enc[tile1_off + 1]) + 1;
                    let tile1_idx_off = tile1_off + 2 + tile1_n * 3;
                    for pos in (0..tile1_w.min(8))
                        .chain(tile1_tail..tile1_w)
                        .chain((63 * tile1_w + tile1_tail)..(64 * tile1_w))
                    {
                        for bad_val in [tile1_n as u8, 255u8] {
                            let mut bad = byte_enc.clone();
                            bad[tile1_idx_off + pos] = bad_val;
                            assert_eq!(
                                decode(w, 64, &bad),
                                Err(Error::Palette),
                                "BYTE right-edge tile1 w={w} n={n} pos={pos} bad_val={bad_val}"
                            );
                        }
                    }
                }
            }
        }
        let full_256 = pixels(w, 64, 256);
        let enc_256 = encode(w, 64, &full_256).unwrap().unwrap();
        assert_eq!(decode(w, 64, &enc_256).unwrap(), full_256);
    }

    // Exercise balanced row-band partitioning across non-divisible tile row counts
    // (12, 14, 17, 18, 20 rows) and mixed RAW / PLANAR_RCT / BYTE / FOUR tiles.
    for (w, h) in [
        (640u32, 705u32),
        (640, 833),
        (960, 1080),
        (640, 1109),
        (1025, 1217),
    ] {
        let mut mixed = ui_text_like(w, h);
        // Overlay a smooth gradient strip and an 8bpp palette strip so all tile decoders run.
        let grad = gradient(w.min(192), h.min(256), |_, _| 255);
        for y in 0..h.min(256) as usize {
            let src_off = y * w.min(192) as usize * 4;
            let dst_off = y * w as usize * 4;
            mixed[dst_off..dst_off + w.min(192) as usize * 4]
                .copy_from_slice(&grad[src_off..src_off + w.min(192) as usize * 4]);
        }
        assert!(encode_into(w, h, &mixed, &mut enc, &mut buf).unwrap());
        dst.resize(mixed.len(), 0);
        dst.fill(0x33);
        decode_into_with_scratch(w, h, &buf, &mut dst, &mut dec).unwrap();
        assert_eq!(dst, mixed, "balanced bands mismatch {w}x{h}");
    }
}

fn make_dense_eda_mix(w: u32, h: u32, raw_ratio_num: u32, raw_ratio_den: u32) -> Vec<u8> {
    let mut out = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        let ty = y / 64;
        for x in 0..w {
            let tx = x / 64;
            let tile_hash = (tx.wrapping_mul(17) + ty.wrapping_mul(31)) % raw_ratio_den;
            let idx = ((y * w + x) * 4) as usize;
            let rgb = if tile_hash < raw_ratio_num {
                // High-density >256-color tile (anti-aliased routing + vias -> RAW BGR)
                let v = x
                    .wrapping_mul(37)
                    .wrapping_add(y.wrapping_mul(73))
                    .wrapping_add((x ^ y).wrapping_mul(11));
                [
                    (v & 0xff) as u8,
                    ((v >> 3) & 0xff) as u8,
                    ((v >> 6) & 0xff) as u8,
                    255,
                ]
            } else if tile_hash + 1 == raw_ratio_den {
                // Smooth gradient / density-heatmap tile -> PLANAR_RCT
                [
                    ((x % 64) * 4) as u8,
                    ((y % 64) * 4) as u8,
                    (((x % 64 + y % 64) * 2) & 0xff) as u8,
                    255,
                ]
            } else {
                // 180-color multi-layer EDA BYTE (8bpp) tile with realistic short runs
                let layer =
                    ((x / 2).wrapping_mul(13) + (y / 2).wrapping_mul(29) + (x & 1) * 7) % 180;
                [
                    (layer.wrapping_mul(43) + 17) as u8,
                    (layer.wrapping_mul(89) + 53) as u8,
                    (layer.wrapping_mul(137) + 97) as u8,
                    255,
                ]
            };
            out[idx..idx + 4].copy_from_slice(&rgb);
        }
    }
    out
}

#[test]
#[ignore]
fn bench_xeda_eda_patches() {
    fn make_pattern(w: u32, h: u32, colors: u32) -> Vec<u8> {
        let mut out = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                let tag = (x / 9 + 3 * (y / 29)) % colors;
                let rgb = if y % 11 == 0 || x % 29 == 0 {
                    [0x30u8, 0xcf, 0xff, 255]
                } else if (x + y) % 5 == 0 {
                    [0, 0, 0, 255]
                } else {
                    [
                        ((tag + 1) * 0x27) as u8,
                        ((tag + 1) * 0x6f) as u8,
                        ((tag + 1) * 0x19) as u8,
                        255,
                    ]
                };
                out[idx..idx + 4].copy_from_slice(&rgb);
            }
        }
        out
    }

    let cases: Vec<(&str, u32, u32, Vec<u8>)> = vec![
        ("k-like-9c", 640, 1125, make_pattern(640, 1125, 9)),
        ("k-like-48c", 640, 1125, make_pattern(640, 1125, 48)),
        (
            "k-dense-mix",
            640,
            1109,
            make_dense_eda_mix(640, 1109, 13, 20),
        ),
        ("z-like-9c", 3250, 1125, make_pattern(3250, 1125, 9)),
        ("z-like-48c", 3250, 1125, make_pattern(3250, 1125, 48)),
        (
            "z-dense-mix",
            3250,
            1125,
            make_dense_eda_mix(3250, 1125, 9, 20),
        ),
    ];

    let mut enc = EncoderScratch::new();
    let mut dec = DecoderScratch::new();
    let mut encoded = Vec::new();
    for (label, w, h, img) in cases {
        let mut out = vec![0u8; img.len()];
        assert!(encode_into(w, h, &img, &mut enc, &mut encoded).unwrap());
        dec.set_timing(true);
        dec.reset_stats();
        decode_into_with_scratch(w, h, &encoded, &mut out, &mut dec).unwrap();
        let st = dec.stats();
        dec.set_timing(false);
        for _ in 0..5 {
            assert!(encode_into(w, h, &img, &mut enc, &mut encoded).unwrap());
            decode_into_with_scratch(w, h, &encoded, &mut out, &mut dec).unwrap();
        }
        let mut e_us = Vec::with_capacity(31);
        let mut d_us = Vec::with_capacity(31);
        for _ in 0..31 {
            let t0 = std::time::Instant::now();
            encode_into(w, h, &img, &mut enc, &mut encoded).unwrap();
            e_us.push(t0.elapsed().as_micros() as u64);
            let t1 = std::time::Instant::now();
            decode_into_with_scratch(w, h, &encoded, &mut out, &mut dec).unwrap();
            d_us.push(t1.elapsed().as_micros() as u64);
        }
        assert_eq!(out, img);
        e_us.sort_unstable();
        d_us.sort_unstable();
        println!(
            "{label:12} {w}x{h} enc_bytes={} (byte={} raw={} rct={} four={}) enc_med={}us dec_med={}us dec_p95={}us",
            encoded.len(),
            st.byte,
            st.raw,
            st.planar_rct,
            st.four,
            e_us[e_us.len() / 2],
            d_us[d_us.len() / 2],
            d_us[(d_us.len() * 95 / 100).min(d_us.len() - 1)],
        );
    }

    for (label, w, h, sleep_ms, iters, img) in [
        (
            "k-paced-90ms",
            640u32,
            1109u32,
            90u64,
            13usize,
            make_dense_eda_mix(640, 1109, 13, 20),
        ),
        (
            "z-paced-42ms",
            3250,
            1125,
            42,
            19,
            make_dense_eda_mix(3250, 1125, 9, 20),
        ),
    ] {
        let mut out = vec![0u8; img.len()];
        assert!(encode_into(w, h, &img, &mut enc, &mut encoded).unwrap());
        decode_into_with_scratch(w, h, &encoded, &mut out, &mut dec).unwrap();
        let mut d_us = Vec::with_capacity(iters);
        for _ in 0..iters {
            std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
            let t1 = std::time::Instant::now();
            decode_into_with_scratch(w, h, &encoded, &mut out, &mut dec).unwrap();
            d_us.push(t1.elapsed().as_micros() as u64);
        }
        assert_eq!(out, img);
        d_us.sort_unstable();
        println!(
            "{label:12} {w}x{h} sleep={}ms dec_p50={}us dec_p95={}us dec_max={}us",
            sleep_ms,
            d_us[d_us.len() / 2],
            d_us[(d_us.len() * 95 / 100).min(d_us.len() - 1)],
            d_us[d_us.len() - 1],
        );
    }
}

#[test]
fn encode_append_preserves_prefix_and_handles_limits_and_smooth_early_exit() {
    let mut scratch = EncoderScratch::new();
    let prefix = b"HEADER-PREFIX".to_vec();

    // Serial (< 512x512) and parallel (>= 512x512) Written + OverLimit.
    for (w, h) in [(64u32, 64u32), (640, 640)] {
        let img = ui_text_like(w, h);
        let expected = encode(w, h, &img).unwrap().unwrap();
        let mut out = prefix.clone();
        assert_eq!(
            encode_append(w, h, &img, &mut scratch, &mut out, expected.len()).unwrap(),
            EncodeAppend::Written(expected.len())
        );
        assert_eq!(&out[..prefix.len()], prefix.as_slice());
        assert_eq!(&out[prefix.len()..], expected.as_slice());
        assert_eq!(decode(w, h, &out[prefix.len()..]).unwrap(), img);

        let mut out_lim = prefix.clone();
        assert_eq!(
            encode_append(w, h, &img, &mut scratch, &mut out_lim, expected.len() - 1).unwrap(),
            EncodeAppend::OverLimit
        );
        assert_eq!(out_lim, prefix);
    }

    // NotSmaller must restore prefix and take precedence over max_payload = 0.
    for (w, h) in [(64u32, 64u32), (512, 512)] {
        let inc = noisy(w, h, 0x1357_2468, |_, _, s| (s >> 48) as u8);
        let mut out = prefix.clone();
        assert_eq!(
            encode_append(w, h, &inc, &mut scratch, &mut out, 0).unwrap(),
            EncodeAppend::NotSmaller
        );
        assert_eq!(out, prefix);
    }

    // Mixed smooth gradient + cliff/noise tiles roundtrip cleanly with early-exit RCT heuristic.
    let mut mixed = gradient(256, 256, |_, _| 255);
    let noise = noisy(256, 256, 0x9999_aaaa, |_, _, _| 255);
    for y in 0..256usize {
        for x in 128..256usize {
            let off = (y * 256 + x) * 4;
            mixed[off..off + 4].copy_from_slice(&noise[off..off + 4]);
        }
    }
    let mut out = prefix.clone();
    let EncodeAppend::Written(n) =
        encode_append(256, 256, &mixed, &mut scratch, &mut out, usize::MAX).unwrap()
    else {
        panic!("expected Written");
    };
    assert_eq!(
        decode(256, 256, &out[prefix.len()..prefix.len() + n]).unwrap(),
        mixed
    );

    // Geometry / length error restores prefix.
    assert_eq!(
        encode_append(64, 64, &[0u8; 16], &mut scratch, &mut out, usize::MAX),
        Err(Error::Length)
    );
    assert_eq!(out.len(), prefix.len() + n);
}
