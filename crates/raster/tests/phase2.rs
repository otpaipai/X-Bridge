use std::borrow::Cow;
use xb_protocol::*;
use xb_raster::{Desktop, LayerInfo, mul_un8, placement_bounds};

const SIZE: Size = Size { w: 12, h: 10 };

fn frame(n: u64, ops: Vec<Op>) -> Frame {
    Frame {
        stamp: Stamp { epoch: 9, frame: n },
        base: n - 1,
        size: SIZE,
        ops,
    }
}

fn baseline(bg: [u8; 4]) -> (Desktop, Frame) {
    let bgra: Vec<u8> = std::iter::repeat_n(bg, SIZE.pixels().unwrap())
        .flatten()
        .collect();
    let f = frame(
        1,
        vec![Op::Patch {
            dst: ROOT,
            rect: SIZE.full(),
            bgra,
        }],
    );
    let mut d = Desktop::new(9).unwrap();
    d.apply(&f).unwrap();
    (d, f)
}

fn px(buf: &[u8], x: u32, y: u32) -> [u8; 4] {
    let off = ((y * SIZE.w + x) * 4) as usize;
    buf[off..off + 4].try_into().unwrap()
}

#[test]
fn mul_un8_matches_exact_rounded_div_255_exhaustively() {
    for a in 0u8..=255 {
        for b in 0u8..=255 {
            let exact = ((u32::from(a) * u32::from(b) + 127) / 255) as u8;
            assert_eq!(mul_un8(a, b), exact, "a={a} b={b}");
        }
    }
}

#[test]
fn alpha_glyph_run_uses_exact_pixman_over_and_clipping() {
    let (mut d, reset) = baseline([100, 150, 200, 255]);
    let glyph = AlphaGlyph {
        index: 42,
        width: 3,
        height: 2,
        subpixel: false,
        alpha: vec![0, 1, 127, 128, 254, 255],
    };
    let fg = 0x00_cc_66_33u32; // R=0xcc, G=0x66, B=0x33
    let clip = Rect {
        x: 1,
        y: 1,
        size: Size { w: 2, h: 2 },
    };
    d.apply(&frame(
        2,
        vec![
            Op::DefineAlphaGlyph(glyph.clone()),
            Op::GlyphRun {
                dst: ROOT,
                clip,
                fg,
                glyphs: vec![GlyphPlacement {
                    index: 42,
                    x: 0,
                    y: 1,
                }],
            },
        ],
    ))
    .unwrap();
    assert_eq!(d.alpha_glyph(42), Some(&glyph));
    let (_, img) = d.image().unwrap();
    // (0, 1) has cov=0 and is outside clip -> untouched
    assert_eq!(px(img, 0, 1), [100, 150, 200, 255]);
    // (0, 2) has cov=128 but is outside clip -> untouched
    assert_eq!(px(img, 0, 2), [100, 150, 200, 255]);
    // (1, 1) cov=1, (2, 1) cov=127, (1, 2) cov=254, (2, 2) cov=255
    for (x, y, cov) in [(1, 1, 1u8), (2, 1, 127), (1, 2, 254), (2, 2, 255)] {
        let inv = 255 - cov;
        let expected = [
            mul_un8(0x33, cov).saturating_add(mul_un8(100, inv)),
            mul_un8(0x66, cov).saturating_add(mul_un8(150, inv)),
            mul_un8(0xcc, cov).saturating_add(mul_un8(200, inv)),
            cov.saturating_add(mul_un8(255, inv)),
        ];
        assert_eq!(px(img, x, y), expected, "pixel ({x},{y}) cov={cov}");
    }

    // Reject missing glyph index and out-of-bounds clip without mutating state.
    let mut bad = d.clone();
    assert_eq!(
        bad.apply(&frame(
            3,
            vec![Op::GlyphRun {
                dst: ROOT,
                clip: SIZE.full(),
                fg,
                glyphs: vec![GlyphPlacement {
                    index: 99,
                    x: 0,
                    y: 0,
                }],
            }]
        )),
        Err(Error::Missing)
    );
    assert!(bad.needs_reset());
    assert_eq!(bad.image(), d.image());

    // Reset clears the alpha glyph table.
    let mut r = reset;
    r.stamp.frame = 3;
    d.apply(&r).unwrap();
    assert_eq!(d.alpha_glyph(42), None);
    assert_eq!(
        d.apply(&frame(
            4,
            vec![Op::GlyphRun {
                dst: ROOT,
                clip: SIZE.full(),
                fg,
                glyphs: vec![GlyphPlacement {
                    index: 42,
                    x: 0,
                    y: 0,
                }],
            }]
        )),
        Err(Error::Missing)
    );
}

