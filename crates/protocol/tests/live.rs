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
        Input::SyncLocks {
            caps: true,
            num: false,
        },
        Input::SyncLocks {
            caps: false,
            num: true,
        },
    ];
    let p = poll(BASE, &events).unwrap();
    assert_eq!(parse_poll(&p, BASE, SIZE).unwrap(), events);
    let mut tx = InputStream::new(BASE.epoch);
    let mut rx = InputStream::new(BASE.epoch);
    let async_pkt = tx.encode(&events).unwrap();
    assert_eq!(rx.decode(&async_pkt, SIZE).unwrap(), events);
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
        vec![5, 0],
        vec![5, 2, 0],
        vec![5, 0, 2],
        vec![6],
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
    // Prefix(20) + op_header(12) + compact rect(8) + len(4) + XEDA payload
    assert_eq!((p.flags, p.body[20]), (0, 10));
    assert_eq!(decode_live(&p).unwrap(), frame);
    for (byte, value) in [(24, 1), (32, 1), (40, 0), (44, 0), (48, 1), (49, 10)] {
        let mut bad = p.clone();
        bad.body[byte] = value;
        assert!(decode_live(&bad).is_err(), "{byte}");
    }
    let mut hostile = p.clone();
    let size = Size { w: 2048, h: 2048 };
    let mut tile = b"XEDA\x03\x00".to_vec();
    for i in [2048u16, 2048, 32, 32] {
        tile.extend(i.to_le_bytes());
    }
    for _ in 0..1024 {
        tile.extend([0, 0, 0, 0]);
    }
    hostile.body.truncate(8);
    // 13 * (2048 * 2048 * 4) = 208 MiB > MAX_BODY (192 MiB).
    for i in [size.w, size.h, 13] {
        hostile.body.extend(i.to_le_bytes());
    }
    for _ in 0..13 {
        for i in [10u32, 0, 1] {
            hostile.body.extend(i.to_le_bytes());
        }
        for i in [0u16, 0, size.w as u16, size.h as u16] {
            hostile.body.extend(i.to_le_bytes());
        }
        hostile.body.extend((tile.len() as u32).to_le_bytes());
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
    for (index, v) in [(0, 0), (2, 0), (4, 2), (6, 1)] {
        let mut bad = p.clone();
        bad.body[index] = v;
        assert!(CursorShape::parse(&bad, BASE).is_err());
    }
    let mut oversized_cursor = p.clone();
    oversized_cursor.body[0..2].copy_from_slice(&(CURSOR_LIMIT + 1).to_le_bytes());
    assert_eq!(
        CursorShape::parse(&oversized_cursor, BASE),
        Err(Error::Bounds)
    );
    let max_cursor = CursorShape {
        width: CURSOR_LIMIT,
        height: CURSOR_LIMIT,
        xhot: CURSOR_LIMIT - 1,
        yhot: CURSOR_LIMIT - 1,
        argb: vec![0xff112233; usize::from(CURSOR_LIMIT) * usize::from(CURSOR_LIMIT)],
    };
    let max_pkt = max_cursor.packet(BASE).unwrap();
    assert_eq!(CursorShape::parse(&max_pkt, BASE).unwrap(), max_cursor);
    for n in 0..p.body.len() {
        let mut bad = p.clone();
        bad.body.truncate(n);
        assert!(CursorShape::parse(&bad, BASE).is_err());
    }
    let mut bad = p;
    bad.body.push(0);
    assert!(CursorShape::parse(&bad, BASE).is_err());
}

#[test]
fn zstd_and_row_delta_roundtrip_with_strict_single_frame_bounds() {
    let size = Size { w: 128, h: 64 };
    let mut smooth = Vec::with_capacity(size.pixels().unwrap() * 4);
    for y in 0..size.h as usize {
        for x in 0..size.w as usize {
            smooth.extend([(16 + x) as u8, (24 + y * 2) as u8, (32 + x + y) as u8, 255]);
        }
    }
    let flat_rect = Rect {
        x: 0,
        y: 0,
        size: Size { w: 64, h: 64 },
    };
    let frame = Frame {
        stamp: BASE,
        base: 7,
        size,
        ops: vec![
            // Eligible for XEDA (solid/indexed) in the same frame as a smooth raw BGRA patch.
            Op::Patch {
                dst: ROOT,
                rect: flat_rect,
                bgra: vec![255; flat_rect.size.pixels().unwrap() * 4],
            },
            Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: smooth,
            },
        ],
    };
    let lz4_pkt = encode_live_with_compression(&frame, false, Compression::Lz4).unwrap();
    let z1_pkt = encode_live_with_compression(&frame, false, Compression::Zstd1).unwrap();
    let z4_pkt = encode_live_with_compression(&frame, false, Compression::Zstd4).unwrap();
    assert!(matches!(lz4_pkt.flags, 0 | 1));
    // With raw BGRA patches (xeda=false), Zstd + ROW_DELTA (2 | 4 = 6) triggers on
    // the smooth continuous-tone patch and shrinks it dramatically relative to LZ4.
    assert_eq!(z1_pkt.flags, 6);
    assert_eq!(z4_pkt.flags, 6);
    assert!(z1_pkt.body.len() * 4 < lz4_pkt.body.len());
    assert_eq!(decode_live(&lz4_pkt).unwrap(), frame);
    assert_eq!(decode_live(&z1_pkt).unwrap(), frame);
    assert_eq!(decode_live(&z4_pkt).unwrap(), frame);

    // With XEDA v3 enabled, PLANAR_RCT encodes the smooth gradient as tag 10 so
    // Zstd compresses the frame directly without tag-5 ROW_DELTA (flags = 2).
    let z1_xeda = encode_live_with_compression(&frame, true, Compression::Zstd1).unwrap();
    let z4_xeda = encode_live_with_compression(&frame, true, Compression::Zstd4).unwrap();
    assert_eq!(z1_xeda.flags, 2);
    assert_eq!(z4_xeda.flags, 2);
    assert_eq!(decode_live(&z1_xeda).unwrap(), frame);
    assert_eq!(decode_live(&z4_xeda).unwrap(), frame);

    // Truncation, bad magic, trailing bytes, and forged ROW_DELTA flags must fail closed.
    for n in 0..z1_pkt.body.len() {
        let mut bad = z1_pkt.clone();
        bad.body.truncate(n);
        assert!(decode_live(&bad).is_err(), "zstd truncate {n}");
    }
    let mut trailing = z1_pkt.clone();
    trailing.body.push(0);
    assert!(decode_live(&trailing).is_err());

    let mut skippable = z1_pkt.clone();
    skippable.body.extend([0x50, 0x2a, 0x4d, 0x18, 0, 0, 0, 0]);
    assert!(decode_live(&skippable).is_err());

    // ROW_DELTA is illegal on uncompressed or LZ4 flags, or when no tag-5 patch used it.
    assert!(
        decode_live(&Packet {
            flags: 4,
            ..lz4_pkt.clone()
        })
        .is_err()
    );
    assert!(
        decode_live(&Packet {
            flags: 5,
            ..lz4_pkt
        })
        .is_err()
    );
    // Malformed patch buffer length must return Error::Length without panicking in sampling.
    let malformed = Frame {
        stamp: BASE,
        base: 7,
        size,
        ops: vec![Op::Patch {
            dst: ROOT,
            rect: size.full(),
            bgra: vec![255; 4096],
        }],
    };
    assert_eq!(
        encode_live_with_compression(&malformed, false, Compression::Zstd1),
        Err(Error::Length)
    );
}

#[test]
fn rate_estimator_selects_lossless_tier_after_rtt_calibration() {
    let mut est = RateEstimator::default();
    assert_eq!(est.select(), Compression::Lz4);
    // Unloaded 20 ms RTT baseline from a small control/idle acknowledgement.
    est.observe(64, 20_000);
    // 64 KiB delivered in 21 ms -> 1 ms transfer -> ~65.5 MB/s -> Lz4
    for _ in 0..4 {
        est.observe(65_536, 21_000);
    }
    assert_eq!(est.select(), Compression::Lz4);
    // Small interactive drag packets with scheduling jitter must not downgrade Lz4.
    let mut jittery = RateEstimator::default();
    jittery.observe(64, 2_000);
    for _ in 0..4 {
        jittery.observe(12_000, 8_000);
    }
    assert_eq!(jittery.estimated_bytes_per_sec(), None);
    assert_eq!(jittery.select(), Compression::Lz4);
    // Constrained jump link: 64 KiB in 26.5 ms -> 6.5 ms transfer -> ~10 MB/s -> Zstd1
    let mut mid = RateEstimator::default();
    mid.observe(64, 20_000);
    for _ in 0..4 {
        mid.observe(65_536, 26_500);
    }
    assert_eq!(mid.select(), Compression::Zstd1);
    // Narrow 16 Mbit/s link: 64 KiB in 53 ms -> 33 ms transfer -> ~1.98 MB/s -> Zstd4
    let mut slow = RateEstimator::default();
    slow.observe(64, 20_000);
    for _ in 0..4 {
        slow.observe(65_536, 53_000);
    }
    assert_eq!(slow.select(), Compression::Zstd4);
}

