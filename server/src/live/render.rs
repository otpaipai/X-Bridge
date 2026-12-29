//! One producer per live attachment. The next frame is derived from the
//! previous *ordered* update. An invalidation forces a fresh slot baseline
//! and discards the speculative caches before sending another dependency.
use super::{cache::ResidualCache, moves, stats};
use crate::{
    display::Wake,
    sessions::{Lease, MirrorHub, SampledCapture},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    any::Any,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};
use xb_capture::{Capture, layers::Underlay, masks};
use xb_protocol::{
    Frame, HEADER, MaskHistory, Packet, Stamp,
    live::{
        AssistNotice, Compression, CursorShape, Input, LiveCodecScratch, RateEstimator,
        encode_live_with_scratch, idle,
    },
};
use xb_raster::{DeltaStats, Desktop};
use xb_transport::Writer;

struct LeaseRef {
    allows_input: bool,
    hub: Arc<MirrorHub>,
    shadow_id: Option<u64>,
}

impl LeaseRef {
    #[allow(clippy::too_many_arguments)]
    fn sample(
        &self,
        device: &mut crate::display::Display,
        previous: Stamp,
        resized: bool,
        events: &[Input],
        arm: bool,
        last_mirror_gen: u64,
        last_viewer_size: Option<xb_protocol::Size>,
        force_mirror_reset: bool,
    ) -> Result<SampledCapture> {
        self.hub.sample(
            device,
            self.allows_input,
            previous,
            resized,
            events,
            arm,
            last_mirror_gen,
            last_viewer_size,
            force_mirror_reset,
        )
    }
}

pub(super) struct Update {
    pub image: Packet,
    pub cursor: Option<Packet>,
    pub assist: Option<Packet>,
    pub reset: bool,
    pub move_groups: usize,
    pub motion: bool,
}

impl Update {
    pub fn idle(previous: Stamp) -> Self {
        Self {
            image: idle(previous),
            cursor: None,
            assist: None,
            reset: false,
            move_groups: 0,
            motion: false,
        }
    }

    pub fn bytes(&self) -> usize {
        HEADER
            + self.image.body.len()
            + self.cursor.as_ref().map_or(0, |p| HEADER + p.body.len())
            + self.assist.as_ref().map_or(0, |p| HEADER + p.body.len())
    }

    pub async fn send(&self, writer: &Writer) -> Result<()> {
        if let Some(assist) = &self.assist {
            writer.send(assist).await?;
        }
        if let Some(cursor) = &self.cursor {
            writer.send(cursor).await?;
        }
        writer.send(&self.image).await
    }
}

pub(super) enum Sample {
    Poll(oneshot::Sender<()>),
    Window { arm: bool, flow: stats::Flow },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompressionMode {
    #[default]
    Lz4,
    Zstd1,
    Zstd4,
    Auto,
}

impl std::str::FromStr for CompressionMode {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim() {
            "lz4" => Ok(Self::Lz4),
            "zstd1" => Ok(Self::Zstd1),
            "zstd4" => Ok(Self::Zstd4),
            "auto" => Ok(Self::Auto),
            other => Err(format!(
                "expected 'lz4', 'zstd1', 'zstd4', or 'auto', got '{other}'"
            )),
        }
    }
}

#[derive(Clone)]
pub struct RenderOptions {
    delta: bool,
    scroll: bool,
    xeda: bool,
    image_cache: bool,
    compression: CompressionMode,
    pub(super) adaptive_window: bool,
    merge_moves: bool,
    stats: Option<Arc<stats::Log>>,
}

impl RenderOptions {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        delta: bool,
        scroll: bool,
        xeda: bool,
        image_cache: bool,
        compression: CompressionMode,
        adaptive_window: bool,
        merge_moves: bool,
        stats: Option<&Path>,
    ) -> Result<Self> {
        Ok(Self {
            delta: delta || scroll,
            scroll,
            xeda,
            image_cache,
            compression,
            adaptive_window,
            merge_moves,
            stats: stats.map(stats::Log::create).transpose()?,
        })
    }
}

const WORKER_QUEUE_CAP: usize = 1;

enum JobStatus {
    Continue,
    StopAfterPanic,
}

type WorkerJob<S> = Box<dyn FnOnce(&mut S, &AtomicBool) -> JobStatus + Send + 'static>;

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

