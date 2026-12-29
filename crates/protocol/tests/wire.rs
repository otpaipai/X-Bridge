use std::io::Read;
use xb_protocol::*;

fn sample() -> Frame {
    let size = Size { w: 32, h: 8 };
    let dst = Handle {
        id: 4,
        generation: 2,
    };
    let rect = size.full();
    Frame {
        stamp: Stamp { epoch: 3, frame: 2 },
        base: 1,
        size,
        ops: vec![
            Op::Create { dst, size },
            Op::Fill {
                dst,
                rect,
                rgb: 0xaeb704,
            },
            Op::Copy {
                src: dst,
                dst: ROOT,
                rects: vec![Blit {
                    sx: 0,
                    sy: 0,
                    to: rect,
                }],
            },
            Op::Drop(dst),
            Op::Patch {
                dst: ROOT,
                rect,
                bgra: vec![255; 1024],
            },
        ],
    }
}

struct Fragmented<'a>(&'a [u8]);
impl Read for Fragmented<'_> {
    fn read(&mut self, dst: &mut [u8]) -> std::io::Result<usize> {
        let n = dst.len().min(3);
        self.0.read(&mut dst[..n])
    }
}

#[test]
fn stream_boundaries_and_truncation() {
    let p = encode_frame(&sample()).unwrap();
    let mut bytes = Vec::new();
    p.write(&mut bytes).unwrap();
    assert_eq!(&bytes[0..8], b"XBR2\x02\x00\x01\x00");
    for end in 0..bytes.len() {
        assert!(Packet::read(&bytes[..end], MAX_BODY).is_err());
    }
    let ack = applied(p.stamp, true);
    let mut ack_bytes = Vec::new();
    ack.write(&mut ack_bytes).unwrap();
    assert_eq!(ack_bytes.len(), MICRO_HEADER);
    assert_eq!(&ack_bytes[0..2], MICRO_MAGIC);
    bytes.extend_from_slice(&ack_bytes);
    let mut stream = Fragmented(&bytes);
    assert_eq!(Packet::read(&mut stream, MAX_BODY).unwrap(), p);
    assert_eq!(Packet::read(&mut stream, 0).unwrap(), ack);
    assert!(stream.0.is_empty());
    // Reject truncated micro-header, oversized micro-header, bad magic/version, and oversized full len.
    for end in 0..ack_bytes.len() {
        assert!(Packet::read(&ack_bytes[..end], MAX_BODY).is_err());
    }
    let micro_with_body = Packet {
        tag: 42,
        flags: 0,
        stamp: Stamp {
            epoch: u32::MAX as u64,
            frame: u32::MAX as u64,
        },
        body: (0..255u8).collect(),
    };
    let mut mb = Vec::new();
    micro_with_body.write(&mut mb).unwrap();
    assert_eq!(mb.len(), MICRO_HEADER + 255);
    assert_eq!(
        Packet::read(&mb[..], 254).unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
    let mut truncated_mb = mb;
    truncated_mb.pop();
    assert_eq!(truncated_mb.len(), MICRO_HEADER + 254);
    assert_eq!(
        Packet::read(&truncated_mb[..], 255).unwrap_err().kind(),
        std::io::ErrorKind::UnexpectedEof
    );
    // Reject legacy XBR1 and unknown prefixes.
    let mut legacy = bytes[..HEADER].to_vec();
    legacy[..4].copy_from_slice(b"XBR1");
    assert_eq!(
        Packet::read(&legacy[..], MAX_BODY).unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
    assert_eq!(
        Packet::read(&b"XN0000000000"[..], MAX_BODY)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidData
    );
    bytes[4] = 0;
    assert!(Packet::read(&bytes[..], MAX_BODY).is_err());
    bytes[4] = VERSION as u8;
    bytes[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(
        Packet::read(&bytes[..HEADER], MAX_BODY).unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
}

#[test]
fn micro_headers_mix_seamlessly_and_fallback_on_boundaries() {
    let cases = [
        // Exact micro-header boundary: tag=255, len=255, epoch/frame=u32::MAX, flags=0
        (
            Packet {
                tag: 255,
                flags: 0,
                stamp: Stamp {
                    epoch: u32::MAX as u64,
                    frame: u32::MAX as u64,
                },
                body: vec![0xab; 255],
            },
            true,
        ),
        // Body too large (256) -> full header
        (
            Packet {
                tag: 1,
                flags: 0,
                stamp: Stamp { epoch: 1, frame: 2 },
                body: vec![0xcd; 256],
            },
            false,
        ),
        // Tag > 255 -> full header
        (
            Packet {
                tag: 256,
                flags: 0,
                stamp: Stamp { epoch: 1, frame: 2 },
                body: vec![1, 2, 3],
            },
            false,
        ),
        // flags != 0 -> full header
        (
            Packet {
                tag: 1,
                flags: 1,
                stamp: Stamp { epoch: 1, frame: 2 },
                body: vec![1, 2, 3],
            },
            false,
        ),
        // epoch > u32::MAX -> full header
        (
            Packet {
                tag: 1,
                flags: 0,
                stamp: Stamp {
                    epoch: u32::MAX as u64 + 1,
                    frame: 0,
                },
                body: vec![],
            },
            false,
        ),
        // frame > u32::MAX -> full header
        (
            Packet {
                tag: 1,
                flags: 0,
                stamp: Stamp {
                    epoch: 0,
                    frame: u32::MAX as u64 + 1,
                },
                body: vec![],
            },
            false,
        ),
    ];
    let mut wire = Vec::new();
    for (pkt, expect_micro) in &cases {
        assert_eq!(pkt.can_use_micro_header(), *expect_micro);
        assert_eq!(
            pkt.header().unwrap().len(),
            if *expect_micro { MICRO_HEADER } else { HEADER }
        );
        pkt.write(&mut wire).unwrap();
    }
    let mut stream = Fragmented(&wire);
    for (expected, _) in &cases {
        assert_eq!(Packet::read(&mut stream, MAX_BODY).unwrap(), *expected);
    }
    assert!(stream.0.is_empty());
}

#[test]
fn compact_rect_and_blit_reject_overflow_and_reserved_opcodes() {
    let mut f = sample();
    let encoded = encode_frame(&f).unwrap();
    // Prefix 20 + Create 20 + Fill 24 + Copy 36 + Drop 12 + Patch (20 + 1024) = 1156
    assert_eq!(encoded.body.len(), 20 + 20 + 24 + 36 + 12 + 20 + 1024);
    assert_eq!(decode_frame(&encoded).unwrap(), f);

    // Rect x/y overflow never truncates silently.
    for bad_rect in [
        Rect {
            x: i16::MAX as i32 + 1,
            y: 0,
            size: Size { w: 1, h: 1 },
        },
        Rect {
            x: i16::MIN as i32 - 1,
            y: 0,
            size: Size { w: 1, h: 1 },
        },
        Rect {
            x: 0,
            y: 0,
            size: Size { w: 0, h: 1 },
        },
        Rect {
            x: 0,
            y: 0,
            size: Size {
                w: MAX_SIDE + 1,
                h: 1,
            },
        },
        Rect {
            x: 0,
            y: 0,
            size: Size { w: 7680, h: 2161 },
        },
    ] {
        let bad = Frame {
            ops: vec![Op::Fill {
                dst: ROOT,
                rect: bad_rect,
                rgb: 0,
            }],
            ..f.clone()
        };
        assert_eq!(encode_frame(&bad), Err(Error::Bounds));
    }

    // Blit sx/sy overflow never truncates silently.
    for (sx, sy) in [(i32::MAX, 0), (0, i32::MIN), (i16::MAX as i32 + 1, 0)] {
        let bad = Frame {
            ops: vec![Op::Copy {
                src: ROOT,
                dst: ROOT,
                rects: vec![Blit {
                    sx,
                    sy,
                    to: Rect {
                        x: 0,
                        y: 0,
                        size: Size { w: 1, h: 1 },
                    },
                }],
            }],
            ..f.clone()
        };
        assert_eq!(encode_frame(&bad), Err(Error::Bounds));
    }

    // Decode rejects compact Rect exceeding MAX_PIXELS or MAX_SIDE.
    let mut over_pixels = encode_frame(&Frame {
        ops: vec![Op::Fill {
            dst: ROOT,
            rect: f.size.full(),
            rgb: 0,
        }],
        ..f.clone()
    })
    .unwrap();
    // Fill body: prefix 20 + op_header 12 + x(2) y(2) w(2) h(2) rgb(4)
    over_pixels.body[36..38].copy_from_slice(&7680u16.to_le_bytes());
    over_pixels.body[38..40].copy_from_slice(&2161u16.to_le_bytes());
    assert_eq!(decode_frame(&over_pixels), Err(Error::Bounds));

    // Reserved opcode (19) still decodes as Unsupported.
    f.ops = vec![Op::Drop(ROOT)];
    let mut reserved = encode_frame(&f).unwrap();
    reserved.body[20..24].copy_from_slice(&19u32.to_le_bytes());
    assert_eq!(decode_frame(&reserved), Err(Error::Unsupported));
}

#[test]
fn preview_patch_op_18_roundtrips_and_rejects_bad_bounds() {
    let size = Size { w: 200, h: 180 };
    let layer = Handle {
        id: LAYER_ID_BASE,
        generation: 4,
    };
    let cases = [
        (
            ROOT,
            Rect {
                x: 1,
                y: 2,
                size: Size { w: 1, h: 1 },
            },
            Size { w: 1, h: 1 },
        ),
        (
            ROOT,
            Rect {
                x: 10,
                y: 12,
                size: Size { w: 129, h: 131 },
            },
            Size { w: 65, h: 66 },
        ),
        (
            layer,
            Rect {
                x: 0,
                y: 0,
                size: Size { w: 64, h: 33 },
            },
            Size { w: 32, h: 17 },
        ),
    ];
    let ops: Vec<Op> = cases
        .into_iter()
        .enumerate()
        .map(|(i, (dst, rect, sample_size))| {
            let px = sample_size.pixels().unwrap();
            let mut data = Vec::with_capacity(px * 4);
            for p in 0..px {
                let v = (p.wrapping_add(i * 17) & 0xff) as u8;
                data.extend([v, v.wrapping_mul(3), v.wrapping_add(50), 255]);
            }
            Op::PreviewPatch {
                dst,
                rect,
                sample_size,
                data,
            }
        })
        .collect();
    let frame = Frame {
        stamp: Stamp { epoch: 2, frame: 3 },
        base: 2,
        size,
        ops,
    };
    let pkt = encode_frame(&frame).unwrap();
    assert_eq!(decode_frame(&pkt).unwrap(), frame);
    let est = estimate_frame_body_bytes(&frame).unwrap();
    assert!(est >= pkt.body.len(), "est={est} < body={}", pkt.body.len());
    check_frame_body_limit(&frame, est).unwrap();
    assert_eq!(check_frame_body_limit(&frame, est - 1), Err(Error::Limit));

    // Reject dst.id == 0 with non-ROOT generation.
    let bad_dst = Frame {
        ops: vec![Op::PreviewPatch {
            dst: Handle {
                id: 0,
                generation: 2,
            },
            rect: Rect {
                x: 0,
                y: 0,
                size: Size { w: 4, h: 4 },
            },
            sample_size: Size { w: 2, h: 2 },
            data: vec![255; 16],
        }],
        ..frame.clone()
    };
    assert_eq!(encode_frame(&bad_dst), Err(Error::Generation));

    // Reject wrong sample_size (not exact ceil(w/2) x ceil(h/2)).
    let bad_sample = Frame {
        ops: vec![Op::PreviewPatch {
            dst: ROOT,
            rect: Rect {
                x: 0,
                y: 0,
                size: Size { w: 5, h: 5 },
            },
            sample_size: Size { w: 2, h: 2 },
            data: vec![255; 16],
        }],
        ..frame.clone()
    };
    assert_eq!(encode_frame(&bad_sample), Err(Error::Bounds));

    // Reject mismatched data length.
    let bad_len = Frame {
        ops: vec![Op::PreviewPatch {
            dst: ROOT,
            rect: Rect {
                x: 0,
                y: 0,
                size: Size { w: 5, h: 5 },
            },
            sample_size: Size { w: 3, h: 3 },
            data: vec![255; 32],
        }],
        ..frame.clone()
    };
    assert_eq!(encode_frame(&bad_len), Err(Error::Length));

    // Reject wire-corrupted sample_size and out-of-bounds ROOT rect.
    let single = Frame {
        ops: vec![Op::PreviewPatch {
            dst: ROOT,
            rect: Rect {
                x: 190,
                y: 0,
                size: Size { w: 10, h: 10 },
            },
            sample_size: Size { w: 5, h: 5 },
            data: vec![255; 100],
        }],
        ..frame
    };
    let mut bad_wire_sample = encode_frame(&single).unwrap();
    // header(20) + op_header(12) + rect(8) = 40 -> sample_size u16 w, u16 h
    bad_wire_sample.body[40..42].copy_from_slice(&4u16.to_le_bytes());
    assert_eq!(decode_frame(&bad_wire_sample), Err(Error::Bounds));

    let mut bad_wire_oob = encode_frame(&single).unwrap();
    // rect.x at offset 32..34 -> push past canvas width 200
    bad_wire_oob.body[32..34].copy_from_slice(&191i16.to_le_bytes());
    assert_eq!(decode_frame(&bad_wire_oob), Err(Error::Bounds));
}

#[test]
fn phase2_ops_12_to_17_roundtrip_and_reject_bad_bounds() {
    let size = Size { w: 64, h: 48 };
    let layer = Handle {
        id: 10,
        generation: 3,
    };
    let glyph = AlphaGlyph {
        index: 4095,
        width: 2,
        height: 3,
        subpixel: false,
        alpha: vec![0, 64, 128, 192, 254, 255],
    };
    let lcd_glyph = AlphaGlyph {
        index: 4094,
        width: 2,
        height: 2,
        subpixel: true,
        alpha: vec![0, 64, 128, 255, 10, 20, 30, 40, 255, 128, 64, 0, 1, 2, 3, 4],
    };
    let lcd_pkt = encode_frame(&Frame {
        stamp: Stamp { epoch: 5, frame: 2 },
        base: 1,
        size,
        ops: vec![Op::DefineAlphaGlyph(lcd_glyph.clone())],
    })
    .unwrap();
    // Width byte sits at body[20 frame hdr + 12 op hdr + 2 index = 34], with 0x80 bit set.
    assert_eq!(lcd_pkt.body[34], 0x80 | 2);
    assert_eq!(
        decode_frame(&lcd_pkt).unwrap().ops,
        vec![Op::DefineAlphaGlyph(lcd_glyph.clone())]
    );
    // Reject bad LCD width (0x80 | 0 and 0x80 | 65) and mismatched A8/BGRA lengths.
    for raw_w in [0x80u8, 0x80 | (MAX_ALPHA_GLYPH_SIDE + 1)] {
        let mut bad = lcd_pkt.clone();
        bad.body[34] = raw_w;
        assert_eq!(decode_frame(&bad), Err(Error::Bounds));
    }
    assert_eq!(
        AlphaGlyph {
            subpixel: true,
            alpha: vec![0; 4], // A8 length instead of BGRA 16
            ..lcd_glyph.clone()
        }
        .check(),
        Err(Error::Length)
    );
    assert_eq!(
        AlphaGlyph {
            subpixel: false,
            alpha: vec![0; 16], // BGRA length instead of A8 4
            ..lcd_glyph
        }
        .check(),
        Err(Error::Length)
    );
    let run = Op::GlyphRun {
        dst: ROOT,
        clip: Rect {
            x: 2,
            y: 4,
            size: Size { w: 20, h: 12 },
        },
        fg: 0x336699,
        glyphs: vec![
            GlyphPlacement {
                index: 4095,
                x: -1,
                y: 5,
            },
            GlyphPlacement {
                index: 0,
                x: 10,
                y: -2,
            },
        ],
    };
    let update_rect = Rect {
        x: 1,
        y: 2,
        size: Size { w: 4, h: 2 },
    };
    let update_data = vec![
        10, 20, 30, 128, 0, 0, 0, 0, 50, 60, 70, 255, 1, 2, 3, 4, 12, 34, 56, 78, 90, 11, 22, 255,
        0, 100, 50, 200, 255, 255, 255, 255,
    ];
    let scene = vec![LayerPlacement {
        layer,
        x: -3,
        y: 7,
        clip: vec![
            Rect {
                x: 0,
                y: 7,
                size: Size { w: 12, h: 10 },
            },
            Rect {
                x: 6,
                y: 7,
                size: Size { w: 8, h: 10 },
            },
        ],
        opacity: 180,
    }];
    let frame = Frame {
        stamp: Stamp { epoch: 5, frame: 2 },
        base: 1,
        size,
        ops: vec![
            Op::DefineAlphaGlyph(glyph.clone()),
            run.clone(),
            Op::CreateLayer {
                layer,
                size: Size { w: 16, h: 12 },
                opaque: false,
            },
            Op::UpdateLayer {
                layer,
                rect: update_rect,
                data: update_data.clone(),
            },
            Op::SetScene(scene.clone()),
            Op::SetScene(vec![]),
            Op::DropLayer(layer),
        ],
    };
    let encoded = encode_frame(&frame).unwrap();
    assert_eq!(decode_frame(&encoded).unwrap(), frame);

    // Every prefix truncation fails cleanly.
    for n in 0..encoded.body.len() {
        let mut bad = encoded.clone();
        bad.body.truncate(n);
        assert!(decode_frame(&bad).is_err(), "truncate {n}");
    }

    // Reject invalid alpha glyph metadata.
    for bad_glyph in [
        AlphaGlyph {
            index: MAX_ALPHA_GLYPHS as u16,
            ..glyph.clone()
        },
        AlphaGlyph {
            width: 0,
            alpha: vec![],
            ..glyph.clone()
        },
        AlphaGlyph {
            height: MAX_ALPHA_GLYPH_SIDE + 1,
            alpha: vec![0; 2 * (usize::from(MAX_ALPHA_GLYPH_SIDE) + 1)],
            ..glyph.clone()
        },
        AlphaGlyph {
            alpha: vec![0; 5],
            ..glyph.clone()
        },
    ] {
        let bad = Frame {
            ops: vec![Op::DefineAlphaGlyph(bad_glyph)],
            ..frame.clone()
        };
        assert!(encode_frame(&bad).is_err());
    }

    // Reject non-ROOT header on DefineAlphaGlyph and SetScene.
    for op in [Op::DefineAlphaGlyph(glyph), Op::SetScene(scene.clone())] {
        let mut p = encode_frame(&Frame {
            ops: vec![op],
            ..frame.clone()
        })
        .unwrap();
        p.body[24..28].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(decode_frame(&p), Err(Error::Unsupported));
    }

    // Reject invalid GlyphRun fg, empty glyphs, oversized run, and bad glyph index.
    for bad_run in [
        Op::GlyphRun {
            dst: ROOT,
            clip: size.full(),
            fg: 0x0100_0000,
            glyphs: vec![GlyphPlacement {
                index: 0,
                x: 0,
                y: 0,
            }],
        },
        Op::GlyphRun {
            dst: ROOT,
            clip: size.full(),
            fg: 0,
            glyphs: vec![],
        },
        Op::GlyphRun {
            dst: ROOT,
            clip: size.full(),
            fg: 0,
            glyphs: vec![
                GlyphPlacement {
                    index: 0,
                    x: 0,
                    y: 0
                };
                MAX_GLYPH_RUN + 1
            ],
        },
        Op::GlyphRun {
            dst: ROOT,
            clip: size.full(),
            fg: 0,
            glyphs: vec![GlyphPlacement {
                index: MAX_ALPHA_GLYPHS as u16,
                x: 0,
                y: 0,
            }],
        },
    ] {
        let bad = Frame {
            ops: vec![bad_run],
            ..frame.clone()
        };
        assert!(encode_frame(&bad).is_err());
    }

    // Reject ROOT / zero-generation handles on layer ops and invalid opaque flag.
    for bad_handle in [
        ROOT,
        Handle {
            id: 0,
            generation: 5,
        },
        Handle {
            id: 2,
            generation: 0,
        },
    ] {
        for bad_op in [
            Op::CreateLayer {
                layer: bad_handle,
                size: Size { w: 4, h: 4 },
                opaque: true,
            },
            Op::UpdateLayer {
                layer: bad_handle,
                rect: update_rect,
                data: update_data.clone(),
            },
            Op::DropLayer(bad_handle),
            Op::SetScene(vec![LayerPlacement {
                layer: bad_handle,
                x: 0,
                y: 0,
                clip: vec![],
                opacity: 255,
            }]),
        ] {
            assert_eq!(
                encode_frame(&Frame {
                    ops: vec![bad_op],
                    ..frame.clone()
                }),
                Err(Error::Generation)
            );
        }
    }

    let mut bad_opaque = encode_frame(&Frame {
        ops: vec![Op::CreateLayer {
            layer,
            size: Size { w: 4, h: 4 },
            opaque: true,
        }],
        ..frame.clone()
    })
    .unwrap();
    *bad_opaque.body.last_mut().unwrap() = 2;
    assert_eq!(decode_frame(&bad_opaque), Err(Error::Unsupported));

    // Reject oversized CreateLayer (> MAX_PIXELS) and SetScene layer/clip limits.
    assert_eq!(
        encode_frame(&Frame {
            ops: vec![Op::CreateLayer {
                layer,
                size: Size { w: 7680, h: 2161 },
                opaque: true,
            }],
            ..frame.clone()
        }),
        Err(Error::Limit)
    );
    assert_eq!(
        encode_frame(&Frame {
            ops: vec![Op::SetScene(vec![scene[0].clone(); MAX_LAYERS + 1])],
            ..frame.clone()
        }),
        Err(Error::Limit)
    );
    assert_eq!(
        encode_frame(&Frame {
            ops: vec![Op::SetScene(vec![LayerPlacement {
                layer,
                x: 0,
                y: 0,
                clip: vec![
                    Rect {
                        x: 0,
                        y: 0,
                        size: Size { w: 2, h: 2 }
                    };
                    MAX_SCENE_CLIPS + 1
                ],
                opacity: 255,
            }])],
            ..frame
        }),
        Err(Error::Limit)
    );
}

#[test]
fn estimate_frame_body_bytes_bounds_encoded_size_and_enforces_limit() {
    let f = sample();
    let est = estimate_frame_body_bytes(&f).unwrap();
    let enc = encode_frame(&f).unwrap();
    assert!(enc.body.len() <= est);
    check_frame_body_limit(&f, est).unwrap();
    assert_eq!(check_frame_body_limit(&f, est - 1), Err(Error::Limit));

    let layer = Handle {
        id: LAYER_ID_BASE,
        generation: 2,
    };
    let phase2 = Frame {
        stamp: Stamp { epoch: 2, frame: 2 },
        base: 1,
        size: Size { w: 64, h: 64 },
        ops: vec![
            Op::DefineAlphaGlyph(AlphaGlyph {
                index: 0,
                width: 2,
                height: 2,
                subpixel: false,
                alpha: vec![1, 2, 3, 4],
            }),
            Op::CreateLayer {
                layer,
                size: Size { w: 8, h: 8 },
                opaque: false,
            },
            Op::GlyphRun {
                dst: layer,
                clip: Size { w: 8, h: 8 }.full(),
                fg: 0x336699,
                glyphs: vec![GlyphPlacement {
                    index: 0,
                    x: 1,
                    y: 1,
                }],
            },
            Op::UpdateLayer {
                layer,
                rect: Size { w: 4, h: 4 }.full(),
                data: vec![128; 64],
            },
            Op::SetScene(vec![LayerPlacement {
                layer,
                x: 2,
                y: 3,
                clip: vec![Rect {
                    x: 2,
                    y: 3,
                    size: Size { w: 4, h: 4 },
                }],
                opacity: 200,
            }]),
            Op::DropLayer(layer),
        ],
    };
    let est2 = estimate_frame_body_bytes(&phase2).unwrap();
    let enc2 = encode_frame(&phase2).unwrap();
    assert_eq!(enc2.body.len(), est2);
    assert_eq!(check_frame_body_limit(&phase2, est2 - 1), Err(Error::Limit));
    assert!(MAX_BODY >= est2);

    // Three 3840x2160 UpdateLayer ops exceed MAX_BODY (72 MiB) cleanly without overflow.
    let big_rect = Size { w: 3840, h: 2160 }.full();
    let big_data = vec![0u8; 3840 * 2160 * 4];
    let oversized = Frame {
        stamp: Stamp { epoch: 2, frame: 3 },
        base: 2,
        size: Size { w: 3840, h: 2160 },
        ops: vec![
            Op::UpdateLayer {
                layer,
                rect: big_rect,
                data: big_data.clone(),
            },
            Op::UpdateLayer {
                layer,
                rect: big_rect,
                data: big_data.clone(),
            },
            Op::UpdateLayer {
                layer,
                rect: big_rect,
                data: big_data,
            },
        ],
    };
    assert!(estimate_frame_body_bytes(&oversized).unwrap() > MAX_BODY);
    assert_eq!(
        check_frame_body_limit(&oversized, MAX_BODY),
        Err(Error::Limit)
    );
}

#[test]
fn bad_lengths_tags_counts_and_flags() {
    let frame = sample();
    let p = encode_frame(&frame).unwrap();
    assert_eq!(decode_frame(&p).unwrap(), frame);
    for n in 0..p.body.len() {
        let mut corrupt = p.clone();
        corrupt.body.truncate(n);
        assert!(decode_frame(&corrupt).is_err());
    }
    for n in [16, 20, 64 + 20, p.body.len() - 1024 - 4] {
        let mut corrupt = p.clone();
        corrupt.body[n..n + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_frame(&corrupt).is_err());
    }
    let mut bad = p.clone();
    bad.flags = 1;
    assert_eq!(decode_frame(&bad), Err(Error::Unsupported));
    bad = p.clone();
    bad.body.push(0);
    assert_eq!(decode_frame(&bad), Err(Error::Length));
    assert_eq!(parse_applied(&p), Err(Error::Ack));
}

#[test]
fn only_the_outstanding_stamp_can_advance_the_sender() {
    let mut sender = Sender::new(3).unwrap();
    let mut f = sample();
    assert_eq!(sender.submit(&f), Err(Error::Sequence));
    f.stamp.frame = 1;
    f.base = 0;
    sender.submit(&f).unwrap();
    assert_eq!(sender.submit(&f), Err(Error::Sequence));
    for (epoch, frame) in [(2, 1), (4, 1), (3, 2), (3, 0)] {
        assert_eq!(
            sender.acknowledge(Stamp { epoch, frame }, true),
            Err(Error::Ack)
        );
        assert_eq!(sender.base(), 0);
    }
    sender.acknowledge(f.stamp, true).unwrap();
    assert_eq!(sender.acknowledge(f.stamp, true), Err(Error::Ack));
    assert_eq!(sender.base(), 1);
    let f = sample();
    sender.submit(&f).unwrap();
    sender.acknowledge(f.stamp, false).unwrap();
    assert_eq!(sender.base(), 0);
    let mut next = f.clone();
    next.stamp.frame = 3;
    next.base = 2;
    assert_eq!(sender.submit(&next), Err(Error::Sequence));
    next.base = 0;
    sender.submit(&next).unwrap();
}

#[test]
fn session_messages_are_bounded_and_epoch_bound() {
    use xb_protocol::control::{Control::*, Denial, Id, Info};
    let id = Id([0xa5; 16]);
    let s = Info {
        id,
        name: "顶层窗口".into(),
        size: Size { w: 1280, h: 720 },
        epoch: 3,
        busy: true,
        live: true,
    };
    let stamp = Stamp { epoch: 3, frame: 2 };
    assert_eq!(id.to_string().parse(), Ok(id));
    for bad in [
        "",
        "x",
        "000000000000000000000000000000α",
        "0x123456789012345678901234567890",
    ] {
        assert!(bad.parse::<Id>().is_err());
    }
    for msg in [
        Hello(xb_protocol::control::Requirements::local()),
        Welcome(xb_protocol::control::Requirements::local()),
        Incompatible(xb_protocol::control::Requirements::local()),
        List,
        Sessions(vec![s.clone()]),
        Get(id),
        Create(s.name.clone()),
        Details(s.clone()),
        Attach(id),
        Attached(s),
        Detach(stamp),
        Detached(stamp),
        Terminate(id, 3),
        Terminated(id),
        Complete(stamp),
        Denied(Denial::Busy),
    ] {
        let mut p = msg.encode().unwrap();
        assert_eq!(xb_protocol::control::Control::decode(&p), Ok(msg));
        p.body.push(0);
        assert!(xb_protocol::control::Control::decode(&p).is_err());
    }
    for bad in ["", "a\nb", &"a".repeat(65)] {
        assert!(Create(bad.into()).encode().is_err());
    }
    for bad in ["", "client", "0.1.2\u{202e}main", "1.0\n2.0", "1.0@host"] {
        let mut info = xb_protocol::control::Requirements::local();
        info.version = bad.into();
        assert!(Welcome(info).encode().is_err());
    }
    let mut p = List.encode().unwrap();
    p.stamp = stamp;
    assert_eq!(
        xb_protocol::control::Control::decode(&p),
        Err(Error::Sequence)
    );
}

#[test]
fn cluster_auth_and_shadow_messages_roundtrip_and_enforce_bounds() {
    use xb_protocol::control::{
        AuthState, ClusterInfo, Control::*, Denial, DevicePair, Id, Info, LoginRequest,
        ShadowAccess, TlsBootstrap,
    };
    use xb_protocol::live::{AssistEntry, AssistNotice};

    let id = Id([0x5c; 16]);
    let info = Info {
        id,
        name: "Virtuoso-IC23".into(),
        size: Size { w: 2560, h: 1440 },
        epoch: 4,
        busy: true,
        live: true,
    };
    let stamp = Stamp { epoch: 4, frame: 9 };
    let pair = DevicePair {
        label: "Office-PC".into(),
        cert_der: vec![0x30; 128],
    };
    for msg in [
        WhoAmI,
        Identity(AuthState {
            authenticated: false,
            user: String::new(),
            is_admin: false,
            paired_fingerprint: None,
        }),
        Identity(AuthState {
            authenticated: true,
            user: "admin_wang".into(),
            is_admin: true,
            paired_fingerprint: Some("sha256:0123456789abcdef".into()),
        }),
        Authenticate(LoginRequest {
            user: "alice".into(),
            password: "ephemeral-secret".into(),
            pair: None,
        }),
        Authenticate(LoginRequest {
            user: "alice".into(),
            password: "paired-secret".into(),
            pair: Some(pair.clone()),
        }),
        PairDevice(pair),
        Paired(TlsBootstrap {
            fingerprint: "sha256:fedcba9876543210".into(),
            server_cert_der: vec![0x30; 96],
            tls_port: 14500,
        }),
        ListCluster { all_users: false },
        ListCluster { all_users: true },
        ClusterSessions(vec![ClusterInfo {
            info,
            owner: "alice".into(),
            node: "cad02".into(),
            endpoint: "cad02.hpc.local:14500".into(),
            viewers: 2,
        }]),
        RouteNode {
            node: "cad02:14500".into(),
            target_user: Some("alice".into()),
        },
        RouteNode {
            node: String::new(),
            target_user: Some("alice".into()),
        },
        Routed,
        AttachShadow {
            id,
            access: ShadowAccess::ViewOnly,
            assistant: "admin_wang".into(),
        },
        SetShadowAccess(stamp, ShadowAccess::SharedInput),
        ShadowAccessChanged(stamp, ShadowAccess::ViewOnly),
        Denied(Denial::Unauthorized),
        Denied(Denial::Forbidden),
        Denied(Denial::RateLimited),
    ] {
        let mut p = msg.encode().unwrap();
        assert_eq!(xb_protocol::control::Control::decode(&p), Ok(msg));
        p.body.push(0);
        assert!(xb_protocol::control::Control::decode(&p).is_err());
    }

    // Password must never leak into Debug formatting
    let req = LoginRequest {
        user: "alice".into(),
        password: "TOP_SECRET_PASSWORD".into(),
        pair: None,
    };
    assert!(!format!("{req:?}").contains("TOP_SECRET_PASSWORD"));

    // Live AssistNotice roundtrip
    let notice = AssistNotice {
        viewers: vec![AssistEntry {
            name: "admin_wang".into(),
            access: ShadowAccess::ViewOnly,
            is_admin: true,
        }],
    };
    let pkt = notice.packet(stamp).unwrap();
    assert_eq!(AssistNotice::parse(&pkt, stamp).unwrap(), notice);
    assert!(AssistNotice::parse(&pkt, Stamp { epoch: 4, frame: 8 }).is_err());
}
#[test]
fn raster_tags_have_strict_length_and_plane_bounds() {
    let mut f = sample();
    f.ops = vec![Op::Line {
        dst: ROOT,
        segment: Segment {
            x: 3,
            y: 0,
            dx: -3,
            dy: 3,
            error: -4,
            count: 4,
        },
        logic: Logic {
            and: 0xff00ff,
            xor: 0x556677,
        },
    }];
    let encoded = encode_frame(&f).unwrap();
    assert_eq!(encoded.body.len(), 20 + 44);
    assert_eq!(decode_frame(&encoded).unwrap(), f);
    for i in [52, 56, 60] {
        let mut p = encoded.clone();
        p.body[i + 3] = 0xff;
        assert!(decode_frame(&p).is_err());
    }
    for n in 0..encoded.body.len() {
        let mut p = encoded.clone();
        p.body.truncate(n);
        assert!(decode_frame(&p).is_err(), "{n}");
    }
}

#[test]
fn mask_fields_are_bounded_and_bit_order_is_preserved() {
    let mut f = sample();
    f.ops = vec![
        Op::DefineMask(Bitmap {
            width: 32,
            rows: vec![0x80000001],
        }),
        Op::Mask {
            dst: ROOT,
            rect: f.size.full(),
            index: 0,
            fg: 3,
            bg: None,
        },
    ];
    let packet = encode_frame(&f).unwrap();
    assert_eq!(decode_frame(&packet).unwrap(), f);
    // Prefix(20) + DefineMask(header 12 + width 4 + h 4 + row 4 = 24)
    // + Mask(header 12 + rect 8 + index 4 + fg 4 + bg 4 = 32)
    for (byte, value) in [
        (24, 2u32),
        (28, 2),
        (32, 0),
        (32, 31),
        (32, 33),
        (36, 0),
        (36, 65),
        (64, 2 * MAX_MASKS as u32),
        (64, u32::MAX),
        (68, 0x1000000),
        (72, 0x1000000),
    ] {
        let mut bad = packet.clone();
        bad.body[byte..byte + 4].copy_from_slice(&u32::to_le_bytes(value));
        assert!(decode_frame(&bad).is_err(), "{byte}={value}");
    }
    for n in 0..packet.body.len() {
        let mut bad = packet.clone();
        bad.body.truncate(n);
        assert!(decode_frame(&bad).is_err());
    }
}