#[test]
fn rate_estimator_one_way_handles_skew_wrap_and_non_monotonic_jumps() {
    // Negative constant clock skew: client clock lags server by 500 ms.
    let mut skewed = RateEstimator::default();
    skewed.observe_one_way(64, 10_000_000, 9_510_000);
    assert_eq!(skewed.min_owd_us(), Some(-490_000));
    assert_eq!(skewed.estimated_bytes_per_sec(), None);
    for _ in 0..4 {
        // 64 KiB delivered with +6.5 ms transfer delay -> ~10 MB/s -> Zstd1
        skewed.observe_one_way(65_536, 10_100_000, 9_616_500);
    }
    assert_eq!(skewed.select(), Compression::Zstd1);

    // u64 timestamp wrap-around across u64::MAX boundary.
    let mut wrapped = RateEstimator::default();
    wrapped.observe_one_way(64, u64::MAX - 2_000, u64::MAX - 500);
    assert_eq!(wrapped.min_owd_us(), Some(1_500));
    for _ in 0..4 {
        // Send near u64::MAX, receive past wrap (+1000 us above baseline -> ~65 MB/s -> Lz4)
        wrapped.observe_one_way(65_536, u64::MAX - 1_000, 1_499);
    }
    assert_eq!(wrapped.select(), Compression::Lz4);

    // Backward jump, zero timestamps, zero bytes, and huge outlier never panic or corrupt.
    let mut edge = RateEstimator::default();
    edge.observe_one_way(0, 100, 200);
    edge.observe_one_way(65_536, 0, 200);
    edge.observe_one_way(65_536, 100, 0);
    assert_eq!(edge.min_owd_us(), None);
    edge.observe_one_way(65_536, 5_000_000, 5_010_000);
    assert_eq!(edge.min_owd_us(), Some(10_000));
    assert_eq!(edge.estimated_bytes_per_sec(), None);
    // Backward clock jump refreshes floor without recording a bogus rate.
    edge.observe_one_way(65_536, 6_000_000, 1_000_000);
    assert_eq!(edge.min_owd_us(), Some(-5_000_000));
    assert_eq!(edge.estimated_bytes_per_sec(), None);
    // Huge forward outlier (>= 5 s) is ignored.
    edge.observe_one_way(65_536, 1_000_000, 1_000_000);
    assert_eq!(edge.estimated_bytes_per_sec(), None);
    assert_eq!(edge.select(), Compression::Lz4);
}

#[test]
fn live_codec_scratch_matches_stateless_wrappers_across_modes() {
    let size = Size { w: 128, h: 64 };
    let mut smooth = Vec::with_capacity(size.pixels().unwrap() * 4);
    for y in 0..size.h as usize {
        for x in 0..size.w as usize {
            smooth.extend([(x * 2) as u8, (y * 3) as u8, (x + y) as u8, 255]);
        }
    }
    let frame = Frame {
        stamp: BASE,
        base: 7,
        size,
        ops: vec![Op::Patch {
            dst: ROOT,
            rect: size.full(),
            bgra: smooth,
        }],
    };
    let mut scratch = LiveCodecScratch::new();
    for xeda in [false, true] {
        for mode in [Compression::Lz4, Compression::Zstd1, Compression::Zstd4] {
            let with_scratch = encode_live_with_scratch(&frame, xeda, mode, &mut scratch).unwrap();
            let stateless = encode_live_with_compression(&frame, xeda, mode).unwrap();
            assert_eq!(with_scratch, stateless);
            let decoded = decode_live_with_scratch(&with_scratch, &mut scratch).unwrap();
            assert_eq!(decoded, frame);
            let first_ptr = match &decoded.ops[0] {
                Op::Patch { bgra, .. } => bgra.as_ptr(),
                _ => panic!("expected patch"),
            };
            scratch.recycle(decoded);
            let reused = decode_live_with_scratch(&with_scratch, &mut scratch).unwrap();
            assert_eq!(reused, frame);
            let second_ptr = match &reused.ops[0] {
                Op::Patch { bgra, .. } => bgra.as_ptr(),
                _ => panic!("expected patch"),
            };
            assert_eq!(
                first_ptr, second_ptr,
                "expected recycled pixel buffer reuse"
            );
            scratch.recycle(reused);
        }
    }
    scratch.clear();
    let small = Frame {
        stamp: BASE,
        base: 1,
        size,
        ops: vec![Op::Fill {
            dst: ROOT,
            rect: size.full(),
            rgb: 0x112233,
        }],
    };
    let pkt = encode_live_with_scratch(&small, false, Compression::Zstd4, &mut scratch).unwrap();
    assert_eq!(pkt.flags, 0);
    assert_eq!(decode_live_with_scratch(&pkt, &mut scratch).unwrap(), small);
}

#[test]
fn update_layer_uses_xeda_v3_lossless_alpha_and_recycles_buffer() {
    let size = Size { w: 128, h: 64 };
    let layer = Handle {
        id: 7,
        generation: 2,
    };
    // Premultiplied BGRA with varying alpha (0, semi-transparent gradient, 255).
    let mut translucent = Vec::with_capacity(size.pixels().unwrap() * 4);
    for y in 0..size.h as usize {
        for x in 0..size.w as usize {
            let a = match y {
                0..=15 => 0u8,
                16..=47 => ((x * 2) & 0xff) as u8,
                _ => 255u8,
            };
            let b = ((a as u16 * 120) / 255) as u8;
            let g = ((a as u16 * 180) / 255) as u8;
            let r = ((a as u16 * 220) / 255) as u8;
            translucent.extend([b, g, r, a]);
        }
    }
    let frame = Frame {
        stamp: BASE,
        base: 7,
        size,
        ops: vec![Op::UpdateLayer {
            layer,
            rect: size.full(),
            data: translucent,
        }],
    };
    let mut scratch = LiveCodecScratch::new();
    let pkt = encode_live_with_scratch(&frame, true, Compression::Lz4, &mut scratch).unwrap();
    // Uncompressed raw would be > 32 KiB; XEDA v3 should shrink dramatically.
    assert!(
        pkt.body.len() < 4096,
        "expected XEDA v3 compression on translucent UpdateLayer, got {} bytes",
        pkt.body.len()
    );
    let first = decode_live_with_scratch(&pkt, &mut scratch).unwrap();
    assert_eq!(first, frame);
    let first_ptr = match &first.ops[0] {
        Op::UpdateLayer { data, .. } => data.as_ptr(),
        _ => panic!("expected UpdateLayer"),
    };
    scratch.recycle(first);
    let second = decode_live_with_scratch(&pkt, &mut scratch).unwrap();
    assert_eq!(second, frame);
    let second_ptr = match &second.ops[0] {
        Op::UpdateLayer { data, .. } => data.as_ptr(),
        _ => panic!("expected UpdateLayer"),
    };
    assert_eq!(
        first_ptr, second_ptr,
        "expected recycled UpdateLayer buffer reuse"
    );

    // Also verify uncompressed XEDA payload rejects invalid length and corrupted payload.
    let raw_pkt = encode_frame(&frame).unwrap();
    assert_eq!(raw_pkt.body[20], OP_UPDATE_LAYER as u8);
    assert_eq!(decode_live(&raw_pkt).unwrap(), frame);
    let mut bad_xeda_len = raw_pkt.clone();
    bad_xeda_len.body[40..44].copy_from_slice(&((size.pixels().unwrap() * 4) as u32).to_le_bytes());
    assert_eq!(decode_live(&bad_xeda_len), Err(Error::Length));
}

#[test]
fn preview_patch_uses_xeda_v3_and_recycles_buffer() {
    let size = Size { w: 260, h: 200 };
    let rect = Rect {
        x: 3,
        y: 5,
        size: Size { w: 129, h: 131 },
    };
    let sample_size = Size { w: 65, h: 66 };
    let mut data = Vec::with_capacity(sample_size.pixels().unwrap() * 4);
    for y in 0..sample_size.h {
        for x in 0..sample_size.w {
            data.extend([
                ((x * 2) & 0xff) as u8,
                ((y * 2) & 0xff) as u8,
                (((x + y) / 2) & 0xff) as u8,
                255,
            ]);
        }
    }
    let raw_bytes = data.len();
    let frame = Frame {
        stamp: BASE,
        base: 7,
        size,
        ops: vec![Op::PreviewPatch {
            dst: ROOT,
            rect,
            sample_size,
            data,
        }],
    };
    let mut scratch = LiveCodecScratch::new();
    let pkt = encode_live_with_scratch(&frame, true, Compression::Lz4, &mut scratch).unwrap();
    assert!(
        pkt.body.len() < raw_bytes / 2,
        "expected XEDA v3 compression on PreviewPatch, got {} vs raw {}",
        pkt.body.len(),
        raw_bytes
    );
    let first = decode_live_with_scratch(&pkt, &mut scratch).unwrap();
    assert_eq!(first, frame);
    let first_ptr = match &first.ops[0] {
        Op::PreviewPatch { data, .. } => data.as_ptr(),
        _ => panic!("expected PreviewPatch"),
    };
    scratch.recycle(first);
    let second = decode_live_with_scratch(&pkt, &mut scratch).unwrap();
    assert_eq!(second, frame);
    let second_ptr = match &second.ops[0] {
        Op::PreviewPatch { data, .. } => data.as_ptr(),
        _ => panic!("expected PreviewPatch"),
    };
    assert_eq!(
        first_ptr, second_ptr,
        "expected recycled PreviewPatch buffer reuse"
    );

    // Reject invalid XEDA length >= raw bytes.
    let raw_pkt = encode_frame(&frame).unwrap();
    assert_eq!(raw_pkt.body[20], OP_PREVIEW_PATCH as u8);
    let mut bad = raw_pkt;
    bad.body[44..48].copy_from_slice(&(raw_bytes as u32).to_le_bytes());
    assert_eq!(decode_live(&bad), Err(Error::Length));
}

