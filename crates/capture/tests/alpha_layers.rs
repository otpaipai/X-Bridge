use xb_capture::alpha::{
    AlphaGlyphDef, AlphaGlyphDict, MAX_ALPHA_GLYPH_BYTES, MAX_ALPHA_GLYPHS, TAG as XBA1,
};
use xb_capture::composite::{
    LAYER_FLAG_ACTIVE, LAYER_FLAG_FALLBACK, MAX_COMPOSITE_LAYERS, MAX_LAYER_CLIPS, TAG as XBL1,
};
use xb_capture::*;
use xb_protocol::*;

fn word(buf: &mut [u8], n: usize, value: u32) {
    buf[n * 4..n * 4 + 4].copy_from_slice(&value.to_le_bytes());
}

fn make_slot(flags: u32, size: Size, ops: &[[u32; 12]], payload: &[u8]) -> Vec<u8> {
    let mut data = vec![0u8; HEADER_SIZE];
    for (i, v) in [
        (0, 2),
        (4, u32::from_le_bytes(*b"XBC1")),
        (5, flags),
        (6, size.w),
        (7, size.h),
        (8, ops.len() as u32),
        (9, payload.len() as u32),
        (10, 0),
    ] {
        word(&mut data, i, v);
    }
    for op in ops.iter().flatten() {
        data.extend(op.to_le_bytes());
    }
    data.extend(payload);
    data
}

fn encode_xba1(defs: &[(u16, u8, u8, &[u8])], runs: &[&[(u16, i16, i16)]]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend((defs.len() as u32).to_le_bytes());
    out.extend((runs.len() as u32).to_le_bytes());
    for &(idx, w, h, alpha) in defs {
        out.extend(idx.to_le_bytes());
        out.push(w);
        out.push(h);
        out.extend_from_slice(alpha);
    }
    for run in runs {
        out.extend((run.len() as u32).to_le_bytes());
        for &(idx, x, y) in *run {
            out.extend(idx.to_le_bytes());
            out.extend(x.to_le_bytes());
            out.extend(y.to_le_bytes());
        }
    }
    out
}

type SceneRow<'a> = (u32, u32, i32, i32, u32, u32, u32, u32, &'a [[i32; 4]]);
type PatchRow<'a> = (u32, u32, i32, i32, u32, u32, &'a [u8]);