#[test]
fn set_scene_leaves_root_untouched_zero_copy_when_empty_and_handles_overlapping_clips() {
    let bg = [40u8, 80, 120, 255];
    let (mut d, reset) = baseline(bg);
    let root_ptr = d.image().unwrap().1.as_ptr();
    // Empty scene is zero-copy borrow of ROOT.
    assert_eq!(d.composited_bgra().unwrap().1.as_ptr(), root_ptr);
    assert!(matches!(
        d.composited_pixels().unwrap().1,
        Cow::Borrowed(slice) if slice.as_ptr() == root_ptr
    ));

    let l1 = Handle {
        id: 10,
        generation: 2,
    };
    let l2 = Handle {
        id: 11,
        generation: 3,
    };
    let l1_size = Size { w: 6, h: 4 };
    let l2_size = Size { w: 3, h: 3 };
    // Premultiplied translucent cyan over l1.
    let l1_px = [100u8, 120, 20, 160];
    let l1_data: Vec<u8> = std::iter::repeat_n(l1_px, l1_size.pixels().unwrap())
        .flatten()
        .collect();
    // Opaque red for l2.
    let l2_px = [10u8, 20, 240, 255];
    let l2_data: Vec<u8> = std::iter::repeat_n(l2_px, l2_size.pixels().unwrap())
        .flatten()
        .collect();

    d.apply(&frame(
        2,
        vec![
            Op::CreateLayer {
                layer: l1,
                size: l1_size,
                opaque: false,
            },
            Op::UpdateLayer {
                layer: l1,
                rect: l1_size.full(),
                data: l1_data.clone(),
            },
            Op::CreateLayer {
                layer: l2,
                size: l2_size,
                opaque: true,
            },
            Op::UpdateLayer {
                layer: l2,
                rect: l2_size.full(),
                data: l2_data.clone(),
            },
            Op::SetScene(vec![
                LayerPlacement {
                    layer: l1,
                    x: 2,
                    y: 2,
                    // Intentionally overlapping clip rects; overlap must NOT double-blend.
                    clip: vec![
                        Rect {
                            x: 2,
                            y: 2,
                            size: Size { w: 4, h: 3 },
                        },
                        Rect {
                            x: 4,
                            y: 2,
                            size: Size { w: 4, h: 3 },
                        },
                    ],
                    opacity: 192,
                },
                LayerPlacement {
                    layer: l2,
                    x: -1, // partially off-screen left edge
                    y: 3,
                    clip: vec![],
                    opacity: 200,
                },
            ]),
        ],
    ))
    .unwrap();

    // Accessors expose layers and scene cleanly.
    let infos: Vec<LayerInfo> = d.layers().collect();
    assert_eq!(infos.len(), 2);
    assert_eq!(d.layer_data(l1), Some(l1_data.as_slice()));
    assert_eq!(d.layer_data(l2), Some(l2_data.as_slice()));
    assert_eq!(
        d.layer_data(Handle {
            id: 10,
            generation: 99
        }),
        None
    );
    assert_eq!(d.scene().len(), 2);

    // ROOT surface is completely untouched by SetScene.
    let raw_root = d.image().unwrap().1;
    assert!(raw_root.as_chunks::<4>().0.iter().all(|&p| p == bg));

    // Check exact composited values on overlap (4, 2) (only l1, single blend despite two clip rects).
    let expected_l1_only = {
        let sa = mul_un8(l1_px[3], 192);
        let inv = 255 - sa;
        [
            mul_un8(l1_px[0], 192).saturating_add(mul_un8(bg[0], inv)),
            mul_un8(l1_px[1], 192).saturating_add(mul_un8(bg[1], inv)),
            mul_un8(l1_px[2], 192).saturating_add(mul_un8(bg[2], inv)),
            sa.saturating_add(mul_un8(bg[3], inv)),
        ]
    };
    let expected_l2_over_bg = {
        let sa = mul_un8(l2_px[3], 200);
        let inv = 255 - sa;
        [
            mul_un8(l2_px[0], 200).saturating_add(mul_un8(bg[0], inv)),
            mul_un8(l2_px[1], 200).saturating_add(mul_un8(bg[1], inv)),
            mul_un8(l2_px[2], 200).saturating_add(mul_un8(bg[2], inv)),
            sa.saturating_add(mul_un8(bg[3], inv)),
        ]
    };

    // Clone before calling composited_bgra to verify PartialEq ignores derived cache.
    let uncached = d.clone();
    let (_, comp) = d.composited_bgra().unwrap();
    assert_eq!(px(comp, 0, 0), bg);
    assert_eq!(px(comp, 3, 2), expected_l1_only);
    assert_eq!(px(comp, 4, 2), expected_l1_only);
    assert_eq!(px(comp, 5, 2), expected_l1_only);
    // Row 5 is outside l1 clip rects (y=2..5) -> raw bg!
    assert_eq!(px(comp, 4, 5), bg);
    // (0, 3) is inside off-screen-clipped l2 only.
    assert_eq!(px(comp, 0, 3), expected_l2_over_bg);
    // PartialEq ignores composited cache populated on `d` vs `uncached`.
    assert_eq!(d, uncached);
    // composited_pixels hits cached borrow after composited_bgra.
    assert!(matches!(d.composited_pixels().unwrap().1, Cow::Borrowed(_)));

    // Move l1 to (3, 2) and verify dirty rect is previous union new bounds, and cache updates cleanly.
    let _ = d.take_dirty_rects();
    let old_p = LayerPlacement {
        layer: l1,
        x: 2,
        y: 2,
        clip: vec![],
        opacity: 192,
    };
    let new_p = LayerPlacement {
        layer: l1,
        x: 3,
        y: 2,
        clip: vec![],
        opacity: 192,
    };
    d.apply(&frame(3, vec![Op::SetScene(vec![old_p])])).unwrap();
    let _ = d.take_dirty_rects();
    let _ = d.composited_bgra();
    d.apply(&frame(4, vec![Op::SetScene(vec![new_p.clone()])]))
        .unwrap();
    let dirty = d.take_dirty_rects();
    assert_eq!(
        dirty,
        vec![Rect {
            x: 2,
            y: 2,
            size: Size { w: 7, h: 4 }
        }]
    );
    let (_, moved) = d.composited_bgra().unwrap();
    // (2, 2) exposed back to bg; (8, 2) newly covered by l1.
    assert_eq!(px(moved, 2, 2), bg);
    assert_eq!(px(moved, 8, 2), expected_l1_only);

    // UpdateLayer dirty rect tracks only visible sub-rect in ROOT coordinates.
    let sub = Rect {
        x: 1,
        y: 1,
        size: Size { w: 2, h: 2 },
    };
    d.apply(&frame(
        5,
        vec![Op::UpdateLayer {
            layer: l1,
            rect: sub,
            data: vec![0; sub.size.pixels().unwrap() * 4],
        }],
    ))
    .unwrap();
    assert_eq!(
        d.take_dirty_rects(),
        vec![Rect {
            x: 4,
            y: 3,
            size: Size { w: 2, h: 2 }
        }]
    );
    let (_, updated) = d.composited_bgra().unwrap();
    assert_eq!(px(updated, 4, 3), bg);
    assert_eq!(px(updated, 3, 2), expected_l1_only);

    // Verify clearing scene restores zero-copy ROOT borrow.
    d.apply(&frame(6, vec![Op::SetScene(vec![])])).unwrap();
    assert_eq!(
        d.composited_bgra().unwrap().1.as_ptr(),
        d.image().unwrap().1.as_ptr()
    );

    // placement_bounds returns None for opacity=0 or wholly off-screen layers.
    assert_eq!(
        placement_bounds(
            SIZE,
            l1_size,
            &LayerPlacement {
                opacity: 0,
                ..new_p.clone()
            }
        ),
        None
    );
    assert_eq!(
        placement_bounds(
            SIZE,
            l1_size,
            &LayerPlacement {
                x: -10,
                y: 0,
                ..new_p
            }
        ),
        None
    );

    // Reset clears layers and scene.
    let mut r = reset;
    r.stamp.frame = 7;
    d.apply(&r).unwrap();
    assert_eq!(d.layers().count(), 0);
    assert!(d.scene().is_empty());
}

