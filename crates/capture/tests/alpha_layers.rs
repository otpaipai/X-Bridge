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
    let alpha_data = encode_xba1(&[(0, 2, 2, &[0, 64, 192, 255])], &[&[(0, 4, 5), (0, 8, 5)]]);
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
            subpixel: false,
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
    // id == 0 / id == 17 / gen == 1 / empty clip
    check_bad(
        &encode_xbl1(
            &[],
            &[(0, 2, 1, 1, 1)],
            &[(0, 2, 0, 0, 1, 1, 255, 1, &[[0, 0, 1, 1]])],
            &[],
        ),
        1,
    );
    check_bad(
        &encode_xbl1(
            &[],
            &[(1, 2, 1, 1, 1)],
            &[(1, 2, 0, 0, 1, 1, 255, 1, &[])],
            &[],
        ),
        1,
    );
    check_bad(
        &encode_xbl1(
            &[],
            &[((MAX_COMPOSITE_LAYERS + 1) as u32, 2, 1, 1, 1)],
            &[(
                (MAX_COMPOSITE_LAYERS + 1) as u32,
                2,
                0,
                0,
                1,
                1,
                255,
                1,
                &[],
            )],
            &[],
        ),
        1,
    );
    check_bad(
        &encode_xbl1(
            &[],
            &[(1, 1, 1, 1, 1)],
            &[(1, 1, 0, 0, 1, 1, 255, 1, &[])],
            &[],
        ),
        1,
    );
    // def not present in scene
    check_bad(&encode_xbl1(&[], &[(1, 2, 1, 1, 1)], &[], &[]), 0);
    // def/scene mismatch
    check_bad(
        &encode_xbl1(
            &[],
            &[(1, 2, 2, 1, 1)],
            &[(1, 2, 0, 0, 3, 1, 255, 1, &[])],
            &[],
        ),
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
        &encode_xbl1(
            &[],
            &[],
            &[(1, 2, 0, 0, 1, 1, 255, 1, &[[99, 0, 2, 1]])],
            &[],
        ),
        1,
    );
    let too_many_clips = vec![[0, 0, 1, 1]; MAX_LAYER_CLIPS + 1];
    check_bad(
        &encode_xbl1(
            &[],
            &[],
            &[(1, 2, 0, 0, 1, 1, 255, 1, &too_many_clips)],
            &[],
        ),
        1,
    );
    // > 32 layers
    let many_defs: Vec<_> = (1..=33u32).map(|id| (id, id + 1, 1, 1, 1)).collect();
    let many_scene: Vec<_> = (1..=33u32)
        .map(|id| (id, id + 1, 0, 0, 1, 1, 255, 1, &[][..]))
        .collect();
    check_bad(&encode_xbl1(&[], &many_defs, &many_scene, &[]), 33);
    // budget overflow (four 8192x2049 layers = > 256 MiB)
    check_bad(
        &encode_xbl1(
            &[],
            &[
                (1, 2, 8192, 2049, 0),
                (2, 3, 8192, 2049, 0),
                (3, 4, 8192, 2049, 0),
                (4, 5, 8192, 2049, 0),
            ],
            &[
                (1, 2, 0, 0, 8192, 2049, 255, 0, &[]),
                (2, 3, 0, 0, 8192, 2049, 255, 0, &[]),
                (3, 4, 0, 0, 8192, 2049, 255, 0, &[]),
                (4, 5, 0, 0, 8192, 2049, 255, 0, &[]),
            ],
            &[],
        ),
        4,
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

#[test]
fn xba1_and_xbl1_bridge_roundtrips_codec_and_executes_on_desktop() {
    let root = Size { w: 16, h: 16 };
    let mut dict = AlphaGlyphDict::default();
    let mut desktop = xb_raster::Desktop::new(1).unwrap();

    // Frame 1: RESET baseline filled with opaque dark slate (B=16, G=32, R=48, A=255).
    let mut base_bgra = Vec::with_capacity(16 * 16 * 4);
    for _ in 0..16 * 16 {
        base_bgra.extend_from_slice(&[16, 32, 48, 255]);
    }
    let mut slot1 = make_slot(
        RESET,
        root,
        &[[6, 0, 1, 0, 0, 0, 0, 16, 16, 0, 0, 0]],
        &base_bgra,
    );
    word(&mut slot1, 0, 1);
    let cap1 = parse(&slot1, 1).unwrap();
    cap1.validate_live(true, true, true).unwrap();
    cap1.validate_phase2(true, true).unwrap();
    let f1 = cap1.into_protocol_frame(&mut dict).unwrap();
    let p1 = encode_frame(&f1).unwrap();
    let d1 = decode_frame(&p1).unwrap();
    desktop.apply(&d1).unwrap();

    // Frame 2: Root Fill -> interleaved root A8 GlyphRun (fg=0xff0000 -> R=255) ->
    // root Patch -> create translucent ARGB32 layer (1, 2) with 2x1 pixels + SetScene.
    let fill_op = [3, 0, 1, 0, 0, 0, 0, 4, 4, 0, 0, 0x000000];
    let glyph_root = [11, 0, 1, 0, 1, 0, 0, 4, 4, 0, 0, 0xff0000];
    let patch_op = [6, 0, 1, 0, 0, 10, 0, 1, 1, 0, 0, 0];
    let xba2 = encode_xba1(&[(0, 1, 1, &[128])], &[&[(0, 1, 1)]]);
    // Premultiplied green at alpha=128 (B=0, G=64, R=0, A=128) and transparent pixel.
    let xbl2 = encode_xbl1(
        &[],
        &[(1, 2, 2, 1, 0)],
        &[(1, 2, 2, 2, 2, 1, 255, 0, &[[2, 2, 2, 1]])],
        &[(1, 2, 0, 0, 2, 1, &[0, 64, 0, 128, 0, 0, 0, 0])],
    );
    let mut slot2 = make_slot(0, root, &[fill_op, glyph_root, patch_op], &[99, 88, 77, 0]);
    word(&mut slot2, 0, 2);
    word(&mut slot2, 24, XBA1);
    word(&mut slot2, 25, xba2.len() as u32);
    word(&mut slot2, 26, 1);
    word(&mut slot2, 27, XBL1);
    word(&mut slot2, 28, xbl2.len() as u32);
    word(&mut slot2, 29, 1);
    word(&mut slot2, 30, LAYER_FLAG_ACTIVE);
    slot2.extend_from_slice(&xba2);
    slot2.extend_from_slice(&xbl2);

    let cap2 = parse(&slot2, 1).unwrap();
    // Legacy validate_live must refuse Phase-2 captures so nothing silently drops them.
    assert_eq!(
        cap2.validate_live(true, true, true),
        Err(Error::Unsupported)
    );
    cap2.validate_phase2(true, true).unwrap();
    assert_eq!(cap2.validate_phase2(false, true), Err(Error::Unsupported));
    assert_eq!(cap2.validate_phase2(true, false), Err(Error::Unsupported));

    let f2 = cap2.into_protocol_frame(&mut dict).unwrap();
    assert!(matches!(f2.ops[0], Op::DefineAlphaGlyph(_)));
    assert!(matches!(f2.ops[1], Op::Fill { .. }));
    assert!(matches!(f2.ops[2], Op::GlyphRun { dst: ROOT, .. }));
    assert!(matches!(f2.ops[3], Op::Patch { .. }));
    assert!(matches!(f2.ops[4], Op::CreateLayer { .. }));
    assert!(matches!(f2.ops[5], Op::UpdateLayer { .. }));
    assert!(matches!(f2.ops[6], Op::SetScene(_)));

    let mut enc_scratch = live::LiveCodecScratch::default();
    let mut dec_scratch = live::LiveCodecScratch::default();
    let p2 = live::encode_live_with_scratch(&f2, true, live::Compression::Lz4, &mut enc_scratch)
        .unwrap();
    let d2 = live::decode_live_with_scratch(&p2, &mut dec_scratch).unwrap();
    desktop.apply(&d2).unwrap();
    dec_scratch.recycle(d2);

    // Check ROOT pixel (1,1): red at cov=128 over black = [0, 0, mul_un8(255, 128), 255].
    let (_, raw_root) = desktop.image().unwrap();
    let at = |buf: &[u8], x: usize, y: usize| {
        let i = (y * 16 + x) * 4;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    };
    assert_eq!(
        at(raw_root, 1, 1),
        [0, 0, xb_raster::mul_un8(255, 128), 255]
    );
    assert_eq!(at(raw_root, 10, 0), [99, 88, 77, 255]);
    // ROOT at (2,2) stays black (untouched by SetScene), while composited pixel blends layer.
    assert_eq!(at(raw_root, 2, 2), [0, 0, 0, 255]);
    let (_, comp2) = desktop.composited_bgra().unwrap();
    assert_eq!(at(comp2, 2, 2), [0, 64, 0, 255]);
    assert_eq!(at(comp2, 3, 2), [0, 0, 0, 255]);

    // Frame 3: Re-use cached glyph (zero DefineAlphaGlyph emitted!) targeting layer (1, 2),
    // and move layer (1, 2) to (5, 4) in the same frame.
    let glyph_layer = [11, 1, 2, 0, 1, 0, 0, 2, 1, 0, 0, 0x0000ff];
    let xba3 = encode_xba1(&[(0, 1, 1, &[128])], &[&[(0, 1, 0)]]);
    let xbl3 = encode_xbl1(
        &[],
        &[],
        &[(1, 2, 5, 4, 2, 1, 255, 0, &[[5, 4, 2, 1]])],
        &[],
    );
    let mut slot3 = make_slot(0, root, &[glyph_layer], &[]);
    word(&mut slot3, 0, 3);
    word(&mut slot3, 24, XBA1);
    word(&mut slot3, 25, xba3.len() as u32);
    word(&mut slot3, 26, 1);
    word(&mut slot3, 27, XBL1);
    word(&mut slot3, 28, xbl3.len() as u32);
    word(&mut slot3, 29, 1);
    word(&mut slot3, 30, LAYER_FLAG_ACTIVE);
    slot3.extend_from_slice(&xba3);
    slot3.extend_from_slice(&xbl3);

    let f3 = parse(&slot3, 1)
        .unwrap()
        .into_protocol_frame(&mut dict)
        .unwrap();
    assert!(
        !f3.ops
            .iter()
            .any(|op| matches!(op, Op::DefineAlphaGlyph(_)))
    );
    let p3 = encode_frame(&f3).unwrap();
    let d3 = decode_frame(&p3).unwrap();
    desktop.apply(&d3).unwrap();

    // Blue at cov=128 over transparent layer pixel at layer (1,0) -> composited at root (6,4).
    let expected_b = xb_raster::mul_un8(255, 128);
    let expected_bgra = [expected_b, 0, 0, 255u8];
    let layer_px = desktop
        .layer_data(Handle {
            id: LAYER_ID_BASE,
            generation: 2,
        })
        .unwrap();
    assert_eq!(&layer_px[4..8], &[expected_b, 0, 0, 128]);
    let (_, comp3) = desktop.composited_bgra().unwrap();
    assert_eq!(at(comp3, 2, 2), [0, 0, 0, 255]);
    assert_eq!(
        at(comp3, 5, 4),
        [
            xb_raster::mul_un8(16, 127),
            64 + xb_raster::mul_un8(32, 127),
            xb_raster::mul_un8(48, 127),
            255,
        ]
    );
    // Over opaque slate [16, 32, 48, 255] with premul [expected_b, 0, 0, 128]:
    let mut exp64 = expected_bgra;
    exp64[0] = expected_b.saturating_add(xb_raster::mul_un8(16, 127));
    exp64[1] = xb_raster::mul_un8(32, 127);
    exp64[2] = xb_raster::mul_un8(48, 127);
    assert_eq!(at(comp3, 6, 4), exp64);

    // Frame 4: Drop last layer -> empty scene returns zero-copy ROOT.
    let xbl4 = encode_xbl1(&[(1, 2)], &[], &[], &[]);
    let mut slot4 = make_slot(0, root, &[], &[]);
    word(&mut slot4, 0, 4);
    word(&mut slot4, 27, XBL1);
    word(&mut slot4, 28, xbl4.len() as u32);
    word(&mut slot4, 29, 0);
    word(&mut slot4, 30, LAYER_FLAG_ACTIVE);
    slot4.extend_from_slice(&xbl4);
    let f4 = parse(&slot4, 1)
        .unwrap()
        .into_protocol_frame(&mut dict)
        .unwrap();
    let d4 = decode_frame(&encode_frame(&f4).unwrap()).unwrap();
    desktop.apply(&d4).unwrap();
    assert!(desktop.scene().is_empty());
    let raw4_ptr = desktop.image().unwrap().1.as_ptr();
    let comp4_ptr = desktop.composited_bgra().unwrap().1.as_ptr();
    assert_eq!(raw4_ptr, comp4_ptr);
}

#[test]
fn bridge_pins_hits_when_dict_is_full_and_rejects_bad_phase2_captures() {
    let root = Size { w: 64, h: 64 };
    let mut dict = AlphaGlyphDict::default();
    let first = [0x01u8, 0x40u8];
    let (slot0, inserted) = dict.insert(2, 1, &first).unwrap();
    assert_eq!((slot0, inserted), (0, true));
    for k in 1..MAX_ALPHA_GLYPHS {
        let (_, ins) = dict
            .insert(2, 1, &[(k & 0xff) as u8, (k >> 8) as u8])
            .unwrap();
        assert!(ins);
    }
    // Frame has 1 hit matching slot 0 and 4095 brand-new glyphs (max total 4096).
    let mut defs = Vec::with_capacity(MAX_ALPHA_GLYPHS);
    defs.push(AlphaGlyphDef {
        index: 0,
        width: 2,
        height: 1,
        subpixel: false,
        alpha: first.to_vec(),
    });
    for k in 1..MAX_ALPHA_GLYPHS {
        defs.push(AlphaGlyphDef {
            index: k as u16,
            width: 2,
            height: 1,
            subpixel: false,
            alpha: vec![(k & 0xff) as u8, ((k >> 8) | 0x80) as u8],
        });
    }
    let runs = vec![alpha::AlphaGlyphRun {
        after_op: 0,
        dst: ROOT,
        clip: root.full(),
        fg: 0xffffff,
        glyphs: vec![
            alpha::AlphaGlyphPlacement {
                index: 0,
                x: 0,
                y: 0,
            },
            alpha::AlphaGlyphPlacement {
                index: 1,
                x: 4,
                y: 0,
            },
        ],
    }];
    let cap_pin = Capture {
        coverage: metrics::Coverage::default(),
        metrics: None,
        flags: 0,
        dirty: 0,
        read: 0,
        moved: 0,
        move_groups: 0,
        frame: Frame {
            stamp: Stamp { epoch: 1, frame: 2 },
            base: 1,
            size: root,
            ops: Vec::new(),
        },
        scene: None,
        redirected_subtrees: 0,
        stopped_after: 0,
        alpha_glyphs: defs,
        alpha_runs: runs,
        layers: None,
        layer_flags: 0,
    };
    let ops = cap_pin.into_protocol_ops(&mut dict).unwrap();
    // Hit at slot 0 stays pinned and unchanged; 4095 new defs occupy slots 1..4096.
    assert_eq!(dict.get(0).unwrap().alpha, first);
    assert_eq!(
        ops.iter()
            .filter(|op| matches!(op, Op::DefineAlphaGlyph(_)))
            .count(),
        MAX_ALPHA_GLYPHS - 1
    );
    let Some(Op::GlyphRun { glyphs, .. }) = ops.last() else {
        panic!("expected trailing GlyphRun");
    };
    assert_eq!(glyphs[0].index, 0);
    assert_ne!(glyphs[1].index, 0);

    // Reject > MAX_SCENE_CLIPS (65 clips passes xb_capture::parse, rejected by bridge).
    let sixty_five = vec![[0, 0, 1, 1]; MAX_SCENE_CLIPS + 1];
    let xbl_clips = encode_xbl1(&[], &[], &[(1, 2, 0, 0, 4, 4, 255, 1, &sixty_five)], &[]);
    let mut slot_clips = make_slot(0, root, &[], &[]);
    word(&mut slot_clips, 27, XBL1);
    word(&mut slot_clips, 28, xbl_clips.len() as u32);
    word(&mut slot_clips, 29, 1);
    word(&mut slot_clips, 30, LAYER_FLAG_ACTIVE);
    slot_clips.extend_from_slice(&xbl_clips);
    let parsed_clips = parse(&slot_clips, 1).unwrap();
    assert_eq!(parsed_clips.into_protocol_ops(&mut dict), Err(Error::Limit));

    // Reject out-of-order after_op without mutating dict.
    let mut fresh_dict = AlphaGlyphDict::default();
    let bad_cap = Capture {
        coverage: metrics::Coverage::default(),
        metrics: None,
        flags: 0,
        dirty: 0,
        read: 0,
        moved: 0,
        move_groups: 0,
        frame: Frame {
            stamp: Stamp { epoch: 1, frame: 2 },
            base: 1,
            size: root,
            ops: vec![Op::Fill {
                dst: ROOT,
                rect: root.full(),
                rgb: 0,
            }],
        },
        scene: None,
        redirected_subtrees: 0,
        stopped_after: 0,
        alpha_glyphs: vec![AlphaGlyphDef {
            index: 0,
            width: 1,
            height: 1,
            subpixel: false,
            alpha: vec![255],
        }],
        alpha_runs: vec![
            alpha::AlphaGlyphRun {
                after_op: 1,
                dst: ROOT,
                clip: root.full(),
                fg: 0,
                glyphs: vec![alpha::AlphaGlyphPlacement {
                    index: 0,
                    x: 0,
                    y: 0,
                }],
            },
            alpha::AlphaGlyphRun {
                after_op: 0,
                dst: ROOT,
                clip: root.full(),
                fg: 0,
                glyphs: vec![alpha::AlphaGlyphPlacement {
                    index: 0,
                    x: 1,
                    y: 0,
                }],
            },
        ],
        layers: None,
        layer_flags: 0,
    };
    assert_eq!(
        bad_cap.into_protocol_ops(&mut fresh_dict),
        Err(Error::Sequence)
    );
    assert!(fresh_dict.is_empty());

    // validate_live rejects raw Phase-2 ops inside frame.ops.
    let raw_op_cap = Capture {
        coverage: metrics::Coverage::default(),
        metrics: None,
        flags: 0,
        dirty: 0,
        read: 0,
        moved: 0,
        move_groups: 0,
        frame: Frame {
            stamp: Stamp { epoch: 1, frame: 2 },
            base: 1,
            size: root,
            ops: vec![Op::SetScene(Vec::new())],
        },
        scene: None,
        redirected_subtrees: 0,
        stopped_after: 0,
        alpha_glyphs: Vec::new(),
        alpha_runs: Vec::new(),
        layers: None,
        layer_flags: 0,
    };
    assert_eq!(
        raw_op_cap.validate_live(true, true, true),
        Err(Error::Unsupported)
    );
}

#[test]
fn interleaved_create_and_layers_sort_by_gen_use_disjoint_ids_and_preserve_z_order() {
    let root = Size { w: 64, h: 64 };
    let mut dict = AlphaGlyphDict::default();
    let mut desktop = xb_raster::Desktop::new(1).unwrap();
    let base_bgra = [0u8, 0, 0, 255].repeat(root.pixels().unwrap());
    desktop
        .apply(&Frame {
            stamp: Stamp { epoch: 1, frame: 1 },
            base: 0,
            size: root,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: root.full(),
                bgra: base_bgra,
            }],
        })
        .unwrap();

    // Pixmap 1 (gen=2) and Pixmap 2 (gen=5) coexist with Layer 1 (gen=3) and Layer 2 (gen=4).
    // XBL1 defs arrive out of generation order (Z-order: Layer 2 below Layer 1).
    let p1 = Handle {
        id: 1,
        generation: 2,
    };
    let p2 = Handle {
        id: 2,
        generation: 5,
    };
    let l1 = Handle {
        id: 1,
        generation: 3,
    };
    let l2 = Handle {
        id: 2,
        generation: 4,
    };
    let cap = Capture {
        coverage: metrics::Coverage::default(),
        metrics: None,
        flags: 0,
        dirty: 0,
        read: 0,
        moved: 0,
        move_groups: 0,
        frame: Frame {
            stamp: Stamp { epoch: 1, frame: 2 },
            base: 1,
            size: root,
            ops: vec![
                Op::Create {
                    dst: p1,
                    size: Size { w: 4, h: 4 },
                },
                Op::Create {
                    dst: p2,
                    size: Size { w: 4, h: 4 },
                },
            ],
        },
        scene: None,
        redirected_subtrees: 0,
        stopped_after: 0,
        alpha_glyphs: Vec::new(),
        alpha_runs: Vec::new(),
        layers: Some(composite::LayerFrame {
            drops: Vec::new(),
            defs: vec![
                composite::LayerDef {
                    layer: l2,
                    size: Size { w: 8, h: 8 },
                    opaque: true,
                },
                composite::LayerDef {
                    layer: l1,
                    size: Size { w: 8, h: 8 },
                    opaque: true,
                },
            ],
            patches: vec![
                composite::LayerPatch {
                    layer: l2,
                    rect: Size { w: 8, h: 8 }.full(),
                    bgra: [0, 0, 200, 255].repeat(64),
                },
                composite::LayerPatch {
                    layer: l1,
                    rect: Size { w: 8, h: 8 }.full(),
                    bgra: [0, 200, 0, 255].repeat(64),
                },
            ],
            // Bottom-to-top Z-order: l2 under l1 must remain preserved.
            scene: vec![
                composite::LayerPlacement {
                    layer: l2,
                    x: 4,
                    y: 4,
                    size: Size { w: 8, h: 8 },
                    opacity: 255,
                    opaque: true,
                    clip: vec![Rect {
                        x: 4,
                        y: 4,
                        size: Size { w: 8, h: 8 },
                    }],
                },
                composite::LayerPlacement {
                    layer: l1,
                    x: 4,
                    y: 4,
                    size: Size { w: 8, h: 8 },
                    opacity: 255,
                    opaque: true,
                    clip: vec![Rect {
                        x: 4,
                        y: 4,
                        size: Size { w: 8, h: 8 },
                    }],
                },
            ],
        }),
        layer_flags: LAYER_FLAG_ACTIVE,
    };

    let estimated = cap.estimate_protocol_body_bytes(&dict).unwrap();
    let f2 = cap.into_protocol_frame(&mut dict).unwrap();
    let wire2 = encode_frame(&f2).unwrap();
    assert!(wire2.body.len() <= estimated);

    let l1_wire = Handle {
        id: LAYER_ID_BASE,
        generation: 3,
    };
    let l2_wire = Handle {
        id: LAYER_ID_BASE + 1,
        generation: 4,
    };
    assert_eq!(
        f2.ops[0],
        Op::Create {
            dst: p1,
            size: Size { w: 4, h: 4 }
        }
    );
    assert_eq!(
        f2.ops[1],
        Op::CreateLayer {
            layer: l1_wire,
            size: Size { w: 8, h: 8 },
            opaque: true,
        }
    );
    assert_eq!(
        f2.ops[2],
        Op::CreateLayer {
            layer: l2_wire,
            size: Size { w: 8, h: 8 },
            opaque: true,
        }
    );
    assert_eq!(
        f2.ops[3],
        Op::Create {
            dst: p2,
            size: Size { w: 4, h: 4 }
        }
    );
    let decoded2 = decode_frame(&wire2).unwrap();
    desktop.apply(&decoded2).unwrap();
    assert_eq!(desktop.scene()[0].layer, l2_wire);
    assert_eq!(desktop.scene()[1].layer, l1_wire);
    // l1 (green) sits on top of l2 (red) at (4,4).
    let (_, comp) = desktop.composited_bgra().unwrap();
    let off = (4 * 64 + 4) * 4;
    assert_eq!(&comp[off..off + 4], &[0, 200, 0, 255]);

    // Same-frame DropLayer + reuse of XBL1 slot 1 (gen=6) alongside Pixmap 1 still live.
    let l1_new = Handle {
        id: 1,
        generation: 6,
    };
    let cap3 = Capture {
        coverage: metrics::Coverage::default(),
        metrics: None,
        flags: 0,
        dirty: 0,
        read: 0,
        moved: 0,
        move_groups: 0,
        frame: Frame {
            stamp: Stamp { epoch: 1, frame: 3 },
            base: 2,
            size: root,
            ops: Vec::new(),
        },
        scene: None,
        redirected_subtrees: 0,
        stopped_after: 0,
        alpha_glyphs: Vec::new(),
        alpha_runs: Vec::new(),
        layers: Some(composite::LayerFrame {
            drops: vec![composite::LayerDrop { layer: l1 }],
            defs: vec![composite::LayerDef {
                layer: l1_new,
                size: Size { w: 4, h: 4 },
                opaque: true,
            }],
            patches: vec![composite::LayerPatch {
                layer: l1_new,
                rect: Size { w: 4, h: 4 }.full(),
                bgra: [220, 0, 0, 255].repeat(16),
            }],
            scene: vec![composite::LayerPlacement {
                layer: l1_new,
                x: 4,
                y: 4,
                size: Size { w: 4, h: 4 },
                opacity: 255,
                opaque: true,
                clip: vec![Rect {
                    x: 4,
                    y: 4,
                    size: Size { w: 4, h: 4 },
                }],
            }],
        }),
        layer_flags: LAYER_FLAG_ACTIVE,
    };
    let f3 = cap3.into_protocol_frame(&mut dict).unwrap();
    desktop
        .apply(&decode_frame(&encode_frame(&f3).unwrap()).unwrap())
        .unwrap();
    let (_, comp3) = desktop.composited_bgra().unwrap();
    assert_eq!(&comp3[off..off + 4], &[220, 0, 0, 255]);

    // Inverted GlyphRun(layer gen=4) before Create(surface gen=3) rejects cleanly without mutating alpha_dict.
    let bad_cap = Capture {
        coverage: metrics::Coverage::default(),
        metrics: None,
        flags: 0,
        dirty: 0,
        read: 0,
        moved: 0,
        move_groups: 0,
        frame: Frame {
            stamp: Stamp { epoch: 1, frame: 4 },
            base: 3,
            size: root,
            ops: vec![Op::Create {
                dst: Handle {
                    id: 3,
                    generation: 7,
                },
                size: Size { w: 2, h: 2 },
            }],
        },
        scene: None,
        redirected_subtrees: 0,
        stopped_after: 0,
        alpha_glyphs: vec![AlphaGlyphDef {
            index: 0,
            width: 1,
            height: 1,
            subpixel: false,
            alpha: vec![200],
        }],
        alpha_runs: vec![alpha::AlphaGlyphRun {
            after_op: 0,
            dst: Handle {
                id: 3,
                generation: 8,
            },
            clip: Size { w: 2, h: 2 }.full(),
            fg: 0xffffff,
            glyphs: vec![alpha::AlphaGlyphPlacement {
                index: 0,
                x: 0,
                y: 0,
            }],
        }],
        layers: Some(composite::LayerFrame {
            drops: Vec::new(),
            defs: vec![composite::LayerDef {
                layer: Handle {
                    id: 3,
                    generation: 8,
                },
                size: Size { w: 2, h: 2 },
                opaque: true,
            }],
            patches: Vec::new(),
            scene: vec![composite::LayerPlacement {
                layer: Handle {
                    id: 3,
                    generation: 8,
                },
                x: 0,
                y: 0,
                size: Size { w: 2, h: 2 },
                opacity: 255,
                opaque: true,
                clip: vec![Rect {
                    x: 0,
                    y: 0,
                    size: Size { w: 2, h: 2 },
                }],
            }],
        }),
        layer_flags: LAYER_FLAG_ACTIVE,
    };
    assert_eq!(
        bad_cap.into_protocol_frame(&mut dict),
        Err(Error::Generation)
    );
    assert!(dict.is_empty());

    // estimate_protocol_body_bytes deduplicates glyphs already in alpha_dict.
    let (idx, inserted) = dict.insert(2, 2, &[1, 2, 3, 4]).unwrap();
    assert!(inserted && idx == 0);
    let hit_cap = Capture {
        coverage: metrics::Coverage::default(),
        metrics: None,
        flags: 0,
        dirty: 0,
        read: 0,
        moved: 0,
        move_groups: 0,
        frame: Frame {
            stamp: Stamp { epoch: 1, frame: 4 },
            base: 3,
            size: root,
            ops: Vec::new(),
        },
        scene: None,
        redirected_subtrees: 0,
        stopped_after: 0,
        alpha_glyphs: vec![AlphaGlyphDef {
            index: 0,
            width: 2,
            height: 2,
            subpixel: false,
            alpha: vec![1, 2, 3, 4],
        }],
        alpha_runs: vec![alpha::AlphaGlyphRun {
            after_op: 0,
            dst: ROOT,
            clip: root.full(),
            fg: 0x112233,
            glyphs: vec![alpha::AlphaGlyphPlacement {
                index: 0,
                x: 0,
                y: 0,
            }],
        }],
        layers: None,
        layer_flags: 0,
    };
    let est_hit = hit_cap.estimate_protocol_body_bytes(&dict).unwrap();
    // 20 (frame header) + 26 + 6 (single GlyphRun entry), 0 for cached DefineAlphaGlyph.
    assert_eq!(est_hit, 52);
    let f_hit = hit_cap.into_protocol_frame(&mut dict).unwrap();
    assert_eq!(encode_frame(&f_hit).unwrap().body.len(), est_hit);
}