#[test]
fn streaming_zstd_roundtrips_resets_switches_tiers_and_beats_stateless() {
    let size = Size { w: 256, h: 128 };
    let make_scrolled_ui = |scroll: usize| {
        let mut buf = Vec::with_capacity(size.pixels().unwrap() * 4);
        for y in 0..size.h as usize {
            let sy = y + scroll;
            for x in 0..size.w as usize {
                // Rich repeating UI + waveform texture (> 4 KiB raw per frame).
                let wave = ((x * 5 + sy * 3) ^ (x.wrapping_mul(11))) & 0x3f;
                let bar: usize = if sy % 16 < 3 { 200 } else { 40 };
                let tick: usize = if x % 24 == 0 { 180 } else { 0 };
                buf.extend_from_slice(&[
                    (bar.wrapping_add(wave)) as u8,
                    (tick.wrapping_add((sy * 7) & 0x7f)) as u8,
                    ((x * 3 + sy) & 0xff) as u8,
                    255,
                ]);
            }
        }
        buf
    };

    let mut tx = LiveCodecScratch::new();
    let mut rx = LiveCodecScratch::new();
    let mut stateless_tx = LiveCodecScratch::new();

    let mut stream_bytes = 0usize;
    let mut stateless_bytes = 0usize;
    for i in 0..10u64 {
        let f = Frame {
            stamp: Stamp {
                epoch: 3,
                frame: i + 1,
            },
            base: i,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: make_scrolled_ui(i as usize * 3),
            }],
        };
        let sp = encode_live_streaming_with_scratch(&f, false, Compression::Zstd1, false, &mut tx)
            .unwrap();
        let lp =
            encode_live_with_scratch(&f, false, Compression::Zstd1, &mut stateless_tx).unwrap();
        if i == 0 {
            assert_ne!(sp.flags & ZSTD_STREAM, 0);
            assert_ne!(sp.flags & ZSTD_STREAM_RESET, 0);
        } else {
            assert_ne!(sp.flags & ZSTD_STREAM, 0);
            assert_eq!(sp.flags & ZSTD_STREAM_RESET, 0);
        }
        stream_bytes += sp.body.len();
        stateless_bytes += lp.body.len();
        assert_eq!(decode_live_with_scratch(&sp, &mut rx).unwrap(), f);
    }
    assert!(
        stream_bytes < stateless_bytes,
        "expected streaming Zstd1 ({stream_bytes}) < stateless Zstd1 ({stateless_bytes})"
    );

    // Explicit reset_stream forces ZSTD_STREAM_RESET.
    let f_reset = Frame {
        stamp: Stamp {
            epoch: 3,
            frame: 11,
        },
        base: 10,
        size,
        ops: vec![Op::Patch {
            dst: ROOT,
            rect: size.full(),
            bgra: make_scrolled_ui(33),
        }],
    };
    let p_reset =
        encode_live_streaming_with_scratch(&f_reset, false, Compression::Zstd1, true, &mut tx)
            .unwrap();
    assert_ne!(p_reset.flags & ZSTD_STREAM_RESET, 0);
    assert_eq!(
        decode_live_with_scratch(&p_reset, &mut rx).unwrap(),
        f_reset
    );

    // Tier switching: Zstd1 -> Zstd4 -> Lz4 -> Zstd1 -> Zstd4.
    let tiers = [
        (Compression::Zstd4, true),
        (Compression::Zstd4, false),
        (Compression::Lz4, false),
        (Compression::Zstd1, true),
        (Compression::Zstd1, false),
        (Compression::Zstd4, true),
    ];
    for (idx, (tier, expect_reset)) in tiers.into_iter().enumerate() {
        let n = 12 + idx as u64;
        let f = Frame {
            stamp: Stamp { epoch: 3, frame: n },
            base: n - 1,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: make_scrolled_ui(40 + idx * 2),
            }],
        };
        let p = encode_live_streaming_with_scratch(&f, false, tier, false, &mut tx).unwrap();
        if tier == Compression::Lz4 {
            assert_eq!(p.flags & ZSTD_STREAM, 0);
        } else {
            assert_ne!(p.flags & ZSTD_STREAM, 0);
            assert_eq!(
                p.flags & ZSTD_STREAM_RESET != 0,
                expect_reset,
                "tier={tier:?} idx={idx}"
            );
        }
        assert_eq!(decode_live_with_scratch(&p, &mut rx).unwrap(), f);
    }

    // base == 0 forces ZSTD_STREAM_RESET even on same tier.
    let f_base0 = Frame {
        stamp: Stamp {
            epoch: 3,
            frame: 20,
        },
        base: 0,
        size,
        ops: vec![Op::Patch {
            dst: ROOT,
            rect: size.full(),
            bgra: make_scrolled_ui(99),
        }],
    };
    let p_base0 =
        encode_live_streaming_with_scratch(&f_base0, false, Compression::Zstd4, false, &mut tx)
            .unwrap();
    assert_ne!(p_base0.flags & ZSTD_STREAM_RESET, 0);
    assert_eq!(
        decode_live_with_scratch(&p_base0, &mut rx).unwrap(),
        f_base0
    );

    // Interleaved stateless ZSTD frame must NOT disturb streaming context.
    let stateless_mid =
        encode_live_with_scratch(&f_reset, false, Compression::Zstd1, &mut stateless_tx).unwrap();
    assert_eq!(stateless_mid.flags & ZSTD_STREAM, 0);
    assert_eq!(
        decode_live_with_scratch(&stateless_mid, &mut rx).unwrap(),
        f_reset
    );
    let f_cont = Frame {
        stamp: Stamp {
            epoch: 3,
            frame: 21,
        },
        base: 20,
        size,
        ops: vec![Op::Patch {
            dst: ROOT,
            rect: size.full(),
            bgra: make_scrolled_ui(102),
        }],
    };
    let p_cont =
        encode_live_streaming_with_scratch(&f_cont, false, Compression::Zstd4, false, &mut tx)
            .unwrap();
    assert_eq!(p_cont.flags & ZSTD_STREAM_RESET, 0);
    assert_eq!(decode_live_with_scratch(&p_cont, &mut rx).unwrap(), f_cont);

    // Reject ZSTD_STREAM without prior reset.
    let mut fresh_rx = LiveCodecScratch::new();
    assert_eq!(
        decode_live_with_scratch(&p_cont, &mut fresh_rx),
        Err(Error::Reset)
    );
    // Reject ZSTD_STREAM_RESET without ZSTD_STREAM.
    let mut bad_reset = p_base0.clone();
    bad_reset.flags = 2 | ZSTD_STREAM_RESET;
    assert_eq!(
        decode_live_with_scratch(&bad_reset, &mut fresh_rx),
        Err(Error::Unsupported)
    );
    // Reject LZ4 | ZSTD_STREAM.
    let mut bad_lz4 = p_base0.clone();
    bad_lz4.flags = 1 | ZSTD_STREAM;
    assert_eq!(
        decode_live_with_scratch(&bad_lz4, &mut fresh_rx),
        Err(Error::Unsupported)
    );
    // Small frame (< 1024 bytes) bypasses stream and triggers reset on next Zstd frame.
    let small = Frame {
        stamp: Stamp {
            epoch: 3,
            frame: 22,
        },
        base: 21,
        size,
        ops: vec![Op::Fill {
            dst: ROOT,
            rect: Size { w: 4, h: 4 }.full(),
            rgb: 0x112233,
        }],
    };
    let p_small =
        encode_live_streaming_with_scratch(&small, false, Compression::Zstd4, false, &mut tx)
            .unwrap();
    assert_eq!(p_small.flags, 0);
    assert_eq!(decode_live_with_scratch(&p_small, &mut rx).unwrap(), small);
    let f_after_small = Frame {
        stamp: Stamp {
            epoch: 3,
            frame: 23,
        },
        base: 22,
        size,
        ops: vec![Op::Patch {
            dst: ROOT,
            rect: size.full(),
            bgra: make_scrolled_ui(105),
        }],
    };
    let p_after_small = encode_live_streaming_with_scratch(
        &f_after_small,
        false,
        Compression::Zstd4,
        false,
        &mut tx,
    )
    .unwrap();
    assert_ne!(p_after_small.flags & ZSTD_STREAM_RESET, 0);
    assert_eq!(
        decode_live_with_scratch(&p_after_small, &mut rx).unwrap(),
        f_after_small
    );

    // Corrupt streaming packet invalidates decoder, then reset recovers.
    let mut corrupt = p_cont.clone();
    let last = corrupt.body.len() - 1;
    corrupt.body[last] ^= 0xff;
    assert!(decode_live_with_scratch(&corrupt, &mut rx).is_err());
    assert_eq!(
        decode_live_with_scratch(&p_cont, &mut rx),
        Err(Error::Reset)
    );
    assert_eq!(
        decode_live_with_scratch(&p_base0, &mut rx).unwrap(),
        f_base0
    );
}

#[test]
fn preview_frame_is_stateless_isolated_and_rejects_non_preview_ops() {
    let size = Size { w: 128, h: 64 };
    let rect = Rect {
        x: 0,
        y: 0,
        size: Size { w: 128, h: 64 },
    };
    let sample_size = Size { w: 64, h: 32 };
    let sample_data: Vec<u8> = (0..sample_size.pixels().unwrap())
        .flat_map(|i| [(i & 0xff) as u8, ((i / 4) & 0xff) as u8, 90, 255])
        .collect();
    let preview = Frame {
        stamp: Stamp { epoch: 5, frame: 1 },
        base: 0,
        size,
        ops: vec![Op::PreviewPatch {
            dst: ROOT,
            rect,
            sample_size,
            data: sample_data,
        }],
    };
    let reliable = Frame {
        stamp: Stamp { epoch: 5, frame: 1 },
        base: 0,
        size,
        ops: vec![Op::Patch {
            dst: ROOT,
            rect: size.full(),
            bgra: vec![42; size.pixels().unwrap() * 4],
        }],
    };
    let reliable2 = Frame {
        stamp: Stamp { epoch: 5, frame: 2 },
        base: 1,
        size,
        ops: vec![Op::Patch {
            dst: ROOT,
            rect: size.full(),
            bgra: vec![43; size.pixels().unwrap() * 4],
        }],
    };

    let mut tx = LiveCodecScratch::new();
    let mut rx = LiveCodecScratch::new();

    let r1 =
        encode_live_streaming_with_scratch(&reliable, false, Compression::Zstd1, false, &mut tx)
            .unwrap();
    assert_eq!(decode_live_with_scratch(&r1, &mut rx).unwrap(), reliable);

    // Encode/decode PREVIEW_FRAME in both Lz4 and Zstd1 without touching stream state.
    for tier in [Compression::Lz4, Compression::Zstd1] {
        let p = encode_preview_live_with_scratch(&preview, false, tier, &mut tx).unwrap();
        assert_eq!(p.tag, PREVIEW_FRAME);
        assert_eq!(p.flags & (ZSTD_STREAM | ZSTD_STREAM_RESET), 0);
        assert_eq!(
            decode_preview_live_with_scratch(&p, &mut rx).unwrap(),
            preview
        );

        // Wrong tag rejected.
        assert_eq!(
            decode_preview_live_with_scratch(
                &Packet {
                    tag: FRAME,
                    ..p.clone()
                },
                &mut rx
            ),
            Err(Error::Unsupported)
        );
        assert_eq!(
            decode_live_with_scratch(&p, &mut rx),
            Err(Error::Unsupported)
        );

        // Streaming flags rejected on PREVIEW_FRAME.
        if p.flags != 0 {
            assert_eq!(
                decode_preview_live_with_scratch(
                    &Packet {
                        flags: 2 | ZSTD_STREAM,
                        ..p.clone()
                    },
                    &mut rx
                ),
                Err(Error::Unsupported)
            );
        }
    }

    // Stream continuation after interleaved PREVIEW_FRAMEs still works with no reset.
    let r2 =
        encode_live_streaming_with_scratch(&reliable2, false, Compression::Zstd1, false, &mut tx)
            .unwrap();
    assert_eq!(r2.flags & ZSTD_STREAM_RESET, 0);
    assert_eq!(decode_live_with_scratch(&r2, &mut rx).unwrap(), reliable2);

    // Non-PreviewPatch ops rejected on both encode and decode.
    assert_eq!(
        encode_preview_live_with_scratch(&reliable, false, Compression::Lz4, &mut tx),
        Err(Error::Unsupported)
    );
    let mut disguised = encode_frame(&reliable).unwrap();
    disguised.tag = PREVIEW_FRAME;
    assert_eq!(
        decode_preview_live_with_scratch(&disguised, &mut rx),
        Err(Error::Unsupported)
    );
}