#[test]
fn layer_limits_budget_generation_opaque_and_dangling_scene_reject_atomically() {
    let (mut d, _) = baseline([0, 0, 0, 255]);

    // Create MAX_LAYERS (32) layers, then reject the 33rd.
    let mut ops = Vec::new();
    for i in 0..MAX_LAYERS {
        ops.push(Op::CreateLayer {
            layer: Handle {
                id: 100 + i as u32,
                generation: 2 + i as u32,
            },
            size: Size { w: 2, h: 2 },
            opaque: i == 0,
        });
    }
    d.apply(&frame(2, ops)).unwrap();
    let l0 = Handle {
        id: 100,
        generation: 2,
    };
    let mut too_many = d.clone();
    assert_eq!(
        too_many.apply(&frame(
            3,
            vec![Op::CreateLayer {
                layer: Handle {
                    id: 200,
                    generation: 50,
                },
                size: Size { w: 2, h: 2 },
                opaque: false,
            }]
        )),
        Err(Error::Limit)
    );

    // Opaque layer rejects translucent UpdateLayer pixels.
    let mut bad_alpha = d.clone();
    assert_eq!(
        bad_alpha.apply(&frame(
            3,
            vec![Op::UpdateLayer {
                layer: l0,
                rect: Rect {
                    x: 0,
                    y: 0,
                    size: Size { w: 1, h: 1 },
                },
                data: vec![1, 2, 3, 254],
            }]
        )),
        Err(Error::Pixels)
    );

    // Surface/layer ID collision and stale generation fail with Error::Generation.
    let mut collide = d.clone();
    assert_eq!(
        collide.apply(&frame(
            3,
            vec![Op::Create {
                dst: Handle {
                    id: 100,
                    generation: 99,
                },
                size: Size { w: 2, h: 2 },
            }]
        )),
        Err(Error::Generation)
    );

    // Dangling layer in SetScene after DropLayer fails with Error::Missing.
    let mut dangling = d.clone();
    assert_eq!(
        dangling.apply(&frame(
            3,
            vec![
                Op::DropLayer(l0),
                Op::SetScene(vec![LayerPlacement {
                    layer: l0,
                    x: 0,
                    y: 0,
                    clip: vec![],
                    opacity: 255,
                }]),
            ]
        )),
        Err(Error::Missing)
    );

    // Out-of-bounds clip rect in SetScene fails with Error::Bounds.
    let mut bad_clip = d.clone();
    assert_eq!(
        bad_clip.apply(&frame(
            3,
            vec![Op::SetScene(vec![LayerPlacement {
                layer: l0,
                x: 0,
                y: 0,
                clip: vec![Rect {
                    x: SIZE.w as i32 - 1,
                    y: 0,
                    size: Size { w: 2, h: 2 },
                }],
                opacity: 255,
            }])]
        )),
        Err(Error::Bounds)
    );

    // Dropping a live scene layer prunes it cleanly from scene.
    d.apply(&frame(
        3,
        vec![Op::SetScene(vec![LayerPlacement {
            layer: l0,
            x: 1,
            y: 1,
            clip: vec![],
            opacity: 255,
        }])],
    ))
    .unwrap();
    assert_eq!(d.scene().len(), 1);
    d.apply(&frame(4, vec![Op::DropLayer(l0)])).unwrap();
    assert!(d.scene().is_empty());

    // Combined resource budget is enforced across surfaces + layers.
    let mut budget = d.clone();
    assert_eq!(
        budget.apply(&frame(
            5,
            vec![
                Op::CreateLayer {
                    layer: Handle {
                        id: 300,
                        generation: 100,
                    },
                    size: Size { w: 4096, h: 4000 }, // 62.5 MiB (<= MAX_PIXELS)
                    opaque: true,
                },
                Op::Create {
                    dst: Handle {
                        id: 301,
                        generation: 101,
                    },
                    size: Size { w: 8192, h: 4096 }, // +128 MiB = 190.5 MiB
                },
                Op::Create {
                    dst: Handle {
                        id: 302,
                        generation: 102,
                    },
                    size: Size { w: 6144, h: 4096 }, // +96 MiB = 286.5 MiB > MAX_RESOURCES (272 MiB)
                },
            ]
        )),
        Err(Error::Limit)
    );
    // Single layer exceeding MAX_PIXELS is rejected even when under MAX_RESOURCES.
    assert_eq!(
        d.clone().apply(&frame(
            5,
            vec![Op::CreateLayer {
                layer: Handle {
                    id: 303,
                    generation: 103,
                },
                size: Size { w: 4096, h: 4096 }, // 16,777,216 > MAX_PIXELS (16,588,800)
                opaque: true,
            }]
        )),
        Err(Error::Limit)
    );
}

