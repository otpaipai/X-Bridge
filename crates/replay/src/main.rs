//! Offline verifier. Oracle images are opened only *after* replay.
#![forbid(unsafe_code)]
mod compare;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::Instant;
use xb_capture::{BUSY, FORCED, OVERFLOW, RESET};
use xb_protocol::*;
use xb_raster::Desktop;

fn roundtrip(packet: &Packet) -> Result<(Packet, Vec<u8>)> {
    let mut data = Vec::new();
    packet.write(&mut data)?;
    let mut cursor = data.as_slice();
    let decoded = Packet::read(&mut cursor, MAX_BODY)?;
    ensure!(cursor.is_empty());
    Ok((decoded, data))
}

fn audit(
    f: &Frame,
    history: &MaskHistory,
    before: &[u8],
    now: &[u8],
    expected: &[u8],
) -> Result<Value> {
    ensure!(now.len() == expected.len(), "oracle length mismatch");
    let width = f.size.w as usize;
    let mut mask = vec![false; f.size.pixels()?];
    let mut mark = |r: Rect| {
        for y in 0..r.size.h {
            let a = (r.y as usize + y as usize) * width + r.x as usize;
            mask[a..a + r.size.w as usize].fill(true);
        }
    };
    let mut masks = Vec::new();
    for op in &f.ops {
        match op {
            Op::DefineMask(bitmap) => masks.push(bitmap),
            Op::Mask {
                dst: ROOT,
                rect,
                index,
                bg,
                ..
            } => {
                if bg.is_some() {
                    mark(*rect);
                } else {
                    let glyph = history
                        .resolve(&masks, *index)
                        .context("missing audit mask")?;
                    for dy in 0..rect.size.h {
                        let bits = glyph.rows[dy as usize % glyph.rows.len()];
                        for dx in 0..rect.size.w {
                            if bits & (1 << (dx % glyph.width)) != 0 {
                                mark(Rect {
                                    x: rect.x + dx as i32,
                                    y: rect.y + dy as i32,
                                    size: Size { w: 1, h: 1 },
                                });
                            }
                        }
                    }
                }
            }
            Op::Scroll(patch) => mark(patch.rect()),
            Op::Patch {
                dst: ROOT, rect, ..
            }
            | Op::Fill {
                dst: ROOT, rect, ..
            }
            | Op::Logic {
                dst: ROOT, rect, ..
            } => mark(*rect),
            Op::Line {
                dst: ROOT, segment, ..
            } => {
                for (x, y) in segment.points(f.size)? {
                    mark(Rect {
                        x,
                        y,
                        size: Size { w: 1, h: 1 },
                    });
                }
            }
            Op::Copy {
                dst: ROOT, rects, ..
            } => {
                for b in rects {
                    mark(b.to);
                }
            }
            _ => {}
        }
    }
    let mut changed = 0;
    let mut missed = 0;
    let mut diff = 0;
    let mut first = None;
    for (i, (a, b)) in now
        .as_chunks::<4>()
        .0
        .iter()
        .zip(expected.as_chunks::<4>().0.iter())
        .enumerate()
    {
        if before.get(i * 4..i * 4 + 4) != Some(b) {
            changed += 1;
            if !mask[i] {
                missed += 1;
            }
        }
        if a != b {
            diff += 1;
            if first.is_none() {
                first = Some(json!({"x": i%width, "y": i/width, "actual": a, "expected": b}));
            }
        }
    }
    Ok(json!({"changed": changed, "uncovered": missed, "different": diff, "first": first}))
}

fn inject(f: &mut Frame, label: &str) -> Result<Option<Error>> {
    if !matches!(label, "missing" | "stale") {
        return Ok(None);
    }
    ensure!(
        matches!(f.ops.first(), Some(Op::Fill { .. })),
        "missing valid prefix"
    );
    let Some(Op::Copy { src, .. }) = f.ops.last_mut() else {
        bail!("missing copy")
    };
    Ok(Some(if label == "missing" {
        src.id = 0xff00;
        Error::Missing
    } else {
        src.generation += 1;
        Error::Generation
    }))
}