#[test]
fn negotiated_lz4_blocks_are_bounded_exact_and_reliable_only() {
    let mut scratch = LiveCodecScratch::new();
    for width in [1025, 2049, 4095] {
        let size = Size { w: width, h: 513 };
        let mut bgra = vec![255; size.pixels().unwrap() * 4];
        // Mix literal and compressible blocks, with a short tail.
        let mut rnd = 23u32;
        for v in &mut bgra[..1_048_576] {
            rnd = rnd.wrapping_mul(1664525).wrapping_add(1013904223);
            *v = (rnd >> 24) as u8;
        }
        let f = Frame {
            stamp: BASE,
            base: BASE.frame - 1,
            size,
            ops: vec![Op::UpdateLayer {
                layer: Handle {
                    id: 3,
                    generation: 8,
                },
                rect: size.full(),
                data: bgra,
            }],
        };
        scratch.set_lz4_blocks(false);
        let old = encode_live_with_scratch(&f, false, Compression::Lz4, &mut scratch).unwrap();
        assert_eq!(old.flags, 1);
        scratch.set_lz4_blocks(true);
        let pkt = encode_live_with_scratch(&f, false, Compression::Lz4, &mut scratch).unwrap();
        assert_eq!(decode_live(&pkt).unwrap(), f);
        // Serial is default; opt-in parallel LZ4 block decompression must match bit-exactly.
        let mut serial_scratch = LiveCodecScratch::new();
        assert!(!serial_scratch.parallel_lz4_decode());
        assert_eq!(
            decode_live_with_scratch(&pkt, &mut serial_scratch).unwrap(),
            f
        );
        let mut par_scratch = LiveCodecScratch::new();
        par_scratch.set_parallel_lz4_decode(true);
        assert!(par_scratch.parallel_lz4_decode());
        assert_eq!(decode_live_with_scratch(&pkt, &mut par_scratch).unwrap(), f);

        if std::thread::available_parallelism().is_ok_and(|n| n.get() >= 2) {
            assert_eq!(pkt.flags, 1 | LZ4_BLOCKS);
            // Corrupt a compressed block payload and confirm both serial and parallel reject it.
            let mut bad = pkt.clone();
            bad.flags = 2 | LZ4_BLOCKS;
            assert!(decode_live(&bad).is_err());
            bad.flags = pkt.flags;
            bad.tag = PREVIEW_FRAME;
            assert!(decode_preview_live_with_scratch(&bad, &mut scratch).is_err());
            bad.tag = FRAME;
            bad.body.push(0);
            assert!(decode_live(&bad).is_err());
            bad.body.truncate(pkt.body.len() - 1);
            assert!(decode_live(&bad).is_err());
            for len in [0, u32::MAX] {
                bad.body[4..8].copy_from_slice(&len.to_le_bytes());
                assert!(decode_live(&bad).is_err());
            }
            // Corrupt the second block's compressed payload (if compressed) to ensure worker errors propagate.
            let first_len = u32::from_le_bytes(pkt.body[4..8].try_into().unwrap()) as usize;
            let second_off = 4 + 4 + first_len;
            if second_off + 8 < pkt.body.len() {
                let second_len =
                    u32::from_le_bytes(pkt.body[second_off..second_off + 4].try_into().unwrap())
                        as usize;
                let expected_block = pkt.body[..4]
                    .try_into()
                    .map(|b| u32::from_le_bytes(b) as usize)
                    .unwrap();
                let count = (expected_block / (1024 * 1024)).min(6);
                let block_len = expected_block.div_ceil(count);
                if second_len < block_len {
                    let mut corrupt = pkt.clone();
                    corrupt.body[second_off + 4] ^= 0xff;
                    corrupt.body[second_off + 5] ^= 0xff;
                    // Guarantee failure on invalid LZ4 block header/tokens for both paths.
                    corrupt.body[second_off..second_off + 4].copy_from_slice(&1u32.to_le_bytes());
                    let _ = decode_live_with_scratch(&corrupt, &mut serial_scratch).unwrap_err();
                    let _ = decode_live_with_scratch(&corrupt, &mut par_scratch).unwrap_err();
                }
            }
        }
    }
}

#[test]
fn codec_scratch_reports_encode_and_decode_timing_only_when_enabled() {
    let size = Size { w: 1024, h: 640 };
    let mut bgra = vec![255u8; size.pixels().unwrap() * 4];
    for y in 0..size.h as usize {
        for x in 0..size.w as usize {
            let off = (y * size.w as usize + x) * 4;
            bgra[off..off + 4].copy_from_slice(&[(x % 256) as u8, (y % 256) as u8, 128, 255]);
        }
    }
    let f = Frame {
        stamp: BASE,
        base: BASE.frame - 1,
        size,
        ops: vec![Op::UpdateLayer {
            layer: Handle {
                id: 1,
                generation: 1,
            },
            rect: size.full(),
            data: bgra,
        }],
    };
    let mut scratch = LiveCodecScratch::new();
    scratch.set_lz4_blocks(true);
    let _ = encode_live_with_scratch(&f, true, Compression::Lz4, &mut scratch).unwrap();
    assert_eq!(scratch.encode_times_us(), (0, 0));
    assert_eq!(scratch.encode_meta(), (0, 0));

    scratch.set_encode_timing(true);
    let pkt = encode_live_with_scratch(&f, true, Compression::Lz4, &mut scratch).unwrap();
    let (ser_us, cmp_us) = scratch.encode_times_us();
    assert!(ser_us > 0 || cmp_us > 0, "expected encode timing > 0");
    let (raw_bytes, blocks) = scratch.encode_meta();
    assert!(raw_bytes > 0, "expected raw_bytes > 0");
    assert_eq!(blocks >= 2, pkt.flags & LZ4_BLOCKS != 0);

    // Streaming Zstd path also populates encode_times_us and encode_meta.
    let _ = encode_live_streaming_with_scratch(&f, true, Compression::Zstd1, true, &mut scratch)
        .unwrap();
    let (z_ser, z_cmp) = scratch.encode_times_us();
    assert!(
        z_ser > 0 || z_cmp > 0,
        "expected streaming encode timing > 0"
    );
    let (z_raw, z_blocks) = scratch.encode_meta();
    assert!(z_raw > 0);
    assert_eq!(z_blocks, 0);

    scratch.set_encode_timing(false);
    assert_eq!(scratch.encode_times_us(), (0, 0));
    assert_eq!(scratch.encode_meta(), (0, 0));

    // Decode timing off by default.
    let decoded = decode_live_with_scratch(&pkt, &mut scratch).unwrap();
    assert_eq!(decoded, f);
    assert_eq!(scratch.decode_timing(), DecodeTiming::default());

    scratch.set_decode_timing(true);
    scratch.set_parallel_lz4_decode(false);
    let decoded = decode_live_with_scratch(&pkt, &mut scratch).unwrap();
    assert_eq!(decoded, f);
    let st = scratch.decode_timing();
    assert!(st.xeda_tiles > 0, "expected XEDA tiles counted: {st:?}");
    assert!(!st.lz4_blocks_parallel);

    scratch.set_parallel_lz4_decode(true);
    let decoded_par = decode_live_with_scratch(&pkt, &mut scratch).unwrap();
    assert_eq!(decoded_par, f);
    let st_par = scratch.decode_timing();
    assert_eq!(st_par.xeda_tiles, st.xeda_tiles);

    scratch.set_decode_timing(false);
    assert_eq!(scratch.decode_timing(), DecodeTiming::default());
}

#[test]
fn two_tier_encode_decode_is_deterministic() {
    let size = Size { w: 1920, h: 1200 };
    let mut bgra = vec![255u8; size.pixels().unwrap() * 4];
    let mut state = 0x517c_c1b7_2722_0a95u64;
    for y in 0..size.h as usize {
        for x in 0..size.w as usize {
            let off = (y * size.w as usize + x) * 4;
            let (b, g, r) = if (x / 16 + y / 16) % 4 == 0 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (
                    (state & 0x3f) as u8,
                    ((state >> 8) & 0x3f) as u8,
                    ((state >> 16) & 0x3f) as u8,
                )
            } else {
                ((x / 4) as u8, (y / 4) as u8, ((x + y) / 8) as u8)
            };
            bgra[off..off + 4].copy_from_slice(&[b, g, r, 255]);
        }
    }
    let f = Frame {
        stamp: BASE,
        base: BASE.frame - 1,
        size,
        ops: vec![Op::UpdateLayer {
            layer: Handle {
                id: 1,
                generation: 1,
            },
            rect: size.full(),
            data: bgra,
        }],
    };
    for tier in [Compression::Lz4, Compression::Zstd1] {
        let mut enc_a = LiveCodecScratch::new();
        let mut enc_b = LiveCodecScratch::new();
        enc_a.set_lz4_blocks(tier == Compression::Lz4);
        enc_b.set_lz4_blocks(tier == Compression::Lz4);

        let pkt_a = encode_live_with_scratch(&f, true, tier, &mut enc_a).unwrap();
        let pkt_b = encode_live_with_scratch(&f, true, tier, &mut enc_b).unwrap();
        assert_eq!(pkt_a.tag, pkt_b.tag);
        assert_eq!(pkt_a.flags, pkt_b.flags);
        assert_eq!(pkt_a.stamp, pkt_b.stamp);
        assert_eq!(pkt_a.body, pkt_b.body);

        // Stateless re-encode on the same scratch must also be byte-identical.
        let pkt_a2 = encode_live_with_scratch(&f, true, tier, &mut enc_a).unwrap();
        assert_eq!(pkt_a.flags, pkt_a2.flags);
        assert_eq!(pkt_a.body, pkt_a2.body);

        let mut dec_serial = LiveCodecScratch::new();
        let mut dec_parallel = LiveCodecScratch::new();
        dec_parallel.set_parallel_lz4_decode(true);
        let out_serial = decode_live_with_scratch(&pkt_a, &mut dec_serial).unwrap();
        let out_parallel = decode_live_with_scratch(&pkt_a, &mut dec_parallel).unwrap();
        assert_eq!(out_serial, f);
        assert_eq!(out_parallel, f);
        assert_eq!(out_serial, out_parallel);
    }
}