#[test]
fn pixmap_one_and_layer_one_coexist_reorder_and_reuse_slot_same_frame() {
    let (mut d, _) = baseline([10, 20, 30, 255]);
    let p1 = Handle {
        id: 1,
        generation: 2,
    };
    let l1 = Handle {
        id: LAYER_ID_BASE,
        generation: 3,
    };
    let l2 = Handle {
        id: LAYER_ID_BASE + 1,
        generation: 4,
    };
    d.apply(&frame(
        2,
        vec![
            Op::Create {
                dst: p1,
                size: Size { w: 4, h: 4 },
            },
            Op::CreateLayer {
                layer: l1,
                size: Size { w: 4, h: 4 },
                opaque: true,
            },
            Op::UpdateLayer {
                layer: l1,
                rect: Size { w: 4, h: 4 }.full(),
                data: [0, 200, 0, 255].repeat(16),
            },
            Op::CreateLayer {
                layer: l2,
                size: Size { w: 4, h: 4 },
                opaque: true,
            },
            Op::UpdateLayer {
                layer: l2,
                rect: Size { w: 4, h: 4 }.full(),
                data: [0, 0, 220, 255].repeat(16),
            },
            Op::SetScene(vec![
                LayerPlacement {
                    layer: l1,
                    x: 2,
                    y: 2,
                    clip: Vec::new(),
                    opacity: 255,
                },
                LayerPlacement {
                    layer: l2,
                    x: 2,
                    y: 2,
                    clip: Vec::new(),
                    opacity: 255,
                },
            ]),
        ],
    ))
    .unwrap();
    let (_, comp) = d.composited_bgra().unwrap();
    assert_eq!(px(comp, 2, 2), [0, 0, 220, 255]);

    // Reorder layers after creation: l1 raised above l2 without recreating either.
    d.apply(&frame(
        3,
        vec![Op::SetScene(vec![
            LayerPlacement {
                layer: l2,
                x: 2,
                y: 2,
                clip: Vec::new(),
                opacity: 255,
            },
            LayerPlacement {
                layer: l1,
                x: 2,
                y: 2,
                clip: Vec::new(),
                opacity: 255,
            },
        ])],
    ))
    .unwrap();
    let (_, comp) = d.composited_bgra().unwrap();
    assert_eq!(px(comp, 2, 2), [0, 200, 0, 255]);

    // Same-frame DropLayer + CreateLayer reusing LAYER_ID_BASE with gen=5 while p1 stays live.
    let l1_reused = Handle {
        id: LAYER_ID_BASE,
        generation: 5,
    };
    d.apply(&frame(
        4,
        vec![
            Op::DropLayer(l1),
            Op::CreateLayer {
                layer: l1_reused,
                size: Size { w: 4, h: 4 },
                opaque: true,
            },
            Op::UpdateLayer {
                layer: l1_reused,
                rect: Size { w: 4, h: 4 }.full(),
                data: [240, 0, 0, 255].repeat(16),
            },
            Op::SetScene(vec![
                LayerPlacement {
                    layer: l2,
                    x: 2,
                    y: 2,
                    clip: Vec::new(),
                    opacity: 255,
                },
                LayerPlacement {
                    layer: l1_reused,
                    x: 2,
                    y: 2,
                    clip: Vec::new(),
                    opacity: 255,
                },
            ]),
            Op::Fill {
                dst: p1,
                rect: Size { w: 4, h: 4 }.full(),
                rgb: 0x112233,
            },
        ],
    ))
    .unwrap();
    let (_, comp) = d.composited_bgra().unwrap();
    assert_eq!(px(comp, 2, 2), [240, 0, 0, 255]);
}