/// Dedicated persistent OS thread owning per-attachment state.
/// Requests are serialized through a bounded channel, panics are caught and
/// returned as errors before stopping the thread, and dropping the handle
/// always signals stop, closes the channel, and joins cleanly.
pub(super) struct RenderWorker<S> {
    tx: Option<mpsc::Sender<WorkerJob<S>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl<S: Send + 'static> RenderWorker<S> {
    pub(super) fn spawn(name: String, mut state: S) -> Result<Self> {
        let (tx, mut rx) = mpsc::channel::<WorkerJob<S>>(WORKER_QUEUE_CAP);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name(name)
            .spawn(move || {
                while let Some(job) = rx.blocking_recv() {
                    if stop_thread.load(Ordering::Acquire) {
                        break;
                    }
                    if matches!(job(&mut state, &stop_thread), JobStatus::StopAfterPanic) {
                        break;
                    }
                }
            })
            .context("spawn render worker")?;
        Ok(Self {
            tx: Some(tx),
            stop,
            thread: Some(thread),
        })
    }

    pub(super) async fn execute<R, F>(&self, f: F) -> Result<R>
    where
        R: Send + 'static,
        F: FnOnce(&mut S, &AtomicBool) -> Result<R> + Send + 'static,
    {
        let tx = self.tx.as_ref().context("render worker stopped")?;
        let (reply_tx, reply_rx) = oneshot::channel();
        let job: WorkerJob<S> = Box::new(move |state, stop| {
            if stop.load(Ordering::Acquire) || reply_tx.is_closed() {
                return JobStatus::Continue;
            }
            match catch_unwind(AssertUnwindSafe(|| f(state, stop))) {
                Ok(result) => {
                    let _ = reply_tx.send(result);
                    JobStatus::Continue
                }
                Err(payload) => {
                    let _ = reply_tx.send(Err(anyhow::anyhow!(
                        "render worker panicked: {}",
                        panic_message(&*payload)
                    )));
                    JobStatus::StopAfterPanic
                }
            }
        });
        tx.send(job)
            .await
            .map_err(|_| anyhow::anyhow!("render worker exited"))?;
        reply_rx
            .await
            .map_err(|_| anyhow::anyhow!("render worker exited"))?
    }
}

impl<S> Drop for RenderWorker<S> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        drop(self.tx.take());
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

struct RenderReply {
    update: Update,
    wake_update: Option<Option<Wake>>,
    last_size: Option<xb_protocol::Size>,
}

struct RenderCore {
    stats: Option<stats::Observer>,
    last_cursor: Option<CursorShape>,
    last_assist: AssistNotice,
    last_mirror_gen: u64,
    last_size: Option<xb_protocol::Size>,
    masks: Option<MaskHistory>,
    sequence: u64,
    audit: Desktop,
    shadow: Option<Desktop>,
    scroll: bool,
    layer: Option<Underlay>,
    image_cache: Option<ResidualCache>,
    merge_moves: bool,
    xeda: bool,
    compression: CompressionMode,
    codec_scratch: LiveCodecScratch,
    rate: Option<Arc<Mutex<RateEstimator>>>,
}

pub(super) struct Renderer {
    pub wake: Option<Wake>,
    has_stats: bool,
    last_size: Option<xb_protocol::Size>,
    rate: Option<Arc<Mutex<RateEstimator>>>,
    worker: RenderWorker<RenderCore>,
}

impl Renderer {
    pub fn new(epoch: u64, options: &RenderOptions) -> Result<Self> {
        let rate = Some(Arc::new(Mutex::new(RateEstimator::default())));
        let has_stats = options.stats.is_some();
        let core = RenderCore::new(epoch, options, rate.clone())?;
        let worker = RenderWorker::spawn(format!("xb-render-{epoch}"), core)?;
        Ok(Self {
            wake: None,
            has_stats,
            last_size: None,
            rate,
            worker,
        })
    }

    pub(super) fn rate_tracker(&self) -> Option<Arc<Mutex<RateEstimator>>> {
        self.rate.clone()
    }

    pub(super) fn observe_rate(&self, write_bytes: usize, elapsed: Duration) {
        if let Some(tracker) = &self.rate
            && let Ok(mut r) = tracker.lock()
        {
            r.observe(
                write_bytes,
                elapsed.as_micros().min(u128::from(u64::MAX)) as u64,
            );
        }
    }

    pub(super) fn has_stats(&self) -> bool {
        self.has_stats
    }

    pub(super) fn last_size(&self) -> Option<xb_protocol::Size> {
        self.last_size
    }