#[test]
fn parse_xba1_subpixel_and_reject_invalid() {
    let root = Size { w: 16, h: 16 };
    let glyph_op = [11, 0, 1, 0, 1, 0, 0, 2, 2, 0, 0, 0x112233];
    let bgra: Vec<u8> = (0..16u8).collect();
    let xba = encode_xba1(&[(0, 2 | 0x80, 2, &bgra)], &[&[(0, 1, 2)]]);
    let mut data = make_slot(0, root, &[glyph_op], &[]);
    word(&mut data, 24, XBA1);
    word(&mut data, 25, xba.len() as u32);
    word(&mut data, 26, 1);
    data.extend_from_slice(&xba);

    let cap = parse(&data, 5).unwrap();
    assert_eq!(cap.alpha_glyphs.len(), 1);
    assert_eq!(
        cap.alpha_glyphs[0],
        AlphaGlyphDef {
            index: 0,
            width: 2,
            height: 2,
            subpixel: true,
            alpha: bgra.clone(),
        }
    );
    assert!(cap.alpha_glyphs[0].check().is_ok());

    // Bridging subpixel glyphs into xb_protocol::AlphaGlyph succeeds and updates dict.
    let mut dict = AlphaGlyphDict::default();
    let proto_frame = cap.into_protocol_frame(&mut dict).unwrap();
    assert_eq!(dict.len(), 1);
    assert!(matches!(
        &proto_frame.ops[0],
        Op::DefineAlphaGlyph(g) if g.subpixel && g.width == 2 && g.height == 2 && g.alpha == bgra
    ));

    // raw_width = 0x80 (width 0 with subpixel flag) must fail with Bounds.
    let mut bad_w = data.clone();
    let xba_off = HEADER_SIZE + OP_SIZE;
    bad_w[xba_off + 8 + 2] = 0x80;
    assert_eq!(parse(&bad_w, 5).unwrap_err(), Error::Bounds);

    // raw_width = 0x80 | 65 (width 65 with subpixel flag) must fail with Bounds.
    let mut bad_w65 = data.clone();
    bad_w65[xba_off + 8 + 2] = 0x80 | 65;
    assert_eq!(parse(&bad_w65, 5).unwrap_err(), Error::Bounds);

    // Truncated subpixel payload (not width*height*4) must fail with Length.
    let mut trunc = data.clone();
    trunc.pop();
    word(&mut trunc, 25, (xba.len() - 1) as u32);
    assert!(parse(&trunc, 5).is_err());

    // AlphaGlyphDef::check rejects wrong length for subpixel flag.
    let bad_def = AlphaGlyphDef {
        index: 0,
        width: 2,
        height: 2,
        subpixel: true,
        alpha: vec![0; 4], // A8 length instead of 4x BGRA length
    };
    assert_eq!(bad_def.check().unwrap_err(), Error::Length);
}