fn save_failure(out: &Path, chain: &[Vec<u8>], row: &Value) -> Result<()> {
    use std::io::Write;
    let mut repro = File::create(out.join("repro.xbr"))?;
    for p in chain {
        repro.write_all(p)?;
    }
    fs::write(out.join("failure.json"), serde_json::to_vec_pretty(row)?)?;
    Ok(())
}

fn run(base: &Path, mode: &str, faults: bool) -> Result<()> {
    let out = base.join(mode);
    let manifest: Vec<Value> = serde_json::from_reader(File::open(out.join("frames.json"))?)?;
    ensure!(!manifest.is_empty());
    let mut sender = Sender::new(1)?;
    let layers = matches!(mode, "layers" | "unified");
    let pixmaps = matches!(mode, "pixmaps" | "unified");
    let raster = matches!(mode, "raster" | "unified");
    let masks = matches!(mode, "masks" | "unified");
    let mut history = MaskHistory::default();
    let mut layer = xb_capture::layers::Underlay::default();
    let mut desktop = Desktop::new(1)?;
    let mut chain = vec![];
    let mut before = vec![];
    let mut results = vec![];
    let mut rejected = 0;
    let mut lost = 0;
    let mut committed = 0;
    for (idx, record) in manifest.iter().enumerate() {
        let id = idx as u64 + 1;
        let label = record["label"].as_str().context("missing label")?;
        ensure!(record["frame"].as_u64() == Some(id));
        if record["lost"] == true {
            ensure!(faults && id == 8 && label == "busy");
            results.push(json!({"frame":id, "label":label, "lost":true}));
            lost += 1;
            continue;
        }
        let path = out.join(format!("{id:06}.cap"));
        let mut cap =
            xb_capture::parse(&fs::read(&path)?, 1).with_context(|| path.display().to_string())?;
        ensure!(cap.frame.stamp.frame == id);
        if layers || pixmaps || raster || masks || mode == "flat" {
            cap.validate_live(pixmaps, raster, masks)?;
            if masks {
                xb_capture::masks::patterns(&mut cap.frame)?;
            }
        }
        let mut f = cap.frame;
        let usage = if layers {
            Some(layer.plan(&mut f, cap.scene)?)
        } else {
            None
        };
        let reused = if masks {
            xb_capture::masks::reuse(&mut f, &history)?
        } else {
            0
        };
        if faults {
            let required = match id {
                1 => RESET,
                3 | 5 => RESET | FORCED,
                6 => RESET | OVERFLOW,
                9 => RESET | BUSY,
                _ => 0,
            };
            ensure!(required == cap.flags, "unexpected flags at {id}");
        } else if label == "work-overflow" || (label == "allocation-overflow" && mode == "probe") {
            ensure!(
                cap.flags == RESET | OVERFLOW && f.base == 0,
                "expected a budget reset at {id}"
            );
        } else {
            ensure!(
                id == 1
                    || cap.flags & RESET == 0
                    || (label == "reset-pixmaps" && cap.flags & FORCED != 0),
                "unexpected reset at {id}"
            );
        }
        let expected_error = if faults { inject(&mut f, label)? } else { None };
        sender.submit(&f)?;
        let encoded = encode_frame(&f)?;
        let (received, bytes) = roundtrip(&encoded)?;
        if f.base == 0 {
            chain.clear();
        }
        let wire = bytes.len();
        chain.push(bytes);
        let decoded = decode_frame(&received)?;
        ensure!(f == decoded);
        let backup = expected_error.map(|_| desktop.clone());
        let begin = Instant::now();
        let result = desktop.apply(&decoded);
        let replay_ns = begin.elapsed().as_nanos() as u64;
        let mut row = json!({"frame":id, "label":label, "ops": f.ops.len(), "wire":wire,
                            "replay_ns":replay_ns, "read":cap.read, "dirty":cap.dirty,
                            "flags":cap.flags, "move":cap.moved});
        if let Some(stats) = usage {
            row["layers"] = json!({"tested":stats.tested,"stored":stats.stored,"restored":stats.restored,
                "moves":stats.moved,"resizes":stats.resized,"reparent":stats.reparented,"stack":stats.restacked});
        }
        if masks {
            let count =
                |predicate: fn(&Op) -> bool| f.ops.iter().filter(|op| predicate(op)).count();
            row["definitions"] = json!(count(|op| matches!(op, Op::DefineMask(_))));
            row["reused"] = json!(reused);
            row["cached_paints"] = json!(count(
                |op| matches!(op, Op::Mask { index, .. } if *index >= MAX_MASKS as u32)
            ));
            row["glyphs"] = json!(count(|op| matches!(op, Op::Mask { bg: None, .. })));
            row["patterns"] = json!(count(|op| matches!(op, Op::Mask { bg: Some(_), .. })));
        }
        if let Some(mut prior) = backup {
            ensure!(
                result.err() == expected_error,
                "fault was not detected: {label}"
            );
            prior.invalidate();
            ensure!(prior == desktop, "partial or unexpected commit at {id}");
            row["rejected"] = json!(label);
            rejected += 1;
        } else {
            if result != Ok(f.stamp) {
                row["error"] = json!(format!("{result:?}"));
                save_failure(&out, &chain, &row)?;
                bail!("unexpected rejection {row}");
            }
            let expected = fs::read(base.join("stock").join(format!("{id:06}.bgra")))?;
            let (_, image) = desktop.image().context("no visible buffer")?;
            let check = audit(&f, &history, &before, image, &expected)?;
            row["pixels"] = check;
            if row["pixels"]["different"] != 0 || row["pixels"]["uncovered"] != 0 {
                save_failure(&out, &chain, &row)?;
                bail!(
                    "pixel check failed at {row}, replay {}/repro.xbr",
                    out.display()
                );
            }
            if masks {
                xb_capture::masks::commit(&mut history, &f)?;
                ensure!(
                    &history == desktop.mask_history(),
                    "mask history mismatch at {id}"
                );
            }
            before = expected;
            committed += 1;
        }
        let (packet, _) = roundtrip(&applied(f.stamp, result.is_ok()))?;
        let (stamp, ok) = parse_applied(&packet)?;
        sender.acknowledge(stamp, ok)?;
        ensure!(sender.acknowledge(stamp, ok) == Err(Error::Ack));
        ensure!(sender.base() == if ok { id } else { 0 });
        println!("{row}");
        results.push(row);
    }
    ensure!(!desktop.needs_reset());
    if faults {
        ensure!(rejected == 2 && lost == 1 && committed == 6);
    }
    fs::write(
        out.join("replay.json"),
        serde_json::to_vec_pretty(&results)?,
    )?;
    eprintln!(
        "{mode}: {committed} verified, {rejected} rejected, {lost} lost, 0 changed pixels missed"
    );
    Ok(())
}