#[test]
fn preview_patch_downsample_and_upsample_match_dims_alpha_and_reject_bad_ops() {
    use xb_raster::downsample_2x2_box;

    // Exact 2x2 box averaging with odd right/bottom edge rounding.
    let odd_size = Size { w: 3, h: 3 };
    let odd_src: Vec<u8> = [
        [0, 0, 0, 255],
        [2, 4, 6, 255],
        [10, 20, 30, 255],
        [4, 8, 12, 255],
        [6, 12, 18, 255],
        [30, 40, 50, 255],
        [100, 100, 100, 255],
        [102, 104, 106, 255],
        [200, 201, 202, 255],
    ]
    .into_iter()
    .flatten()
    .collect();
    let (sample_size, down) = downsample_2x2_box(odd_size, &odd_src).unwrap();
    assert_eq!(sample_size, Size { w: 2, h: 2 });
    assert_eq!(&down[0..4], &[3, 6, 9, 255]); // avg(0,2,4,6)=3, avg(0,4,8,12)=6, avg(0,6,12,18)=9
    assert_eq!(&down[4..8], &[20, 30, 40, 255]); // avg(10,30)=20, avg(20,40)=30, avg(30,50)=40
    assert_eq!(&down[8..12], &[101, 102, 103, 255]); // avg(100,102)=101
    assert_eq!(&down[12..16], &[200, 201, 202, 255]); // single corner pixel

    // 1x1 edge case.
    let (s1, d1) = downsample_2x2_box(Size { w: 1, h: 1 }, &[11, 22, 33, 128]).unwrap();
    assert_eq!(s1, Size { w: 1, h: 1 });
    assert_eq!(d1, vec![11, 22, 33, 128]);

    // Apply PreviewPatch onto ROOT with odd rect inside 12x10 desktop.
    let (mut d, _) = baseline([10, 10, 10, 255]);
    let _ = d.take_dirty_rects();
    let rect = Rect {
        x: 3,
        y: 2,
        size: odd_size,
    };
    d.apply(&frame(
        2,
        vec![Op::PreviewPatch {
            dst: ROOT,
            rect,
            sample_size,
            data: down.clone(),
        }],
    ))
    .unwrap();
    assert_eq!(d.take_dirty_rects(), vec![rect]);
    let (_, img) = d.image().unwrap();
    // 2x2 nearest fills (3..5, 2..4) with [3,6,9,255], edge (5,2..4) with [20,30,40,255],
    // edge (3..5,4) with [101,102,103,255], corner (5,4) with [200,201,202,255].
    assert_eq!(px(img, 3, 2), [3, 6, 9, 255]);
    assert_eq!(px(img, 4, 3), [3, 6, 9, 255]);
    assert_eq!(px(img, 5, 2), [20, 30, 40, 255]);
    assert_eq!(px(img, 5, 3), [20, 30, 40, 255]);
    assert_eq!(px(img, 3, 4), [101, 102, 103, 255]);
    assert_eq!(px(img, 4, 4), [101, 102, 103, 255]);
    assert_eq!(px(img, 5, 4), [200, 201, 202, 255]);
    // Neighbor outside rect untouched.
    assert_eq!(px(img, 2, 2), [10, 10, 10, 255]);
    assert_eq!(px(img, 6, 4), [10, 10, 10, 255]);

    // Translucent layer accepts non-opaque PreviewPatch and tracks intersected dirty rect.
    let layer = Handle {
        id: LAYER_ID_BASE,
        generation: 2,
    };
    let lrect = Rect {
        x: 0,
        y: 0,
        size: Size { w: 5, h: 3 },
    };
    let (ls, ldata) = downsample_2x2_box(lrect.size, &[64, 32, 16, 128].repeat(15)).unwrap();
    d.apply(&frame(
        3,
        vec![
            Op::CreateLayer {
                layer,
                size: lrect.size,
                opaque: false,
            },
            Op::SetScene(vec![LayerPlacement {
                layer,
                x: 1,
                y: 1,
                clip: Vec::new(),
                opacity: 255,
            }]),
            Op::PreviewPatch {
                dst: layer,
                rect: lrect,
                sample_size: ls,
                data: ldata,
            },
        ],
    ))
    .unwrap();
    assert_eq!(
        d.take_dirty_rects(),
        vec![Rect {
            x: 1,
            y: 1,
            size: lrect.size,
        }]
    );
    let lpx = d.layer_data(layer).unwrap();
    assert_eq!(&lpx[0..4], &[64, 32, 16, 128]);
    assert_eq!(
        &lpx[(2 * 5 + 4) * 4..(2 * 5 + 4) * 4 + 4],
        &[64, 32, 16, 128]
    );

    // Reject bad sample_size, non-opaque ROOT pixels, and non-layer surface handle.
    let mut bad = d.clone();
    assert_eq!(
        bad.apply(&frame(
            4,
            vec![Op::PreviewPatch {
                dst: ROOT,
                rect,
                sample_size: Size { w: 1, h: 1 },
                data: vec![0, 0, 0, 255],
            }],
        )),
        Err(Error::Bounds)
    );
    let mut bad_alpha = d.clone();
    assert_eq!(
        bad_alpha.apply(&frame(
            4,
            vec![Op::PreviewPatch {
                dst: ROOT,
                rect,
                sample_size,
                data: [10, 20, 30, 128].repeat(4),
            }],
        )),
        Err(Error::Pixels)
    );
    let offscreen = Handle {
        id: 1,
        generation: 5,
    };
    let mut bad_surface = d.clone();
    bad_surface
        .apply(&frame(
            4,
            vec![Op::Create {
                dst: offscreen,
                size: Size { w: 4, h: 4 },
            }],
        ))
        .unwrap();
    assert_eq!(
        bad_surface.apply(&frame(
            5,
            vec![Op::PreviewPatch {
                dst: offscreen,
                rect: Size { w: 4, h: 4 }.full(),
                sample_size: Size { w: 2, h: 2 },
                data: [0, 0, 0, 255].repeat(4),
            }],
        )),
        Err(Error::Missing)
    );
}