#[test]
fn lz4_fine_blocks_threshold_pool_equivalence_and_rejections() {
    fn compressible_frame(raw_bytes: usize) -> Frame {
        let pixels = raw_bytes.div_ceil(4);
        let w = 1024u32;
        let h = pixels.div_ceil(w as usize) as u32;
        let mut bgra = vec![0u8; w as usize * h as usize * 4];
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut i = 0;
        while i < bgra.len() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let run = 8 + ((state as usize) % 24);
            let v = ((state >> 24) & 0x3f) as u8;
            let take = run.min(bgra.len() - i);
            bgra[i..i + take].fill(v);
            i += take;
        }
        let size = Size { w, h };
        Frame {
            stamp: BASE,
            base: BASE.frame - 1,
            size,
            ops: vec![Op::UpdateLayer {
                layer: Handle {
                    id: 2,
                    generation: 3,
                },
                rect: size.full(),
                data: bgra,
            }],
        }
    }

    let has_par = std::thread::available_parallelism().is_ok_and(|n| n.get() >= 2);

    // 1.70 MiB: coarse stays single-block (flags=1); fine splits into 6 blocks (flags=0x61).
    let f_mid = compressible_frame(1_780_685);
    let mut enc_coarse = LiveCodecScratch::new();
    enc_coarse.set_encode_timing(true);
    enc_coarse.set_lz4_blocks(true);
    let pkt_coarse =
        encode_live_with_scratch(&f_mid, false, Compression::Lz4, &mut enc_coarse).unwrap();
    assert_eq!(pkt_coarse.flags, 1);
    assert_eq!(enc_coarse.encode_meta().1, 1);
    assert_eq!(decode_live(&pkt_coarse).unwrap(), f_mid);

    let mut enc_fine_pool = LiveCodecScratch::new();
    enc_fine_pool.set_encode_timing(true);
    enc_fine_pool.set_lz4_blocks(true);
    enc_fine_pool.set_lz4_fine_blocks(true);
    enc_fine_pool.set_lz4_pool(true);
    let pkt_fine_pool =
        encode_live_with_scratch(&f_mid, false, Compression::Lz4, &mut enc_fine_pool).unwrap();

    let mut enc_fine_scope = LiveCodecScratch::new();
    enc_fine_scope.set_encode_timing(true);
    enc_fine_scope.set_lz4_blocks(true);
    enc_fine_scope.set_lz4_fine_blocks(true);
    enc_fine_scope.set_lz4_pool(false);
    let pkt_fine_scope =
        encode_live_with_scratch(&f_mid, false, Compression::Lz4, &mut enc_fine_scope).unwrap();

    assert_eq!(pkt_fine_pool.flags, pkt_fine_scope.flags);
    assert_eq!(pkt_fine_pool.body, pkt_fine_scope.body);

    let mut dec_serial = LiveCodecScratch::new();
    let mut dec_par_pool = LiveCodecScratch::new();
    dec_par_pool.set_parallel_lz4_decode(true);
    dec_par_pool.set_lz4_pool(true);
    let mut dec_par_scope = LiveCodecScratch::new();
    dec_par_scope.set_parallel_lz4_decode(true);
    dec_par_scope.set_lz4_pool(false);
    assert_eq!(
        decode_live_with_scratch(&pkt_fine_pool, &mut dec_serial).unwrap(),
        f_mid
    );
    assert_eq!(
        decode_live_with_scratch(&pkt_fine_pool, &mut dec_par_pool).unwrap(),
        f_mid
    );
    assert_eq!(
        decode_live_with_scratch(&pkt_fine_pool, &mut dec_par_scope).unwrap(),
        f_mid
    );

    if has_par {
        assert_eq!(pkt_fine_pool.flags, 1 | LZ4_BLOCKS | LZ4_FINE_BLOCKS);
        assert_eq!(enc_fine_pool.encode_meta().1, 6);

        // Reject LZ4_FINE_BLOCKS without LZ4_BLOCKS, with Zstd, or on PREVIEW_FRAME.
        let mut bad = pkt_fine_pool.clone();
        bad.flags = 1 | LZ4_FINE_BLOCKS;
        assert!(decode_live(&bad).is_err());
        bad.flags = 2 | LZ4_BLOCKS | LZ4_FINE_BLOCKS;
        assert!(decode_live(&bad).is_err());
        bad.flags = pkt_fine_pool.flags;
        bad.tag = PREVIEW_FRAME;
        assert!(decode_preview_live_with_scratch(&bad, &mut dec_serial).is_err());

        // Reject 0x61 packet claiming raw_len < 512 KiB.
        let mut tiny = pkt_fine_pool.clone();
        tiny.body[..4].copy_from_slice(&(256 * 1024u32).to_le_bytes());
        assert!(decode_live_with_scratch(&tiny, &mut dec_serial).is_err());
        assert!(decode_live_with_scratch(&tiny, &mut dec_par_pool).is_err());

        // Corrupt block #2 and confirm serial, pooled parallel, and scoped parallel all reject.
        let first_len = u32::from_le_bytes(pkt_fine_pool.body[4..8].try_into().unwrap()) as usize;
        let second_off = 4 + 4 + first_len;
        if second_off + 8 < pkt_fine_pool.body.len() {
            let mut corrupt = pkt_fine_pool.clone();
            corrupt.body[second_off..second_off + 4].copy_from_slice(&1u32.to_le_bytes());
            assert!(decode_live_with_scratch(&corrupt, &mut dec_serial).is_err());
            assert!(decode_live_with_scratch(&corrupt, &mut dec_par_pool).is_err());
            assert!(decode_live_with_scratch(&corrupt, &mut dec_par_scope).is_err());
        }
    }

    // < 512 KiB stays single-block even when fine blocks are enabled.
    let f_small = compressible_frame(256 * 1024);
    let pkt_small =
        encode_live_with_scratch(&f_small, false, Compression::Lz4, &mut enc_fine_pool).unwrap();
    assert_eq!(pkt_small.flags, 1);
    assert_eq!(enc_fine_pool.encode_meta().1, 1);
    assert_eq!(decode_live(&pkt_small).unwrap(), f_small);

    // >= 6 MiB emits coarse 0x21 (both coarse and fine produce 6 blocks).
    let f_big = compressible_frame(6 * 1024 * 1024 + 4096);
    let pkt_big =
        encode_live_with_scratch(&f_big, false, Compression::Lz4, &mut enc_fine_pool).unwrap();
    if has_par {
        assert_eq!(pkt_big.flags, 1 | LZ4_BLOCKS);
        assert_eq!(enc_fine_pool.encode_meta().1, 6);
    }
    assert_eq!(
        decode_live_with_scratch(&pkt_big, &mut dec_par_pool).unwrap(),
        f_big
    );
}

#[test]
fn lz4_blocks_oversized_bound_frame_roundtrips_without_retaining() {
    let size = Size { w: 3840, h: 2160 };
    let bgra = vec![255u8; size.pixels().unwrap() * 4]; // 33,177,600 B (31.64 MiB raw; 6 * bound > 32 MiB)
    let f = Frame {
        stamp: Stamp { epoch: 1, frame: 1 },
        base: 0,
        size,
        ops: vec![Op::Patch {
            dst: ROOT,
            rect: size.full(),
            bgra,
        }],
    };
    let mut enc_pool = LiveCodecScratch::new();
    enc_pool.set_lz4_blocks(true);
    enc_pool.set_lz4_pool(true);
    let mut enc_scope = LiveCodecScratch::new();
    enc_scope.set_lz4_blocks(true);
    enc_scope.set_lz4_pool(false);

    let pkt_pool = encode_live_with_scratch(&f, false, Compression::Lz4, &mut enc_pool).unwrap();
    let pkt_scope = encode_live_with_scratch(&f, false, Compression::Lz4, &mut enc_scope).unwrap();
    if std::thread::available_parallelism().is_ok_and(|n| n.get() >= 2) {
        assert_eq!(pkt_pool.flags, 1 | LZ4_BLOCKS);
    }
    assert_eq!(pkt_pool.flags, pkt_scope.flags);
    assert_eq!(pkt_pool.body, pkt_scope.body);

    let mut dec_pool = LiveCodecScratch::new();
    dec_pool.set_parallel_lz4_decode(true);
    dec_pool.set_lz4_pool(true);
    assert_eq!(
        decode_live_with_scratch(&pkt_pool, &mut dec_pool).unwrap(),
        f
    );
}

