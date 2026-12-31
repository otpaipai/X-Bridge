//! Local, opt-in diagnostics for the live path. No identifiers from X11,
//! input contents, credentials, geometry or image data belong in this file.
use super::{cache::CacheStats, render::Update};
use anyhow::{Context, Result};
use std::{
    fmt::Write as _,
    fs::{File, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};
use xb_capture::{Capture, metrics::KEYS};
use xb_protocol::{
    Frame, MAX_MASKS, Op, ROOT, Stamp,
    live::{Compression, ShadowPrediction},
};
use xb_raster::DeltaStats;

const TRANSPORT_HEADER: &str = "event,attachment,epoch,frame,serial,mono_us,changed,reset,bytes,pending,pending_bytes,wait_us,applied,client_process_valid,client_process_us";

/// Shared validation rule for receiver processing latency reported in `Receipt`.
/// Excludes unapplied frames, missing timestamps, clock regressions, and
/// implausible stalls >= 5 s.
pub(super) fn valid_client_process_us(
    applied: bool,
    client_recv_us: u64,
    client_apply_us: u64,
) -> Option<u64> {
    if applied
        && client_recv_us != 0
        && let Some(elapsed_us) = client_apply_us.checked_sub(client_recv_us)
        && elapsed_us < 5_000_000
    {
        Some(elapsed_us)
    } else {
        None
    }
}

/// Monotonic timestamp in microseconds, sharing the clock domain of Xvfb
/// `XBD1` metrics (`publish_us`, `readback_end_us`) and `tests/eda_replay.c`.
pub(super) fn monotonic_us() -> u64 {
    let ts = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    let secs = u64::try_from(ts.tv_sec).unwrap_or(0);
    let nsecs = u64::try_from(ts.tv_nsec).unwrap_or(0);
    secs.saturating_mul(1_000_000).saturating_add(nsecs / 1_000)
}

fn transport_path(capture_path: &Path) -> std::path::PathBuf {
    let stem = capture_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("capture");
    let name = format!("{stem}-transport.csv");
    match capture_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(name),
        _ => std::path::PathBuf::from(name),
    }
}

#[derive(Default)]
pub(super) struct Costs {
    layer_read_bytes: usize,
    captures: u8,
    pub underlay_tested: usize,
    pub underlay_restored: usize,
    pub serialize_us: u64,
    pub compress_us: u64,
    pub raw_bytes: usize,
    pub lz4_blocks: u8,
    pub cache: CacheStats,
    pub repairs: usize,
    pub tier: Option<Compression>,
    pub rate: Option<u64>,
    pub shadow: ShadowPrediction,
}

impl Costs {
    /// Include rejected XBL1 payloads even when a second capture is needed.
    pub fn capture(&mut self, capture: &Capture) {
        self.captures += 1;
        if let Some(layers) = &capture.layers {
            self.layer_read_bytes += layers.patches.iter().map(|p| p.bgra.len()).sum::<usize>();
        }
    }
}

/// Window state at capture admission. Zeros for ordinary polls. Deferrals
/// count only pre-capture pressure, not pacing or a prepared large update.
#[derive(Clone, Copy, Default)]
pub(super) struct Flow {
    pub dragging: bool,
    pub credits: usize,
    pub limit: usize,
    pub pending: usize,
    pub bytes: usize,
    pub last_us: u64,
    pub min_us: u64,
    pub deferred: u8,
    pub wait_us: u64,
    pub phase_us: u64,
    pub congested: bool,
    pub applied: Application,
}

/// Last timed, applied FRAME observed before admission. This can be older
/// than the frame being logged, or repeated while several frames overlap.
#[derive(Default, Copy, Clone)]
pub(super) struct Application {
    pub frame: u64,
    pub elapsed_us: u64,
}

pub struct Log {
    file: Mutex<File>,
    transport: Mutex<File>,
    next: AtomicU64,
}

pub struct Observer {
    log: Arc<Log>,
    number: u64,
}

/// Cloneable sidecar writer sharing `capture.csv`'s attachment number.
/// `serial` uniquely identifies each FIFO pipeline slot (including `idle`
/// messages that reuse `frame`). `pending` and `pending_bytes` on `admit`
/// reflect queue state immediately after admission. Synchronous file writes
/// run outside the queue mutex but still inside the window task, so `written`
/// minus `admit` includes diagnostic I/O and is not pure network time.
#[derive(Clone)]
pub(super) struct Transport {
    log: Arc<Log>,
    number: u64,
}

impl Transport {
    fn write_row(&self, line: &str) -> Result<()> {
        self.log
            .transport
            .lock()
            .unwrap()
            .write_all(line.as_bytes())
            .context("write transport statistics")
    }