#[test]
fn subpixel_lcd_glyph_uses_exact_pixman_component_alpha_over() {
    let (mut d, _) = baseline([100, 150, 200, 255]);
    let layer = Handle {
        id: LAYER_ID_BASE,
        generation: 2,
    };
    let lsize = Size { w: 4, h: 4 };
    let dst_l = [50u8, 80, 120, 180];
    let lcd = AlphaGlyph {
        index: 7,
        width: 2,
        height: 1,
        subpixel: true,
        // Pixel 0: transparent skip; Pixel 1: distinct per-channel coverage.
        alpha: vec![0, 0, 0, 0, 32, 127, 220, 160],
    };
    let fg = 0x00_ee_77_22u32; // R=0xee, G=0x77, B=0x22
    d.apply(&frame(
        2,
        vec![
            Op::DefineAlphaGlyph(lcd.clone()),
            Op::GlyphRun {
                dst: ROOT,
                clip: SIZE.full(),
                fg,
                glyphs: vec![GlyphPlacement {
                    index: 7,
                    x: 1,
                    y: 2,
                }],
            },
            Op::CreateLayer {
                layer,
                size: lsize,
                opaque: false,
            },
            Op::UpdateLayer {
                layer,
                rect: lsize.full(),
                data: dst_l.repeat(lsize.pixels().unwrap()),
            },
            Op::GlyphRun {
                dst: layer,
                clip: lsize.full(),
                fg,
                glyphs: vec![GlyphPlacement {
                    index: 7,
                    x: 1,
                    y: 1,
                }],
            },
        ],
    ))
    .unwrap();

    // Opaque ROOT: out_a stays 255, each color channel uses its own coverage.
    let (_, img) = d.image().unwrap();
    assert_eq!(px(img, 1, 2), [100, 150, 200, 255]);
    let expected_root = [
        mul_un8(0x22, 32).saturating_add(mul_un8(100, 255 - 32)),
        mul_un8(0x77, 127).saturating_add(mul_un8(150, 255 - 127)),
        mul_un8(0xee, 220).saturating_add(mul_un8(200, 255 - 220)),
        255,
    ];
    assert_eq!(px(img, 2, 2), expected_root);

    // Translucent Layer: out_a uses ca over dst_a.
    let ldata = d.layer_data(layer).unwrap();
    let lpx = |x: usize, y: usize| -> [u8; 4] {
        let o = (y * 4 + x) * 4;
        ldata[o..o + 4].try_into().unwrap()
    };
    assert_eq!(lpx(1, 1), dst_l);
    let expected_layer = [
        mul_un8(0x22, 32).saturating_add(mul_un8(dst_l[0], 255 - 32)),
        mul_un8(0x77, 127).saturating_add(mul_un8(dst_l[1], 255 - 127)),
        mul_un8(0xee, 220).saturating_add(mul_un8(dst_l[2], 255 - 220)),
        160u8.saturating_add(mul_un8(dst_l[3], 255 - 160)),
    ];
    assert_eq!(lpx(2, 1), expected_layer);
}