#[test]
fn direct_append_xeda_roundtrips_patch_fallback_scroll_layer_and_preview() {
    let size = Size { w: 256, h: 128 };
    let layer = Handle {
        id: 500,
        generation: 2,
    };
    let solid_bgra = [0x11u8, 0x22, 0x33, 0xff].repeat(size.pixels().unwrap());
    // Incompressible varying-alpha patch triggers tag=10 -> tag=5 fallback.
    let mut s = 0xfeed_beef_u64;
    let noisy_rect = Rect {
        x: 0,
        y: 0,
        size: Size { w: 64, h: 64 },
    };
    let mut noisy_bgra = Vec::with_capacity(64 * 64 * 4);
    for _ in 0..(64 * 64) {
        s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        noisy_bgra.extend_from_slice(&[
            (s >> 8) as u8,
            (s >> 16) as u8,
            (s >> 24) as u8,
            (s >> 32) as u8,
        ]);
    }
    let mut scroll_bgra = [0x44u8, 0x55, 0x66, 0xff].repeat(64 * 64);
    for px in scroll_bgra.as_chunks_mut::<4>().0.iter_mut().step_by(2) {
        *px = [0x33, 0x22, 0x11, 0xff];
    }
    let scroll = Scroll::new(
        Rect {
            x: 64,
            y: 0,
            size: Size { w: 64, h: 64 },
        },
        4,
        0,
        0x112233,
        scroll_bgra,
    )
    .unwrap();
    let f = Frame {
        stamp: Stamp { epoch: 1, frame: 2 },
        base: 1,
        size,
        ops: vec![
            Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: solid_bgra,
            },
            Op::Patch {
                dst: ROOT,
                rect: noisy_rect,
                bgra: noisy_bgra,
            },
            Op::Scroll(scroll),
            Op::CreateLayer {
                layer,
                size: Size { w: 64, h: 64 },
                opaque: true,
            },
            Op::UpdateLayer {
                layer,
                rect: Rect {
                    x: 0,
                    y: 0,
                    size: Size { w: 64, h: 64 },
                },
                data: [0x77u8, 0x88, 0x99, 0xff].repeat(64 * 64),
            },
        ],
    };
    let mut enc = LiveCodecScratch::new();
    let mut dec = LiveCodecScratch::new();
    let pkt = encode_live_with_scratch(&f, true, Compression::Lz4, &mut enc).unwrap();
    assert_eq!(decode_live_with_scratch(&pkt, &mut dec).unwrap(), f);

    let prev = Frame {
        stamp: Stamp { epoch: 1, frame: 3 },
        base: 2,
        size,
        ops: vec![Op::PreviewPatch {
            dst: ROOT,
            rect: Rect {
                x: 0,
                y: 0,
                size: Size { w: 128, h: 64 },
            },
            sample_size: Size { w: 64, h: 32 },
            data: [0xaau8, 0xbb, 0xcc, 0xff].repeat(64 * 32),
        }],
    };
    let prev_pkt =
        encode_preview_live_with_scratch(&prev, true, Compression::Lz4, &mut enc).unwrap();
    assert_eq!(
        decode_preview_live_with_scratch(&prev_pkt, &mut dec).unwrap(),
        prev
    );
}

#[test]
fn shadow_predictor_isolates_zstd_streams_bounds_probes_and_stabilizes_tiers() {
    use xb_protocol::live::{ShadowFrameObs, ShadowTierPredictor};

    // Build a realistic 512x256 structured gradient+grid frame (~524 KiB BGRA)
    // where LZ4, Zstd-1, and Zstd-4 exhibit distinct compression ratios and CPU costs.
    let size = Size { w: 512, h: 256 };
    let make_frame = |seq: u64, base: u64| -> Frame {
        let mut bgra = Vec::with_capacity(size.pixels().unwrap() * 4);
        for y in 0..size.h {
            for x in 0..size.w {
                let grid =
                    if (x + seq as u32).is_multiple_of(17) || (y + seq as u32).is_multiple_of(19) {
                        220u8
                    } else {
                        ((x * 3 + y * 5 + seq as u32 * 7) & 0x7f) as u8
                    };
                let b = grid.wrapping_add(((x >> 2) & 0x1f) as u8);
                let g = grid.wrapping_add(((y >> 2) & 0x1f) as u8);
                let r = (b ^ g).wrapping_add((seq & 0x0f) as u8);
                bgra.extend_from_slice(&[b, g, r, 0xff]);
            }
        }
        Frame {
            stamp: Stamp {
                epoch: 1,
                frame: seq,
            },
            base,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra,
            }],
        }
    };

    // 1. Verify streaming Zstd bit-exact isolation when interleaved with shadow probes.
    for tier in [Compression::Zstd1, Compression::Zstd4] {
        let mut clean_enc = LiveCodecScratch::new();
        let mut probed_enc = LiveCodecScratch::new();
        clean_enc.set_encode_timing(true);
        probed_enc.set_encode_timing(true);
        let mut predictor = ShadowTierPredictor::new();
        let mut dec = LiveCodecScratch::new();
        let t0 = std::time::Instant::now();

        for i in 1..=6u64 {
            let f = make_frame(i, i - 1);
            let expected =
                encode_live_streaming_with_scratch(&f, true, tier, i == 1, &mut clean_enc).unwrap();
            let actual =
                encode_live_streaming_with_scratch(&f, true, tier, i == 1, &mut probed_enc)
                    .unwrap();
            let (ser_us, cmp_us) = probed_enc.encode_times_us();
            let (raw_bytes, _) = probed_enc.encode_meta();
            let pred = predictor.observe_and_predict(
                ShadowFrameObs {
                    frame: i,
                    is_reset: i == 1,
                    active_tier: tier,
                    raw_bytes,
                    compressed_body_bytes: actual.body.len(),
                    extra_wire_bytes: 0,
                    serialize_us: ser_us,
                    outer_compress_us: cmp_us,
                    estimated_bps: Some(12_500_000),
                    applied_frame: i.saturating_sub(1),
                    client_process_us: 1_800,
                    allow_probe: true,
                    now: t0 + std::time::Duration::from_secs(i * 2),
                },
                &probed_enc,
            );
            assert_eq!(
                actual, expected,
                "shadow probe mutated streaming Zstd output"
            );
            assert_eq!(decode_live_with_scratch(&actual, &mut dec).unwrap(), f);
            assert!(pred.probe_bytes <= 64 * 1024);
            if i <= 2 {
                assert!(pred.probe_bytes > 0);
            } else {
                assert_eq!(pred.probe_bytes, 0);
            }
        }
        // Frame 1 (reset) and Frame 2 (first incremental workload >= 1s after reset)
        // run probes; frames 3..=6 remain stationary (< 64 frames) and do not probe.
        assert_eq!(predictor.probes_done(), 2);
    }

    // 2. Verify cold start, probe rate limits (<= 1/64 frames, <= 1/s, <= 64 KiB, skip congested),
    // bandwidth tier differentiation, and 3-window hysteresis + fast backoff.
    let mut enc = LiveCodecScratch::new();
    enc.set_encode_timing(true);
    enc.set_lz4_blocks(true);
    enc.set_lz4_fine_blocks(true);
    let mut predictor = ShadowTierPredictor::new();
    let t0 = std::time::Instant::now();

    let f1 = make_frame(1, 0);
    let pkt1 =
        encode_live_streaming_with_scratch(&f1, true, Compression::Lz4, true, &mut enc).unwrap();
    let (ser1, cmp1) = enc.encode_times_us();
    let (raw1, _) = enc.encode_meta();
    assert!(raw1 > 64 * 1024, "expected >64 KiB serialized frame");

    // Congestion / queue backlog skips probing even on cold start; cold B_eff -> Lz4.
    let cold_congested = predictor.observe_and_predict(
        ShadowFrameObs {
            frame: 1,
            is_reset: true,
            active_tier: Compression::Lz4,
            raw_bytes: raw1,
            compressed_body_bytes: pkt1.body.len(),
            extra_wire_bytes: 0,
            serialize_us: ser1,
            outer_compress_us: cmp1,
            estimated_bps: None,
            applied_frame: 0,
            client_process_us: 0,
            allow_probe: false,
            now: t0,
        },
        &enc,
    );
    assert_eq!(cold_congested.probe_bytes, 0);
    assert_eq!(predictor.probes_done(), 0);
    assert_eq!(cold_congested.candidate, Some(Compression::Lz4));
    assert_eq!(cold_congested.recommended, Some(Compression::Lz4));

    // First uncongested frame triggers the initial <= 64 KiB bootstrap probe.
    let boot = predictor.observe_and_predict(
        ShadowFrameObs {
            frame: 2,
            is_reset: false,
            active_tier: Compression::Lz4,
            raw_bytes: raw1,
            compressed_body_bytes: pkt1.body.len(),
            extra_wire_bytes: 0,
            serialize_us: ser1,
            outer_compress_us: cmp1,
            estimated_bps: Some(125_000_000), // 1000 Mbit/s
            applied_frame: 1,
            client_process_us: 1_500,
            allow_probe: true,
            now: t0 + std::time::Duration::from_millis(20),
        },
        &enc,
    );
    assert_eq!(boot.probe_bytes, 64 * 1024);
    assert_eq!(predictor.probes_done(), 1);
    // Live wall-clock probe times can vary under heavy single-core contention
    // or unoptimized -O0 builds; verify argmin consistency here and test exact
    // bandwidth tier winners in the deterministic allow_probe=false cases below.
    let min_pred = boot
        .pred_lz4_us
        .min(boot.pred_zstd1_us)
        .min(boot.pred_zstd4_us);
    let expected_cand = if boot.pred_lz4_us == min_pred {
        Compression::Lz4
    } else if boot.pred_zstd1_us == min_pred {
        Compression::Zstd1
    } else {
        Compression::Zstd4
    };
    assert_eq!(boot.candidate, Some(expected_cand));
    assert!(boot.pred_zstd4_bytes <= boot.pred_zstd1_bytes);
    assert!(boot.pred_zstd1_bytes < boot.pred_lz4_bytes);

    // Next 65 frames at < 1s must NOT trigger another probe; only after both
    // >= 64 frames AND >= 1s wall time may the second 64 KiB probe run.
    for step in 0..65u64 {
        let frame_no = 3 + step;
        let pred = predictor.observe_and_predict(
            ShadowFrameObs {
                frame: frame_no,
                is_reset: false,
                active_tier: Compression::Lz4,
                raw_bytes: raw1,
                compressed_body_bytes: pkt1.body.len(),
                extra_wire_bytes: 0,
                serialize_us: ser1,
                outer_compress_us: cmp1,
                estimated_bps: Some(250_000),
                applied_frame: frame_no - 1,
                client_process_us: 1_500,
                allow_probe: true,
                now: t0 + std::time::Duration::from_millis(500),
            },
            &enc,
        );
        assert_eq!(pred.probe_bytes, 0);
    }
    assert_eq!(predictor.probes_done(), 1);
    let reprobe = predictor.observe_and_predict(
        ShadowFrameObs {
            frame: 68,
            is_reset: false,
            active_tier: Compression::Lz4,
            raw_bytes: raw1,
            compressed_body_bytes: pkt1.body.len(),
            extra_wire_bytes: 0,
            serialize_us: ser1,
            outer_compress_us: cmp1,
            estimated_bps: Some(250_000),
            applied_frame: 67,
            client_process_us: 1_500,
            allow_probe: true,
            now: t0 + std::time::Duration::from_millis(1_500),
        },
        &enc,
    );
    assert_eq!(reprobe.probe_bytes, 64 * 1024);
    assert_eq!(predictor.probes_done(), 2);

    // 3. Deterministic cost-crossover, 3-window hysteresis, and 1-window fast backoff
    // (allow_probe=false so debug -O0 vs release -O3 wall-clock timing cannot jitter).
    let mut det = ShadowTierPredictor::new();
    let big_raw = 4 * 1024 * 1024;
    let lz4_body = (big_raw * 65) / 100;
    // At 1000 Mbit/s (125 MB/s), Lz4 wins.
    let hi = det.observe_and_predict(
        ShadowFrameObs {
            frame: 1,
            is_reset: true,
            active_tier: Compression::Lz4,
            raw_bytes: big_raw,
            compressed_body_bytes: lz4_body,
            extra_wire_bytes: 0,
            serialize_us: 6_000,
            outer_compress_us: 8_000,
            estimated_bps: Some(125_000_000),
            applied_frame: 0,
            client_process_us: 0,
            allow_probe: false,
            now: t0,
        },
        &enc,
    );
    assert_eq!(hi.candidate, Some(Compression::Lz4));
    assert_eq!(hi.recommended, Some(Compression::Lz4));

    // At 100 Mbit/s (12.5 MB/s), Zstd1 wins; at 10 Mbit/s (1.25 MB/s), Zstd4 wins.
    // Feed 10 Mbit/s across three 8-frame windows (frames 2..=25): windows 1 and 2
    // must hold Lz4, and window 3 (frame 24, since frame 1 already added 1 sample)
    // promotes recommended to Zstd4.
    let mid = det.observe_and_predict(
        ShadowFrameObs {
            frame: 2,
            is_reset: false,
            active_tier: Compression::Lz4,
            raw_bytes: big_raw,
            compressed_body_bytes: lz4_body,
            extra_wire_bytes: 0,
            serialize_us: 6_000,
            outer_compress_us: 8_000,
            estimated_bps: Some(12_500_000),
            applied_frame: 1,
            client_process_us: 10_000,
            allow_probe: false,
            now: t0,
        },
        &enc,
    );
    assert_eq!(mid.candidate, Some(Compression::Zstd1));

    let mut det = ShadowTierPredictor::new();
    for fno in 1..=24u64 {
        let p = det.observe_and_predict(
            ShadowFrameObs {
                frame: fno,
                is_reset: fno == 1,
                active_tier: Compression::Lz4,
                raw_bytes: big_raw,
                compressed_body_bytes: lz4_body,
                extra_wire_bytes: 0,
                serialize_us: 6_000,
                outer_compress_us: 8_000,
                estimated_bps: Some(1_250_000), // 10 Mbit/s -> Zstd4
                applied_frame: fno.saturating_sub(1),
                client_process_us: 10_000,
                allow_probe: false,
                now: t0,
            },
            &enc,
        );
        assert_eq!(p.candidate, Some(Compression::Zstd4));
        if fno < 24 {
            assert_eq!(p.recommended, Some(Compression::Lz4));
        } else {
            assert_eq!(p.recommended, Some(Compression::Zstd4));
        }
    }

    // Sub-LAN recovery below the 50 MB/s LAN hard floor (e.g. 35 MB/s) triggers
    // asymmetric 1-window fast backoff to Lz4 (8 frames instead of 24 frames),
    // overriding post-switch cooldown.
    for fno in 25..=32u64 {
        let p = det.observe_and_predict(
            ShadowFrameObs {
                frame: fno,
                is_reset: false,
                active_tier: Compression::Lz4,
                raw_bytes: big_raw,
                compressed_body_bytes: lz4_body,
                extra_wire_bytes: 0,
                serialize_us: 6_000,
                outer_compress_us: 8_000,
                estimated_bps: Some(35_000_000),
                applied_frame: fno - 1,
                client_process_us: 10_000,
                allow_probe: false,
                now: t0,
            },
            &enc,
        );
        assert_eq!(p.candidate, Some(Compression::Lz4));
        if fno < 32 {
            assert_eq!(p.recommended, Some(Compression::Zstd4));
        } else {
            assert_eq!(p.recommended, Some(Compression::Lz4));
        }
    }

    // 4. Bouncing active tier (Lz4 -> Zstd1 on an easy frame -> Lz4 on a dense frame)
    // must never invert predicted byte ordering (Zstd4 <= Zstd1 <= Lz4).
    let mut bounce = ShadowTierPredictor::new();
    let _ = bounce.observe_and_predict(
        ShadowFrameObs {
            frame: 1,
            is_reset: true,
            active_tier: Compression::Lz4,
            raw_bytes: raw1,
            compressed_body_bytes: pkt1.body.len(),
            extra_wire_bytes: 0,
            serialize_us: ser1,
            outer_compress_us: cmp1,
            estimated_bps: None,
            applied_frame: 0,
            client_process_us: 0,
            allow_probe: true,
            now: t0,
        },
        &enc,
    );
    let _ = bounce.observe_and_predict(
        ShadowFrameObs {
            frame: 2,
            is_reset: false,
            active_tier: Compression::Zstd1,
            raw_bytes: 1_800_000,
            compressed_body_bytes: 150_000, // transient flat frame on Zstd1
            extra_wire_bytes: 0,
            serialize_us: 5_000,
            outer_compress_us: 4_000,
            estimated_bps: Some(15_000_000),
            applied_frame: 1,
            client_process_us: 4_000,
            allow_probe: false,
            now: t0 + std::time::Duration::from_millis(50),
        },
        &enc,
    );
    for fno in 3..=6u64 {
        let p = bounce.observe_and_predict(
            ShadowFrameObs {
                frame: fno,
                is_reset: false,
                active_tier: Compression::Lz4,
                raw_bytes: 1_800_000,
                compressed_body_bytes: 360_000, // denser frame back on Lz4
                extra_wire_bytes: 0,
                serialize_us: 5_000,
                outer_compress_us: 2_500,
                estimated_bps: Some(125_000_000),
                applied_frame: fno - 1,
                client_process_us: 4_000,
                allow_probe: false,
                now: t0 + std::time::Duration::from_millis(50 * fno),
            },
            &enc,
        );
        assert!(p.pred_zstd4_bytes <= p.pred_zstd1_bytes);
        assert!(p.pred_zstd1_bytes <= p.pred_lz4_bytes);
    }
}