    pub async fn prepare(
        mut self,
        lease: &Lease,
        previous: Stamp,
        resized: bool,
        events: Vec<Input>,
        sample: Sample,
    ) -> Result<(Self, Update)> {
        let display = lease.display.clone().context("no live display")?;
        let active = lease.active.clone();
        let lease_for_sample = LeaseRef {
            allows_input: lease.allows_input(),
            hub: lease.hub.clone(),
            shadow_id: lease.shadow_id(),
        };
        let reply = self
            .worker
            .execute(move |core, stop| {
                core.prepare_frame(
                    display,
                    active,
                    lease_for_sample,
                    previous,
                    resized,
                    events,
                    sample,
                    stop,
                )
            })
            .await?;
        if let Some(wake) = reply.wake_update {
            self.wake = wake;
        }
        self.last_size = reply.last_size;
        Ok((self, reply.update))
    }
}

impl RenderCore {
    fn new(
        epoch: u64,
        options: &RenderOptions,
        rate: Option<Arc<Mutex<RateEstimator>>>,
    ) -> Result<Self> {
        Ok(Self {
            stats: options.stats.as_ref().map(stats::Log::attach),
            last_cursor: None,
            last_assist: AssistNotice::default(),
            last_mirror_gen: 0,
            last_size: None,
            masks: None,
            sequence: 0,
            audit: Desktop::new(epoch)?,
            shadow: options.delta.then(|| Desktop::new(epoch)).transpose()?,
            layer: None,
            image_cache: options.image_cache.then(ResidualCache::new),
            merge_moves: options.merge_moves,
            scroll: options.scroll,
            xeda: options.xeda,
            compression: options.compression,
            codec_scratch: LiveCodecScratch::new(),
            rate,
        })
    }