#[test]
fn ephemeral_preview_overlay_causes_zero_divergence_when_dropped_or_overwritten() {
    let bg = [10, 20, 30, 255];
    let (mut with_preview, reset) = baseline(bg);
    let mut dropped = with_preview.clone();
    let before_stamp = with_preview.stamp();
    let layer = Handle {
        id: LAYER_ID_BASE,
        generation: 2,
    };
    let lsize = Size { w: 4, h: 4 };
    let lbase = [40, 80, 120, 255];
    let setup = frame(
        2,
        vec![
            Op::CreateLayer {
                layer,
                size: lsize,
                opaque: true,
            },
            Op::UpdateLayer {
                layer,
                rect: lsize.full(),
                data: lbase.repeat(lsize.pixels().unwrap()),
            },
            Op::SetScene(vec![LayerPlacement {
                layer,
                x: 6,
                y: 4,
                clip: vec![],
                opacity: 255,
            }]),
        ],
    );
    with_preview.apply(&setup).unwrap();
    dropped.apply(&setup).unwrap();
    let _ = with_preview.take_dirty_rects();
    let root_snapshot = with_preview.image().unwrap().1.to_vec();
    let layer_snapshot = with_preview.layer_data(layer).unwrap().to_vec();
    let stamp_before = with_preview.stamp();

    // Ephemeral preview targeting ROOT, live layer, stale layer handle, and OOB rect.
    let preview_frame = Frame {
        stamp: Stamp {
            epoch: 9,
            frame: 99,
        },
        base: 2,
        size: SIZE,
        ops: vec![
            Op::PreviewPatch {
                dst: ROOT,
                rect: Rect {
                    x: 0,
                    y: 0,
                    size: Size { w: 4, h: 4 },
                },
                sample_size: Size { w: 2, h: 2 },
                data: [200, 100, 50, 255].repeat(4),
            },
            Op::PreviewPatch {
                dst: layer,
                rect: Rect {
                    x: 0,
                    y: 0,
                    size: Size { w: 2, h: 2 },
                },
                sample_size: Size { w: 1, h: 1 },
                data: vec![11, 22, 33, 255],
            },
            // Missing/stale layer handle: must be silently skipped.
            Op::PreviewPatch {
                dst: Handle {
                    id: LAYER_ID_BASE + 5,
                    generation: 99,
                },
                rect: Rect {
                    x: 0,
                    y: 0,
                    size: Size { w: 2, h: 2 },
                },
                sample_size: Size { w: 1, h: 1 },
                data: vec![9, 9, 9, 255],
            },
            // Out-of-bounds ROOT preview (stale from pre-resize): silently skipped.
            Op::PreviewPatch {
                dst: ROOT,
                rect: Rect {
                    x: 20,
                    y: 0,
                    size: Size { w: 2, h: 2 },
                },
                sample_size: Size { w: 1, h: 1 },
                data: vec![7, 7, 7, 255],
            },
        ],
    };
    with_preview
        .apply_ephemeral_preview(&preview_frame)
        .unwrap();
    assert!(with_preview.has_preview_overlay());
    // Must NOT advance stamp or mutate canonical ROOT/layer buffers.
    assert_eq!(with_preview.stamp(), stamp_before);
    assert_ne!(before_stamp, stamp_before);
    assert_eq!(with_preview.image().unwrap().1, root_snapshot.as_slice());
    assert_eq!(
        with_preview.layer_data(layer).unwrap(),
        layer_snapshot.as_slice()
    );
    assert!(!with_preview.dirty_rects().is_empty());
    // Equality ignores ephemeral overlay!
    assert_eq!(with_preview, dropped);

    // Composited output DOES show both ROOT and layer preview pixels.
    let (_, comp) = with_preview.composited_bgra().unwrap();
    assert_eq!(px(comp, 0, 0), [200, 100, 50, 255]);
    assert_eq!(px(comp, 6, 4), [11, 22, 33, 255]);
    assert_eq!(px(comp, 8, 6), lbase);

    // Non-PreviewPatch op rejected.
    assert_eq!(
        with_preview.apply_ephemeral_preview(&frame(
            3,
            vec![Op::Fill {
                dst: ROOT,
                rect: Size { w: 2, h: 2 }.full(),
                rgb: 0,
            }],
        )),
        Err(Error::Unsupported)
    );

    // Reliable update partially overwriting ROOT preview clears overlapped area
    // while leaving untouched strip visible.
    let reliable = frame(
        3,
        vec![
            Op::Fill {
                dst: ROOT,
                rect: Rect {
                    x: 0,
                    y: 0,
                    size: Size { w: 2, h: 4 },
                },
                rgb: 0x00_44_55_66,
            },
            Op::UpdateLayer {
                layer,
                rect: Rect {
                    x: 0,
                    y: 0,
                    size: Size { w: 2, h: 2 },
                },
                data: [99, 88, 77, 255].repeat(4),
            },
        ],
    );
    with_preview.apply(&reliable).unwrap();
    dropped.apply(&reliable).unwrap();
    let (_, comp_after) = with_preview.composited_bgra().unwrap();
    assert_eq!(px(comp_after, 0, 0), [0x66, 0x55, 0x44, 255]);
    assert_eq!(px(comp_after, 2, 0), [200, 100, 50, 255]);
    assert_eq!(px(comp_after, 6, 4), [99, 88, 77, 255]);

    // Clearing preview overlay restores exact 0%-divergence match with dropped.
    with_preview.clear_preview_overlay();
    assert!(!with_preview.has_preview_overlay());
    assert_eq!(
        with_preview.composited_bgra().unwrap().1,
        dropped.composited_bgra().unwrap().1
    );

    // base == 0 reset clears ALL preview overlays.
    with_preview
        .apply_ephemeral_preview(&preview_frame)
        .unwrap();
    assert!(with_preview.has_preview_overlay());
    let mut r4 = reset;
    r4.stamp.frame = 4;
    with_preview.apply(&r4).unwrap();
    dropped.apply(&r4).unwrap();
    assert!(!with_preview.has_preview_overlay());
    assert_eq!(
        with_preview.composited_bgra().unwrap().1,
        dropped.composited_bgra().unwrap().1
    );
}