#[test]
fn shadow_tier_predictor_512k_prefix_calibrates_wide_row_zstd4_delta_and_stage2_selection() {
    use xb_protocol::live::{
        Compression, LiveCodecScratch, ShadowFrameObs, ShadowTierPredictor,
        encode_live_streaming_with_scratch,
    };

    // Build a 2048x256 dense schematic-like frame (~1.5 MiB serialized XEDA,
    // ~384 KiB per tile row: > 64 KiB LZ4 window, <= 512 KiB Zstd window).
    // Keep overall compressibility around ~35-65% (well above the 1/64 floor)
    // while repeating multi-pixel motifs across rows ~384 KiB apart amidst
    // 4-byte hash collisions that Zstd-4 (`dfast`) resolves better than Zstd-1 (`fast`).
    let size = Size { w: 2048, h: 256 };
    let mut phrases = vec![[0u8; 32]; 2048];
    let mut st = 0x243f_6a88_85a3_08d3u64;
    for (idx, phrase) in phrases.iter_mut().enumerate() {
        let head = ((idx % 32) as u32).wrapping_mul(0x9e37_79b1);
        phrase[..4].copy_from_slice(&[
            (head & 0xff) as u8,
            ((head >> 8) & 0xff) as u8,
            ((head >> 16) & 0xff) as u8,
            0xff,
        ]);
        for px in phrase[4..].as_chunks_mut::<4>().0 {
            st = st
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *px = [st as u8, (st >> 16) as u8, (st >> 32) as u8, 0xff];
        }
    }
    let mut bgra = Vec::with_capacity((size.w * size.h * 4) as usize);
    for y in 0..size.h {
        let tile_row = (y / 64) as usize;
        let in_row = (y % 64) as usize;
        for seg in 0..(size.w as usize / 8) {
            if (seg + in_row).is_multiple_of(3) {
                // Unmatched high-entropy cell (~33% literals) so ratio stays ~0.40-0.60.
                for k in 0..8usize {
                    st = st
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1 + (k as u64));
                    bgra.extend_from_slice(&[st as u8, (st >> 16) as u8, (st >> 32) as u8, 0xff]);
                }
            } else {
                // Cross-row phrase ~384 KiB apart with colliding 4-byte prefixes.
                let pid = (seg * 13 + in_row * 29 + (tile_row / 2) * 7) % phrases.len();
                bgra.extend_from_slice(&phrases[pid]);
            }
        }
    }
    let small_size = Size { w: 1024, h: 128 };
    let small_bgra = bgra[..(small_size.w * small_size.h * 4) as usize].to_vec();
    let frame = Frame {
        stamp: Stamp { epoch: 1, frame: 1 },
        base: 0,
        size,
        ops: vec![Op::Patch {
            dst: ROOT,
            rect: size.full(),
            bgra,
        }],
    };

    let mut enc_lz4 = LiveCodecScratch::new();
    enc_lz4.set_encode_timing(true);
    enc_lz4.set_lz4_blocks(true);
    enc_lz4.set_lz4_fine_blocks(true);
    let mut enc_z1 = LiveCodecScratch::new();
    let mut enc_z4 = LiveCodecScratch::new();

    let pkt_lz4 =
        encode_live_streaming_with_scratch(&frame, true, Compression::Lz4, true, &mut enc_lz4)
            .unwrap();
    let pkt_z1 =
        encode_live_streaming_with_scratch(&frame, true, Compression::Zstd1, true, &mut enc_z1)
            .unwrap();
    let pkt_z4 =
        encode_live_streaming_with_scratch(&frame, true, Compression::Zstd4, true, &mut enc_z4)
            .unwrap();
    let (raw_bytes, _) = enc_lz4.encode_meta();
    assert!(raw_bytes > 512 * 1024, "expected > 512 KiB serialized XEDA");
    assert!(pkt_z4.body.len() < pkt_z1.body.len());
    assert!(pkt_z1.body.len() < pkt_lz4.body.len());

    let mut pred = ShadowTierPredictor::new();
    let t0 = std::time::Instant::now();
    // Before probing or rate estimation, select_tier returns fallback / Lz4.
    assert_eq!(
        pred.select_tier(None, Compression::Zstd4, &enc_lz4),
        Compression::Lz4
    );
    assert_eq!(
        pred.select_tier(Some(1_250_000), Compression::Zstd4, &enc_lz4),
        Compression::Zstd4
    );

    let obs1 = pred.observe_and_predict(
        ShadowFrameObs {
            frame: 1,
            is_reset: true,
            active_tier: Compression::Lz4,
            raw_bytes,
            compressed_body_bytes: pkt_lz4.body.len(),
            extra_wire_bytes: 0,
            serialize_us: 4_000,
            outer_compress_us: 3_000,
            estimated_bps: None,
            applied_frame: 0,
            client_process_us: 0,
            allow_probe: true,
            now: t0,
        },
        &enc_lz4,
    );
    assert_eq!(obs1.probe_bytes, 64 * 1024);
    assert!(
        obs1.pred_zstd4_bytes < obs1.pred_zstd1_bytes,
        "512 KiB prefix probe must separate Zstd-4 ({}) from Zstd-1 ({})",
        obs1.pred_zstd4_bytes,
        obs1.pred_zstd1_bytes
    );
    assert!(obs1.pred_zstd1_bytes < obs1.pred_lz4_bytes);

    // >= 2x raw_bytes regime shift with an actual smaller serialized buffer still
    // obeys the hard 1s rate limit at +400 ms, then re-probes once >= 1s elapses.
    let small_frame = Frame {
        stamp: Stamp { epoch: 1, frame: 2 },
        base: 1,
        size: small_size,
        ops: vec![Op::Patch {
            dst: ROOT,
            rect: small_size.full(),
            bgra: small_bgra,
        }],
    };
    let mut enc_small = LiveCodecScratch::new();
    enc_small.set_encode_timing(true);
    let pkt_small = encode_live_streaming_with_scratch(
        &small_frame,
        true,
        Compression::Lz4,
        false,
        &mut enc_small,
    )
    .unwrap();
    let (raw_small, _) = enc_small.encode_meta();
    assert!(
        raw_bytes >= raw_small * 2 && raw_small >= 32 * 1024,
        "expected >=2x smaller valid probe frame: {raw_bytes} vs {raw_small}"
    );
    let sub_sec_shift = pred.observe_and_predict(
        ShadowFrameObs {
            frame: 2,
            is_reset: true,
            active_tier: Compression::Lz4,
            raw_bytes: raw_small,
            compressed_body_bytes: pkt_small.body.len(),
            extra_wire_bytes: 0,
            serialize_us: 1_500,
            outer_compress_us: 1_000,
            estimated_bps: Some(125_000_000),
            applied_frame: 1,
            client_process_us: 2_000,
            allow_probe: true,
            now: t0 + std::time::Duration::from_millis(400),
        },
        &enc_small,
    );
    assert_eq!(sub_sec_shift.probe_bytes, 0);
    assert_eq!(pred.probes_done(), 1);
    let after_sec_shift = pred.observe_and_predict(
        ShadowFrameObs {
            frame: 3,
            is_reset: true,
            active_tier: Compression::Lz4,
            raw_bytes: raw_small,
            compressed_body_bytes: pkt_small.body.len(),
            extra_wire_bytes: 0,
            serialize_us: 1_500,
            outer_compress_us: 1_000,
            estimated_bps: Some(125_000_000),
            applied_frame: 2,
            client_process_us: 2_000,
            allow_probe: true,
            now: t0 + std::time::Duration::from_millis(1_100),
        },
        &enc_small,
    );
    assert!(after_sec_shift.probe_bytes > 0);
    assert_eq!(pred.probes_done(), 2);

    // Once B_eff first arrives after bootstrap probe, select_tier seeds immediately from
    // the calibrated model (tested deterministically at 1000 Mbit/s and very low WAN rate).
    let mut lan_pred = ShadowTierPredictor::new();
    let _ = lan_pred.observe_and_predict(
        ShadowFrameObs {
            frame: 1,
            is_reset: true,
            active_tier: Compression::Lz4,
            raw_bytes,
            compressed_body_bytes: pkt_lz4.body.len(),
            extra_wire_bytes: 0,
            serialize_us: 4_000,
            outer_compress_us: 3_000,
            estimated_bps: None,
            applied_frame: 0,
            client_process_us: 0,
            allow_probe: true,
            now: t0,
        },
        &enc_lz4,
    );
    assert_eq!(
        lan_pred.select_tier(Some(125_000_000), Compression::Lz4, &enc_lz4),
        Compression::Lz4
    );

    let mut wan_pred = ShadowTierPredictor::new();
    let _ = wan_pred.observe_and_predict(
        ShadowFrameObs {
            frame: 1,
            is_reset: true,
            active_tier: Compression::Lz4,
            raw_bytes,
            compressed_body_bytes: pkt_lz4.body.len(),
            extra_wire_bytes: 0,
            serialize_us: 4_000,
            outer_compress_us: 3_000,
            estimated_bps: None,
            applied_frame: 0,
            client_process_us: 0,
            allow_probe: true,
            now: t0,
        },
        &enc_lz4,
    );
    assert_eq!(
        wan_pred.select_tier(Some(100_000), Compression::Zstd4, &enc_lz4),
        Compression::Zstd4
    );

    // Low -> LAN (>= 50 MB/s, including exact 50 MB/s and < 4 KiB frames) -> Low:
    // Returning to >= 50_000_000 B/s must immediately return and recommend Lz4
    // (even on < 4 KiB tiny patches or modest cost gaps) and clear `sub_lan_seeded`,
    // while 49_999_999 B/s remains governed by sub-LAN hysteresis; dropping back
    // to 100 KB/s (`100_000` B/s) after LAN must immediately re-seed Zstd4 on the first frame.
    assert_eq!(
        wan_pred.select_tier(Some(49_999_999), Compression::Lz4, &enc_lz4),
        Compression::Zstd4
    );
    assert_eq!(
        wan_pred.select_tier(Some(50_000_000), Compression::Zstd4, &enc_lz4),
        Compression::Lz4
    );
    let tiny_lan = wan_pred.observe_and_predict(
        ShadowFrameObs {
            frame: 2,
            is_reset: false,
            active_tier: Compression::Lz4,
            raw_bytes: 2_048, // < 4 KiB frame on exact 50 MB/s LAN floor
            compressed_body_bytes: 1_200,
            extra_wire_bytes: 0,
            serialize_us: 120,
            outer_compress_us: 40,
            estimated_bps: Some(50_000_000),
            applied_frame: 1,
            client_process_us: 200,
            allow_probe: false,
            now: t0 + std::time::Duration::from_millis(50),
        },
        &enc_lz4,
    );
    assert_eq!(tiny_lan.recommended, Some(Compression::Lz4));
    assert_eq!(
        wan_pred.select_tier(Some(100_000), Compression::Zstd4, &enc_lz4),
        Compression::Zstd4
    );

    // Shadow-only path (`observe_and_predict` without `select_tier`) also snaps
    // `recommended` back to Lz4 immediately at >= 50 MB/s on < 4 KiB frames.
    let mut shadow_only = ShadowTierPredictor::new();
    for fno in 1..=24u64 {
        let _ = shadow_only.observe_and_predict(
            ShadowFrameObs {
                frame: fno,
                is_reset: fno == 1,
                active_tier: Compression::Zstd4,
                raw_bytes: 64 * 1024,
                compressed_body_bytes: 24 * 1024,
                extra_wire_bytes: 0,
                serialize_us: 500,
                outer_compress_us: 800,
                estimated_bps: Some(1_250_000),
                applied_frame: fno.saturating_sub(1),
                client_process_us: 700,
                allow_probe: false,
                now: t0,
            },
            &enc_lz4,
        );
    }
    let below_floor = shadow_only.observe_and_predict(
        ShadowFrameObs {
            frame: 25,
            is_reset: false,
            active_tier: Compression::Zstd4,
            raw_bytes: 2_048,
            compressed_body_bytes: 1_024,
            extra_wire_bytes: 0,
            serialize_us: 100,
            outer_compress_us: 80,
            estimated_bps: Some(49_999_999),
            applied_frame: 24,
            client_process_us: 150,
            allow_probe: false,
            now: t0,
        },
        &enc_lz4,
    );
    assert_eq!(below_floor.recommended, Some(Compression::Zstd4));
    let at_floor = shadow_only.observe_and_predict(
        ShadowFrameObs {
            frame: 26,
            is_reset: false,
            active_tier: Compression::Zstd4,
            raw_bytes: 2_048,
            compressed_body_bytes: 1_024,
            extra_wire_bytes: 0,
            serialize_us: 100,
            outer_compress_us: 80,
            estimated_bps: Some(50_000_000),
            applied_frame: 25,
            client_process_us: 150,
            allow_probe: false,
            now: t0,
        },
        &enc_lz4,
    );
    assert_eq!(at_floor.recommended, Some(Compression::Lz4));
}