    fn active_compression(&self) -> Compression {
        match self.compression {
            CompressionMode::Lz4 => Compression::Lz4,
            CompressionMode::Zstd1 => Compression::Zstd1,
            CompressionMode::Zstd4 => Compression::Zstd4,
            CompressionMode::Auto => self
                .rate
                .as_ref()
                .and_then(|t| t.lock().ok().map(|r| r.select()))
                .unwrap_or(Compression::Lz4),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_frame(
        &mut self,
        display: crate::sessions::SharedDisplay,
        active: tokio::sync::watch::Receiver<bool>,
        lease_for_sample: LeaseRef,
        previous: Stamp,
        resized: bool,
        events: Vec<Input>,
        sample: Sample,
        stop: &AtomicBool,
    ) -> Result<RenderReply> {
        let started = self.stats.as_ref().map(|_| Instant::now());
        let need_shadow_init = lease_for_sample.hub.total_viewers() > 1 && self.shadow.is_none();
        if need_shadow_init {
            self.shadow = Some(Desktop::new(previous.epoch)?);
        }
        let mut wake_update = None;
        let (mut capture, reference, cursor, current_assist) = {
            let mut device = display.lock().unwrap();
            // A disconnected reader can cancel this request while the
            // worker is still waiting for the display lock.
            ensure!(*active.borrow(), "retired capture");
            ensure!(!stop.load(Ordering::Acquire), "render worker stopped");
            let reset = previous.frame == 0;
            if reset {
                wake_update = Some(device.wake());
                self.masks = device.masks_enabled().then(MaskHistory::default);
            }
            let arm = matches!(sample, Sample::Window { arm: true, .. });
            let sampled = lease_for_sample.sample(
                &mut device,
                previous,
                resized,
                &events,
                arm,
                self.last_mirror_gen,
                self.last_size,
                need_shadow_init,
            )?;
            if sampled.from_mirror {
                self.last_mirror_gen = sampled.mirror_gen;
            } else {
                self.last_mirror_gen = 0;
            }
            let assist = lease_for_sample.hub.assist_for(lease_for_sample.shadow_id);
            (sampled.capture, sampled.reference, sampled.cursor, assist)
        };
        ensure!(!stop.load(Ordering::Acquire), "render worker stopped");
        let size_changed = self
            .last_size
            .is_some_and(|prev_sz| !capture.frame.ops.is_empty() && prev_sz != capture.frame.size);
        if !capture.frame.ops.is_empty() {
            self.last_size = Some(capture.frame.size);
        }
        let move_groups = capture.move_groups;
        let cursor = self.cursor_packet(cursor, previous)?;
        let assist = self.assist_packet(current_assist, previous)?;
        let mut measurement = self
            .stats
            .as_ref()
            .zip(started)
            .map(|(log, start)| {
                let flow = match sample {
                    Sample::Window { flow, .. } => flow,
                    Sample::Poll(_) => stats::Flow::default(),
                };
                log.sampled(&capture, start, flow)
            })
            .transpose()?;
        let moves = if self.merge_moves && move_groups >= 2 && capture.frame.base != 0 {
            moves::compact(&mut capture.frame)
        } else {
            moves::Stats::default()
        };
        let (planned, delta) = self.plan(capture, reference, previous, resized || size_changed)?;
        if let Some(s) = &mut measurement {
            s.planned(delta, moves)?;
        }
        ensure!(!stop.load(Ordering::Acquire), "render worker stopped");
        let reset = planned.as_ref().is_some_and(|frame| frame.base == 0);
        let image = if let Some(frame) = &planned {
            // The ordinary Poll path must read input while encoding,
            // including when the downstream packet is not ready yet.
            if let Sample::Poll(ack) = sample {
                let _ = ack.send(());
            }
            let tier = self.active_compression();
            encode_live_with_scratch(frame, self.xeda, tier, &mut self.codec_scratch)?
        } else {
            idle(previous)
        };
        let update = Update {
            image,
            cursor,
            assist,
            reset,
            move_groups,
            motion: move_groups != 0 || delta.translated >= 96 * 96,
        };
        if let Some((log, s)) = self.stats.as_ref().zip(measurement) {
            log.finish(
                s,
                planned.as_ref(),
                update.image.stamp.frame,
                update.bytes(),
            )?;
        }
        Ok(RenderReply {
            update,
            wake_update,
            last_size: self.last_size,
        })
    }

    fn cursor_packet(
        &mut self,
        cursor: Option<CursorShape>,
        previous: Stamp,
    ) -> Result<Option<Packet>> {
        let Some(shape) = cursor else { return Ok(None) };
        // Distinct X resources can draw an identical cursor. Compare the
        // complete image and hotspot, and replay them on every new baseline.
        if previous.frame != 0 && self.last_cursor.as_ref() == Some(&shape) {
            return Ok(None);
        }
        let packet = shape.packet(previous)?;
        self.last_cursor = Some(shape);
        Ok(Some(packet))
    }

    fn assist_packet(&mut self, notice: AssistNotice, previous: Stamp) -> Result<Option<Packet>> {
        if previous.frame == 0 && notice.viewers.is_empty() {
            return Ok(None);
        }
        if previous.frame != 0 && notice == self.last_assist {
            return Ok(None);
        }
        let pkt = notice.packet(previous)?;
        self.last_assist = notice;
        Ok(Some(pkt))
    }

    fn plan(
        &mut self,
        capture: Capture,
        reference: Option<Vec<u8>>,
        previous: Stamp,
        resized: bool,
    ) -> Result<(Option<Frame>, DeltaStats)> {
        let mut delta = DeltaStats::default();
        let mut frame = capture.frame;
        let mut changed = !frame.ops.is_empty();
        if changed {
            let n = self
                .sequence
                .checked_add(1)
                .context("frame counter exhausted")?;
            frame.stamp = Stamp {
                epoch: previous.epoch,
                frame: n,
            };
            if frame.base != 0 {
                ensure!(
                    !resized && previous.frame != 0 && previous.frame == self.sequence,
                    "invalid capture predecessor"
                );
                frame.base = previous.frame;
            } else {
                if reference.is_some() && (capture.scene.is_some() || capture.stopped_after > 0) {
                    eprintln!(
                        "window audit: {} nodes, {} redirected subtrees skipped, {} visits before capacity fallback",
                        capture.scene.as_ref().map_or(0, |s| s.nodes.len()),
                        capture.redirected_subtrees,
                        capture.stopped_after
                    );
                }
                self.layer = capture.scene.is_some().then(Underlay::default);
            }
            let movement = if let Some(cache) = &mut self.layer {
                cache.plan(&mut frame, capture.scene)?.movement
            } else {
                None
            };
            if let Some(history) = &self.masks {
                masks::reuse(&mut frame, history)?;
            }
            if let Some(replica) = &mut self.shadow {
                delta = if self.scroll {
                    replica.compact_motion_with_hint(&mut frame, movement)?
                } else {
                    replica.compact(&mut frame)?
                };
                if frame.ops.is_empty() {
                    if let Some(cache) = &mut self.layer {
                        cache.unchanged(&frame)?;
                    }
                    changed = false;
                }
            }
            if changed {
                if let Some(history) = &mut self.masks {
                    masks::commit(history, &frame)?;
                }
                self.sequence = n;
                if let Some(cache) = &mut self.image_cache {
                    cache.plan(&mut frame)?;
                }
            }
        }
        if let Some(image) = reference {
            if changed {
                self.audit.apply(&frame)?;
            }
            let (size, actual) = self.audit.image().context("audit baseline missing")?;
            ensure!(image.len() == actual.len(), "audit geometry mismatch");
            if let Some(offset) = image.iter().zip(actual).position(|(a, b)| a != b) {
                let i = offset / 4;
                bail!(
                    "X11 audit mismatch at frame {}, x={} y={} ops={}",
                    self.sequence,
                    i % size.w as usize,
                    i / size.w as usize,
                    frame.ops.len()
                );
            }
        }
        ensure!(
            changed || (previous.frame != 0 && !resized),
            "empty initial screen"
        );
        Ok((changed.then_some(frame), delta))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_equality_is_exact_and_resets_are_self_contained() -> Result<()> {
        let mut renderer = RenderCore::new(
            3,
            &RenderOptions::new(
                false,
                false,
                false,
                false,
                CompressionMode::Lz4,
                false,
                false,
                None,
            )?,
            None,
        )?;
        let base = Stamp { epoch: 3, frame: 0 };
        let normal = Stamp { epoch: 3, frame: 1 };
        let mut shape = CursorShape {
            width: 2,
            height: 1,
            xhot: 0,
            yhot: 0,
            argb: vec![0xff123456, 0],
        };
        assert!(renderer.cursor_packet(Some(shape.clone()), base)?.is_some());
        assert!(renderer.cursor_packet(None, normal)?.is_none());
        assert!(
            renderer
                .cursor_packet(Some(shape.clone()), normal)?
                .is_none()
        );
        shape.argb[0] ^= 1;
        assert!(
            renderer
                .cursor_packet(Some(shape.clone()), normal)?
                .is_some()
        );
        shape.xhot = 1;
        assert!(
            renderer
                .cursor_packet(Some(shape.clone()), normal)?
                .is_some()
        );
        assert!(renderer.cursor_packet(Some(shape), base)?.is_some());
        assert!(
            renderer
                .cursor_packet(Some(CursorShape::default()), normal)?
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn image_cache_without_delta_rejects_stale_replica_generation() -> Result<()> {
        use xb_capture::{RESET, metrics::Coverage};
        use xb_protocol::{Blit, Handle, Op, ROOT, Rect, Size};

        let mut renderer = RenderCore::new(
            7,
            &RenderOptions::new(
                false,
                false,
                false,
                true,
                CompressionMode::Lz4,
                false,
                false,
                None,
            )?,
            None,
        )?;
        let size = Size { w: 128, h: 128 };
        let tile = Size { w: 64, h: 64 };
        let wrap = |base: u64, flags: u32, ops: Vec<Op>| -> Result<Capture> {
            let cap = Capture {
                coverage: Coverage::default(),
                metrics: None,
                flags,
                dirty: 0,
                read: 0,
                moved: 0,
                move_groups: 0,
                frame: Frame {
                    stamp: Stamp { epoch: 7, frame: 1 },
                    base,
                    size,
                    ops,
                },
                scene: None,
                redirected_subtrees: 0,
                stopped_after: 0,
                alpha_glyphs: Vec::new(),
                alpha_runs: Vec::new(),
                layers: None,
                layer_flags: 0,
            };
            cap.validate_live(true, false, false)?;
            Ok(cap)
        };
        let patch = |w: u32, h: u32, seed: u8| {
            let mut bgra = vec![255u8; (w * h * 4) as usize];
            for (i, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                px[0] = seed.wrapping_add(i as u8);
                px[1] = seed.wrapping_mul(3).wrapping_add((i >> 3) as u8);
                px[2] = seed ^ (i as u8);
            }
            Op::Patch {
                dst: ROOT,
                rect: Size { w, h }.full(),
                bgra,
            }
        };

        let g3 = Handle {
            id: 1,
            generation: 3,
        };
        let g4 = Handle {
            id: 1,
            generation: 4,
        };
        let f1 = wrap(0, RESET, vec![patch(128, 128, 1)])?;
        assert!(
            renderer
                .plan(f1, None, Stamp { epoch: 7, frame: 0 }, false)?
                .0
                .is_some()
        );

        let f2 = wrap(
            1,
            0,
            vec![
                Op::Create {
                    dst: g3,
                    size: tile,
                },
                patch(64, 64, 17),
                Op::Copy {
                    src: ROOT,
                    dst: g3,
                    rects: vec![Blit {
                        sx: 0,
                        sy: 0,
                        to: tile.full(),
                    }],
                },
            ],
        )?;
        assert!(
            renderer
                .plan(f2, None, Stamp { epoch: 7, frame: 1 }, false)?
                .0
                .is_some()
        );

        let f3 = wrap(
            2,
            0,
            vec![
                Op::Drop(g3),
                Op::Create {
                    dst: g4,
                    size: tile,
                },
                patch(64, 64, 29),
                Op::Copy {
                    src: ROOT,
                    dst: g4,
                    rects: vec![Blit {
                        sx: 0,
                        sy: 0,
                        to: tile.full(),
                    }],
                },
            ],
        )?;
        assert!(
            renderer
                .plan(f3, None, Stamp { epoch: 7, frame: 2 }, false)?
                .0
                .is_some()
        );

        let stale_f4 = wrap(
            3,
            0,
            vec![Op::Copy {
                src: g3,
                dst: ROOT,
                rects: vec![Blit {
                    sx: 0,
                    sy: 0,
                    to: Rect {
                        x: 0,
                        y: 0,
                        size: tile,
                    },
                }],
            }],
        )?;
        assert!(
            renderer
                .plan(stale_f4, None, Stamp { epoch: 7, frame: 3 }, false)
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn render_worker_sequences_frames_on_single_persistent_thread() -> Result<()> {
        let worker = RenderWorker::spawn("xb-render-test-seq".into(), 0u64)?;
        let mut seen_threads = Vec::new();
        for expected in 1..=5u64 {
            let (val, tid) = worker
                .execute(move |seq, _| {
                    *seq += 1;
                    Ok((*seq, thread::current().id()))
                })
                .await?;
            assert_eq!(val, expected);
            seen_threads.push(tid);
        }
        assert!(seen_threads.iter().all(|id| *id == seen_threads[0]));
        assert_ne!(seen_threads[0], thread::current().id());
        // Normal errors propagate without killing the worker.
        let err = worker
            .execute(|_, _| -> Result<()> { bail!("transient frame error") })
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("transient frame error"));
        let next = worker
            .execute(|seq, _| {
                *seq += 1;
                Ok(*seq)
            })
            .await?;
        assert_eq!(next, 6);
        Ok(())
    }

    #[tokio::test]
    async fn render_worker_drop_stops_and_joins_cleanly() -> Result<()> {
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let worker = RenderWorker::spawn("xb-render-test-drop".into(), DropFlag(dropped.clone()))?;
        worker.execute(|_, _| Ok(())).await?;
        assert!(!dropped.load(Ordering::Acquire));
        drop(worker);
        assert!(dropped.load(Ordering::Acquire));
        Ok(())
    }

    #[tokio::test]
    async fn render_worker_catches_panics_and_reports_subsequent_exit() -> Result<()> {
        let worker = RenderWorker::spawn("xb-render-test-panic".into(), 0u64)?;
        let err = worker
            .execute(|_, _| -> Result<()> { panic!("boom during encode") })
            .await
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("render worker panicked"), "got: {msg}");
        assert!(msg.contains("boom during encode"), "got: {msg}");
        // Subsequent call after worker exit returns an error promptly instead of hanging.
        let follow =
            tokio::time::timeout(Duration::from_secs(2), worker.execute(|seq, _| Ok(*seq)))
                .await
                .expect("must not hang after worker exit");
        assert!(follow.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn render_worker_cancels_cleanly_when_drop_races_inflight_job() -> Result<()> {
        let started = Arc::new(AtomicBool::new(false));
        let saw_stop = Arc::new(AtomicBool::new(false));
        let started_t = started.clone();
        let saw_stop_t = saw_stop.clone();
        let worker = RenderWorker::spawn("xb-render-test-cancel".into(), ())?;
        {
            let fut = worker.execute(move |(), stop| {
                started_t.store(true, Ordering::Release);
                let deadline = Instant::now() + Duration::from_secs(2);
                while !stop.load(Ordering::Acquire) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(1));
                }
                saw_stop_t.store(stop.load(Ordering::Acquire), Ordering::Release);
                Ok(())
            });
            tokio::pin!(fut);
            tokio::select! {
                _ = &mut fut => panic!("job should stay pending until stopped"),
                _ = async {
                    while !started.load(Ordering::Acquire) {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                } => {}
            }
        }
        drop(worker);
        assert!(saw_stop.load(Ordering::Acquire));
        Ok(())
    }
}