#[test]
fn future_preview_survives_an_older_reliable_draw_but_not_its_repair() {
    let (mut desktop, _) = baseline([0, 0, 0, 255]);
    let preview = frame(
        3,
        vec![Op::PreviewPatch {
            dst: ROOT,
            rect: SIZE.full(),
            sample_size: Size { w: 6, h: 5 },
            data: [3, 0, 0, 255].repeat(30),
        }],
    );
    let paint = |n| {
        frame(
            n,
            vec![Op::Fill {
                dst: ROOT,
                rect: SIZE.full(),
                rgb: n as u32,
            }],
        )
    };
    desktop.apply_ephemeral_preview(&preview).unwrap();
    assert_eq!(px(desktop.composited_bgra().unwrap().1, 0, 0)[0], 3);
    // Stream 1 was delayed. Its frame 2 is the source for the newer preview.
    desktop.apply(&paint(2)).unwrap();
    assert_eq!(px(desktop.composited_bgra().unwrap().1, 0, 0)[0], 3);
    desktop.apply(&frame(3, vec![])).unwrap();
    assert_eq!(px(desktop.composited_bgra().unwrap().1, 0, 0)[0], 3);
    desktop.apply(&paint(4)).unwrap();
    assert!(!desktop.has_preview_overlay());
    assert_eq!(px(desktop.composited_bgra().unwrap().1, 0, 0)[0], 4);
    // The old overlay must not undo convergence if it arrives after the repair.
    desktop.apply_ephemeral_preview(&preview).unwrap();
    assert!(!desktop.has_preview_overlay());
}