    #[allow(clippy::too_many_arguments)]
    pub fn admit(
        &self,
        stamp: Stamp,
        serial: u64,
        changed: bool,
        reset: bool,
        bytes: usize,
        pending: usize,
        pending_bytes: usize,
        wait_us: u64,
    ) -> Result<()> {
        let now = monotonic_us();
        let line = format!(
            "admit,{},{},{},{serial},{now},{},{},{bytes},{pending},{pending_bytes},{wait_us},0,0,0\n",
            self.number,
            stamp.epoch,
            stamp.frame,
            u8::from(changed),
            u8::from(reset),
        );
        self.write_row(&line)
    }

    pub fn written(&self, stamp: Stamp, serial: u64) -> Result<()> {
        let now = monotonic_us();
        let line = format!(
            "written,{},{},{},{serial},{now},0,0,0,0,0,0,0,0,0\n",
            self.number, stamp.epoch, stamp.frame,
        );
        self.write_row(&line)
    }

    pub fn ack(
        &self,
        stamp: Stamp,
        serial: u64,
        applied: bool,
        client_process_us: Option<u64>,
    ) -> Result<()> {
        let now = monotonic_us();
        let (valid, elapsed) = match client_process_us {
            Some(us) => (1u8, us),
            None => (0u8, 0),
        };
        let line = format!(
            "ack,{},{},{},{serial},{now},0,0,0,0,0,0,{},{valid},{elapsed}\n",
            self.number,
            stamp.epoch,
            stamp.frame,
            u8::from(applied),
        );
        self.write_row(&line)
    }
}

// Elapsed microseconds in a single blocking task. These are local service
// durations. The separate XBD1 timestamps come from the server's Xvfb.
pub struct Sample {
    line: String,
    done: Instant,
    encode_us: Option<u128>,
    applied: Application,
}

impl Log {
    pub fn create(path: &Path) -> Result<Arc<Self>> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .context("create capture statistics")?;
        write!(
            file,
            "attachment,epoch,slot,flags,dirty,read_bytes,examined,accepted,rejected,accepted_area,rejected_area,{},capture_us,credits,window_limit,pending,pending_bytes,receipt_us,min_receipt_us,deferred,admission_wait_us,move_groups,phase_shift_us,plan_us,searches,candidates,translated,predicted,merge_tried,merge_pairs,merge_saved,merge_bounded,merge_clipped,merge_conflict,merge_missing,merge_unchanged,encode_us,frame,updated,wire_bytes,copied,restored,patched,draw_ops,layer_patched",
            KEYS.join(",")
        )?;
        write!(
            file,
            ",layer_read_bytes,layer_copied,preview_ops,preview_pixels,preview_data_bytes,preview_packet_bytes,repair_ops,cache_lookups,cache_hits,cache_stores,cache_evictions,cache_saved_raw_bytes,compression_tier,frame_flags,estimated_Bps,applied_frame,client_process_us"
        )?;
        writeln!(
            file,
            ",serialize_image_us,outer_compress_us,cache_skip_size,cache_skip_uniform,cache_skip_budget,cache_reset_entries,cache_peak_bytes,captures,underlay_tested,underlay_restored,scenes,mask_defs,mask_draws,mask_history_draws,alpha_defs,alpha_glyphs,raw_frame_bytes,lz4_blocks,shadow_tier,shadow_candidate_tier,shadow_pred_lz4_us,shadow_pred_zstd1_us,shadow_pred_zstd4_us,shadow_pred_lz4_bytes,shadow_pred_zstd1_bytes,shadow_pred_zstd4_bytes,shadow_probe_bytes"
        )?;
        let sidecar = transport_path(path);
        let mut transport = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&sidecar)
            .with_context(|| format!("create transport statistics {}", sidecar.display()))?;
        writeln!(transport, "{TRANSPORT_HEADER}")?;
        Ok(Arc::new(Self {
            file: Mutex::new(file),
            transport: Mutex::new(transport),
            next: AtomicU64::new(1),
        }))
    }

    pub fn attach(self: &Arc<Self>) -> Observer {
        Observer {
            log: self.clone(),
            number: self.next.fetch_add(1, Ordering::Relaxed),
        }
    }
}