fn encode_xbl1(
    drops: &[(u32, u32)],
    defs: &[(u32, u32, u32, u32, u32)],
    scene: &[SceneRow<'_>],
    patches: &[PatchRow<'_>],
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend((drops.len() as u32).to_le_bytes());
    out.extend((defs.len() as u32).to_le_bytes());
    out.extend((patches.len() as u32).to_le_bytes());
    out.extend((scene.len() as u32).to_le_bytes());
    for &(id, g) in drops {
        out.extend(id.to_le_bytes());
        out.extend(g.to_le_bytes());
    }
    for &(id, g, w, h, opaque) in defs {
        for v in [id, g, w, h, opaque] {
            out.extend(v.to_le_bytes());
        }
    }
    for &(id, g, x, y, w, h, opacity, opaque, clips) in scene {
        for v in [
            id,
            g,
            x as u32,
            y as u32,
            w,
            h,
            opacity,
            opaque,
            clips.len() as u32,
        ] {
            out.extend(v.to_le_bytes());
        }
        for c in clips {
            for v in c {
                out.extend((*v as u32).to_le_bytes());
            }
        }
    }
    for &(id, g, px, py, pw, ph, bgra) in patches {
        for v in [id, g, px as u32, py as u32, pw, ph] {
            out.extend(v.to_le_bytes());
        }
        out.extend_from_slice(bgra);
    }
    out
}

#[test]
fn alpha_glyph_slot_parses_root_and_preserves_op_order() {
    let size = Size { w: 64, h: 32 };
    let fill = [3, 0, 1, 0, 0, 0, 0, 64, 32, 0, 0, 0x112233];
    let glyph_op = [11, 0, 1, 0, 2, 4, 5, 20, 10, 0, 0, 0xaabbcc];
    let patch_op = [6, 0, 1, 0, 0, 0, 0, 1, 1, 0, 0, 0];
    let alpha_data = encode_xba1(
        &[(0, 2, 2, &[0, 64, 192, 255])],
        &[&[(0, 4, 5), (0, 8, 5)]],
    );
    let mut data = make_slot(0, size, &[fill, glyph_op, patch_op], &[9, 8, 7, 0]);
    word(&mut data, 24, XBA1);
    word(&mut data, 25, alpha_data.len() as u32);
    word(&mut data, 26, 1);
    data.extend_from_slice(&alpha_data);

    let cap = parse(&data, 5).unwrap();
    assert_eq!(cap.alpha_glyphs.len(), 1);
    assert_eq!(
        cap.alpha_glyphs[0],
        AlphaGlyphDef {
            index: 0,
            width: 2,
            height: 2,
            alpha: vec![0, 64, 192, 255],
        }
    );
    assert_eq!(cap.alpha_runs.len(), 1);
    let run = &cap.alpha_runs[0];
    assert_eq!(run.after_op, 1);
    assert_eq!(run.dst, ROOT);
    assert_eq!(run.fg, 0xaabbcc);
    assert_eq!(
        run.clip,
        Rect {
            x: 4,
            y: 5,
            size: Size { w: 20, h: 10 },
        }
    );
    assert_eq!(run.glyphs.len(), 2);
    assert_eq!(run.glyphs[1].x, 8);
    assert_eq!(run.glyphs[1].y, 5);
    assert_eq!(cap.layers, None);
    assert_eq!(cap.layer_flags, 0);

    // Every truncated prefix must fail without panicking.
    for n in 0..data.len() {
        assert!(parse(&data[..n], 5).is_err(), "prefix {n}");
    }
    let mut trailing = data.clone();
    trailing.push(0);
    assert!(parse(&trailing, 5).is_err());

    // Header and record mutations must be rejected.
    for (idx, val) in [
        (24, 0),
        (25, (MAX_ALPHA_GLYPH_BYTES + 1) as u32),
        (26, 2),
        (26, (MAX_ALPHA_GLYPHS + 1) as u32),
        (31, 1),
        (32 + 12 + 3, 1),
        (32 + 12 + 4, 1),
        (32 + 12 + 9, 1),
        (32 + 12 + 10, 1),
        (32 + 12 + 11, 0x0100_0000),
        (32 + 12 + 7, 61),
    ] {
        let mut bad = data.clone();
        word(&mut bad, idx, val);
        assert!(parse(&bad, 5).is_err(), "word {idx}={val}");
    }

    // RESET or PIXELS with XBA1 must fail.
    for bad_flags in [RESET, PIXELS | RESET] {
        let mut bad = data.clone();
        word(&mut bad, 5, bad_flags);
        assert!(parse(&bad, 5).is_err(), "flags={bad_flags}");
    }

    // Op 11 after Patch must fail.
    let mut bad_order = make_slot(0, size, &[patch_op, glyph_op], &[1, 2, 3, 4]);
    word(&mut bad_order, 24, XBA1);
    word(&mut bad_order, 25, alpha_data.len() as u32);
    word(&mut bad_order, 26, 1);
    bad_order.extend_from_slice(&alpha_data);
    assert!(parse(&bad_order, 5).is_err());

    // Orphaned run in XBA1 must fail.
    let mut orphan = make_slot(0, size, &[fill], &[]);
    word(&mut orphan, 24, XBA1);
    word(&mut orphan, 25, alpha_data.len() as u32);
    word(&mut orphan, 26, 1);
    orphan.extend_from_slice(&alpha_data);
    assert!(parse(&orphan, 5).is_err());
}

#[test]
fn adversarial_xba1_payload_rejected() {
    let size = Size { w: 16, h: 16 };
    let glyph_op = [11, 0, 1, 0, 1, 0, 0, 4, 4, 0, 0, 0x00ff00];
    let check_bad = |payload: &[u8], defs_hdr: u32| {
        let mut data = make_slot(0, size, &[glyph_op], &[]);
        word(&mut data, 24, XBA1);
        word(&mut data, 25, payload.len() as u32);
        word(&mut data, 26, defs_hdr);
        data.extend_from_slice(payload);
        assert!(parse(&data, 1).is_err());
    };
    // index mismatch
    check_bad(&encode_xba1(&[(1, 1, 1, &[128])], &[&[(0, 0, 0)]]), 1);
    // width == 0 / width == 65 / height == 0 / height == 65
    check_bad(&encode_xba1(&[(0, 0, 1, &[])], &[&[(0, 0, 0)]]), 1);
    check_bad(&encode_xba1(&[(0, 65, 1, &[0; 65])], &[&[(0, 0, 0)]]), 1);
    check_bad(&encode_xba1(&[(0, 1, 0, &[])], &[&[(0, 0, 0)]]), 1);
    check_bad(&encode_xba1(&[(0, 1, 65, &[0; 65])], &[&[(0, 0, 0)]]), 1);
    // glyph index out of range
    check_bad(&encode_xba1(&[(0, 1, 1, &[128])], &[&[(1, 0, 0)]]), 1);
    // empty run
    check_bad(&encode_xba1(&[(0, 1, 1, &[128])], &[&[]]), 1);
    // def_count header mismatch
    check_bad(&encode_xba1(&[(0, 1, 1, &[128])], &[&[(0, 0, 0)]]), 2);
}

#[test]
fn alpha_glyph_dict_dedups_and_evicts_at_4096() {
    let mut dict = AlphaGlyphDict::default();
    assert!(dict.is_empty());
    assert!(dict.insert(0, 1, &[]).is_err());
    assert!(dict.insert(65, 1, &[0; 65]).is_err());
    assert!(dict.insert(2, 2, &[1, 2, 3]).is_err());

    let (i0, new0) = dict.insert(1, 1, &[10]).unwrap();
    let (i0_dup, new0_dup) = dict.insert(1, 1, &[10]).unwrap();
    assert_eq!((i0, new0), (0, true));
    assert_eq!((i0_dup, new0_dup), (0, false));

    for k in 1..MAX_ALPHA_GLYPHS {
        let lo = (k & 0xff) as u8;
        let hi = (k >> 8) as u8;
        let (idx, inserted) = dict.insert(2, 1, &[lo, hi]).unwrap();
        assert!(inserted);
        assert_eq!(idx as usize, k);
    }
    assert_eq!(dict.len(), MAX_ALPHA_GLYPHS);
    // Inserting a 4097th unique glyph evicts slot 0 (FIFO).
    let (evicted, inserted) = dict.insert(2, 1, &[0xff, 0xff]).unwrap();
    assert!(inserted);
    assert_eq!(evicted, 0);
    assert_eq!(dict.len(), MAX_ALPHA_GLYPHS);
    assert_eq!(dict.get(0).unwrap().alpha, vec![0xff, 0xff]);
    // Re-inserting evicted glyph takes slot 1.
    let (reidx, re_new) = dict.insert(1, 1, &[10]).unwrap();
    assert!(re_new);
    assert_eq!(reidx, 1);
    dict.clear();
    assert!(dict.is_empty());
}

#[test]
fn composite_layer_create_move_zero_readback_update_drop_and_alpha_target() {
    let root = Size { w: 100, h: 80 };

    // Frame A: Create one translucent ARGB32 layer + one opaque depth-24 layer.
    let xbl_create = encode_xbl1(
        &[],
        &[(1, 2, 2, 1, 0), (2, 3, 2, 1, 1)],
        &[
            (1, 2, 10, 20, 2, 1, 200, 0, &[[10, 20, 2, 1]]),
            (2, 3, -4, 30, 2, 1, 255, 1, &[[0, 30, 2, 1]]),
        ],
        &[
            (1, 2, 0, 0, 2, 1, &[1, 2, 3, 128, 4, 5, 6, 64]),
            (2, 3, 0, 0, 2, 1, &[7, 8, 9, 0, 10, 11, 12, 55]),
        ],
    );
    let mut slot_a = make_slot(0, root, &[], &[]);
    word(&mut slot_a, 27, XBL1);
    word(&mut slot_a, 28, xbl_create.len() as u32);
    word(&mut slot_a, 29, 2);
    word(&mut slot_a, 30, LAYER_FLAG_ACTIVE);
    slot_a.extend_from_slice(&xbl_create);

    let cap_a = parse(&slot_a, 9).unwrap();
    assert_eq!(cap_a.read, 0);
    assert_eq!(cap_a.layer_flags, LAYER_FLAG_ACTIVE);
    let lf = cap_a.layers.unwrap();
    assert_eq!(lf.defs.len(), 2);
    assert_eq!(lf.scene.len(), 2);
    assert_eq!(lf.scene[0].opacity, 200);
    assert!(!lf.scene[0].opaque);
    assert_eq!(lf.scene[1].x, -4);
    assert!(lf.scene[1].opaque);
    // Translucent alpha preserved verbatim; opaque alpha normalized to 255.
    assert_eq!(lf.patches[0].bgra, vec![1, 2, 3, 128, 4, 5, 6, 64]);
    assert_eq!(lf.patches[1].bgra, vec![7, 8, 9, 255, 10, 11, 12, 255]);

    // Frame B: Move layer 1 with ZERO root readback and ZERO pixel patch bytes.
    let xbl_move = encode_xbl1(
        &[],
        &[],
        &[(1, 2, 40, 50, 2, 1, 200, 0, &[[40, 50, 2, 1]])],
        &[],
    );
    let mut slot_b = make_slot(0, root, &[], &[]);
    word(&mut slot_b, 27, XBL1);
    word(&mut slot_b, 28, xbl_move.len() as u32);
    word(&mut slot_b, 29, 1);
    word(&mut slot_b, 30, LAYER_FLAG_ACTIVE);
    slot_b.extend_from_slice(&xbl_move);

    let cap_b = parse(&slot_b, 9).unwrap();
    assert_eq!(cap_b.read, 0);
    assert_eq!(cap_b.dirty, 0);
    assert!(cap_b.frame.ops.is_empty());
    let lf_b = cap_b.layers.unwrap();
    assert!(lf_b.drops.is_empty());
    assert!(lf_b.defs.is_empty());
    assert!(lf_b.patches.is_empty());
    assert_eq!(lf_b.scene[0].x, 40);
    assert_eq!(lf_b.scene[0].y, 50);

    // Frame C: Alpha glyph run targeting layer 1 combined with XBL1 + XBD1 + XBG1.
    let tree = [42u32, 1, 0, 0, 0, 0, 100, 80, 0, 1, 0, 0, 100, 80];
    let xba = encode_xba1(&[(0, 2, 2, &[10, 20, 30, 40])], &[&[(0, 1, 2)]]);
    let glyph_op = [11, 1, 3, 0, 1, 0, 0, 16, 12, 0, 0, 0xffffff];
    let xbl_target = encode_xbl1(
        &[(1, 2)],
        &[(1, 3, 16, 12, 0)],
        &[(1, 3, 40, 50, 16, 12, 255, 0, &[[40, 50, 16, 12]])],
        &[],
    );
    let mut slot_c = make_slot(0, root, &[glyph_op], &[]);
    word(&mut slot_c, 16, scene::MAGIC);
    word(&mut slot_c, 17, (tree.len() * 4) as u32);
    word(&mut slot_c, 18, 1);
    word(&mut slot_c, 22, metrics::TAG);
    word(&mut slot_c, 23, metrics::BYTES as u32);
    word(&mut slot_c, 24, XBA1);
    word(&mut slot_c, 25, xba.len() as u32);
    word(&mut slot_c, 26, 1);
    word(&mut slot_c, 27, XBL1);
    word(&mut slot_c, 28, xbl_target.len() as u32);
    word(&mut slot_c, 29, 1);
    word(&mut slot_c, 30, LAYER_FLAG_ACTIVE);
    slot_c.extend(tree.into_iter().flat_map(u32::to_le_bytes));
    for i in 0..metrics::KEYS.len() {
        slot_c.extend((i as u64).to_le_bytes());
    }
    slot_c.extend_from_slice(&xba);
    slot_c.extend_from_slice(&xbl_target);

    let cap_c = parse(&slot_c, 9).unwrap();
    assert_eq!(cap_c.alpha_runs.len(), 1);
    assert_eq!(
        cap_c.alpha_runs[0].dst,
        Handle {
            id: 1,
            generation: 3,
        }
    );
    assert_eq!(cap_c.scene.as_ref().unwrap().nodes[0].id.xid, 42);
    assert_eq!(cap_c.metrics.unwrap()[3], 3);
    assert_eq!(cap_c.layers.as_ref().unwrap().drops.len(), 1);
    for n in 0..slot_c.len() {
        assert!(parse(&slot_c[..n], 9).is_err(), "combined prefix {n}");
    }

    // Frame D: Last layer dropped -> empty scene is valid.
    let xbl_empty = encode_xbl1(&[(1, 3)], &[], &[], &[]);
    let mut slot_d = make_slot(0, root, &[], &[]);
    word(&mut slot_d, 27, XBL1);
    word(&mut slot_d, 28, xbl_empty.len() as u32);
    word(&mut slot_d, 29, 0);
    word(&mut slot_d, 30, LAYER_FLAG_ACTIVE);
    slot_d.extend_from_slice(&xbl_empty);
    let cap_d = parse(&slot_d, 9).unwrap();
    assert!(cap_d.layers.unwrap().scene.is_empty());

    // Frame E: Fallback mode without XBL1 section (both RESET and steady fallback).
    let mut full_patch = vec![0u8; root.pixels().unwrap() * 4];
    full_patch[3] = 255;
    let mut slot_e = make_slot(
        RESET | UNPROVEN,
        root,
        &[[6, 0, 1, 0, 0, 0, 0, root.w, root.h, 0, 0, 0]],
        &full_patch,
    );
    word(&mut slot_e, 30, LAYER_FLAG_FALLBACK);
    let cap_e = parse(&slot_e, 9).unwrap();
    assert_eq!(cap_e.layer_flags, LAYER_FLAG_FALLBACK);
    assert_eq!(cap_e.layers, None);

    // Invalid flag combo ACTIVE | FALLBACK must fail.
    let mut bad_flags = slot_e.clone();
    word(&mut bad_flags, 30, LAYER_FLAG_ACTIVE | LAYER_FLAG_FALLBACK);
    assert!(parse(&bad_flags, 9).is_err());
}

#[test]
fn adversarial_xbl1_limits_and_bounds_rejected() {
    let root = Size { w: 100, h: 80 };
    let check_bad = |payload: &[u8], scene_hdr: u32| {
        let mut data = make_slot(0, root, &[], &[]);
        word(&mut data, 27, XBL1);
        word(&mut data, 28, payload.len() as u32);
        word(&mut data, 29, scene_hdr);
        word(&mut data, 30, LAYER_FLAG_ACTIVE);
        data.extend_from_slice(payload);
        assert!(parse(&data, 1).is_err());
    };
    // id == 0 / id == 17 / gen == 1
    check_bad(
        &encode_xbl1(&[], &[(0, 2, 1, 1, 1)], &[(0, 2, 0, 0, 1, 1, 255, 1, &[])], &[]),
        1,
    );
    check_bad(
        &encode_xbl1(
            &[],
            &[((MAX_COMPOSITE_LAYERS + 1) as u32, 2, 1, 1, 1)],
            &[((MAX_COMPOSITE_LAYERS + 1) as u32, 2, 0, 0, 1, 1, 255, 1, &[])],
            &[],
        ),
        1,
    );
    check_bad(
        &encode_xbl1(&[], &[(1, 1, 1, 1, 1)], &[(1, 1, 0, 0, 1, 1, 255, 1, &[])], &[]),
        1,
    );
    // def not present in scene
    check_bad(&encode_xbl1(&[], &[(1, 2, 1, 1, 1)], &[], &[]), 0);
    // def/scene mismatch
    check_bad(
        &encode_xbl1(&[], &[(1, 2, 2, 1, 1)], &[(1, 2, 0, 0, 3, 1, 255, 1, &[])], &[]),
        1,
    );
    // x out of i16
    check_bad(
        &encode_xbl1(&[], &[], &[(1, 2, 40000, 0, 1, 1, 255, 1, &[])], &[]),
        1,
    );
    // opacity > 255 / opaque > 1
    check_bad(
        &encode_xbl1(&[], &[], &[(1, 2, 0, 0, 1, 1, 256, 1, &[])], &[]),
        1,
    );
    check_bad(
        &encode_xbl1(&[], &[], &[(1, 2, 0, 0, 1, 1, 255, 2, &[])], &[]),
        1,
    );
    // clip outside root / > MAX_LAYER_CLIPS
    check_bad(
        &encode_xbl1(&[], &[], &[(1, 2, 0, 0, 1, 1, 255, 1, &[[99, 0, 2, 1]])], &[]),
        1,
    );
    let too_many_clips = vec![[0, 0, 1, 1]; MAX_LAYER_CLIPS + 1];
    check_bad(
        &encode_xbl1(&[], &[], &[(1, 2, 0, 0, 1, 1, 255, 1, &too_many_clips)], &[]),
        1,
    );
    // > 16 layers
    let many_defs: Vec<_> = (1..=17u32).map(|id| (id, id + 1, 1, 1, 1)).collect();
    let many_scene: Vec<_> = (1..=17u32)
        .map(|id| (id, id + 1, 0, 0, 1, 1, 255, 1, &[][..]))
        .collect();
    check_bad(&encode_xbl1(&[], &many_defs, &many_scene, &[]), 17);
    // budget overflow (two 8192x2049 layers = > 128 MiB)
    check_bad(
        &encode_xbl1(
            &[],
            &[(1, 2, 8192, 2049, 0), (2, 3, 8192, 2049, 0)],
            &[
                (1, 2, 0, 0, 8192, 2049, 255, 0, &[]),
                (2, 3, 0, 0, 8192, 2049, 255, 0, &[]),
            ],
            &[],
        ),
        2,
    );
    // patch wrong generation / out of bounds / missing layer
    check_bad(
        &encode_xbl1(
            &[],
            &[],
            &[(1, 2, 0, 0, 2, 1, 255, 1, &[])],
            &[(1, 3, 0, 0, 1, 1, &[0; 4])],
        ),
        1,
    );
    check_bad(
        &encode_xbl1(
            &[],
            &[],
            &[(1, 2, 0, 0, 2, 1, 255, 1, &[])],
            &[(1, 2, 1, 0, 2, 1, &[0; 8])],
        ),
        1,
    );
    check_bad(
        &encode_xbl1(&[], &[], &[], &[(1, 2, 0, 0, 1, 1, &[0; 4])]),
        0,
    );
    // duplicate scene layer ID
    check_bad(
        &encode_xbl1(
            &[],
            &[],
            &[
                (1, 2, 0, 0, 1, 1, 255, 1, &[]),
                (1, 3, 0, 0, 1, 1, 255, 1, &[]),
            ],
            &[],
        ),
        2,
    );
}