#[test]
fn alpha_glyph_dict_separates_a8_and_subpixel_same_dims() {
    let mut dict = AlphaGlyphDict::default();
    let a8_bytes = vec![10u8; 4]; // 2x2 A8
    let lcd_bytes = vec![10u8; 16]; // 2x2 subpixel BGRA

    let (i_a8, new_a8) = dict.insert_subpixel(2, 2, false, &a8_bytes).unwrap();
    assert!(new_a8);
    let (i_lcd, new_lcd) = dict.insert_subpixel(2, 2, true, &lcd_bytes).unwrap();
    assert!(new_lcd);
    assert_ne!(i_a8, i_lcd);

    assert_eq!(dict.lookup(2, 2, &a8_bytes), Some(i_a8));
    assert_eq!(dict.lookup_subpixel(2, 2, false, &a8_bytes), Some(i_a8));
    assert_eq!(dict.lookup_subpixel(2, 2, true, &lcd_bytes), Some(i_lcd));
    assert_eq!(dict.lookup_subpixel(2, 2, true, &a8_bytes), None);
    assert_eq!(dict.lookup_subpixel(2, 2, false, &lcd_bytes), None);
    assert!(!dict.get(i_a8).unwrap().subpixel);
    assert!(dict.get(i_lcd).unwrap().subpixel);

    // Same 4 bytes on a 1x1 glyph: A8 (1 byte) vs subpixel (4 bytes) never collide,
    // and insert rejects mismatched byte length.
    assert_eq!(
        dict.insert_subpixel(1, 1, true, &[1]).unwrap_err(),
        Error::Length
    );
    assert_eq!(
        dict.insert_subpixel(1, 1, false, &[1, 2, 3, 4])
            .unwrap_err(),
        Error::Length
    );
}