impl Observer {
    pub(super) fn transport(&self) -> Transport {
        Transport {
            log: self.log.clone(),
            number: self.number,
        }
    }
    pub fn sampled(&self, capture: &Capture, start: Instant, flow: Flow) -> Result<Sample> {
        let elapsed = start.elapsed();
        let c = capture.coverage;
        let stamp = capture.frame.stamp;
        let mut line = String::with_capacity(384);
        write!(
            line,
            "{},{},{},{},{},{},{},{},{},{},{}",
            self.number,
            stamp.epoch,
            stamp.frame,
            capture.flags,
            capture.dirty,
            capture.read,
            c.examined,
            c.accepted,
            c.rejected,
            c.accepted_area,
            c.rejected_area
        )?;
        for v in capture
            .metrics
            .as_ref()
            .context("missing Xvfb diagnostics")?
        {
            write!(line, ",{v}")?;
        }
        write!(
            line,
            ",{},{},{},{},{},{},{},{},{},{},{}",
            elapsed.as_micros(),
            flow.credits,
            flow.limit,
            flow.pending,
            flow.bytes,
            flow.last_us,
            flow.min_us,
            flow.deferred,
            flow.wait_us,
            capture.move_groups,
            flow.phase_us
        )?;
        Ok(Sample {
            line,
            applied: flow.applied,
            encode_us: None,
            done: Instant::now(),
        })
    }

    pub fn finish(
        &self,
        mut sample: Sample,
        frame: Option<&Frame>,
        update: &Update,
        costs: &Costs,
    ) -> Result<()> {
        let encode_us = sample
            .encode_us
            .unwrap_or_else(|| sample.done.elapsed().as_micros());
        let (mut copied, mut restored, mut patched, mut draw_ops) = (0, 0, 0, 0);
        let mut layer_patched = 0;
        let mut layer_copied = 0;
        let (mut previews, mut preview_pixels, mut preview_data) = (0, 0, 0);
        let (mut scenes, mut mask_defs, mut masks, mut history, mut alpha_defs, mut glyphs) =
            (0, 0, 0, 0, 0, 0);
        if let Some(frame) = frame {
            for op in &frame.ops {
                match op {
                    Op::Copy {
                        src,
                        dst: ROOT,
                        rects,
                    } => {
                        let area = if *src == ROOT {
                            &mut copied
                        } else {
                            &mut restored
                        };
                        for blit in rects {
                            *area += blit.to.size.pixels()?;
                        }
                    }
                    Op::CopyLayer { blit, .. } => {
                        let pixels = blit.to.size.pixels()?;
                        layer_copied += pixels;
                        copied += pixels;
                    }
                    Op::PreviewPatch { rect, data, .. } => {
                        previews += 1;
                        preview_pixels += rect.size.pixels()?;
                        preview_data += data.len();
                    }
                    Op::UpdateLayer { rect, .. } => {
                        let pixels = rect.size.pixels()?;
                        layer_patched += pixels;
                        patched += pixels;
                    }
                    Op::Scroll(patch) => {
                        copied += patch.inherited();
                        patched += patch.rect().size.pixels()? - patch.inherited();
                    }
                    Op::Patch {
                        dst: ROOT, rect, ..
                    } => patched += rect.size.pixels()?,
                    Op::SetScene(_) => scenes += 1,
                    Op::DefineMask(_) => mask_defs += 1,
                    Op::Mask {
                        dst: ROOT, index, ..
                    } => {
                        masks += 1;
                        history += usize::from(*index as usize >= MAX_MASKS);
                        draw_ops += 1;
                    }
                    Op::DefineAlphaGlyph(_) => alpha_defs += 1,
                    Op::GlyphRun { glyphs: run, .. } => glyphs += run.len(),
                    Op::Fill { dst: ROOT, .. }
                    | Op::Logic { dst: ROOT, .. }
                    | Op::Line { dst: ROOT, .. } => draw_ops += 1,
                    _ => (),
                }
            }
        }
        let updated = u8::from(frame.is_some());
        let number = update.image.stamp.frame;
        let bytes = update.bytes();
        write!(
            sample.line,
            ",{encode_us},{number},{updated},{bytes},{copied},{restored},{patched},{draw_ops},{layer_patched}"
        )?;
        // This counts planned XBR3 bytes. An independent preview may still
        // be cancelled before or during transport.
        let separate = update.preview.as_ref().map_or(0, Update::packet_wire_bytes);
        let tier_code = |t: Option<Compression>| match t {
            None => 0u8,
            Some(Compression::Lz4) => 1,
            Some(Compression::Zstd1) => 2,
            Some(Compression::Zstd4) => 3,
        };
        let tier = tier_code(costs.tier);
        let shadow_tier = tier_code(costs.shadow.recommended);
        let shadow_cand = tier_code(costs.shadow.candidate);
        let cache = costs.cache;
        write!(
            sample.line,
            ",{},{layer_copied},{previews},{preview_pixels},{preview_data},{separate},{},{},{},{},{},{},{tier},{},{},{},{}",
            costs.layer_read_bytes,
            costs.repairs,
            cache.lookups,
            cache.hits,
            cache.stores,
            cache.evictions,
            cache.saved_bytes,
            // Flags are a union over the same logical sample as the
            // peak block count. The final marker can itself be raw.
            update
                .slices
                .iter()
                .chain(update.preview.iter())
                .fold(update.image.flags, |flags, packet| flags | packet.flags),
            costs.rate.unwrap_or(0),
            sample.applied.frame,
            sample.applied.elapsed_us
        )?;
        writeln!(
            sample.line,
            ",{},{},{},{},{},{},{},{},{},{},{scenes},{mask_defs},{masks},{history},{alpha_defs},{glyphs},{},{},{shadow_tier},{shadow_cand},{},{},{},{},{},{},{}",
            costs.serialize_us,
            costs.compress_us,
            cache.skipped_size,
            cache.skipped_uniform,
            cache.skipped_budget,
            cache.reset_entries,
            cache.peak_bytes,
            costs.captures,
            costs.underlay_tested,
            costs.underlay_restored,
            costs.raw_bytes,
            costs.lz4_blocks,
            costs.shadow.pred_lz4_us,
            costs.shadow.pred_zstd1_us,
            costs.shadow.pred_zstd4_us,
            costs.shadow.pred_lz4_bytes,
            costs.shadow.pred_zstd1_bytes,
            costs.shadow.pred_zstd4_bytes,
            costs.shadow.probe_bytes,
        )?;
        self.log
            .file
            .lock()
            .unwrap()
            .write_all(sample.line.as_bytes())?;
        Ok(())
    }
}