fn repro(path: &Path) -> Result<()> {
    let mut file = BufReader::new(File::open(path)?);
    let mut desktop = None;
    let mut n = 0;
    while !std::io::BufRead::fill_buf(&mut file)?.is_empty() {
        let p = Packet::read(&mut file, MAX_BODY)?;
        let f = decode_frame(&p)?;
        let d = desktop.get_or_insert(Desktop::new(f.stamp.epoch)?);
        d.apply(&f)?;
        n += 1;
    }
    let d = desktop.context("empty recording")?;
    let (_, data) = d.image().context("no visible buffer")?;
    fs::write(path.with_extension("bgra"), data)?;
    eprintln!("{n} frames replayed, last {:?}", d.stamp());
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [file] if file.ends_with(".xbr") => repro(Path::new(file)),
        [cmd, dir, source] if cmd == "compare" => compare::run(Path::new(dir), source),
        [dir, mode]
            if matches!(
                mode.as_str(),
                "probe"
                    | "pixels"
                    | "faults"
                    | "split"
                    | "layers"
                    | "pixmaps"
                    | "raster"
                    | "masks"
                    | "unified"
                    | "flat"
            ) =>
        {
            let faults = mode == "faults";
            run(
                &PathBuf::from(dir),
                if faults { "probe" } else { mode },
                faults,
            )
        }
        _ => bail!(
            "usage: xb-replay <case-dir> probe|pixels|split|flat|layers|pixmaps|raster|masks|unified|faults OR xb-replay compare <case-dir> <mode> OR xb-replay repro.xbr"
        ),
    }
}
