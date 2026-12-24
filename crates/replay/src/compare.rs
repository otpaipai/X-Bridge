//! Matched ablations of the live wire codec. Timers exclude input cloning,
//! file I/O and the independent pixel oracle. Never drop a slow sample.
use super::*;
use xb_protocol::live::{decode_live, encode_live_with, idle};
use xb_raster::DeltaStats;

struct Trial {
    name: &'static str,
    client: Desktop,
    shadow: Option<Desktop>,
    indexed: bool,
}
fn ns(t: Instant) -> u64 {
    t.elapsed().as_nanos() as u64
}

impl Trial {
    fn new(name: &'static str, delta: bool, indexed: bool) -> Result<Self> {
        Ok(Self {
            name,
            client: Desktop::new(1)?,
            shadow: delta.then(|| Desktop::new(1)).transpose()?,
            indexed,
        })
    }

    fn measure(&mut self, mut f: Frame) -> Result<Value> {
        let previous = self.client.stamp();
        f.stamp.frame = previous.frame + 1;
        if f.base != 0 {
            f.base = previous.frame;
        }
        let (stats, filter_ns) = if let Some(shadow) = &mut self.shadow {
            let start = Instant::now();
            let stats = shadow.compact(&mut f)?;
            (stats, ns(start))
        } else {
            (DeltaStats::default(), 0)
        };
        let before = Instant::now();
        let packet = if f.ops.is_empty() {
            idle(previous)
        } else {
            encode_live_with(&f, self.indexed)?
        };
        let encode_ns = ns(before);
        let bytes = HEADER + packet.body.len();
        let (decode_ns, apply_ns) = if f.ops.is_empty() {
            ensure!(previous.frame > 0);
            (0, 0)
        } else {
            let before = Instant::now();
            let decoded = decode_live(&packet)?;
            let elapsed = ns(before);
            let before = Instant::now();
            self.client.apply(&decoded)?;
            let draw = ns(before);
            ensure!(decoded == f, "non-lossless codec result");
            (elapsed, draw)
        };
        Ok(
            json!({"strategy":self.name,"filter_ns":filter_ns,"encode_ns":encode_ns,
            "decode_ns":decode_ns,"apply_ns":apply_ns,"bytes":bytes,"idle":f.ops.is_empty(),
            "inspected":stats.inspected,"omitted":stats.omitted,"fragments":stats.fragments,
            "unchanged":stats.unchanged,"ops":f.ops.len()}),
        )
    }
}

pub(super) fn run(root: &Path, source: &str) -> Result<()> {
    ensure!(
        matches!(source, "flat" | "masks" | "raster" | "pixmaps" | "pixels"),
        "choose a live-compatible source"
    );
    let out = root.join(source);
    let frames: Vec<Value> = serde_json::from_reader(File::open(out.join("frames.json"))?)?;
    ensure!(!frames.is_empty());
    let mut results = vec![];
    for round in 0..=5 {
        let mut group = [
            Trial::new("lz4", false, false)?,
            Trial::new("delta", true, false)?,
            Trial::new("xeda", false, true)?,
            Trial::new("both", true, true)?,
        ];
        for (i, record) in frames.iter().enumerate() {
            let id = i + 1;
            let label = record["label"].as_str().context("label")?;
            let mut capture = xb_capture::parse(&fs::read(out.join(format!("{id:06}.cap")))?, 1)?;
            capture.validate_live(source == "pixmaps", source == "raster", source == "masks")?;
            ensure!(capture.frame.stamp.frame == id as u64);
            if source == "masks" {
                xb_capture::masks::patterns(&mut capture.frame)?;
            }
            let mut rows = vec![];
            group.rotate_left(1);
            if i == 0 {
                group.rotate_left(round % 4);
            }
            for variant in &mut group {
                let mut row = variant.measure(capture.frame.clone())?;
                row["frame"] = json!(id);
                row["round"] = json!(round);
                row["label"] = json!(label);
                row["read"] = json!(capture.read);
                rows.push(row);
            }
            let expected = fs::read(root.join("stock").join(format!("{id:06}.bgra")))?;
            for variant in &group {
                let image = variant.client.image().context("missing baseline")?.1;
                if image != expected {
                    let pos = image.iter().zip(&expected).position(|(a, b)| a != b);
                    bail!(
                        "image mismatch at {id} {label} {} byte {pos:?}",
                        variant.name
                    );
                }
                if let Some(replica) = &variant.shadow {
                    ensure!(
                        *replica == variant.client,
                        "resource mismatch at {id} {}",
                        variant.name
                    );
                }
            }
            if round > 0 {
                results.extend(rows);
            }
            std::hint::black_box(&group);
        }
    }
    fs::write(out.join("compare.json"), serde_json::to_vec(&results)?)?;
    println!(
        "{} {source}: {} frames, four paths, one warmup and five measured passes, exact",
        root.display(),
        frames.len()
    );
    Ok(())
}