impl Sample {
    pub fn planned(&mut self, delta: DeltaStats, moves: super::moves::Stats) -> Result<()> {
        write!(
            self.line,
            ",{},{},{},{},{},{},{},{},{},{},{},{},{}",
            self.done.elapsed().as_micros(),
            delta.searches,
            delta.candidates,
            delta.translated,
            delta.predicted,
            moves.tried,
            moves.merged,
            moves.saved,
            moves.bounded,
            moves.clipped,
            moves.conflict,
            moves.missing,
            moves.unchanged
        )?;
        self.encode_us = None;
        self.done = Instant::now();
        Ok(())
    }

    pub fn mark_encoded(&mut self) {
        self.encode_us = Some(self.done.elapsed().as_micros());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_sidecar_writes_aligned_columns_and_reports_errors() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "xb-stats-test-{}-{}",
            std::process::id(),
            monotonic_us()
        ));
        std::fs::create_dir_all(&dir)?;
        let cap_path = dir.join("capture.csv");
        let sidecar_path = dir.join("capture-transport.csv");
        let log = Log::create(&cap_path)?;
        let obs = log.attach();
        let tr = obs.transport();
        let stamp = Stamp { epoch: 7, frame: 3 };
        tr.admit(stamp, 11, true, false, 1234, 2, 2048, 55)?;
        tr.written(stamp, 11)?;
        tr.ack(stamp, 11, true, valid_client_process_us(true, 100, 520))?;
        drop(tr);
        drop(obs);
        drop(log);

        assert_eq!(valid_client_process_us(false, 100, 520), None);
        assert_eq!(valid_client_process_us(true, 0, 520), None);
        assert_eq!(valid_client_process_us(true, 520, 100), None);
        assert_eq!(valid_client_process_us(true, 100, 5_000_100), None);
        assert_eq!(valid_client_process_us(true, 100, 520), Some(420));

        let text = std::fs::read_to_string(&sidecar_path)?;
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], TRANSPORT_HEADER);
        let cols = lines[0].split(',').count();
        assert_eq!(cols, 15);
        for (idx, row) in lines[1..].iter().enumerate() {
            assert_eq!(
                row.split(',').count(),
                cols,
                "row {idx} column count mismatch: {row}"
            );
        }
        assert!(lines[1].starts_with("admit,1,7,3,11,"));
        assert!(lines[1].ends_with(",1,0,1234,2,2048,55,0,0,0"));
        assert!(lines[2].starts_with("written,1,7,3,11,"));
        assert!(lines[3].starts_with("ack,1,7,3,11,"));
        assert!(lines[3].ends_with(",1,1,420"));

        // Verify write_all failures propagate as Err instead of being swallowed.
        let ro_file = File::open(&sidecar_path)?;
        let ro_log = Arc::new(Log {
            file: Mutex::new(File::open(&cap_path)?),
            transport: Mutex::new(ro_file),
            next: AtomicU64::new(1),
        });
        let ro_tr = ro_log.attach().transport();
        assert!(ro_tr.written(stamp, 12).is_err());

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
