use xb_capture::*;
use xb_protocol::*;

fn word(buf: &mut [u8], n: usize, value: u32) {
    buf[n * 4..n * 4 + 4].copy_from_slice(&value.to_le_bytes());
}

fn slot(flags: u32, ops: &[[u32; 12]], payload: &[u8]) -> Vec<u8> {
    let mut data = vec![0u8; HEADER_SIZE];
    for (i, v) in [
        (0, 2),
        (4, u32::from_le_bytes(*b"XBC1")),
        (5, flags),
        (6, 2),
        (7, 1),
        (8, ops.len() as u32),
        (9, payload.len() as u32),
        (10, 2),
    ] {
        word(&mut data, i, v);
    }
    for op in ops.iter().flatten() {
        data.extend(op.to_le_bytes());
    }
    data.extend(payload);
    data
}

const PATCH: [u32; 12] = [6, 0, 1, 0, 0, 0, 0, 2, 1, 0, 0, 0];
const COPY: [u32; 12] = [5, 0, 1, 0, 1, 0, 0, 1, 1, 1, 0, 1];

#[test]
fn drop_record_with_zero_rect_parses_cleanly() {
    let drop_rec = [2, 2, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let cap = parse(&slot(0, &[drop_rec], &[]), 3).unwrap();
    assert_eq!(
        cap.frame.ops,
        vec![Op::Drop(Handle {
            id: 2,
            generation: 8,
        })]
    );
}

#[test]
fn exact_slot_size_and_normalized_pixels() {
    let mut full = slot(RESET | FORCED, &[PATCH], &[1, 2, 3, 0, 4, 5, 6, 17]);
    for n in 0..full.len() {
        assert!(parse(&full[..n], 1).is_err(), "prefix {n}");
    }
    let cap = parse(&full, 7).unwrap();
    assert_eq!(cap.frame.stamp, Stamp { epoch: 7, frame: 2 });
    assert_eq!(cap.frame.base, 0);
    assert!(matches!(&cap.frame.ops[..], [Op::Patch{bgra,..}] if bgra == &[1,2,3,255,4,5,6,255]));
    assert_eq!(parse(&full, 0).unwrap_err(), Error::Sequence);
    full.push(0);
    assert_eq!(parse(&full, 7).unwrap_err(), Error::Length);
}

#[test]
fn inconsistent_reset_and_budget_fail_before_replay() {
    let full = slot(RESET, &[PATCH], &[0; 8]);
    for (index, value) in [
        (0, 0),
        (4, 0),
        (5, BUSY),
        (5, OVERFLOW),
        (5, 64),
        (6, 0),
        (7, MAX_SIDE + 1),
        (8, u32::MAX),
        (9, u32::MAX),
        (10, 3),
        (32, 0),
        (33, 1),
        (38, u32::MAX),
    ] {
        let mut bad = full.clone();
        word(&mut bad, index, value);
        assert!(parse(&bad, 1).is_err(), "{index}");
    }
    let mut part = PATCH;
    part[7] = 1;
    assert_eq!(
        parse(&slot(RESET, &[part], &[0; 4]), 1).unwrap_err(),
        Error::Reset
    );
    assert!(parse(&slot(RESET, &[], &[]), 1).is_err());
    assert!(parse(&slot(PIXELS, &[COPY], &[]), 1).is_err());
    assert!(parse(&slot(0, &[PATCH, COPY], &[0; 8]), 1).is_err());
}

#[test]
fn only_adjacent_equal_snapshot_groups_merge() {
    let mut other = COPY;
    other[5] = 1;
    other[9] = 0;
    let mut next = COPY;
    next[11] = 2;
    let moves = parse(&slot(0, &[COPY, other, next], &[]), 2).unwrap();
    assert_eq!(moves.moved, 3);
    assert!(matches!(&moves.frame.ops[..],
        [Op::Copy{rects:a,..},Op::Copy{rects:b,..}] if a.len()==2 && b.len()==1));
    assert!(parse(&slot(0, &[COPY, next, COPY], &[]), 2).is_err());
    other[3] = 9;
    assert!(parse(&slot(0, &[COPY, other], &[]), 2).is_err());
}

#[test]
fn visible_replica_is_a_post_patch_copy_only() {
    let create = [1, 2, 8, 0, 0, 0, 0, 2, 1, 0, 0, 0];
    let save = [7, 2, 8, 0, 1, 0, 0, 1, 1, 1, 0, 4];
    let sample = slot(0, &[create, PATCH, save], &[0; 8]);
    let cap = parse(&sample, 1).unwrap();
    cap.validate_live(true, false, false).unwrap();
    assert!(cap.validate_live(false, false, false).is_err());
    assert!(matches!(
        cap.frame.ops.last(),
        Some(Op::Copy {
            src: ROOT,
            dst: Handle {
                id: 2,
                generation: 8
            },
            ..
        })
    ));
    for (index, value) in [(1, 0), (2, 1), (3, 1), (4, 2), (9, 2), (10, 1), (11, 0)] {
        let mut bad = sample.clone();
        word(&mut bad, 32 + 24 + index, value);
        assert!(parse(&bad, 1).is_err(), "{index}");
    }
    assert!(parse(&slot(0, &[create, save], &[]), 1).is_err());
    let mut part = PATCH;
    part[7] = 1;
    assert!(parse(&slot(0, &[part, save, part], &[0; 8]), 1).is_err());
    for op in [
        [3, 2, 8, 0, 0, 0, 0, 1, 1, 0, 0, 0xabcdef],
        [1, 0x200004, 8, 0, 0, 0, 0, 1, 1, 0, 0, 0],
    ] {
        let cap = parse(&slot(0, &[op], &[]), 1).unwrap();
        assert!(cap.validate_live(true, false, false).is_err());
    }
}

#[test]
fn glyph_tail_is_distinct_from_pixels_and_cannot_leak_padding() {
    let glyph = [10, 0, 1, 0, 0, 0, 0, 2, 1, 0, 0, 0xbada55];
    let mut data = slot(0, &[glyph, glyph, PATCH], &[5; 8]);
    word(&mut data, 21, 8);
    data.extend([1, 0, 0, 0, 1, 0, 0, 0]);
    let cap = parse(&data, 42).unwrap();
    assert_eq!(cap.read, 8);
    assert!(matches!(
        &cap.frame.ops[..],
        [
            Op::DefineMask(_),
            Op::Mask {
                index: 0,
                bg: None,
                ..
            },
            Op::Mask {
                index: 0,
                bg: None,
                ..
            },
            Op::Patch { .. }
        ]
    ));
    assert!(cap.validate_live(true, true, false).is_err());
    assert!(cap.validate_live(true, true, true).is_ok());
    for (index, value) in [
        (21, 4),
        (21, 7),
        (21, 12),
        (21, 65537),
        (17, 4),
        (9, 12),
        (33, 1),
        (35, 2),
        (37, 1),
        (39, 0),
        (39, 33),
        (40, 65),
        (41, 1),
        (43, 0x1000000),
    ] {
        let mut bad = data.clone();
        word(&mut bad, index, value);
        assert!(parse(&bad, 42).is_err(), "{index}={value}");
    }
    let last = data.len() - 1;
    data[last] = 128;
    assert!(parse(&data, 42).is_err());
}

#[test]
fn combined_slot_separates_tree_glyphs_and_diagnostics() {
    let create = [1, 1, 3, 0, 0, 0, 0, 2, 1, 0, 0, 0];
    let logic = [8, 0, 1, 0xffffff, 4, 0, 0, 2, 1, 0, 0, 0];
    let glyph = [10, 0, 1, 0, 0, 0, 0, 2, 1, 0, 0, 0xbada55];
    let save = [7, 1, 3, 0, 1, 0, 0, 2, 1, 0, 0, 1];
    let mut data = slot(0, &[create, logic, glyph, PATCH, save], &[5; 8]);
    let tree = [42u32, 1, 0, 0, 0, 0, 2, 1, 0, 1, 0, 0, 2, 1];
    word(&mut data, 16, scene::MAGIC);
    word(&mut data, 17, tree.len() as u32 * 4);
    word(&mut data, 18, 1);
    word(&mut data, 21, 4);
    data.extend(tree.into_iter().flat_map(u32::to_le_bytes));
    data.extend(2u32.to_le_bytes());
    let plain = parse(&data, 1).unwrap();
    word(&mut data, 22, metrics::TAG);
    word(&mut data, 23, metrics::BYTES as u32);
    for i in 0..metrics::KEYS.len() {
        data.extend((0xabc00000 + i as u64).to_le_bytes());
    }
    let cap = parse(&data, 1).unwrap();
    assert_eq!(cap.frame, plain.frame);
    assert_eq!(cap.scene.as_ref().unwrap().nodes[0].id.xid, 42);
    assert!(matches!(&cap.frame.ops[2], Op::DefineMask(bitmap) if bitmap.rows == [2]));
    assert_eq!(cap.metrics.unwrap()[0], 0xabc00000);
    cap.validate_live(true, true, true).unwrap();
    assert!(cap.validate_live(false, true, true).is_err());
    assert!(cap.validate_live(true, false, true).is_err());
    assert!(cap.validate_live(true, true, false).is_err());
    for n in 0..data.len() {
        assert!(parse(&data[..n], 1).is_err(), "prefix {n}");
    }
    for (index, value) in [(17, 52), (17, 60), (18, 2), (21, 3), (21, 8), (23, 0)] {
        let mut bad = data.clone();
        word(&mut bad, index, value);
        assert!(parse(&bad, 1).is_err(), "{index}={value}");
    }
    // The last slot and generation two are still available without layers.
    for (index, value) in [(33, 128), (34, 2)] {
        let mut bad = data.clone();
        word(&mut bad, index, value);
        let mut cap = parse(&bad, 1).unwrap();
        assert!(cap.validate_live(true, true, true).is_err());
        cap.scene = None;
        cap.stopped_after = 4096;
        assert!(cap.validate_live(true, true, true).is_err());
        cap.stopped_after = 0;
        cap.validate_live(true, true, true).unwrap();
    }
}

#[test]
fn optional_diagnostics_have_exact_boundaries_and_no_wire_effect() {
    let mut buf = slot(RESET, &[PATCH], &[1; 8]);
    for (i, value) in [7, 5, 2, 140, 50].into_iter().enumerate() {
        word(&mut buf, 11 + i, value);
    }
    let plain = parse(&buf, 1).unwrap();
    assert_eq!(plain.coverage.examined, 7);
    assert_eq!(plain.coverage.accepted_area, 140);
    assert_eq!(plain.coverage.rejected_area, 50);
    assert_eq!(plain.metrics, None);
    word(&mut buf, 22, metrics::TAG);
    word(&mut buf, 23, metrics::BYTES as u32);
    assert!(parse(&buf, 1).is_err());
    for i in 0..metrics::KEYS.len() {
        buf.extend_from_slice(&(5_000_000_000u64 + i as u64).to_le_bytes());
    }
    let traced = parse(&buf, 1).unwrap();
    assert_eq!(traced.frame, plain.frame);
    assert_eq!(traced.metrics.unwrap()[7], 5_000_000_007);
    buf.push(42);
    assert!(parse(&buf, 1).is_err());
    buf.pop();
    word(&mut buf, 22, 0);
    assert!(parse(&buf, 1).is_err());
    word(&mut buf, 22, metrics::TAG);
    word(&mut buf, 23, u32::MAX);
    assert!(parse(&buf, 1).is_err());
}
