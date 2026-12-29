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
use xb_capture::{
    Capture,
    alpha::AlphaGlyphDict,
    composite::{LAYER_FLAG_FALLBACK, LayerFrame},
    layers::Underlay,
    masks, scene,
};
use xb_protocol::{
    Error, Frame, HEADER, MAX_BODY, MAX_SCENE_CLIPS, MICRO_HEADER, MaskHistory, Packet, Rect,
    Stamp, check_frame_body_limit,
    live::{
        AssistNotice, Compression, CursorShape, Input, LiveCodecScratch, RateEstimator,
        encode_live_with_scratch, idle,
    },
};
use xb_raster::{DeltaStats, Desktop};
use xb_transport::{WIRE_CHUNK_SIZE, Writer, is_bulk_tag};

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

    fn packet_wire_bytes(p: &Packet) -> usize {
        if !is_bulk_tag(p.tag) && p.can_use_micro_header() {
            MICRO_HEADER + p.body.len()
        } else if p.body.is_empty() {
            HEADER
        } else {
            p.body.len().div_ceil(WIRE_CHUNK_SIZE) * HEADER + p.body.len()
        }
    }

    pub fn bytes(&self) -> usize {
        Self::packet_wire_bytes(&self.image)
            + self.cursor.as_ref().map_or(0, Self::packet_wire_bytes)
            + self.assist.as_ref().map_or(0, Self::packet_wire_bytes)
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

pub(crate) enum Phase2Convert {
    Ready {
        frame: Frame,
        has_phase2: bool,
        scene_meta: Option<scene::Scene>,
        layer_fallback: bool,
    },
    /// Valid `XBL1` frame exceeded `max_body.min(MAX_BODY)`; `alpha_dict` is untouched.
    /// Callers materialize a composited single full-screen `ROOT` `RESET` `Patch`
    /// and enter `server_layer_fallback`.
    Overflow(Box<Capture>),
    Fallback,
}

/// Materialize a composited single full-screen `ROOT` `Op::Patch` (`base = 0`)
/// onto a temporary `Desktop` cloned from `base_desktop`, leaving `alpha_dict`
/// and `base_desktop` completely untouched.
pub(crate) fn materialize_composited_reset(
    capture: Capture,
    base_desktop: Option<&Desktop>,
    epoch: u64,
    sequence: u64,
    max_body: usize,
) -> Result<Frame> {
    let size = capture.frame.size;
    let body_limit = max_body.min(MAX_BODY);
    let patch_bytes = 20usize
        .checked_add(24)
        .and_then(|n| {
            size.pixels()
                .ok()
                .and_then(|p| p.checked_mul(4))
                .and_then(|b| n.checked_add(b))
        })
        .ok_or(Error::Limit)?;
    if patch_bytes > body_limit {
        return Err(Error::Limit.into());
    }
    let mut temp = if let Some(existing) = base_desktop
        && existing.image().map(|(s, _)| s) == Some(size)
        && !existing.needs_reset()
        && capture.frame.base != 0
    {
        existing.clone()
    } else if capture.frame.base == 0 {
        Desktop::new(epoch)?
    } else {
        let mut fresh = Desktop::new(epoch)?;
        let bg = [0u8, 0, 0, 255].repeat(size.pixels()?);
        fresh.apply(&Frame {
            stamp: Stamp { epoch, frame: 1 },
            base: 0,
            size,
            ops: vec![xb_protocol::Op::Patch {
                dst: xb_protocol::ROOT,
                rect: size.full(),
                bgra: bg,
            }],
        })?;
        fresh
    };
    let mut temp_dict = AlphaGlyphDict::default();
    let mut proto = capture.into_protocol_frame(&mut temp_dict)?;
    if proto.base == 0 {
        proto.stamp = Stamp {
            epoch: temp.stamp().epoch,
            frame: temp.stamp().frame.saturating_add(1).max(1),
        };
    } else {
        proto.stamp = Stamp {
            epoch: temp.stamp().epoch,
            frame: temp.stamp().frame.saturating_add(1),
        };
        proto.base = temp.stamp().frame;
    }
    temp.apply(&proto)?;
    let (_, comp) = temp
        .composited_bgra()
        .context("composited fallback baseline missing")?;
    let frame = Frame {
        stamp: Stamp {
            epoch,
            frame: sequence.saturating_add(1).max(1),
        },
        base: 0,
        size,
        ops: vec![xb_protocol::Op::Patch {
            dst: xb_protocol::ROOT,
            rect: size.full(),
            bgra: comp.to_vec(),
        }],
    };
    check_frame_body_limit(&frame, body_limit)?;
    Ok(frame)
}

/// Exact lossless rectangle coalescing: removes duplicates/contained rects and
/// merges horizontally or vertically aligned touching/overlapping rects until a
/// fixed point. Never widens the union into uncovered pixels.
fn coalesce_exact_rects(clips: &mut Vec<Rect>) {
    clips.retain(|r| r.size.w > 0 && r.size.h > 0);
    if clips.len() <= 1 {
        return;
    }
    loop {
        let mut changed = false;
        clips.sort_unstable_by_key(|r| (r.y, r.x, r.size.h, r.size.w));
        let mut horiz: Vec<Rect> = Vec::with_capacity(clips.len());
        for r in clips.drain(..) {
            if let Some(last) = horiz.last_mut() {
                if *last == r {
                    changed = true;
                    continue;
                }
                let lx1 = i64::from(last.x) + i64::from(last.size.w);
                let rx1 = i64::from(r.x) + i64::from(r.size.w);
                if last.y == r.y && last.size.h == r.size.h && i64::from(r.x) <= lx1 {
                    last.size.w = (lx1.max(rx1) - i64::from(last.x)) as u32;
                    changed = true;
                    continue;
                }
            }
            horiz.push(r);
        }
        horiz.sort_unstable_by_key(|r| (r.x, r.y, r.size.w, r.size.h));
        for r in horiz {
            if let Some(last) = clips.last_mut() {
                let ly1 = i64::from(last.y) + i64::from(last.size.h);
                let ry1 = i64::from(r.y) + i64::from(r.size.h);
                if last.x == r.x && last.size.w == r.size.w && i64::from(r.y) <= ly1 {
                    last.size.h = (ly1.max(ry1) - i64::from(last.y)) as u32;
                    changed = true;
                    continue;
                }
            }
            clips.push(r);
        }
        if clips.len() > 1 {
            let mut keep = vec![true; clips.len()];
            for i in 0..clips.len() {
                if !keep[i] {
                    continue;
                }
                let a = clips[i];
                let ax1 = i64::from(a.x) + i64::from(a.size.w);
                let ay1 = i64::from(a.y) + i64::from(a.size.h);
                for j in 0..clips.len() {
                    if i == j || !keep[j] {
                        continue;
                    }
                    let b = clips[j];
                    let bx1 = i64::from(b.x) + i64::from(b.size.w);
                    let by1 = i64::from(b.y) + i64::from(b.size.h);
                    if b.x <= a.x && b.y <= a.y && bx1 >= ax1 && by1 >= ay1 {
                        keep[i] = false;
                        changed = true;
                        break;
                    }
                }
            }
            let mut idx = 0;
            clips.retain(|_| {
                let k = keep[idx];
                idx += 1;
                k
            });
        }
        if !changed || clips.len() <= 1 {
            break;
        }
    }
}

fn coalesce_layer_frame_clips(layers: &mut LayerFrame) -> bool {
    for placement in &mut layers.scene {
        if placement.clip.len() > MAX_SCENE_CLIPS {
            coalesce_exact_rects(&mut placement.clip);
            if placement.clip.len() > MAX_SCENE_CLIPS {
                return false;
            }
        }
    }
    true
}

/// Validate and translate Phase-2 `XBA1`/`XBL1` capture payloads into protocol
/// ops `12..=17`, preserving `alpha_dict` untouched on `Fallback` or `Err`.
///
/// Pre-checks the conservative expanded body byte budget against
/// `max_body.min(MAX_BODY)` before mutating `alpha_dict`. Persistent
/// `LAYER_FLAG_FALLBACK` frames after entering fallback pass through as
/// normal incremental root capture rather than looping full-screen `RESET`s.
pub(crate) fn convert_phase2_capture(
    mut capture: Capture,
    alpha_dict: &mut AlphaGlyphDict,
    alpha_enabled: bool,
    layers_enabled: bool,
    in_layer_fallback: bool,
    max_body: usize,
) -> Result<Phase2Convert> {
    let layer_fallback = capture.layer_flags == LAYER_FLAG_FALLBACK;
    if layer_fallback && capture.frame.base != 0 && !in_layer_fallback {
        return Ok(Phase2Convert::Fallback);
    }
    let has_phase2 = !capture.alpha_glyphs.is_empty()
        || !capture.alpha_runs.is_empty()
        || capture.layers.is_some();
    if !has_phase2 {
        return Ok(Phase2Convert::Ready {
            frame: capture.frame,
            has_phase2: false,
            scene_meta: capture.scene,
            layer_fallback,
        });
    }
    if let Some(lf) = capture.layers.as_mut()
        && !coalesce_layer_frame_clips(lf)
    {
        return Ok(Phase2Convert::Fallback);
    }
    match capture.validate_phase2(alpha_enabled, layers_enabled) {
        Ok(()) => {}
        Err(Error::Limit) => return Ok(Phase2Convert::Fallback),
        Err(e) => return Err(e.into()),
    }
    let body_limit = max_body.min(MAX_BODY);
    match capture.estimate_protocol_body_bytes(alpha_dict) {
        Ok(bytes) if bytes <= body_limit => {}
        Ok(_) | Err(Error::Limit) => {
            return Ok(if capture.layers.is_some() {
                Phase2Convert::Overflow(Box::new(capture))
            } else {
                Phase2Convert::Fallback
            });
        }
        Err(e) => return Err(e.into()),
    }
    let scene_meta = capture.scene.take();
    match capture.into_protocol_frame(alpha_dict) {
        Ok(frame) => Ok(Phase2Convert::Ready {
            frame,
            has_phase2: true,
            scene_meta,
            layer_fallback,
        }),
        Err(Error::Limit) => Ok(Phase2Convert::Fallback),
        Err(e) => Err(e.into()),
    }
}

struct RenderCore {
    stats: Option<stats::Observer>,
    last_cursor: Option<CursorShape>,
    last_assist: AssistNotice,
    last_mirror_gen: u64,
    last_size: Option<xb_protocol::Size>,
    masks: Option<MaskHistory>,
    alpha_dict: AlphaGlyphDict,
    alpha_enabled: bool,
    layers_enabled: bool,
    in_layer_fallback: bool,
    server_layer_fallback: bool,
    last_emitted_scene: Vec<xb_protocol::LayerPlacement>,
    max_body: usize,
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
            alpha_dict: AlphaGlyphDict::default(),
            alpha_enabled: true,
            layers_enabled: true,
            in_layer_fallback: false,
            server_layer_fallback: false,
            last_emitted_scene: Vec::new(),
            max_body: MAX_BODY,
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
        let (capture, mut reference, cursor, current_assist) = {
            let mut device = display.lock().unwrap();
            // A disconnected reader can cancel this request while the
            // worker is still waiting for the display lock.
            ensure!(*active.borrow(), "retired capture");
            ensure!(!stop.load(Ordering::Acquire), "render worker stopped");
            let reset = previous.frame == 0;
            if reset {
                wake_update = Some(device.wake());
                self.masks = device.masks_enabled().then(MaskHistory::default);
                self.alpha_enabled = device.alpha_enabled();
                self.layers_enabled = device.layers_enabled();
                self.in_layer_fallback = false;
                self.server_layer_fallback = false;
                self.last_emitted_scene.clear();
                self.alpha_dict.clear();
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
        if resized || previous.frame == 0 || capture.frame.base == 0 {
            self.alpha_dict.clear();
            self.last_emitted_scene.clear();
            if resized || previous.frame == 0 {
                self.server_layer_fallback = false;
            }
        }
        let move_groups = capture.move_groups;
        let redirected_subtrees = capture.redirected_subtrees;
        let stopped_after = capture.stopped_after;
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
        let mut server_overflow_frame = None;
        let (mut frame, has_phase2, scene_meta, redirected_subtrees, stopped_after, move_groups) =
            if self.server_layer_fallback
                && capture.frame.base != 0
                && capture.frame.ops.is_empty()
                && capture.layers.is_none()
                && capture.alpha_runs.is_empty()
            {
                (
                    capture.frame,
                    false,
                    capture.scene,
                    redirected_subtrees,
                    stopped_after,
                    move_groups,
                )
            } else {
                match convert_phase2_capture(
                    capture,
                    &mut self.alpha_dict,
                    self.alpha_enabled,
                    self.layers_enabled,
                    self.in_layer_fallback,
                    self.max_body,
                )? {
                    Phase2Convert::Ready {
                        mut frame,
                        has_phase2,
                        scene_meta,
                        layer_fallback,
                    } => {
                        self.in_layer_fallback = layer_fallback;
                        if frame.base == 0 || !has_phase2 {
                            self.server_layer_fallback = false;
                        }
                        if frame.base != 0
                            && matches!(
                                frame.ops.as_slice(),
                                [xb_protocol::Op::SetScene(p)] if p == &self.last_emitted_scene
                            )
                        {
                            frame.ops.clear();
                        }
                        (
                            frame,
                            has_phase2,
                            scene_meta,
                            redirected_subtrees,
                            stopped_after,
                            move_groups,
                        )
                    }
                    Phase2Convert::Overflow(ov_cap) => {
                        let base_desktop = self.shadow.as_ref().or(Some(&self.audit));
                        if let Ok(mat) = materialize_composited_reset(
                            *ov_cap,
                            base_desktop,
                            previous.epoch,
                            self.sequence,
                            self.max_body,
                        ) {
                            self.alpha_dict.clear();
                            self.layer = None;
                            self.last_emitted_scene.clear();
                            self.server_layer_fallback = true;
                            server_overflow_frame = Some(mat);
                            (
                                Frame {
                                    stamp: previous,
                                    base: 0,
                                    size: self
                                        .last_size
                                        .unwrap_or(xb_protocol::Size { w: 1, h: 1 }),
                                    ops: Vec::new(),
                                },
                                false,
                                None,
                                0,
                                0,
                                0,
                            )
                        } else {
                            let (fallback_cap, fallback_ref) = {
                                let mut device = display.lock().unwrap();
                                ensure!(*active.borrow(), "retired capture");
                                ensure!(!stop.load(Ordering::Acquire), "render worker stopped");
                                let arm = matches!(sample, Sample::Window { arm: true, .. });
                                device.update(previous.epoch, true, &[], arm)?
                            };
                            reference = fallback_ref;
                            self.alpha_dict.clear();
                            self.layer = None;
                            self.last_emitted_scene.clear();
                            self.in_layer_fallback =
                                fallback_cap.layer_flags == LAYER_FLAG_FALLBACK;
                            self.server_layer_fallback = true;
                            (
                                fallback_cap.frame,
                                false,
                                fallback_cap.scene,
                                fallback_cap.redirected_subtrees,
                                fallback_cap.stopped_after,
                                fallback_cap.move_groups,
                            )
                        }
                    }
                    Phase2Convert::Fallback => {
                        // Lossless root RESET fallback without re-injecting input events.
                        let (fallback_cap, fallback_ref) = {
                            let mut device = display.lock().unwrap();
                            ensure!(*active.borrow(), "retired capture");
                            ensure!(!stop.load(Ordering::Acquire), "render worker stopped");
                            let arm = matches!(sample, Sample::Window { arm: true, .. });
                            device.update(previous.epoch, true, &[], arm)?
                        };
                        reference = fallback_ref;
                        self.alpha_dict.clear();
                        self.layer = None;
                        self.last_emitted_scene.clear();
                        self.in_layer_fallback = fallback_cap.layer_flags == LAYER_FLAG_FALLBACK;
                        self.server_layer_fallback = false;
                        measurement = self
                            .stats
                            .as_ref()
                            .zip(started)
                            .map(|(log, start)| {
                                let flow = match sample {
                                    Sample::Window { flow, .. } => flow,
                                    Sample::Poll(_) => stats::Flow::default(),
                                };
                                log.sampled(&fallback_cap, start, flow)
                            })
                            .transpose()?;
                        (
                            fallback_cap.frame,
                            false,
                            fallback_cap.scene,
                            fallback_cap.redirected_subtrees,
                            fallback_cap.stopped_after,
                            fallback_cap.move_groups,
                        )
                    }
                }
            };
        if let Some(mat) = server_overflow_frame {
            frame = mat;
        }
        if frame.base != 0
            && !frame.ops.is_empty()
            && matches!(
                check_frame_body_limit(&frame, self.max_body),
                Err(Error::Limit)
            )
        {
            let (fallback_cap, fallback_ref) = {
                let mut device = display.lock().unwrap();
                ensure!(*active.borrow(), "retired capture");
                ensure!(!stop.load(Ordering::Acquire), "render worker stopped");
                let arm = matches!(sample, Sample::Window { arm: true, .. });
                device.update(previous.epoch, true, &[], arm)?
            };
            reference = fallback_ref;
            self.alpha_dict.clear();
            self.layer = None;
            self.last_emitted_scene.clear();
            self.in_layer_fallback = fallback_cap.layer_flags == LAYER_FLAG_FALLBACK;
            measurement = self
                .stats
                .as_ref()
                .zip(started)
                .map(|(log, start)| {
                    let flow = match sample {
                        Sample::Window { flow, .. } => flow,
                        Sample::Poll(_) => stats::Flow::default(),
                    };
                    log.sampled(&fallback_cap, start, flow)
                })
                .transpose()?;
            frame = fallback_cap.frame;
            let (planned, delta) = self.plan_converted(
                frame,
                false,
                fallback_cap.scene,
                fallback_cap.redirected_subtrees,
                fallback_cap.stopped_after,
                reference,
                previous,
                true,
            )?;
            if let Some(s) = &mut measurement {
                s.planned(delta, moves::Stats::default())?;
            }
            ensure!(!stop.load(Ordering::Acquire), "render worker stopped");
            let image = if let Some(frame) = &planned {
                check_frame_body_limit(frame, self.max_body)?;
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
                cursor: self.cursor_packet(cursor, previous)?,
                assist: self.assist_packet(current_assist, previous)?,
                reset: planned.as_ref().is_some_and(|frame| frame.base == 0),
                move_groups: fallback_cap.move_groups,
                motion: fallback_cap.move_groups != 0 || delta.translated >= 96 * 96,
            };
            if let Some((log, s)) = self.stats.as_ref().zip(measurement) {
                log.finish(
                    s,
                    planned.as_ref(),
                    update.image.stamp.frame,
                    update.bytes(),
                )?;
            }
            return Ok(RenderReply {
                update,
                wake_update,
                last_size: self.last_size,
            });
        }
        let size_changed = self
            .last_size
            .is_some_and(|prev_sz| !frame.ops.is_empty() && prev_sz != frame.size);
        if !frame.ops.is_empty() {
            self.last_size = Some(frame.size);
        }
        let cursor = self.cursor_packet(cursor, previous)?;
        let assist = self.assist_packet(current_assist, previous)?;
        let moves = if self.merge_moves && move_groups >= 2 && frame.base != 0 {
            moves::compact(&mut frame)
        } else {
            moves::Stats::default()
        };
        let (planned, delta) = self.plan_converted(
            frame,
            has_phase2,
            scene_meta,
            redirected_subtrees,
            stopped_after,
            reference,
            previous,
            resized || size_changed,
        )?;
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

    #[cfg(test)]
    fn plan(
        &mut self,
        capture: Capture,
        reference: Option<Vec<u8>>,
        previous: Stamp,
        resized: bool,
    ) -> Result<(Option<Frame>, DeltaStats)> {
        if resized || previous.frame == 0 || capture.frame.base == 0 {
            self.alpha_dict.clear();
            self.last_emitted_scene.clear();
        }
        let redirected_subtrees = capture.redirected_subtrees;
        let stopped_after = capture.stopped_after;
        let (frame, has_phase2, scene_meta) = if self.server_layer_fallback
            && capture.frame.base != 0
            && capture.frame.ops.is_empty()
            && capture.layers.is_none()
            && capture.alpha_runs.is_empty()
        {
            (capture.frame, false, capture.scene)
        } else {
            match convert_phase2_capture(
                capture,
                &mut self.alpha_dict,
                self.alpha_enabled,
                self.layers_enabled,
                self.in_layer_fallback,
                self.max_body,
            )? {
                Phase2Convert::Ready {
                    mut frame,
                    has_phase2,
                    scene_meta,
                    layer_fallback,
                } => {
                    self.in_layer_fallback = layer_fallback;
                    if frame.base == 0 || !has_phase2 {
                        self.server_layer_fallback = false;
                    }
                    if frame.base != 0
                        && matches!(
                            frame.ops.as_slice(),
                            [xb_protocol::Op::SetScene(p)] if p == &self.last_emitted_scene
                        )
                    {
                        frame.ops.clear();
                    }
                    (frame, has_phase2, scene_meta)
                }
                Phase2Convert::Overflow(ov_cap) => {
                    let base_desktop = self.shadow.as_ref().or(Some(&self.audit));
                    let mat = materialize_composited_reset(
                        *ov_cap,
                        base_desktop,
                        previous.epoch,
                        self.sequence,
                        self.max_body,
                    )?;
                    self.alpha_dict.clear();
                    self.layer = None;
                    self.last_emitted_scene.clear();
                    self.server_layer_fallback = true;
                    (mat, false, None)
                }
                Phase2Convert::Fallback => bail!(Error::Limit),
            }
        };
        check_frame_body_limit(&frame, self.max_body)?;
        self.plan_converted(
            frame,
            has_phase2,
            scene_meta,
            redirected_subtrees,
            stopped_after,
            reference,
            previous,
            resized,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_converted(
        &mut self,
        mut frame: Frame,
        has_phase2: bool,
        scene_meta: Option<scene::Scene>,
        redirected_subtrees: u32,
        stopped_after: u32,
        reference: Option<Vec<u8>>,
        previous: Stamp,
        resized: bool,
    ) -> Result<(Option<Frame>, DeltaStats)> {
        let mut delta = DeltaStats::default();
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
                if reference.is_some() && (scene_meta.is_some() || stopped_after > 0) {
                    eprintln!(
                        "window audit: {} nodes, {} redirected subtrees skipped, {} visits before capacity fallback",
                        scene_meta.as_ref().map_or(0, |s| s.nodes.len()),
                        redirected_subtrees,
                        stopped_after
                    );
                }
                self.alpha_dict.clear();
                self.layer = (!has_phase2 && scene_meta.is_some()).then(Underlay::default);
            }
            if has_phase2 {
                // Underlay only understands root-only ops; drop it so later frames stay aligned.
                self.layer = None;
            }
            let movement = if let Some(cache) = &mut self.layer {
                cache.plan(&mut frame, scene_meta)?.movement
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
                if frame.base == 0 {
                    self.last_emitted_scene.clear();
                } else {
                    for op in &frame.ops {
                        match op {
                            xb_protocol::Op::DropLayer(h) => {
                                self.last_emitted_scene.retain(|p| p.layer != *h);
                            }
                            xb_protocol::Op::SetScene(placements) => {
                                self.last_emitted_scene.clone_from(placements);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        if let Some(image) = reference {
            if changed {
                self.audit.apply(&frame)?;
            }
            let (size, actual) = self
                .audit
                .composited_bgra()
                .context("audit baseline missing")?;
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

    #[allow(clippy::too_many_arguments)]
    fn phase2_capture(
        epoch: u64,
        frame_no: u64,
        base: u64,
        size: xb_protocol::Size,
        ops: Vec<xb_protocol::Op>,
        alpha_glyphs: Vec<xb_capture::alpha::AlphaGlyphDef>,
        alpha_runs: Vec<xb_capture::alpha::AlphaGlyphRun>,
        layers: Option<LayerFrame>,
        layer_flags: u32,
    ) -> Capture {
        use xb_capture::{RESET, metrics::Coverage};
        Capture {
            coverage: Coverage::default(),
            metrics: None,
            flags: if base == 0 { RESET } else { 0 },
            dirty: 0,
            read: 0,
            moved: 0,
            move_groups: 0,
            frame: Frame {
                stamp: Stamp {
                    epoch,
                    frame: frame_no,
                },
                base,
                size,
                ops,
            },
            scene: None,
            redirected_subtrees: 0,
            stopped_after: 0,
            alpha_glyphs,
            alpha_runs,
            layers,
            layer_flags,
        }
    }

    #[test]
    fn update_bytes_accounts_for_micro_and_full_headers() {
        let idle_u = Update::idle(Stamp { epoch: 1, frame: 5 });
        assert!(idle_u.image.can_use_micro_header());
        assert_eq!(idle_u.bytes(), MICRO_HEADER);

        let big_u = Update {
            image: Packet {
                tag: xb_protocol::FRAME,
                flags: 1,
                stamp: Stamp { epoch: 1, frame: 6 },
                body: vec![0u8; 40],
            },
            cursor: Some(Packet {
                tag: xb_protocol::live::CURSOR,
                flags: 0,
                stamp: Stamp { epoch: 1, frame: 5 },
                body: vec![0u8; 8],
            }),
            assist: None,
            reset: false,
            move_groups: 0,
            motion: false,
        };
        assert_eq!(big_u.bytes(), HEADER + 40 + MICRO_HEADER + 8);

        let chunked_len = WIRE_CHUNK_SIZE + 123;
        let chunked_u = Update {
            image: Packet {
                tag: xb_protocol::FRAME,
                flags: 0,
                stamp: Stamp { epoch: 1, frame: 7 },
                body: vec![0u8; chunked_len],
            },
            cursor: None,
            assist: None,
            reset: false,
            move_groups: 0,
            motion: false,
        };
        assert_eq!(chunked_u.bytes(), 2 * HEADER + chunked_len);

        let bulk_small = Update {
            image: Packet {
                tag: xb_protocol::FRAME,
                flags: 0,
                stamp: Stamp { epoch: 1, frame: 8 },
                body: vec![0u8; 16],
            },
            cursor: None,
            assist: None,
            reset: false,
            move_groups: 0,
            motion: false,
        };
        assert_eq!(bulk_small.bytes(), HEADER + 16);
    }

    #[test]
    fn alpha_glyph_dict_persists_across_frames_and_clears_on_reset() -> Result<()> {
        use xb_capture::alpha::{AlphaGlyphDef, AlphaGlyphPlacement, AlphaGlyphRun};
        use xb_protocol::{Op, ROOT, Size};

        let size = Size { w: 64, h: 64 };
        let mut renderer = RenderCore::new(
            11,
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
        let reset = phase2_capture(
            11,
            1,
            0,
            size,
            vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: vec![255u8; size.pixels()? * 4],
            }],
            Vec::new(),
            Vec::new(),
            None,
            0,
        );
        renderer.plan(
            reset,
            None,
            Stamp {
                epoch: 11,
                frame: 0,
            },
            false,
        )?;

        let glyph = AlphaGlyphDef {
            index: 0,
            width: 2,
            height: 2,
            alpha: vec![0, 64, 192, 255],
        };
        let run = AlphaGlyphRun {
            after_op: 0,
            dst: ROOT,
            clip: Rect {
                x: 4,
                y: 4,
                size: Size { w: 8, h: 8 },
            },
            fg: 0x112233,
            glyphs: vec![AlphaGlyphPlacement {
                index: 0,
                x: 4,
                y: 4,
            }],
        };
        let f2 = phase2_capture(
            11,
            2,
            1,
            size,
            Vec::new(),
            vec![glyph.clone()],
            vec![run.clone()],
            None,
            0,
        );
        let (out2, _) = renderer.plan(
            f2,
            None,
            Stamp {
                epoch: 11,
                frame: 1,
            },
            false,
        )?;
        let out2 = out2.expect("glyph frame emitted");
        assert!(
            out2.ops
                .iter()
                .any(|op| matches!(op, Op::DefineAlphaGlyph(_)))
        );
        assert_eq!(renderer.alpha_dict.len(), 1);

        // Repeating the same glyph reuses slot 0 without re-emitting DefineAlphaGlyph.
        let f3 = phase2_capture(
            11,
            3,
            2,
            size,
            Vec::new(),
            vec![glyph.clone()],
            vec![run.clone()],
            None,
            0,
        );
        let (out3, _) = renderer.plan(
            f3,
            None,
            Stamp {
                epoch: 11,
                frame: 2,
            },
            false,
        )?;
        let out3 = out3.expect("glyph run emitted");
        assert!(
            !out3
                .ops
                .iter()
                .any(|op| matches!(op, Op::DefineAlphaGlyph(_)))
        );
        assert!(out3.ops.iter().any(|op| matches!(op, Op::GlyphRun { .. })));

        // Reset clears AlphaGlyphDict so the next glyph frame defines it again.
        let f4_reset = phase2_capture(
            11,
            4,
            0,
            size,
            vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: vec![255u8; size.pixels()? * 4],
            }],
            Vec::new(),
            Vec::new(),
            None,
            0,
        );
        renderer.plan(
            f4_reset,
            None,
            Stamp {
                epoch: 11,
                frame: 3,
            },
            false,
        )?;
        assert!(renderer.alpha_dict.is_empty());

        let f5 = phase2_capture(11, 5, 4, size, Vec::new(), vec![glyph], vec![run], None, 0);
        let (out5, _) = renderer.plan(
            f5,
            None,
            Stamp {
                epoch: 11,
                frame: 4,
            },
            false,
        )?;
        let out5 = out5.expect("redefined glyph frame emitted");
        assert!(
            out5.ops
                .iter()
                .any(|op| matches!(op, Op::DefineAlphaGlyph(_)))
        );
        Ok(())
    }

    #[test]
    fn set_scene_only_move_is_emitted_with_delta_and_image_cache() -> Result<()> {
        use xb_capture::composite::{LAYER_FLAG_ACTIVE, LayerDef, LayerPlacement};
        use xb_protocol::{Handle, Op, ROOT, Size};

        let size = Size { w: 128, h: 128 };
        let layer_h = Handle {
            id: 1,
            generation: 2,
        };
        let mut renderer = RenderCore::new(
            12,
            &RenderOptions::new(
                true,
                true,
                true,
                true,
                CompressionMode::Lz4,
                false,
                false,
                None,
            )?,
            None,
        )?;
        let mut client = Desktop::new(12)?;

        let f1 = phase2_capture(
            12,
            1,
            0,
            size,
            vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: vec![255u8; size.pixels()? * 4],
            }],
            Vec::new(),
            Vec::new(),
            None,
            0,
        );
        let out1 = renderer
            .plan(
                f1,
                None,
                Stamp {
                    epoch: 12,
                    frame: 0,
                },
                false,
            )?
            .0
            .unwrap();
        client.apply(&out1)?;

        // Create layer with zero root ops.
        let lf2 = LayerFrame {
            drops: Vec::new(),
            defs: vec![LayerDef {
                layer: layer_h,
                size: Size { w: 32, h: 32 },
                opaque: false,
            }],
            patches: Vec::new(),
            scene: vec![LayerPlacement {
                layer: layer_h,
                x: 10,
                y: 12,
                size: Size { w: 32, h: 32 },
                opacity: 200,
                opaque: false,
                clip: vec![Rect {
                    x: 10,
                    y: 12,
                    size: Size { w: 32, h: 32 },
                }],
            }],
        };
        let f2 = phase2_capture(
            12,
            2,
            1,
            size,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some(lf2),
            LAYER_FLAG_ACTIVE,
        );
        let out2 = renderer
            .plan(
                f2,
                None,
                Stamp {
                    epoch: 12,
                    frame: 1,
                },
                false,
            )?
            .0
            .expect("layer create emitted");
        client.apply(&out2)?;

        // Move-only SetScene: count == 0, root_read == 0, patches == 0.
        let lf3 = LayerFrame {
            drops: Vec::new(),
            defs: Vec::new(),
            patches: Vec::new(),
            scene: vec![LayerPlacement {
                layer: layer_h,
                x: 60,
                y: 44,
                size: Size { w: 32, h: 32 },
                opacity: 200,
                opaque: false,
                clip: vec![Rect {
                    x: 60,
                    y: 44,
                    size: Size { w: 32, h: 32 },
                }],
            }],
        };
        let f3 = phase2_capture(
            12,
            3,
            2,
            size,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some(lf3),
            LAYER_FLAG_ACTIVE,
        );
        let out3 = renderer
            .plan(
                f3,
                None,
                Stamp {
                    epoch: 12,
                    frame: 2,
                },
                false,
            )?
            .0
            .expect("SetScene-only move must not be skipped as no-op");
        assert!(matches!(out3.ops.as_slice(), [Op::SetScene(_)]));
        client.apply(&out3)?;
        assert_eq!(client.scene()[0].x, 60);
        assert_eq!(client.scene()[0].y, 44);
        Ok(())
    }

    #[test]
    fn clip_coalescing_reduces_adjacent_rects_and_falls_back_when_uncoalesceable() -> Result<()> {
        use xb_capture::composite::{LAYER_FLAG_ACTIVE, LayerDef, LayerPlacement};
        use xb_protocol::{Handle, Size};

        let size = Size { w: 512, h: 512 };
        let layer_h = Handle {
            id: 1,
            generation: 2,
        };
        // 80 touching 4x8 horizontal strips across y=0..8 coalesce to 1 rect!
        let touching: Vec<Rect> = (0..80)
            .map(|i| Rect {
                x: i * 4,
                y: 0,
                size: Size { w: 4, h: 8 },
            })
            .collect();
        let cap_ok = phase2_capture(
            13,
            2,
            1,
            size,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some(LayerFrame {
                drops: Vec::new(),
                defs: vec![LayerDef {
                    layer: layer_h,
                    size: Size { w: 320, h: 8 },
                    opaque: true,
                }],
                patches: Vec::new(),
                scene: vec![LayerPlacement {
                    layer: layer_h,
                    x: 0,
                    y: 0,
                    size: Size { w: 320, h: 8 },
                    opacity: 255,
                    opaque: true,
                    clip: touching,
                }],
            }),
            LAYER_FLAG_ACTIVE,
        );
        let mut dict = AlphaGlyphDict::default();
        let Phase2Convert::Ready { frame, .. } =
            convert_phase2_capture(cap_ok, &mut dict, true, true, false, MAX_BODY)?
        else {
            panic!("expected coalesced Ready frame");
        };
        let Some(xb_protocol::Op::SetScene(placements)) = frame.ops.last() else {
            panic!("missing SetScene");
        };
        assert_eq!(
            placements[0].clip,
            vec![Rect {
                x: 0,
                y: 0,
                size: Size { w: 320, h: 8 },
            }]
        );

        // 80 disjoint checkerboard 2x2 rects cannot coalesce without widening -> Fallback!
        let disjoint: Vec<Rect> = (0..80)
            .map(|i| Rect {
                x: (i % 10) * 8,
                y: (i / 10) * 8,
                size: Size { w: 2, h: 2 },
            })
            .collect();
        let cap_fb = phase2_capture(
            13,
            3,
            2,
            size,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some(LayerFrame {
                drops: Vec::new(),
                defs: Vec::new(),
                patches: Vec::new(),
                scene: vec![LayerPlacement {
                    layer: layer_h,
                    x: 0,
                    y: 0,
                    size: Size { w: 128, h: 128 },
                    opacity: 255,
                    opaque: true,
                    clip: disjoint,
                }],
            }),
            LAYER_FLAG_ACTIVE,
        );
        assert!(matches!(
            convert_phase2_capture(cap_fb, &mut dict, true, true, false, MAX_BODY)?,
            Phase2Convert::Fallback
        ));

        // Non-reset capture marked LAYER_FLAG_FALLBACK also returns Fallback on initial entry.
        let cap_flag = phase2_capture(
            13,
            4,
            3,
            size,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            LAYER_FLAG_FALLBACK,
        );
        assert!(matches!(
            convert_phase2_capture(cap_flag, &mut dict, true, true, false, MAX_BODY)?,
            Phase2Convert::Fallback
        ));
        Ok(())
    }

    #[test]
    fn large_layers_exceeding_max_body_fall_back_before_committing_state() -> Result<()> {
        use xb_capture::{
            alpha::AlphaGlyphDef,
            composite::{LAYER_FLAG_ACTIVE, LayerDef, LayerPatch, LayerPlacement},
        };
        use xb_protocol::{Handle, Size};

        let size = Size { w: 3840, h: 2160 };
        let layer_data = vec![255u8; size.pixels()? * 4];
        let mut dict = AlphaGlyphDict::default();
        let (existing_idx, inserted) = dict.insert(1, 1, &[111])?;
        assert!(inserted && existing_idx == 0);

        let defs: Vec<_> = (1..=3u32)
            .map(|id| LayerDef {
                layer: Handle {
                    id,
                    generation: 1 + id,
                },
                size,
                opaque: true,
            })
            .collect();
        let patches: Vec<_> = (1..=3u32)
            .map(|id| LayerPatch {
                layer: Handle {
                    id,
                    generation: 1 + id,
                },
                rect: size.full(),
                bgra: layer_data.clone(),
            })
            .collect();
        let scene: Vec<_> = (1..=3u32)
            .map(|id| LayerPlacement {
                layer: Handle {
                    id,
                    generation: 1 + id,
                },
                x: 0,
                y: 0,
                size,
                opacity: 255,
                opaque: true,
                clip: vec![size.full()],
            })
            .collect();
        let new_glyph = AlphaGlyphDef {
            index: 0,
            width: 2,
            height: 2,
            alpha: vec![10, 20, 30, 40],
        };
        let run = xb_capture::alpha::AlphaGlyphRun {
            after_op: 0,
            dst: xb_protocol::ROOT,
            clip: Rect {
                x: 0,
                y: 0,
                size: Size { w: 4, h: 4 },
            },
            fg: 0xffffff,
            glyphs: vec![xb_capture::alpha::AlphaGlyphPlacement {
                index: 0,
                x: 0,
                y: 0,
            }],
        };
        // 3 * 3840x2160 * 4 = 99,532,800 B (< 128 MiB layer budget, > 72 MiB MAX_BODY).
        let cap = phase2_capture(
            20,
            2,
            1,
            size,
            Vec::new(),
            vec![new_glyph.clone()],
            vec![run],
            Some(LayerFrame {
                drops: Vec::new(),
                defs,
                patches,
                scene,
            }),
            LAYER_FLAG_ACTIVE,
        );
        assert!(cap.estimate_protocol_body_bytes(&dict)? > MAX_BODY);
        let Phase2Convert::Overflow(ov_cap) =
            convert_phase2_capture(cap, &mut dict, true, true, false, MAX_BODY)?
        else {
            panic!("expected Phase2Convert::Overflow");
        };
        // alpha_dict must remain completely unchanged on Overflow!
        assert_eq!(dict.len(), 1);
        assert_eq!(dict.lookup(1, 1, &[111]), Some(0));
        assert_eq!(dict.lookup(2, 2, &[10, 20, 30, 40]), None);
        // Materializing produces a single full-screen ROOT Patch < MAX_BODY.
        let mat = materialize_composited_reset(*ov_cap, None, 20, 1, MAX_BODY)?;
        assert_eq!(mat.base, 0);
        assert!(matches!(
            mat.ops.as_slice(),
            [xb_protocol::Op::Patch { dst: xb_protocol::ROOT, rect, .. }] if *rect == size.full()
        ));
        check_frame_body_limit(&mat, MAX_BODY)?;

        // Smaller negotiated max_body (4 MiB) rejects a 5 MiB UpdateLayer cleanly without mutating dict.
        let small_size = Size { w: 1280, h: 1024 }; // 5 MiB
        let small_h = Handle {
            id: 1,
            generation: 2,
        };
        let cap_small = phase2_capture(
            20,
            2,
            1,
            small_size,
            Vec::new(),
            vec![new_glyph],
            vec![xb_capture::alpha::AlphaGlyphRun {
                after_op: 0,
                dst: xb_protocol::ROOT,
                clip: Rect {
                    x: 0,
                    y: 0,
                    size: Size { w: 4, h: 4 },
                },
                fg: 0xffffff,
                glyphs: vec![xb_capture::alpha::AlphaGlyphPlacement {
                    index: 0,
                    x: 0,
                    y: 0,
                }],
            }],
            Some(LayerFrame {
                drops: Vec::new(),
                defs: vec![LayerDef {
                    layer: small_h,
                    size: small_size,
                    opaque: true,
                }],
                patches: vec![LayerPatch {
                    layer: small_h,
                    rect: small_size.full(),
                    bgra: vec![255u8; small_size.pixels()? * 4],
                }],
                scene: vec![LayerPlacement {
                    layer: small_h,
                    x: 0,
                    y: 0,
                    size: small_size,
                    opacity: 255,
                    opaque: true,
                    clip: vec![small_size.full()],
                }],
            }),
            LAYER_FLAG_ACTIVE,
        );
        assert!(matches!(
            convert_phase2_capture(cap_small, &mut dict, true, true, false, 4 * 1024 * 1024)?,
            Phase2Convert::Overflow(_)
        ));
        assert_eq!(dict.len(), 1);
        Ok(())
    }

    #[test]
    fn persistent_layer_fallback_emits_single_reset_then_idle_and_resumes() -> Result<()> {
        use xb_protocol::{Op, ROOT, Size};

        let size = Size { w: 64, h: 64 };
        let mut renderer = RenderCore::new(
            21,
            &RenderOptions::new(
                true,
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
        let f1 = phase2_capture(
            21,
            1,
            0,
            size,
            vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: vec![255u8; size.pixels()? * 4],
            }],
            Vec::new(),
            Vec::new(),
            None,
            0,
        );
        assert!(
            renderer
                .plan(
                    f1,
                    None,
                    Stamp {
                        epoch: 21,
                        frame: 0,
                    },
                    false,
                )?
                .0
                .is_some()
        );
        assert!(!renderer.in_layer_fallback);

        // Entering fallback with base=0 emits exactly one RESET and sets in_layer_fallback.
        let f2 = phase2_capture(
            21,
            2,
            0,
            size,
            vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: vec![255u8; size.pixels()? * 4],
            }],
            Vec::new(),
            Vec::new(),
            None,
            LAYER_FLAG_FALLBACK,
        );
        let out2 = renderer
            .plan(
                f2,
                None,
                Stamp {
                    epoch: 21,
                    frame: 1,
                },
                false,
            )?
            .0
            .unwrap();
        assert_eq!(out2.base, 0);
        assert!(renderer.in_layer_fallback);

        // Subsequent idle fallback frames must NOT trigger another RESET.
        for n in 3..=5u64 {
            let fn_idle = phase2_capture(
                21,
                n,
                n - 1,
                size,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                None,
                LAYER_FLAG_FALLBACK,
            );
            assert!(
                renderer
                    .plan(
                        fn_idle,
                        None,
                        Stamp {
                            epoch: 21,
                            frame: 2,
                        },
                        false,
                    )?
                    .0
                    .is_none()
            );
            assert!(renderer.in_layer_fallback);
        }

        // Leaving fallback clears in_layer_fallback and resumes incremental root ops.
        let f6 = phase2_capture(
            21,
            6,
            5,
            size,
            vec![Op::Fill {
                dst: ROOT,
                rect: Rect {
                    x: 0,
                    y: 0,
                    size: Size { w: 4, h: 4 },
                },
                rgb: 0x112233,
            }],
            Vec::new(),
            Vec::new(),
            None,
            0,
        );
        let out6 = renderer
            .plan(
                f6,
                None,
                Stamp {
                    epoch: 21,
                    frame: 2,
                },
                false,
            )?
            .0
            .unwrap();
        assert_ne!(out6.base, 0);
        assert!(!renderer.in_layer_fallback);
        Ok(())
    }

    #[test]
    fn unchanged_standalone_set_scene_is_omitted_as_idle() -> Result<()> {
        use xb_capture::composite::{LAYER_FLAG_ACTIVE, LayerDef, LayerPlacement};
        use xb_protocol::{Handle, Op, ROOT, Size};

        let size = Size { w: 64, h: 64 };
        let layer_h = Handle {
            id: 1,
            generation: 2,
        };
        let mut renderer = RenderCore::new(
            22,
            &RenderOptions::new(
                true,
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
        let f1 = phase2_capture(
            22,
            1,
            0,
            size,
            vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: vec![255u8; size.pixels()? * 4],
            }],
            Vec::new(),
            Vec::new(),
            None,
            0,
        );
        assert!(
            renderer
                .plan(
                    f1,
                    None,
                    Stamp {
                        epoch: 22,
                        frame: 0,
                    },
                    false,
                )?
                .0
                .is_some()
        );
        let placement = LayerPlacement {
            layer: layer_h,
            x: 4,
            y: 6,
            size: Size { w: 8, h: 8 },
            opacity: 255,
            opaque: true,
            clip: vec![Rect {
                x: 4,
                y: 6,
                size: Size { w: 8, h: 8 },
            }],
        };
        let f2 = phase2_capture(
            22,
            2,
            1,
            size,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some(LayerFrame {
                drops: Vec::new(),
                defs: vec![LayerDef {
                    layer: layer_h,
                    size: Size { w: 8, h: 8 },
                    opaque: true,
                }],
                patches: Vec::new(),
                scene: vec![placement.clone()],
            }),
            LAYER_FLAG_ACTIVE,
        );
        assert!(
            renderer
                .plan(
                    f2,
                    None,
                    Stamp {
                        epoch: 22,
                        frame: 1,
                    },
                    false,
                )?
                .0
                .is_some()
        );
        let f3_dup = phase2_capture(
            22,
            3,
            2,
            size,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some(LayerFrame {
                drops: Vec::new(),
                defs: Vec::new(),
                patches: Vec::new(),
                scene: vec![placement],
            }),
            LAYER_FLAG_ACTIVE,
        );
        assert!(
            renderer
                .plan(
                    f3_dup,
                    None,
                    Stamp {
                        epoch: 22,
                        frame: 2,
                    },
                    false,
                )?
                .0
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn xeda_v3_encodes_translucent_update_layer_losslessly() -> Result<()> {
        use xb_protocol::{Handle, Op, ROOT, Size, live::decode_live};

        let size = Size { w: 128, h: 128 };
        let layer_h = Handle {
            id: 1,
            generation: 2,
        };
        let mut bgra = Vec::with_capacity(64 * 64 * 4);
        for y in 0..64u32 {
            for x in 0..64u32 {
                let a = if (x + y) % 5 == 0 {
                    0u8
                } else if y < 32 {
                    128u8
                } else {
                    255u8
                };
                // Premultiplied BGRA (each channel <= a).
                let b = ((x * 3) as u8).min(a);
                let g = ((y * 2) as u8).min(a);
                let r = (((x ^ y) * 5) as u8).min(a);
                bgra.extend([b, g, r, a]);
            }
        }
        let frame = Frame {
            stamp: Stamp {
                epoch: 14,
                frame: 2,
            },
            base: 1,
            size,
            ops: vec![
                Op::CreateLayer {
                    layer: layer_h,
                    size: Size { w: 64, h: 64 },
                    opaque: false,
                },
                Op::UpdateLayer {
                    layer: layer_h,
                    rect: Size { w: 64, h: 64 }.full(),
                    data: bgra.clone(),
                },
            ],
        };
        let mut scratch = LiveCodecScratch::new();
        let pkt = encode_live_with_scratch(&frame, true, Compression::Lz4, &mut scratch)?;
        let decoded = decode_live(&pkt)?;
        let mut oracle = Desktop::new(14)?;
        let mut actual = Desktop::new(14)?;
        let reset = Frame {
            stamp: Stamp {
                epoch: 14,
                frame: 1,
            },
            base: 0,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: vec![255u8; size.pixels()? * 4],
            }],
        };
        oracle.apply(&reset)?;
        actual.apply(&reset)?;
        oracle.apply(&frame)?;
        actual.apply(&decoded)?;
        assert_eq!(actual.layer_data(layer_h), Some(bgra.as_slice()));
        assert_eq!(actual, oracle);
        Ok(())
    }
}