#[test]
fn xba1_subpixel_end_to_end_codec_and_raster() {
    let root = Size { w: 8, h: 8 };
    let mut desktop = xb_raster::Desktop::new(9).unwrap();
    let bg = [10u8, 20, 30, 255].repeat(root.pixels().unwrap());
    let reset = Frame {
        stamp: Stamp { epoch: 9, frame: 1 },
        base: 0,
        size: root,
        ops: vec![Op::Patch {
            dst: ROOT,
            rect: root.full(),
            bgra: bg,
        }],
    };
    desktop
        .apply(&decode_frame(&encode_frame(&reset).unwrap()).unwrap())
        .unwrap();

    // 2x1 subpixel glyph with distinct per-channel coverage (cb, cg, cr, ca).
    let lcd = vec![
        64, 128, 255, 255, // pixel (0,0)
        255, 0, 192, 192, // pixel (1,0)
    ];
    let fg = 0x80c0ffu32; // r=0x80, g=0xc0, b=0xff
    let glyph_op = [11, 0, 1, 0, 1, 2, 3, 4, 2, 0, 0, fg];
    let xba = encode_xba1(&[(0, 2 | 0x80, 1, &lcd)], &[&[(0, 2, 3)]]);
    let mut data = make_slot(0, root, &[glyph_op], &[]);
    word(&mut data, 0, 2);
    word(&mut data, 24, XBA1);
    word(&mut data, 25, xba.len() as u32);
    word(&mut data, 26, 1);
    data.extend_from_slice(&xba);

    let cap = parse(&data, 9).unwrap();
    let mut dict = AlphaGlyphDict::default();
    let est = cap.estimate_protocol_body_bytes(&dict).unwrap();
    let proto = cap.into_protocol_frame(&mut dict).unwrap();
    assert_eq!(proto.ops.len(), 2);
    let pkt = encode_frame(&proto).unwrap();
    assert_eq!(pkt.body.len(), est);
    let decoded = decode_frame(&pkt).unwrap();
    assert_eq!(decoded, proto);
    desktop.apply(&decoded).unwrap();

    let (_, img) = desktop.image().unwrap();
    let px = |x: usize, y: usize| -> [u8; 4] {
        let i = (y * root.w as usize + x) * 4;
        [img[i], img[i + 1], img[i + 2], img[i + 3]]
    };
    let over = |d: u8, s: u8, c: u8| -> u8 {
        xb_raster::mul_un8(s, c).saturating_add(xb_raster::mul_un8(d, 255 - c))
    };
    // fg is 0xRRGGBB = (r=0x80, g=0xc0, b=0xff); bg is (b=10, g=20, r=30, a=255).
    assert_eq!(
        px(2, 3),
        [
            over(10, 0xff, 64),
            over(20, 0xc0, 128),
            over(30, 0x80, 255),
            255,
        ]
    );
    assert_eq!(
        px(3, 3),
        [
            over(10, 0xff, 255),
            over(20, 0xc0, 0),
            over(30, 0x80, 192),
            255,
        ]
    );
    // Neighbor outside glyph stays untouched.
    assert_eq!(px(1, 3), [10, 20, 30, 255]);
}
