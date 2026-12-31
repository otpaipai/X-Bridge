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
    Error, Frame, HEADER, MAX_BODY, MAX_OPS, MAX_SCENE_CLIPS, MICRO_HEADER, MaskHistory, Op,
    Packet, ROOT, Rect, Size, Stamp, check_frame_body_limit, estimate_op_body_bytes,
    live::{
        AssistNotice, Compression, CursorShape, Input, LiveCodecScratch, RateEstimator,
        encode_live_slice_streaming_with_scratch, encode_live_streaming_with_scratch,
        encode_preview_live_with_scratch, idle,
    },
};
use xb_raster::{DeltaStats, Desktop, downsample_2x2_box};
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
    pub preview: Option<Packet>,
    pub slices: Vec<Packet>,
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
            preview: None,
            slices: Vec::new(),
            image: idle(previous),
            cursor: None,
            assist: None,
            reset: false,
            move_groups: 0,
            motion: false,
        }
    }

    pub(super) fn packet_wire_bytes(p: &Packet) -> usize {
        if !is_bulk_tag(p.tag) && p.can_use_micro_header() {
            MICRO_HEADER + p.body.len()
        } else if p.body.is_empty() {
            HEADER
        } else {
            p.body.len().div_ceil(WIRE_CHUNK_SIZE) * HEADER + p.body.len()
        }
    }

    pub fn bytes(&self) -> usize {
        self.slices
            .iter()
            .map(Self::packet_wire_bytes)
            .sum::<usize>()
            + Self::packet_wire_bytes(&self.image)
            + self.preview.as_ref().map_or(0, Self::packet_wire_bytes)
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
        if let Some(preview) = &self.preview {
            if self.image.tag == xb_protocol::FRAME {
                // Paired pure-preview delivery: start tag=4 non-blockingly and send
                // the zero-op reliable FRAME marker without cancelling this preview.
                let _ = writer.send_paired_preview(preview, &self.image).await?;
                return Ok(());
            }
            // Best-effort ephemeral overlay: skip cleanly on busy TCP or legacy single-stream.
            let _ = writer.send_ephemeral_preview(preview).await?;
        }
        for slice in &self.slices {
            writer.send(slice).await?;
        }
        writer.send(&self.image).await
    }
}

pub(super) enum Sample {
    Poll(oneshot::Sender<()>),
    Window {
        arm: bool,
        flow: stats::Flow,
        ephemeral_preview: bool,
    },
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
    strict_lossless: bool,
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
    pub fn with_strict_lossless(mut self, enabled: bool) -> Self {
        self.strict_lossless = enabled;
        self
    }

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
            strict_lossless: false,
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
    convergence_deadline: Option<Instant>,
}

/// Progressive half-resolution preview emission and `80 ms` idle lossless
/// convergence tracker.
pub(super) mod progressive {
    use super::*;

    pub(super) const MIN_PREVIEW_SIDE: u32 = 128;
    pub(super) const IDLE_CONVERGENCE_DELAY: Duration = Duration::from_millis(80);
    const HIGH_CHURN_FRAMES: u32 = 4;
    const HIGH_CHURN_GAP: Duration = Duration::from_millis(50);
    const MAX_PENDING_RECTS: usize = 64;

    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub(super) struct PreviewSignal {
        pub congested: bool,
        pub high_churn: bool,
    }

    pub(super) fn should_emit_preview(
        rect: Rect,
        signal: PreviewSignal,
        preview_bytes: usize,
        full_bytes: usize,
    ) -> bool {
        (signal.congested || signal.high_churn)
            && rect.size.w >= MIN_PREVIEW_SIDE
            && rect.size.h >= MIN_PREVIEW_SIDE
            && preview_bytes < full_bytes
    }

    fn rect_bounds(r: Rect) -> (i64, i64, i64, i64) {
        let x0 = i64::from(r.x);
        let y0 = i64::from(r.y);
        (x0, y0, x0 + i64::from(r.size.w), y0 + i64::from(r.size.h))
    }

    fn bounds_intersect(a: (i64, i64, i64, i64), b: (i64, i64, i64, i64)) -> bool {
        a.0 < b.2 && b.0 < a.2 && a.1 < b.3 && b.1 < a.3
    }

    fn to_rect(x0: i64, y0: i64, x1: i64, y1: i64) -> Option<Rect> {
        if x0 >= x1 || y0 >= y1 {
            return None;
        }
        Some(Rect {
            x: x0 as i32,
            y: y0 as i32,
            size: Size {
                w: (x1 - x0) as u32,
                h: (y1 - y0) as u32,
            },
        })
    }

    fn union_rect(a: Rect, b: Rect) -> Rect {
        let ab = rect_bounds(a);
        let bb = rect_bounds(b);
        Rect {
            x: ab.0.min(bb.0) as i32,
            y: ab.1.min(bb.1) as i32,
            size: Size {
                w: (ab.2.max(bb.2) - ab.0.min(bb.0)) as u32,
                h: (ab.3.max(bb.3) - ab.1.min(bb.1)) as u32,
            },
        }
    }

    fn rect_area(r: Rect) -> u64 {
        u64::from(r.size.w) * u64::from(r.size.h)
    }

    fn subtract_into(target: Rect, hole: Rect, out: &mut Vec<Rect>) {
        let tb = rect_bounds(target);
        let hb = rect_bounds(hole);
        if !bounds_intersect(tb, hb) {
            out.push(target);
            return;
        }
        let ix0 = tb.0.max(hb.0);
        let iy0 = tb.1.max(hb.1);
        let ix1 = tb.2.min(hb.2);
        let iy1 = tb.3.min(hb.3);
        if let Some(r) = to_rect(tb.0, tb.1, tb.2, iy0) {
            out.push(r);
        }
        if let Some(r) = to_rect(tb.0, iy1, tb.2, tb.3) {
            out.push(r);
        }
        if let Some(r) = to_rect(tb.0, iy0, ix0, iy1) {
            out.push(r);
        }
        if let Some(r) = to_rect(ix1, iy0, tb.2, iy1) {
            out.push(r);
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct PendingRect {
        pub(super) rect: Rect,
        pub(super) since: Instant,
    }

    fn shift_bounds(b: (i64, i64, i64, i64), dx: i64, dy: i64) -> (i64, i64, i64, i64) {
        (b.0 + dx, b.1 + dy, b.2 + dx, b.3 + dy)
    }

    fn intersect_bounds(
        a: (i64, i64, i64, i64),
        b: (i64, i64, i64, i64),
    ) -> Option<(i64, i64, i64, i64)> {
        let x0 = a.0.max(b.0);
        let y0 = a.1.max(b.1);
        let x1 = a.2.min(b.2);
        let y1 = a.3.min(b.3);
        (x0 < x1 && y0 < y1).then_some((x0, y0, x1, y1))
    }

    fn extract_patch_from_root(canvas: Size, root_bgra: &[u8], rect: Rect) -> Option<Op> {
        let x0 = rect.x.max(0);
        let y0 = rect.y.max(0);
        let x1 = (i64::from(rect.x) + i64::from(rect.size.w)).min(i64::from(canvas.w)) as i32;
        let y1 = (i64::from(rect.y) + i64::from(rect.size.h)).min(i64::from(canvas.h)) as i32;
        if x0 >= x1 || y0 >= y1 {
            return None;
        }
        let rw = (x1 - x0) as u32;
        let rh = (y1 - y0) as u32;
        let stride = canvas.w as usize * 4;
        let row_bytes = rw as usize * 4;
        let mut bgra = Vec::with_capacity(row_bytes * rh as usize);
        for dy in 0..rh as usize {
            let off = (y0 as usize + dy) * stride + x0 as usize * 4;
            bgra.extend_from_slice(&root_bgra[off..off + row_bytes]);
        }
        Some(Op::Patch {
            dst: ROOT,
            rect: Rect {
                x: x0,
                y: y0,
                size: Size { w: rw, h: rh },
            },
            bgra,
        })
    }

    #[derive(Debug, Default)]
    pub(super) struct PreviewState {
        pending: Vec<PendingRect>,
        last_frame_at: Option<Instant>,
        churn_streak: u32,
    }

    impl PreviewState {
        pub(super) fn clear(&mut self) {
            self.pending.clear();
            self.last_frame_at = None;
            self.churn_streak = 0;
        }

        #[cfg(test)]
        pub(super) fn pending(&self) -> &[PendingRect] {
            &self.pending
        }

        pub(super) fn convergence_deadline(&self) -> Option<Instant> {
            self.pending
                .iter()
                .map(|p| p.since + IDLE_CONVERGENCE_DELAY)
                .min()
        }

        pub(super) fn convergence_due(&self, now: Instant) -> bool {
            self.convergence_deadline().is_some_and(|d| now >= d)
        }

        /// Update frame churn tracking and return the effective signal.
        pub(super) fn observe_frame(
            &mut self,
            now: Instant,
            base_signal: PreviewSignal,
        ) -> PreviewSignal {
            if let Some(prev) = self.last_frame_at
                && now.saturating_duration_since(prev) <= HIGH_CHURN_GAP
            {
                self.churn_streak = self.churn_streak.saturating_add(1);
            } else {
                self.churn_streak = 1;
            }
            self.last_frame_at = Some(now);
            PreviewSignal {
                congested: base_signal.congested,
                high_churn: base_signal.high_churn || self.churn_streak >= HIGH_CHURN_FRAMES,
            }
        }

        fn add_pending(&mut self, rect: Rect, since: Instant) {
            if rect.size.w == 0 || rect.size.h == 0 {
                return;
            }
            let nb = rect_bounds(rect);
            if let Some(existing) = self.pending.iter_mut().find(|p| {
                let pb = rect_bounds(p.rect);
                pb.0 <= nb.0 && pb.1 <= nb.1 && pb.2 >= nb.2 && pb.3 >= nb.3
            }) {
                // Keep the older deadline if `existing` already started waiting earlier.
                existing.since = existing.since.min(since);
                return;
            }
            let mut merged_since = since;
            self.pending.retain(|p| {
                let pb = rect_bounds(p.rect);
                if nb.0 <= pb.0 && nb.1 <= pb.1 && nb.2 >= pb.2 && nb.3 >= pb.3 {
                    merged_since = merged_since.min(p.since);
                    false
                } else {
                    true
                }
            });
            self.pending.push(PendingRect {
                rect,
                since: merged_since,
            });
            while self.pending.len() > MAX_PENDING_RECTS {
                let mut best = (0usize, 1usize);
                let mut best_waste = u64::MAX;
                let mut best_area = u64::MAX;
                for i in 0..self.pending.len() {
                    let ai = rect_area(self.pending[i].rect);
                    for j in (i + 1)..self.pending.len() {
                        let u = union_rect(self.pending[i].rect, self.pending[j].rect);
                        let ua = rect_area(u);
                        let waste = ua.saturating_sub(ai + rect_area(self.pending[j].rect));
                        if (waste, ua) < (best_waste, best_area) {
                            best = (i, j);
                            best_waste = waste;
                            best_area = ua;
                        }
                    }
                }
                let joined = union_rect(self.pending[best.0].rect, self.pending[best.1].rect);
                let earliest = self.pending[best.0].since.min(self.pending[best.1].since);
                self.pending[best.0] = PendingRect {
                    rect: joined,
                    since: earliest,
                };
                self.pending.swap_remove(best.1);
            }
        }

        fn subtract_pending(&mut self, hole: Rect) {
            if self.pending.is_empty() || hole.size.w == 0 || hole.size.h == 0 {
                return;
            }
            let mut next = Vec::with_capacity(self.pending.len());
            let mut parts = Vec::with_capacity(4);
            for entry in self.pending.drain(..) {
                parts.clear();
                subtract_into(entry.rect, hole, &mut parts);
                for rect in parts.drain(..) {
                    next.push(PendingRect {
                        rect,
                        since: entry.since,
                    });
                }
            }
            self.pending = next;
        }

        fn earliest_overlapping_since(&self, r: Rect) -> Option<Instant> {
            let rb = rect_bounds(r);
            self.pending
                .iter()
                .filter(|p| bounds_intersect(rect_bounds(p.rect), rb))
                .map(|p| p.since)
                .min()
        }

        /// Capture exact lossless pre-frame repair patches for ALL prior-frame
        /// `pending` regions whenever `ops` contains any `Copy { src: ROOT,
        /// dst != ROOT }` (covering direct and transitive `ROOT -> ROOT ->
        /// offscreen` readbacks before `shadow.compact` mutates `shadow`).
        /// Intentionally does not subtract same-frame `Patch`/`Fill` ops, as
        /// `delta` may omit or rewrite them.
        pub(super) fn capture_readback_repairs(&self, shadow: &Desktop, ops: &[Op]) -> Vec<Op> {
            if self.pending.is_empty() {
                return Vec::new();
            }
            let has_readback = ops
                .iter()
                .any(|op| matches!(op, Op::Copy { src: ROOT, dst, .. } if *dst != ROOT));
            if !has_readback {
                return Vec::new();
            }
            let Some((canvas, root_bgra)) = shadow.image() else {
                return Vec::new();
            };
            self.pending
                .iter()
                .filter_map(|p| extract_patch_from_root(canvas, root_bgra, p.rect))
                .collect()
        }

        /// Downgrade eligible large `ROOT` `Op::Patch` ops to half-res
        /// `Op::PreviewPatch` while maintaining exact pending-lossless tracking
        /// and enforcing a conservative lossless barrier before any
        /// `Copy { src: ROOT, dst != ROOT }`.
        ///
        /// Returns `false` (leaving `frame.ops` and `self.pending` untouched)
        /// when `pre_repairs` cannot ALL fit within `MAX_OPS` and
        /// `max_body.min(MAX_BODY)`, signaling the caller to emit a lossless
        /// baseline reset instead of accepting partial repairs.
        #[must_use]
        pub(super) fn apply_to_frame(
            &mut self,
            frame: &mut Frame,
            signal: PreviewSignal,
            now: Instant,
            allow_preview: bool,
            mut pre_repairs: Vec<Op>,
            max_body: usize,
        ) -> bool {
            if frame.base == 0 {
                self.clear();
                return true;
            }
            // Never accept partial pre-frame repairs: verify every required
            // repair fits alongside `frame.ops` before mutating any state.
            if !pre_repairs.is_empty() {
                let body_limit = max_body.min(MAX_BODY);
                let cur_ops: usize = frame
                    .ops
                    .iter()
                    .map(|op| match op {
                        Op::Copy { rects, .. } => rects.len().max(1),
                        _ => 1,
                    })
                    .sum();
                let Ok(cur_ops_bytes) = frame.ops.iter().try_fold(20usize, |acc, op| {
                    estimate_op_body_bytes(op).map(|c| acc.saturating_add(c))
                }) else {
                    return false;
                };
                let mut rem_ops = match MAX_OPS.checked_sub(cur_ops) {
                    Some(n) => n,
                    None => return false,
                };
                let mut rem_bytes = match body_limit.checked_sub(cur_ops_bytes) {
                    Some(n) => n,
                    None => return false,
                };
                for rep in &pre_repairs {
                    if rem_ops == 0 {
                        return false;
                    }
                    let Ok(cost) = estimate_op_body_bytes(rep) else {
                        return false;
                    };
                    if cost > rem_bytes {
                        return false;
                    }
                    rem_ops -= 1;
                    rem_bytes -= cost;
                }
                // Subtract all prepended repairs from `pending` BEFORE
                // processing this frame's own updates so a same-frame
                // re-preview on the same region isn't accidentally cleared.
                for rep in &pre_repairs {
                    if let Op::Patch {
                        dst: ROOT, rect, ..
                    } = rep
                    {
                        self.subtract_pending(*rect);
                    }
                }
            }
            // Whenever a frame contains ANY `Copy { src: ROOT, dst != ROOT }`,
            // conservatively disable all `PreviewPatch` emission before that
            // offscreen save to prevent transitive `A -> B -> offscreen`
            // contamination.
            let last_readback_idx = frame
                .ops
                .iter()
                .rposition(|op| matches!(op, Op::Copy { src: ROOT, dst, .. } if *dst != ROOT));
            for (i, op) in frame.ops.iter_mut().enumerate() {
                match op {
                    Op::Patch {
                        dst: ROOT,
                        rect,
                        bgra,
                    } => {
                        let r = *rect;
                        let hits_barrier = last_readback_idx.is_some_and(|j| i < j);
                        if allow_preview
                            && !hits_barrier
                            && (signal.congested || signal.high_churn)
                            && r.size.w >= MIN_PREVIEW_SIDE
                            && r.size.h >= MIN_PREVIEW_SIDE
                            && let Ok((sample_size, data)) = downsample_2x2_box(r.size, bgra)
                            && should_emit_preview(r, signal, data.len(), bgra.len())
                        {
                            *op = Op::PreviewPatch {
                                dst: ROOT,
                                rect: r,
                                sample_size,
                                data,
                            };
                            // Refreshing a region with a brand new preview starts a fresh 80 ms timer.
                            self.subtract_pending(r);
                            self.add_pending(r, now);
                        } else {
                            self.subtract_pending(r);
                        }
                    }
                    Op::PreviewPatch {
                        dst: ROOT, rect, ..
                    } => {
                        let r = *rect;
                        self.subtract_pending(r);
                        self.add_pending(r, now);
                    }
                    Op::Fill {
                        dst: ROOT, rect, ..
                    } => {
                        self.subtract_pending(*rect);
                    }
                    Op::Copy {
                        src,
                        dst: ROOT,
                        rects,
                    } => {
                        if *src != ROOT {
                            for b in rects.iter() {
                                self.subtract_pending(b.to);
                            }
                        } else {
                            // Evaluate source overlap against pre-Copy pending state.
                            let sources: Vec<Option<Instant>> = rects
                                .iter()
                                .map(|b| {
                                    self.earliest_overlapping_since(Rect {
                                        x: b.sx,
                                        y: b.sy,
                                        size: b.to.size,
                                    })
                                })
                                .collect();
                            for (b, copied_since) in rects.iter().zip(sources) {
                                if let Some(since) = copied_since {
                                    self.add_pending(b.to, since);
                                } else {
                                    self.subtract_pending(b.to);
                                }
                            }
                        }
                    }
                    Op::Scroll(patch) => {
                        let r = patch.rect();
                        let rb = rect_bounds(r);
                        let (dx, dy) = patch.offset();
                        let shifted = shift_bounds(rb, i64::from(dx), i64::from(dy));
                        let propagated: Vec<PendingRect> = match intersect_bounds(rb, shifted) {
                            Some(src_box) => self
                                .pending
                                .iter()
                                .filter_map(|p| {
                                    let hit = intersect_bounds(rect_bounds(p.rect), src_box)?;
                                    let dst_box = intersect_bounds(
                                        shift_bounds(hit, -i64::from(dx), -i64::from(dy)),
                                        rb,
                                    )?;
                                    let dst_rect =
                                        to_rect(dst_box.0, dst_box.1, dst_box.2, dst_box.3)?;
                                    Some(PendingRect {
                                        rect: dst_rect,
                                        since: p.since,
                                    })
                                })
                                .collect(),
                            None => Vec::new(),
                        };
                        self.subtract_pending(r);
                        for pr in propagated {
                            self.add_pending(pr.rect, pr.since);
                        }
                    }
                    _ => {}
                }
            }
            if !pre_repairs.is_empty() {
                pre_repairs.append(&mut frame.ops);
                frame.ops = pre_repairs;
            }
            true
        }

        /// Append exact lossless `Op::Patch` ops from `shadow` for pending
        /// regions that have waited `>= IDLE_CONVERGENCE_DELAY` (`80 ms`) even
        /// when unrelated small updates keep arriving, avoiding starvation.
        pub(super) fn append_due_convergence_ops(
            &mut self,
            shadow: &Desktop,
            frame: &mut Frame,
            now: Instant,
            max_body: usize,
        ) -> Result<usize> {
            if !self.convergence_due(now) {
                return Ok(0);
            }
            let Some((canvas, root_bgra)) = shadow.image() else {
                self.pending.clear();
                return Ok(0);
            };
            let body_limit = max_body.min(MAX_BODY);
            let cur_ops: usize = frame
                .ops
                .iter()
                .map(|op| match op {
                    Op::Copy { rects, .. } => rects.len().max(1),
                    _ => 1,
                })
                .sum();
            let cur_bytes: usize = 20usize
                + frame
                    .ops
                    .iter()
                    .filter_map(|op| estimate_op_body_bytes(op).ok())
                    .sum::<usize>();
            let mut rem_ops = MAX_OPS.saturating_sub(cur_ops);
            let mut rem_bytes = body_limit.saturating_sub(cur_bytes);
            let mut emitted = 0usize;
            let mut leftover = Vec::new();
            for entry in self.pending.drain(..) {
                if now < entry.since + IDLE_CONVERGENCE_DELAY {
                    leftover.push(entry);
                    continue;
                }
                let rect = entry.rect;
                let x0 = rect.x.max(0);
                let y0 = rect.y.max(0);
                let x1 =
                    (i64::from(rect.x) + i64::from(rect.size.w)).min(i64::from(canvas.w)) as i32;
                let y1 =
                    (i64::from(rect.y) + i64::from(rect.size.h)).min(i64::from(canvas.h)) as i32;
                if x0 >= x1 || y0 >= y1 {
                    continue;
                }
                let rw = (x1 - x0) as u32;
                let rh = (y1 - y0) as u32;
                let row_bytes = rw as usize * 4;
                if rem_ops == 0 || rem_bytes < 24 + row_bytes {
                    leftover.push(PendingRect {
                        rect: Rect {
                            x: x0,
                            y: y0,
                            size: Size { w: rw, h: rh },
                        },
                        since: entry.since,
                    });
                    continue;
                }
                let max_rows = ((rem_bytes - 24) / row_bytes).min(rh as usize) as u32;
                let emit_h = max_rows.max(1);
                let emit_rect = Rect {
                    x: x0,
                    y: y0,
                    size: Size { w: rw, h: emit_h },
                };
                if let Some(op) = extract_patch_from_root(canvas, root_bgra, emit_rect) {
                    let cost = estimate_op_body_bytes(&op)?;
                    rem_ops = rem_ops.saturating_sub(1);
                    rem_bytes = rem_bytes.saturating_sub(cost);
                    frame.ops.push(op);
                    emitted += 1;
                }
                if emit_h < rh {
                    leftover.push(PendingRect {
                        rect: Rect {
                            x: x0,
                            y: y0 + emit_h as i32,
                            size: Size {
                                w: rw,
                                h: rh - emit_h,
                            },
                        },
                        since: entry.since,
                    });
                }
            }
            self.pending = leftover;
            Ok(emitted)
        }

        /// Emit exact bit-exact `Op::Patch` ops from `shadow` covering due
        /// pending preview regions within `max_body.min(MAX_BODY)`, slicing
        /// large rects into row strips when necessary so convergence never
        /// fails with Limit.
        pub(super) fn take_convergence_frame(
            &mut self,
            shadow: &Desktop,
            epoch: u64,
            base: u64,
            next_seq: u64,
            now: Instant,
            max_body: usize,
        ) -> Result<Option<Frame>> {
            let Some((canvas, _)) = shadow.image() else {
                self.pending.clear();
                return Ok(None);
            };
            let mut conv = Frame {
                stamp: Stamp {
                    epoch,
                    frame: next_seq,
                },
                base,
                size: canvas,
                ops: Vec::new(),
            };
            let emitted = self.append_due_convergence_ops(shadow, &mut conv, now, max_body)?;
            Ok((emitted > 0).then_some(conv))
        }
    }
}

fn needs_server_fallback_baseline(server_layer_fallback: bool, capture: &Capture) -> bool {
    server_layer_fallback
        && capture.frame.base != 0
        && (capture.layers.is_some() || !capture.alpha_runs.is_empty())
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
    use xb_capture::BoundedFrame;
    match capture.into_bounded_frame(alpha_dict, alpha_enabled, layers_enabled, max_body) {
        Ok(BoundedFrame::Overflow(cap)) if cap.layers.is_some() => Ok(Phase2Convert::Overflow(cap)),
        Ok(BoundedFrame::Overflow(_)) => Ok(Phase2Convert::Fallback),
        Ok(BoundedFrame::Ready(frame, scene_meta)) => Ok(Phase2Convert::Ready {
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
    strict_lossless: bool,
    costs: stats::Costs,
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
    force_next_capture_reset: bool,
    last_emitted_scene: Vec<xb_protocol::LayerPlacement>,
    max_body: usize,
    sequence: u64,
    audit: Desktop,
    shadow: Option<Desktop>,
    scroll: bool,
    layer_copy: bool,
    slices_enabled: bool,
    interactive_move: bool,
    layer: Option<Underlay>,
    image_cache: Option<ResidualCache>,
    image_pool: Option<xb_capture::ImagePool>,
    recycle_bufs: Vec<Vec<u8>>,
    merge_moves: bool,
    xeda: bool,
    compression: CompressionMode,
    auto_cost_selection: bool,
    pending_split_snapshot: Option<(Compression, Option<u64>)>,
    codec_scratch: LiveCodecScratch,
    stream_reset_pending: bool,
    rate: Option<Arc<Mutex<RateEstimator>>>,
    shadow_predictor: Option<xb_protocol::live::ShadowTierPredictor>,
    preview: progressive::PreviewState,
}

pub(super) struct Renderer {
    pub wake: Option<Wake>,
    has_stats: bool,
    wants_flow: bool,
    transport: Option<stats::Transport>,
    last_size: Option<xb_protocol::Size>,
    convergence_deadline: Option<Instant>,
    rate: Option<Arc<Mutex<RateEstimator>>>,
    worker: RenderWorker<RenderCore>,
}

impl Renderer {
    pub fn new(
        epoch: u64,
        options: &RenderOptions,
        neg: xb_protocol::control::Negotiated,
    ) -> Result<Self> {
        let rate = Some(Arc::new(Mutex::new(RateEstimator::default())));
        let has_stats = options.stats.is_some();
        let mut core = RenderCore::new(epoch, options, rate.clone())?;
        let wants_flow = has_stats || core.shadow_predictor.is_some();
        let transport = core.stats.as_ref().map(stats::Observer::transport);
        core.max_body = (neg.max_body as usize).min(MAX_BODY);
        core.layer_copy = neg.has(xb_protocol::control::FEAT_LAYER_COPY);
        core.interactive_move = neg.has(xb_protocol::control::FEAT_INTERACTIVE_MOVE)
            && !options.strict_lossless
            && crate::display::env_flag_enabled("XB_INTERACTIVE_MOVE", true);
        core.slices_enabled = neg.has(xb_protocol::control::FEAT_XBR3_SLICES)
            && crate::display::env_flag_enabled("XB_XBR3_SLICES", true);
        core.codec_scratch.set_encode_timing(wants_flow);
        core.codec_scratch
            .set_lz4_blocks(neg.has(xb_protocol::control::FEAT_LZ4_BLOCKS));
        let fine_blocks = neg.has(xb_protocol::control::FEAT_LZ4_FINE_BLOCKS)
            && crate::display::env_flag_enabled("XB_LZ4_FINE_BLOCKS", true);
        core.codec_scratch.set_lz4_fine_blocks(fine_blocks);
        if !crate::display::env_flag_enabled("XB_LZ4_POOL", true) {
            core.codec_scratch.set_lz4_pool(false);
        }
        let worker = RenderWorker::spawn(format!("xb-render-{epoch}"), core)?;
        Ok(Self {
            wake: None,
            has_stats,
            wants_flow,
            transport,
            last_size: None,
            convergence_deadline: None,
            rate,
            worker,
        })
    }

    pub(super) fn transport(&self) -> Option<stats::Transport> {
        self.transport.clone()
    }

    pub(super) fn convergence_deadline(&self) -> Option<Instant> {
        self.convergence_deadline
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

    pub(super) fn wants_flow(&self) -> bool {
        self.wants_flow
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
        self.convergence_deadline = reply.convergence_deadline;
        Ok((self, reply.update))
    }
}

const SLICE_TRIGGER_RAW_BYTES: usize = 2 * 1024 * 1024;
const SLICE_TARGET_RAW_BYTES: usize = 1536 * 1024;
const SLICE_BAND_ROWS: u32 = 256;
const SLICE_MIN_TAIL_ROWS: u32 = 128;

fn split_frame_into_slices(frame: &Frame) -> Option<Vec<Frame>> {
    if frame.ops.is_empty() {
        return None;
    }
    let mut total_est = 0usize;
    for op in &frame.ops {
        total_est = total_est.saturating_add(estimate_op_body_bytes(op).ok()?);
    }
    if total_est < SLICE_TRIGGER_RAW_BYTES {
        return None;
    }

    let mut slices: Vec<Frame> = Vec::with_capacity(total_est.div_ceil(SLICE_TARGET_RAW_BYTES) + 1);
    let mut cur_ops: Vec<Op> = Vec::new();
    let mut cur_bytes = 0usize;
    let flush = |slices: &mut Vec<Frame>, cur_ops: &mut Vec<Op>, cur_bytes: &mut usize| {
        if !cur_ops.is_empty() {
            slices.push(Frame {
                stamp: frame.stamp,
                base: frame.base,
                size: frame.size,
                ops: std::mem::take(cur_ops),
            });
            *cur_bytes = 0;
        }
    };

    for op in &frame.ops {
        match op {
            Op::Patch { dst, rect, bgra }
                if rect.size.h >= SLICE_BAND_ROWS + SLICE_MIN_TAIL_ROWS
                    && bgra.len() >= 512 * 1024 =>
            {
                let row_bytes = rect.size.w as usize * 4;
                if row_bytes == 0 || bgra.len() != row_bytes * rect.size.h as usize {
                    let est = estimate_op_body_bytes(op).ok()?;
                    if !cur_ops.is_empty() && cur_bytes + est > SLICE_TARGET_RAW_BYTES {
                        flush(&mut slices, &mut cur_ops, &mut cur_bytes);
                    }
                    cur_ops.push(op.clone());
                    cur_bytes = cur_bytes.saturating_add(est);
                    continue;
                }
                let mut y_off = 0u32;
                while y_off < rect.size.h {
                    let rem = rect.size.h - y_off;
                    let band_h = if rem < SLICE_BAND_ROWS + SLICE_MIN_TAIL_ROWS {
                        rem
                    } else {
                        SLICE_BAND_ROWS
                    };
                    let start = y_off as usize * row_bytes;
                    let end = (y_off + band_h) as usize * row_bytes;
                    let band_len = end - start;
                    if !cur_ops.is_empty() && cur_bytes + band_len > SLICE_TARGET_RAW_BYTES {
                        flush(&mut slices, &mut cur_ops, &mut cur_bytes);
                    }
                    cur_ops.push(Op::Patch {
                        dst: *dst,
                        rect: Rect {
                            x: rect.x,
                            y: rect.y + y_off as i32,
                            size: Size {
                                w: rect.size.w,
                                h: band_h,
                            },
                        },
                        bgra: bgra[start..end].to_vec(),
                    });
                    cur_bytes = cur_bytes.saturating_add(band_len);
                    if cur_bytes >= SLICE_TARGET_RAW_BYTES {
                        flush(&mut slices, &mut cur_ops, &mut cur_bytes);
                    }
                    y_off += band_h;
                }
            }
            Op::UpdateLayer { layer, rect, data }
                if rect.size.h >= SLICE_BAND_ROWS + SLICE_MIN_TAIL_ROWS
                    && data.len() >= 512 * 1024 =>
            {
                let row_bytes = rect.size.w as usize * 4;
                if row_bytes == 0 || data.len() != row_bytes * rect.size.h as usize {
                    let est = estimate_op_body_bytes(op).ok()?;
                    if !cur_ops.is_empty() && cur_bytes + est > SLICE_TARGET_RAW_BYTES {
                        flush(&mut slices, &mut cur_ops, &mut cur_bytes);
                    }
                    cur_ops.push(op.clone());
                    cur_bytes = cur_bytes.saturating_add(est);
                    continue;
                }
                let mut y_off = 0u32;
                while y_off < rect.size.h {
                    let rem = rect.size.h - y_off;
                    let band_h = if rem < SLICE_BAND_ROWS + SLICE_MIN_TAIL_ROWS {
                        rem
                    } else {
                        SLICE_BAND_ROWS
                    };
                    let start = y_off as usize * row_bytes;
                    let end = (y_off + band_h) as usize * row_bytes;
                    let band_len = end - start;
                    if !cur_ops.is_empty() && cur_bytes + band_len > SLICE_TARGET_RAW_BYTES {
                        flush(&mut slices, &mut cur_ops, &mut cur_bytes);
                    }
                    cur_ops.push(Op::UpdateLayer {
                        layer: *layer,
                        rect: Rect {
                            x: rect.x,
                            y: rect.y + y_off as i32,
                            size: Size {
                                w: rect.size.w,
                                h: band_h,
                            },
                        },
                        data: data[start..end].to_vec(),
                    });
                    cur_bytes = cur_bytes.saturating_add(band_len);
                    if cur_bytes >= SLICE_TARGET_RAW_BYTES {
                        flush(&mut slices, &mut cur_ops, &mut cur_bytes);
                    }
                    y_off += band_h;
                }
            }
            _ => {
                let est = estimate_op_body_bytes(op).ok()?;
                if !cur_ops.is_empty() && cur_bytes + est > SLICE_TARGET_RAW_BYTES {
                    flush(&mut slices, &mut cur_ops, &mut cur_bytes);
                }
                cur_ops.push(op.clone());
                cur_bytes = cur_bytes.saturating_add(est);
                if cur_bytes >= SLICE_TARGET_RAW_BYTES {
                    flush(&mut slices, &mut cur_ops, &mut cur_bytes);
                }
            }
        }
    }
    flush(&mut slices, &mut cur_ops, &mut cur_bytes);
    (slices.len() >= 2).then_some(slices)
}

impl RenderCore {
    fn new(
        epoch: u64,
        options: &RenderOptions,
        rate: Option<Arc<Mutex<RateEstimator>>>,
    ) -> Result<Self> {
        let predictor_on = crate::display::env_flag_enabled("XB_SHADOW_PREDICTOR", true);
        let auto_cost_on = crate::display::env_flag_enabled("XB_AUTO_TIER_COST", true);
        Self::new_with_flags(epoch, options, rate, predictor_on, auto_cost_on)
    }

    fn new_with_flags(
        epoch: u64,
        options: &RenderOptions,
        rate: Option<Arc<Mutex<RateEstimator>>>,
        predictor_on: bool,
        auto_cost_on: bool,
    ) -> Result<Self> {
        let auto_cost_selection =
            options.compression == CompressionMode::Auto && predictor_on && auto_cost_on;
        let shadow_predictor = (auto_cost_selection || (options.stats.is_some() && predictor_on))
            .then(xb_protocol::live::ShadowTierPredictor::new);
        let track_codec = options.stats.is_some() || shadow_predictor.is_some();
        let mut codec_scratch = LiveCodecScratch::new();
        codec_scratch.set_encode_timing(track_codec);
        Ok(Self {
            stats: options.stats.as_ref().map(stats::Log::attach),
            strict_lossless: options.strict_lossless,
            costs: stats::Costs::default(),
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
            force_next_capture_reset: false,
            last_emitted_scene: Vec::new(),
            max_body: MAX_BODY,
            sequence: 0,
            audit: Desktop::new(epoch)?,
            shadow: options.delta.then(|| Desktop::new(epoch)).transpose()?,
            layer: None,
            image_cache: options.image_cache.then(ResidualCache::new),
            image_pool: None,
            recycle_bufs: Vec::new(),
            merge_moves: options.merge_moves,
            scroll: options.scroll,
            layer_copy: false,
            slices_enabled: false,
            interactive_move: false,
            xeda: options.xeda,
            compression: options.compression,
            auto_cost_selection,
            pending_split_snapshot: None,
            codec_scratch,
            stream_reset_pending: true,
            rate,
            shadow_predictor,
            preview: progressive::PreviewState::default(),
        })
    }

    fn snapshot_update_compression(&mut self) -> (Compression, Option<u64>) {
        let track_codec = self.stats.is_some() || self.shadow_predictor.is_some();
        let (fallback_auto, estimated_bps) =
            if self.compression == CompressionMode::Auto || track_codec {
                self.rate
                    .as_ref()
                    .and_then(|t| t.lock().ok())
                    .map_or((Compression::Lz4, None), |r| {
                        (r.select(), r.estimated_bytes_per_sec())
                    })
            } else {
                (Compression::Lz4, None)
            };
        let tier = match self.compression {
            CompressionMode::Lz4 => Compression::Lz4,
            CompressionMode::Zstd1 => Compression::Zstd1,
            CompressionMode::Zstd4 => Compression::Zstd4,
            CompressionMode::Auto => {
                if self.auto_cost_selection
                    && let Some(pred) = self.shadow_predictor.as_mut()
                {
                    pred.select_tier(estimated_bps, fallback_auto, &self.codec_scratch)
                } else {
                    fallback_auto
                }
            }
        };
        if track_codec {
            self.costs.tier = Some(tier);
            self.costs.rate = estimated_bps;
        }
        (tier, estimated_bps)
    }

    fn encode_reliable_frame_with_tier(
        &mut self,
        frame: &Frame,
        tier: Compression,
    ) -> Result<Packet> {
        let reset_stream = std::mem::take(&mut self.stream_reset_pending) || frame.base == 0;
        let res = encode_live_streaming_with_scratch(
            frame,
            self.xeda,
            tier,
            reset_stream,
            &mut self.codec_scratch,
        );
        if res.is_err() {
            self.stream_reset_pending = true;
        } else {
            self.record_encode_times();
        }
        res.map_err(Into::into)
    }

    fn encode_reliable_frame(&mut self, frame: &Frame) -> Result<Packet> {
        // When paired after `encode_ephemeral_preview`, reuse the single logical
        // update `(tier, rate)` snapshot so an interleaved `Receipt` on the reader
        // task cannot overwrite `costs.tier` / `costs.rate` on the zero-op marker.
        let tier = if frame.ops.is_empty()
            && let Some((snap_tier, _)) = self.pending_split_snapshot.take()
        {
            snap_tier
        } else {
            self.pending_split_snapshot = None;
            self.snapshot_update_compression().0
        };
        self.encode_reliable_frame_with_tier(frame, tier)
    }

    // A split preview and its reliable marker are two encodes for one sample.
    fn record_encode_times(&mut self) {
        if self.stats.is_some() || self.shadow_predictor.is_some() {
            let (serialize, compress) = self.codec_scratch.encode_times_us();
            let (raw_bytes, lz4_blocks) = self.codec_scratch.encode_meta();
            self.costs.serialize_us += serialize;
            self.costs.compress_us += compress;
            self.costs.raw_bytes += raw_bytes;
            self.costs.lz4_blocks = self.costs.lz4_blocks.max(lz4_blocks);
        }
    }

    fn finish_frame_telemetry(
        &mut self,
        mut measurement: Option<stats::Sample>,
        planned: Option<&Frame>,
        update: &Update,
        flow: stats::Flow,
        now: Instant,
    ) -> Result<()> {
        self.pending_split_snapshot = None;
        if let Some(s) = &mut measurement {
            s.mark_encoded();
        }
        if let Some(frame) = planned
            && let Some(predictor) = self.shadow_predictor.as_mut()
            && let Some(active_tier) = self.costs.tier
        {
            let aux_wire = update.cursor.as_ref().map_or(0, Update::packet_wire_bytes)
                + update.assist.as_ref().map_or(0, Update::packet_wire_bytes);
            let (raw_bytes, compressed_body_bytes, extra_wire_bytes, allow_probe) =
                if let Some(preview_pkt) = &update.preview {
                    (
                        self.costs.raw_bytes.saturating_sub(update.image.body.len()),
                        preview_pkt.body.len(),
                        aux_wire + Update::packet_wire_bytes(&update.image),
                        false,
                    )
                } else {
                    let slices_body: usize = update.slices.iter().map(|p| p.body.len()).sum();
                    (
                        self.costs.raw_bytes,
                        slices_body + update.image.body.len(),
                        aux_wire + update.slices.len() * HEADER,
                        !flow.congested && flow.deferred == 0 && flow.pending == 0,
                    )
                };
            self.costs.shadow = predictor.observe_and_predict(
                xb_protocol::live::ShadowFrameObs {
                    frame: update.image.stamp.frame,
                    is_reset: frame.base == 0,
                    active_tier,
                    raw_bytes,
                    compressed_body_bytes,
                    extra_wire_bytes,
                    serialize_us: self.costs.serialize_us,
                    outer_compress_us: self.costs.compress_us,
                    estimated_bps: self.costs.rate,
                    applied_frame: flow.applied.frame,
                    client_process_us: flow.applied.elapsed_us,
                    allow_probe,
                    now,
                },
                &self.codec_scratch,
            );
        }
        if let (Some(log), Some(s)) = (self.stats.as_ref(), measurement) {
            log.finish(s, planned, update, &self.costs)?;
        }
        Ok(())
    }

    fn encode_ephemeral_preview_with_tier(
        &mut self,
        frame: &Frame,
        tier: Compression,
    ) -> Result<Packet> {
        let packet =
            encode_preview_live_with_scratch(frame, self.xeda, tier, &mut self.codec_scratch)?;
        self.record_encode_times();
        Ok(packet)
    }

    pub(super) fn encode_ephemeral_preview(&mut self, frame: &Frame) -> Result<Packet> {
        let snap = self.snapshot_update_compression();
        let pkt = self.encode_ephemeral_preview_with_tier(frame, snap.0)?;
        self.pending_split_snapshot = Some(snap);
        Ok(pkt)
    }

    fn add_move_hint(&self, f: &mut Frame, delta: &DeltaStats, dragging: bool) {
        // Attach only after shadow validation, and never to resets or pixel updates.
        if self.interactive_move
            && !self.strict_lossless
            && dragging
            && let Some(h) = delta.moved_layer
            && delta.scene_moves == 1
            && f.base != 0
            && matches!(f.ops.as_slice(), [Op::SetScene(ps)] if ps.iter().filter(|p|p.layer==h).count()==1)
        {
            f.ops.push(Op::InteractiveMove(h));
        }
    }

    fn encode_reliable_slices(&mut self, frame: &Frame) -> Result<(Vec<Packet>, Packet)> {
        if self.slices_enabled
            && let Some(slice_frames) = split_frame_into_slices(frame)
        {
            self.pending_split_snapshot = None;
            let tier = self.snapshot_update_compression().0;
            let first_reset = std::mem::take(&mut self.stream_reset_pending) || frame.base == 0;
            let total = slice_frames.len();
            let mut slices = Vec::with_capacity(total.saturating_sub(1));
            for (idx, sf) in slice_frames.iter().enumerate() {
                let tag = if idx + 1 == total {
                    xb_protocol::FRAME
                } else {
                    xb_protocol::FRAME_SLICE
                };
                let force_reset = idx == 0 && first_reset;
                match encode_live_slice_streaming_with_scratch(
                    tag,
                    sf,
                    self.xeda,
                    tier,
                    force_reset,
                    &mut self.codec_scratch,
                ) {
                    Ok(pkt) => {
                        self.record_encode_times();
                        if idx + 1 == total {
                            return Ok((slices, pkt));
                        }
                        slices.push(pkt);
                    }
                    Err(err) => {
                        self.stream_reset_pending = true;
                        return Err(err.into());
                    }
                }
            }
        }
        Ok((Vec::new(), self.encode_reliable_frame(frame)?))
    }

    fn encode_update_packets(
        &mut self,
        frame: &Frame,
        ephemeral_preview: bool,
    ) -> Result<(Option<Packet>, Vec<Packet>, Packet)> {
        self.pending_split_snapshot = None;
        let is_pure_preview = frame.base != 0
            && !frame.ops.is_empty()
            && frame
                .ops
                .iter()
                .all(|op| matches!(op, Op::PreviewPatch { .. }));
        if ephemeral_preview
            && is_pure_preview
            && let Ok(preview_pkt) = self.encode_ephemeral_preview(frame)
        {
            let marker = Frame {
                stamp: frame.stamp,
                base: frame.base,
                size: frame.size,
                ops: Vec::new(),
            };
            return Ok((
                Some(preview_pkt),
                Vec::new(),
                self.encode_reliable_frame(&marker)?,
            ));
        }
        let (slices, image) = self.encode_reliable_slices(frame)?;
        Ok((None, slices, image))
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
        self.costs = stats::Costs::default();
        self.pending_split_snapshot = None;
        let started = self.stats.as_ref().map(|_| Instant::now());
        let need_shadow_init = lease_for_sample.hub.total_viewers() > 1 && self.shadow.is_none();
        if need_shadow_init {
            self.shadow = Some(Desktop::new(previous.epoch)?);
        }
        let mut wake_update = None;
        let (mut capture, mut reference, cursor, current_assist) = {
            let mut device = display.lock().unwrap();
            // A disconnected reader can cancel this request while the
            // worker is still waiting for the display lock.
            ensure!(*active.borrow(), "retired capture");
            ensure!(!stop.load(Ordering::Acquire), "render worker stopped");
            let reset = previous.frame == 0;
            if reset || resized || self.image_pool.is_none() {
                self.image_pool = device.image_pool();
            }
            if reset {
                wake_update = Some(device.wake());
                self.masks = device.masks_enabled().then(MaskHistory::default);
                self.alpha_enabled = device.alpha_enabled();
                self.layers_enabled = device.layers_enabled();
                self.in_layer_fallback = false;
                self.server_layer_fallback = false;
                self.force_next_capture_reset = false;
                self.last_emitted_scene.clear();
                self.alpha_dict.clear();
                self.preview.clear();
                if let Some(pred) = self.shadow_predictor.as_mut() {
                    pred.reset_epoch();
                }
            }
            let arm = matches!(sample, Sample::Window { arm: true, .. });
            let sampled = lease_for_sample.sample(
                &mut device,
                previous,
                resized || self.force_next_capture_reset,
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
        if self.stats.is_some() {
            self.costs.capture(&capture);
        }
        // After a server-side layer overflow reset or oversized repair fallback,
        // never let incremental deltas pass through to plan_converted.
        if (self.force_next_capture_reset && capture.frame.base != 0)
            || needs_server_fallback_baseline(self.server_layer_fallback, &capture)
        {
            let (fresh_cap, fresh_ref) = {
                let mut device = display.lock().unwrap();
                ensure!(*active.borrow(), "retired capture");
                ensure!(!stop.load(Ordering::Acquire), "render worker stopped");
                let arm = matches!(sample, Sample::Window { arm: true, .. });
                device.update(previous.epoch, true, &[], arm)?
            };
            capture = fresh_cap;
            if self.stats.is_some() {
                self.costs.capture(&capture);
            }
            reference = fresh_ref;
        }
        if resized || previous.frame == 0 || capture.frame.base == 0 {
            self.alpha_dict.clear();
            self.last_emitted_scene.clear();
            self.preview.clear();
            self.force_next_capture_reset = false;
            self.stream_reset_pending = true;
            if resized || previous.frame == 0 {
                self.server_layer_fallback = false;
            }
        }
        let now = Instant::now();
        let base_signal = progressive::PreviewSignal {
            congested: matches!(
                sample,
                Sample::Window {
                    flow: stats::Flow {
                        congested: true,
                        ..
                    },
                    ..
                }
            ),
            high_churn: false,
        };
        let move_groups = capture.move_groups;
        let redirected_subtrees = capture.redirected_subtrees;
        let stopped_after = capture.stopped_after;
        let flow = match sample {
            Sample::Window { flow, .. } => flow,
            Sample::Poll(_) => stats::Flow::default(),
        };
        let mut measurement = self
            .stats
            .as_ref()
            .zip(started)
            .map(|(log, start)| log.sampled(&capture, start, flow))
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
                        if frame.base == 0 {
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
                            self.preview.clear();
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
                            if self.stats.is_some() {
                                self.costs.capture(&fallback_cap);
                            }
                            reference = fallback_ref;
                            self.alpha_dict.clear();
                            self.layer = None;
                            self.last_emitted_scene.clear();
                            self.preview.clear();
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
                        if self.stats.is_some() {
                            self.costs.capture(&fallback_cap);
                        }
                        reference = fallback_ref;
                        self.alpha_dict.clear();
                        self.layer = None;
                        self.last_emitted_scene.clear();
                        self.preview.clear();
                        self.in_layer_fallback = fallback_cap.layer_flags == LAYER_FLAG_FALLBACK;
                        self.server_layer_fallback = false;
                        measurement = self
                            .stats
                            .as_ref()
                            .zip(started)
                            .map(|(log, start)| log.sampled(&fallback_cap, start, flow))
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
            if self.stats.is_some() {
                self.costs.capture(&fallback_cap);
            }
            reference = fallback_ref;
            self.alpha_dict.clear();
            self.layer = None;
            self.last_emitted_scene.clear();
            self.preview.clear();
            self.in_layer_fallback = fallback_cap.layer_flags == LAYER_FLAG_FALLBACK;
            measurement = self
                .stats
                .as_ref()
                .zip(started)
                .map(|(log, start)| log.sampled(&fallback_cap, start, flow))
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
            let (slices, image) = if let Some(frame) = &planned {
                check_frame_body_limit(frame, self.max_body)?;
                if let Sample::Poll(ack) = sample {
                    let _ = ack.send(());
                }
                self.stream_reset_pending = true;
                self.encode_reliable_slices(frame)?
            } else {
                (Vec::new(), idle(previous))
            };
            let update = Update {
                preview: None,
                slices,
                image,
                cursor: self.cursor_packet(cursor, previous)?,
                assist: self.assist_packet(current_assist, previous)?,
                reset: planned.as_ref().is_some_and(|frame| frame.base == 0),
                move_groups: fallback_cap.move_groups,
                motion: fallback_cap.move_groups != 0
                    || delta.scene_moves != 0
                    || delta.translated >= 96 * 96,
            };
            self.finish_frame_telemetry(measurement, planned.as_ref(), &update, flow, now)?;
            if let (Some(pool), Some(mut frame)) = (&self.image_pool, planned) {
                pool.recycle_frame(&mut frame);
            }
            return Ok(RenderReply {
                update,
                wake_update,
                last_size: self.last_size,
                convergence_deadline: self.preview.convergence_deadline(),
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
        let (mut planned, delta) = self.plan_converted_at(
            frame,
            has_phase2,
            scene_meta,
            redirected_subtrees,
            stopped_after,
            reference,
            previous,
            resized || size_changed,
            base_signal,
            now,
        )?;
        if let Some(f) = &mut planned {
            self.add_move_hint(f, &delta, flow.dragging);
        }
        if let Some(s) = &mut measurement {
            s.planned(delta, moves)?;
        }
        ensure!(!stop.load(Ordering::Acquire), "render worker stopped");
        let ephemeral_preview = matches!(
            sample,
            Sample::Window {
                ephemeral_preview: true,
                ..
            }
        );
        let reset = planned.as_ref().is_some_and(|frame| frame.base == 0);
        let (preview, slices, image) = if let Some(frame) = &planned {
            // The ordinary Poll path must read input while encoding,
            // including when the downstream packet is not ready yet.
            if let Sample::Poll(ack) = sample {
                let _ = ack.send(());
            }
            self.encode_update_packets(frame, ephemeral_preview)?
        } else {
            (None, Vec::new(), idle(previous))
        };
        let update = Update {
            preview,
            slices,
            image,
            cursor,
            assist,
            reset,
            move_groups,
            motion: move_groups != 0 || delta.scene_moves != 0 || delta.translated >= 96 * 96,
        };
        self.finish_frame_telemetry(measurement, planned.as_ref(), &update, flow, now)?;
        if let (Some(pool), Some(mut frame)) = (&self.image_pool, planned) {
            pool.recycle_frame(&mut frame);
        }
        Ok(RenderReply {
            update,
            wake_update,
            last_size: self.last_size,
            convergence_deadline: self.preview.convergence_deadline(),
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
        self.plan_at(
            capture,
            reference,
            previous,
            resized,
            progressive::PreviewSignal::default(),
            Instant::now(),
        )
    }

    #[cfg(test)]
    fn plan_at(
        &mut self,
        capture: Capture,
        reference: Option<Vec<u8>>,
        previous: Stamp,
        resized: bool,
        signal: progressive::PreviewSignal,
        now: Instant,
    ) -> Result<(Option<Frame>, DeltaStats)> {
        if resized || previous.frame == 0 || capture.frame.base == 0 {
            self.alpha_dict.clear();
            self.last_emitted_scene.clear();
            self.preview.clear();
            self.force_next_capture_reset = false;
            self.stream_reset_pending = true;
            if resized || previous.frame == 0 {
                self.server_layer_fallback = false;
            }
        }
        if (self.force_next_capture_reset && capture.frame.base != 0)
            || needs_server_fallback_baseline(self.server_layer_fallback, &capture)
        {
            bail!(Error::Reset);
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
                    if frame.base == 0 {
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
                    self.preview.clear();
                    self.server_layer_fallback = true;
                    (mat, false, None)
                }
                Phase2Convert::Fallback => bail!(Error::Limit),
            }
        };
        check_frame_body_limit(&frame, self.max_body)?;
        self.plan_converted_at(
            frame,
            has_phase2,
            scene_meta,
            redirected_subtrees,
            stopped_after,
            reference,
            previous,
            resized,
            signal,
            now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_converted(
        &mut self,
        frame: Frame,
        has_phase2: bool,
        scene_meta: Option<scene::Scene>,
        redirected_subtrees: u32,
        stopped_after: u32,
        reference: Option<Vec<u8>>,
        previous: Stamp,
        resized: bool,
    ) -> Result<(Option<Frame>, DeltaStats)> {
        self.plan_converted_at(
            frame,
            has_phase2,
            scene_meta,
            redirected_subtrees,
            stopped_after,
            reference,
            previous,
            resized,
            progressive::PreviewSignal::default(),
            Instant::now(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_converted_at(
        &mut self,
        mut frame: Frame,
        has_phase2: bool,
        scene_meta: Option<scene::Scene>,
        redirected_subtrees: u32,
        stopped_after: u32,
        reference: Option<Vec<u8>>,
        previous: Stamp,
        resized: bool,
        base_signal: progressive::PreviewSignal,
        now: Instant,
    ) -> Result<(Option<Frame>, DeltaStats)> {
        let mut delta = DeltaStats::default();
        let mut changed = !frame.ops.is_empty();
        let mut pre_readback_repairs = Vec::new();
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
                let underlay = cache.plan(&mut frame, scene_meta)?;
                self.costs.underlay_tested = underlay.tested;
                self.costs.underlay_restored = underlay.restored;
                underlay.movement
            } else {
                None
            };
            if let Some(history) = &self.masks {
                masks::reuse(&mut frame, history)?;
            }
            if frame.base != 0
                && let Some(replica) = &self.shadow
            {
                pre_readback_repairs = self.preview.capture_readback_repairs(replica, &frame.ops);
            }
            if let Some(replica) = &mut self.shadow {
                delta = if self.scroll {
                    if let Some(pool) = &self.image_pool {
                        self.recycle_bufs.clear();
                        let st = replica.compact_motion_with_layers_into(
                            &mut frame,
                            movement,
                            self.layer_copy,
                            &mut self.recycle_bufs,
                        )?;
                        for buf in self.recycle_bufs.drain(..) {
                            pool.recycle(buf);
                        }
                        st
                    } else {
                        replica.compact_motion_with_layers(&mut frame, movement, self.layer_copy)?
                    }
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
                    self.costs.cache = cache.plan(&mut frame)?;
                }
                if frame.base == 0 {
                    self.last_emitted_scene.clear();
                }
                for op in &frame.ops {
                    match op {
                        xb_protocol::Op::DropLayer(h) => {
                            self.last_emitted_scene.retain(|p| p.layer != *h);
                        }
                        xb_protocol::Op::SetScene(placements) => {
                            if frame.base != 0 {
                                // Count wire handles after the residual cache remaps generations.
                                for p in placements {
                                    if self.last_emitted_scene.iter().any(|old| {
                                        old.layer == p.layer && (old.x, old.y) != (p.x, p.y)
                                    }) {
                                        delta.scene_moves += 1;
                                        delta.moved_layer =
                                            (delta.scene_moves == 1).then_some(p.layer);
                                    }
                                }
                            }
                            self.last_emitted_scene.clone_from(placements);
                        }
                        _ => {}
                    }
                }
            }
        }
        let has_reference = reference.is_some();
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
        if changed {
            // This option is immutable for the whole attachment. Starting at
            // the planner keeps both reliable and ephemeral paths exact and
            // never creates repair debt, even with continuous churn.
            if self.strict_lossless {
                ensure!(
                    !frame
                        .ops
                        .iter()
                        .any(|op| matches!(op, Op::PreviewPatch { .. })),
                    "unexpected preview in strict lossless source"
                );
                return Ok((Some(frame), delta));
            }
            let signal = self.preview.observe_frame(now, base_signal);
            let repairs = if frame.base == 0 {
                0
            } else {
                pre_readback_repairs.len()
            };
            if !self.preview.apply_to_frame(
                &mut frame,
                signal,
                now,
                self.shadow.is_some(),
                pre_readback_repairs,
                self.max_body,
            ) {
                let Some((size, bgra)) = self.shadow.as_mut().and_then(Desktop::composited_bgra)
                else {
                    bail!(Error::Reset);
                };
                let mut baseline = Frame {
                    stamp: frame.stamp,
                    base: 0,
                    size,
                    ops: vec![Op::Patch {
                        dst: ROOT,
                        rect: size.full(),
                        bgra: bgra.to_vec(),
                    }],
                };
                check_frame_body_limit(&baseline, self.max_body)?;
                if let Some(cache) = &mut self.image_cache {
                    self.costs.cache = cache.plan(&mut baseline)?;
                }
                if let Some(history) = &mut self.masks {
                    *history = MaskHistory::default();
                }
                self.alpha_dict.clear();
                self.layer = None;
                self.last_emitted_scene.clear();
                self.preview.clear();
                self.force_next_capture_reset = true;
                if has_phase2 {
                    self.server_layer_fallback = true;
                }
                return Ok((Some(baseline), delta));
            }
            let before = frame.ops.len();
            // Flush any pending regions that have waited >= 80 ms even while
            // unrelated small updates keep arriving (prevents starvation).
            if frame.base != 0
                && let Some(shadow) = &self.shadow
            {
                self.preview
                    .append_due_convergence_ops(shadow, &mut frame, now, self.max_body)?;
            }
            self.costs.repairs = repairs + frame.ops.len().saturating_sub(before);
            return Ok((Some(frame), delta));
        }
        if !resized
            && previous.frame != 0
            && previous.frame == self.sequence
            && self.preview.convergence_due(now)
            && let Some(shadow) = &mut self.shadow
        {
            let n = self
                .sequence
                .checked_add(1)
                .context("frame counter exhausted")?;
            if let Some(conv) = self.preview.take_convergence_frame(
                shadow,
                previous.epoch,
                previous.frame,
                n,
                now,
                self.max_body,
            )? {
                shadow.apply(&conv)?;
                if has_reference {
                    self.audit.apply(&conv)?;
                }
                if let Some(layer) = &mut self.layer {
                    layer.advance_convergence(&conv)?;
                }
                self.sequence = n;
                self.costs.repairs = conv.ops.len();
                return Ok((Some(conv), delta));
            }
        }
        Ok((None, delta))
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
            preview: None,
            slices: Vec::new(),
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
            preview: None,
            slices: Vec::new(),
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
            preview: None,
            slices: Vec::new(),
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

        let paired_u = Update {
            preview: Some(Packet {
                tag: xb_protocol::PREVIEW_FRAME,
                flags: 1,
                stamp: Stamp { epoch: 1, frame: 9 },
                body: vec![0u8; 8192],
            }),
            slices: Vec::new(),
            image: Packet {
                tag: xb_protocol::FRAME,
                flags: 0,
                stamp: Stamp { epoch: 1, frame: 9 },
                body: vec![0u8; 20],
            },
            cursor: None,
            assist: None,
            reset: false,
            move_groups: 0,
            motion: false,
        };
        assert_eq!(paired_u.bytes(), HEADER + 20 + HEADER + 8192);
    }

    #[test]
    fn auto_compression_stage2_operates_without_capture_stats() -> Result<()> {
        let opts = RenderOptions::new(
            false,
            false,
            true,
            false,
            CompressionMode::Auto,
            true,
            false,
            None,
        )?;
        // Explicit opt-out flag configurations work deterministically regardless of shell env.
        let legacy_auto = RenderCore::new_with_flags(19, &opts, None, true, false)?;
        assert!(!legacy_auto.auto_cost_selection);
        assert!(legacy_auto.shadow_predictor.is_none());
        let no_pred = RenderCore::new_with_flags(19, &opts, None, false, true)?;
        assert!(!no_pred.auto_cost_selection);
        assert!(no_pred.shadow_predictor.is_none());

        let rate = Arc::new(Mutex::new(RateEstimator::default()));
        let mut core = RenderCore::new_with_flags(19, &opts, Some(rate.clone()), true, true)?;
        assert!(core.stats.is_none());
        assert!(core.auto_cost_selection);
        assert!(core.shadow_predictor.is_some());

        let size = Size { w: 512, h: 256 };
        let mut bgra = Vec::with_capacity(size.pixels()? * 4);
        for y in 0..size.h {
            for x in 0..size.w {
                let wire = ((x / 8) ^ (y / 16)) as u8;
                bgra.extend_from_slice(&[
                    wire.wrapping_mul(29),
                    wire.wrapping_mul(71),
                    x as u8,
                    255,
                ]);
            }
        }
        let f1 = Frame {
            stamp: Stamp {
                epoch: 19,
                frame: 1,
            },
            base: 0,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: bgra.clone(),
            }],
        };
        let pkt1 = core.encode_reliable_frame(&f1)?;
        assert_eq!(pkt1.flags & 0b11, 1); // Cold start without B_eff -> LZ4
        let upd1 = Update {
            preview: None,
            slices: Vec::new(),
            image: pkt1,
            cursor: None,
            assist: None,
            reset: true,
            move_groups: 0,
            motion: false,
        };
        let t0 = Instant::now();
        core.finish_frame_telemetry(None, Some(&f1), &upd1, stats::Flow::default(), t0)?;
        assert_eq!(
            core.shadow_predictor.as_ref().map(|p| p.probes_done()),
            Some(1)
        );

        // Simulate a 10 Mbit/s (1.25 MB/s) link calibration in RateEstimator:
        // 125 KB delivered in 100 ms above unloaded RTT floor.
        {
            let mut r = rate.lock().unwrap();
            r.observe(512, 1_000);
            r.observe(125_000, 101_000);
        }
        let f2 = Frame {
            stamp: Stamp {
                epoch: 19,
                frame: 2,
            },
            base: 1,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra,
            }],
        };
        let pkt2 = core.encode_reliable_frame(&f2)?;
        // Stage-2 switches away from LZ4 into streaming Zstd with ZSTD_STREAM_RESET.
        assert_eq!(pkt2.flags & 0b11, 2);
        assert_ne!(pkt2.flags & xb_protocol::live::ZSTD_STREAM, 0);
        assert_ne!(pkt2.flags & xb_protocol::live::ZSTD_STREAM_RESET, 0);
        Ok(())
    }

    #[test]
    fn auto_compression_high_to_low_rate_after_lan_start_seeds_zstd_without_lz4_bounce()
    -> Result<()> {
        let set_bps = |r: &Arc<Mutex<RateEstimator>>, bps: u64| {
            let mut guard = r.lock().unwrap();
            *guard = RateEstimator::default();
            guard.observe(512, 1_000);
            guard.observe((bps / 10) as usize, 101_000);
            assert_eq!(guard.estimated_bytes_per_sec(), Some(bps));
        };
        let opts = RenderOptions::new(
            false,
            false,
            true,
            false,
            CompressionMode::Auto,
            true,
            false,
            None,
        )?;
        let size = Size { w: 512, h: 256 };
        let mut bgra = Vec::with_capacity(size.pixels()? * 4);
        let mut st = 0x517c_c1b7_2722_0a95u64;
        for y in 0..size.h {
            for x in 0..size.w {
                if (x + y) % 5 == 0 {
                    st = st
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    bgra.extend_from_slice(&[st as u8, (st >> 16) as u8, (st >> 32) as u8, 255]);
                } else {
                    let wire = ((x / 8) ^ (y / 16)) as u8;
                    bgra.extend_from_slice(&[
                        wire.wrapping_mul(29),
                        wire.wrapping_mul(71),
                        (x / 4) as u8,
                        255,
                    ]);
                }
            }
        }

        // Test both congested Frame-1 (probe deferred to Frame 2) and uncongested Frame-1
        // (probe runs at 70 MB/s on Frame 1 before rate drops to 1.25 MB/s on Frame 2).
        for first_congested in [true, false] {
            let rate = Arc::new(Mutex::new(RateEstimator::default()));
            let mut core = RenderCore::new_with_flags(23, &opts, Some(rate.clone()), true, true)?;
            let mut view = LiveCodecScratch::new();
            let t0 = Instant::now();

            for i in 1..=4u64 {
                core.costs = stats::Costs::default();
                set_bps(&rate, if i == 1 { 70_000_000 } else { 1_250_000 });
                let frame = Frame {
                    stamp: Stamp {
                        epoch: 23,
                        frame: i,
                    },
                    base: i - 1,
                    size,
                    ops: vec![Op::Patch {
                        dst: ROOT,
                        rect: size.full(),
                        bgra: bgra.clone(),
                    }],
                };
                let image = core.encode_reliable_frame(&frame)?;
                let decoded = xb_protocol::live::decode_live_with_scratch(&image, &mut view)?;
                assert_eq!(decoded, frame);
                if i == 1 {
                    assert_eq!(image.flags & 0b11, 1); // 70 MB/s -> LZ4
                } else {
                    // Must stay in streaming Zstd across Frames 2..=4 without bouncing back to LZ4!
                    assert_eq!(
                        image.flags & 0b11,
                        2,
                        "first_congested={first_congested} frame {i} bounced back to LZ4"
                    );
                }
                let upd = Update {
                    preview: None,
                    slices: Vec::new(),
                    image,
                    cursor: None,
                    assist: None,
                    reset: i == 1,
                    move_groups: 0,
                    motion: false,
                };
                let flow = stats::Flow {
                    congested: first_congested && i == 1,
                    ..Default::default()
                };
                core.finish_frame_telemetry(
                    None,
                    Some(&frame),
                    &upd,
                    flow,
                    t0 + Duration::from_millis(i * 250),
                )?;
            }
        }
        Ok(())
    }

    #[test]
    fn auto_compression_low_to_lan_to_low_recovers_lz4_at_50mbps_and_small_frames_then_reseeds()
    -> Result<()> {
        let set_bps = |r: &Arc<Mutex<RateEstimator>>, bps: u64| {
            let mut guard = r.lock().unwrap();
            *guard = RateEstimator::default();
            guard.observe(512, 1_000);
            guard.observe((bps / 10) as usize, 101_000);
            assert_eq!(guard.estimated_bytes_per_sec(), Some(bps));
        };
        let opts = RenderOptions::new(
            false,
            false,
            true,
            false,
            CompressionMode::Auto,
            true,
            false,
            None,
        )?;
        let canvas = Size { w: 640, h: 320 };
        let mut master = Vec::with_capacity(canvas.pixels()? * 4);
        let mut st = 0x9e37_79b9_7f4a_7c15u64;
        for y in 0..canvas.h {
            for x in 0..canvas.w {
                if (x + y) % 5 == 0 {
                    st = st
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    master.extend_from_slice(&[st as u8, (st >> 16) as u8, (st >> 32) as u8, 255]);
                } else {
                    let wire = ((x / 8) ^ (y / 16)) as u8;
                    master.extend_from_slice(&[
                        wire.wrapping_mul(31),
                        wire.wrapping_mul(67),
                        (x / 4) as u8,
                        255,
                    ]);
                }
            }
        }
        let crop = |w: u32, h: u32, ox: u32, oy: u32| -> (xb_protocol::Rect, Vec<u8>) {
            let mut out = Vec::with_capacity((w as usize) * (h as usize) * 4);
            for row in 0..h {
                let sy = (oy + row) as usize;
                let sx = ox as usize;
                let start = (sy * (canvas.w as usize) + sx) * 4;
                out.extend_from_slice(&master[start..start + (w as usize) * 4]);
            }
            (
                xb_protocol::Rect {
                    x: ox as i32,
                    y: oy as i32,
                    size: Size { w, h },
                },
                out,
            )
        };

        // Cover exact 50 MB/s LAN floor and 70 MB/s across <4 KiB (`32x24`,
        // `1024 <= raw < 4096`), `48x32`, medium (`160x96`), and large (`512x256`).
        for lan_bps in [50_000_000u64, 70_000_000] {
            for (pw, ph) in [(32u32, 24u32), (48, 32), (160, 96), (512, 256)] {
                let rate = Arc::new(Mutex::new(RateEstimator::default()));
                let mut core =
                    RenderCore::new_with_flags(31, &opts, Some(rate.clone()), true, true)?;
                let mut view = LiveCodecScratch::new();
                let t0 = Instant::now();

                // f1: Cold start (no B_eff) runs initial probe on 512x256 patch in LZ4.
                let (r1, b1) = crop(512, 256, 0, 0);
                let f1 = Frame {
                    stamp: Stamp {
                        epoch: 31,
                        frame: 1,
                    },
                    base: 0,
                    size: canvas,
                    ops: vec![Op::Patch {
                        dst: ROOT,
                        rect: r1,
                        bgra: b1,
                    }],
                };
                core.costs = stats::Costs::default();
                let p1 = core.encode_reliable_frame(&f1)?;
                assert_eq!(p1.flags & 0b11, 1);
                assert_eq!(
                    xb_protocol::live::decode_live_with_scratch(&p1, &mut view)?,
                    f1
                );
                core.finish_frame_telemetry(
                    None,
                    Some(&f1),
                    &Update {
                        preview: None,
                        slices: Vec::new(),
                        image: p1,
                        cursor: None,
                        assist: None,
                        reset: true,
                        move_groups: 0,
                        motion: false,
                    },
                    stats::Flow::default(),
                    t0,
                )?;

                // f2: Drop to 1.25 MB/s -> seeds streaming Zstd with ZSTD_STREAM_RESET.
                set_bps(&rate, 1_250_000);
                let (r2, b2) = crop(512, 256, 4, 2);
                let f2 = Frame {
                    stamp: Stamp {
                        epoch: 31,
                        frame: 2,
                    },
                    base: 1,
                    size: canvas,
                    ops: vec![Op::Patch {
                        dst: ROOT,
                        rect: r2,
                        bgra: b2,
                    }],
                };
                core.costs = stats::Costs::default();
                let p2 = core.encode_reliable_frame(&f2)?;
                assert_eq!(p2.flags & 0b11, 2);
                assert_ne!(p2.flags & xb_protocol::live::ZSTD_STREAM_RESET, 0);
                assert_eq!(
                    xb_protocol::live::decode_live_with_scratch(&p2, &mut view)?,
                    f2
                );
                core.finish_frame_telemetry(
                    None,
                    Some(&f2),
                    &Update {
                        preview: None,
                        slices: Vec::new(),
                        image: p2,
                        cursor: None,
                        assist: None,
                        reset: false,
                        move_groups: 0,
                        motion: false,
                    },
                    stats::Flow::default(),
                    t0 + Duration::from_millis(50),
                )?;

                // f3..=66: Recover to LAN (50 or 70 MB/s) -> 64/64 frames MUST immediately
                // select LZ4 (never stay stuck in Zstd), including <4 KiB 32x24 patches.
                set_bps(&rate, lan_bps);
                let mut saw_sub_4k_raw = false;
                for fno in 3..=66u64 {
                    let ox = ((fno as u32) * 3) % (canvas.w - pw);
                    let oy = ((fno as u32) * 2) % (canvas.h - ph);
                    let (rect, bgra) = crop(pw, ph, ox, oy);
                    let frame = Frame {
                        stamp: Stamp {
                            epoch: 31,
                            frame: fno,
                        },
                        base: fno - 1,
                        size: canvas,
                        ops: vec![Op::Patch {
                            dst: ROOT,
                            rect,
                            bgra,
                        }],
                    };
                    core.costs = stats::Costs::default();
                    let pkt = core.encode_reliable_frame(&frame)?;
                    assert_eq!(
                        core.costs.tier,
                        Some(Compression::Lz4),
                        "lan_bps={lan_bps} patch={pw}x{ph} frame={fno} failed to return to Lz4"
                    );
                    assert_ne!(pkt.flags & 0b11, 2);
                    if core.costs.raw_bytes < 4 * 1024 {
                        saw_sub_4k_raw = true;
                    } else {
                        assert_eq!(pkt.flags & 0b11, 1);
                    }
                    assert_eq!(
                        xb_protocol::live::decode_live_with_scratch(&pkt, &mut view)?,
                        frame
                    );
                    core.finish_frame_telemetry(
                        None,
                        Some(&frame),
                        &Update {
                            preview: None,
                            slices: Vec::new(),
                            image: pkt,
                            cursor: None,
                            assist: None,
                            reset: false,
                            move_groups: 0,
                            motion: false,
                        },
                        stats::Flow::default(),
                        t0 + Duration::from_millis(fno * 30),
                    )?;
                }
                if (pw, ph) == (32, 24) {
                    assert!(saw_sub_4k_raw, "32x24 case must exercise raw_bytes < 4 KiB");
                }

                // f67..=70: Drop back to 1.25 MB/s -> f67 MUST immediately re-seed streaming
                // Zstd (with ZSTD_STREAM_RESET after the LZ4 segment) without lingering on LZ4.
                set_bps(&rate, 1_250_000);
                for fno in 67..=70u64 {
                    let (rect, bgra) = crop(512, 256, ((fno - 67) * 4) as u32, 6);
                    let frame = Frame {
                        stamp: Stamp {
                            epoch: 31,
                            frame: fno,
                        },
                        base: fno - 1,
                        size: canvas,
                        ops: vec![Op::Patch {
                            dst: ROOT,
                            rect,
                            bgra,
                        }],
                    };
                    core.costs = stats::Costs::default();
                    let pkt = core.encode_reliable_frame(&frame)?;
                    assert_eq!(
                        pkt.flags & 0b11,
                        2,
                        "lan_bps={lan_bps} patch={pw}x{ph} frame={fno} failed to re-seed Zstd after LAN"
                    );
                    if fno == 67 {
                        assert_ne!(pkt.flags & xb_protocol::live::ZSTD_STREAM_RESET, 0);
                    }
                    assert_eq!(
                        xb_protocol::live::decode_live_with_scratch(&pkt, &mut view)?,
                        frame
                    );
                    core.finish_frame_telemetry(
                        None,
                        Some(&frame),
                        &Update {
                            preview: None,
                            slices: Vec::new(),
                            image: pkt,
                            cursor: None,
                            assist: None,
                            reset: false,
                            move_groups: 0,
                            motion: false,
                        },
                        stats::Flow::default(),
                        t0 + Duration::from_millis(fno * 30),
                    )?;
                }
            }
        }
        Ok(())
    }

    #[test]
    fn split_preview_and_marker_share_single_tier_and_rate_snapshot() -> Result<()> {
        let rate = Arc::new(Mutex::new(RateEstimator::default()));
        let opts = RenderOptions::new(
            false,
            false,
            true,
            false,
            CompressionMode::Auto,
            true,
            false,
            None,
        )?;
        let mut core = RenderCore::new_with_flags(29, &opts, Some(rate.clone()), true, true)?;
        let size = Size { w: 1024, h: 768 };
        let pix: Vec<u8> = (0u32..(512 * 384))
            .flat_map(|n| [n as u8, (n / 750) as u8, (n / 8) as u8, 255])
            .collect();
        let preview_frame = Frame {
            stamp: Stamp {
                epoch: 29,
                frame: 3,
            },
            base: 2,
            size,
            ops: vec![Op::PreviewPatch {
                dst: ROOT,
                rect: size.full(),
                sample_size: Size { w: 512, h: 384 },
                data: pix,
            }],
        };
        let marker = Frame {
            stamp: preview_frame.stamp,
            base: 2,
            size,
            ops: Vec::new(),
        };

        {
            let mut r = rate.lock().unwrap();
            r.observe(512, 1_000);
            r.observe(7_000_000, 101_000); // 70 MB/s -> Lz4
        }
        let preview_pkt = core.encode_ephemeral_preview(&preview_frame)?;
        assert_eq!(preview_pkt.flags & 0b11, 1);
        assert_eq!(core.costs.tier, Some(Compression::Lz4));
        assert_eq!(core.costs.rate, Some(70_000_000));

        // Interleave an async Receipt updating RateEstimator to 1.25 MB/s before marker encode.
        {
            let mut r = rate.lock().unwrap();
            *r = RateEstimator::default();
            r.observe(512, 1_000);
            r.observe(125_000, 101_000);
        }
        let marker_pkt = core.encode_reliable_frame(&marker)?;
        assert_eq!(marker_pkt.flags, 0);
        // Logical update must retain the preview's Lz4 tier and 70 MB/s snapshot!
        assert_eq!(core.costs.tier, Some(Compression::Lz4));
        assert_eq!(core.costs.rate, Some(70_000_000));

        let upd = Update {
            preview: Some(preview_pkt),
            slices: Vec::new(),
            image: marker_pkt,
            cursor: None,
            assist: None,
            reset: false,
            move_groups: 0,
            motion: false,
        };
        core.finish_frame_telemetry(
            None,
            Some(&preview_frame),
            &upd,
            stats::Flow::default(),
            Instant::now(),
        )?;
        assert_eq!(core.costs.shadow.probe_bytes, 0);
        Ok(())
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
            subpixel: false,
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
        let (out3, stats) = renderer.plan(
            f3,
            None,
            Stamp {
                epoch: 12,
                frame: 2,
            },
            false,
        )?;
        assert_eq!(stats.scene_moves, 1);
        let mut out3 = out3.expect("SetScene-only move must not be skipped as no-op");
        assert!(matches!(out3.ops.as_slice(), [Op::SetScene(_)]));
        renderer.add_move_hint(&mut out3, &stats, true);
        assert_eq!(out3.ops.len(), 1);
        renderer.interactive_move = true;
        renderer.add_move_hint(&mut out3, &stats, false);
        assert_eq!(out3.ops.len(), 1);
        renderer.strict_lossless = true;
        renderer.add_move_hint(&mut out3, &stats, true);
        assert_eq!(out3.ops.len(), 1);
        renderer.strict_lossless = false;
        renderer.add_move_hint(&mut out3, &stats, true);
        assert!(matches!(
            out3.ops.as_slice(),
            [Op::SetScene(_), Op::InteractiveMove(_)]
        ));
        client.apply(&out3)?;
        assert_eq!(stats.moved_layer, Some(client.scene()[0].layer));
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

        let defs: Vec<_> = (1..=7u32)
            .map(|id| LayerDef {
                layer: Handle {
                    id,
                    generation: 1 + id,
                },
                size,
                opaque: true,
            })
            .collect();
        let patches: Vec<_> = (1..=7u32)
            .map(|id| LayerPatch {
                layer: Handle {
                    id,
                    generation: 1 + id,
                },
                rect: size.full(),
                bgra: layer_data.clone(),
            })
            .collect();
        let scene: Vec<_> = (1..=7u32)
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
            subpixel: false,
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
        // 7 * 3840x2160 * 4 = 232,243,200 B (< 256 MiB layer budget, > 192 MiB MAX_BODY).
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
        let pkt = xb_protocol::live::encode_live_with_scratch(
            &frame,
            true,
            Compression::Lz4,
            &mut scratch,
        )?;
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

    #[test]
    fn strict_lossless_never_downgrades_or_owes_a_repair() -> Result<()> {
        let size = Size { w: 256, h: 160 };
        let options = RenderOptions::new(
            true,
            true,
            true,
            false,
            CompressionMode::Auto,
            true,
            false,
            None,
        )?
        .with_strict_lossless(true);
        for split in [false, true] {
            let mut server = RenderCore::new(30, &options, None)?;
            let mut peer = Desktop::new(30)?;
            let mut stamp = Stamp {
                epoch: 30,
                frame: 0,
            };
            let start = Instant::now();
            for i in 0..8u8 {
                let bgra = [i, 10, 40, 255].repeat(size.pixels()?);
                let mut ops = vec![Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: bgra.clone(),
                }];
                if i % 2 == 1 {
                    ops.insert(
                        0,
                        Op::Fill {
                            dst: ROOT,
                            rect: size.full(),
                            rgb: 0x030201,
                        },
                    );
                }
                let cap = phase2_capture(
                    30,
                    stamp.frame + 1,
                    stamp.frame,
                    size,
                    ops,
                    vec![],
                    vec![],
                    None,
                    0,
                );
                let (frame, _) = server.plan_at(
                    cap,
                    None,
                    stamp,
                    false,
                    progressive::PreviewSignal {
                        congested: true,
                        high_churn: true,
                    },
                    start + Duration::from_millis(u64::from(i) * 16),
                )?;
                let frame = frame.context("missing change")?;
                assert!(
                    !frame
                        .ops
                        .iter()
                        .any(|op| matches!(op, Op::PreviewPatch { .. }))
                );
                assert!(server.encode_update_packets(&frame, split)?.0.is_none());
                assert!(server.preview.convergence_deadline().is_none());
                peer.apply(&frame)?;
                assert_eq!(peer.image().unwrap().1, bgra);
                stamp = frame.stamp;
            }
        }
        Ok(())
    }

    #[test]
    fn progressive_preview_triggers_and_converges_bit_exact_after_80ms() -> Result<()> {
        use xb_protocol::{Blit, Op, ROOT, Rect, Size};

        let size = Size { w: 400, h: 300 };
        let make_pattern = |w: u32, h: u32, seed: u8| -> Vec<u8> {
            let mut buf = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                for x in 0..w {
                    buf.extend([
                        seed.wrapping_add(x as u8),
                        seed.wrapping_mul(3).wrapping_add(y as u8),
                        ((x ^ y) as u8).wrapping_add(seed),
                        255,
                    ]);
                }
            }
            buf
        };
        let wrap = |base: u64, ops: Vec<Op>| -> Capture {
            phase2_capture(
                30,
                base + 1,
                base,
                size,
                ops,
                Vec::new(),
                Vec::new(),
                None,
                0,
            )
        };

        let mut server = RenderCore::new(
            30,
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
        let mut client = Desktop::new(30)?;
        let t0 = Instant::now();

        // Frame 1: RESET baseline always lossless.
        let (Some(f1), _) = server.plan_at(
            wrap(
                0,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: vec![255u8; size.pixels()? * 4],
                }],
            ),
            None,
            Stamp {
                epoch: 30,
                frame: 0,
            },
            false,
            progressive::PreviewSignal {
                congested: true,
                high_churn: true,
            },
            t0,
        )?
        else {
            panic!("expected reset frame");
        };
        assert!(matches!(f1.ops.as_slice(), [Op::Patch { .. }]));
        client.apply(&f1)?;

        // Frame 2: Uncongested large patch stays lossless Op::Patch.
        let large_rect = Rect {
            x: 10,
            y: 10,
            size: Size { w: 161, h: 135 },
        };
        let (Some(f2), _) = server.plan_at(
            wrap(
                1,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: large_rect,
                    bgra: make_pattern(161, 135, 1),
                }],
            ),
            None,
            f1.stamp,
            false,
            progressive::PreviewSignal::default(),
            t0 + Duration::from_millis(100),
        )?
        else {
            panic!("expected frame 2");
        };
        assert!(matches!(f2.ops.as_slice(), [Op::Patch { .. }]));
        assert!(server.preview.pending().is_empty());
        client.apply(&f2)?;

        // Frame 3: Congested small patch (< 128x128) stays lossless Op::Patch.
        let small_rect = Rect {
            x: 20,
            y: 20,
            size: Size { w: 127, h: 128 },
        };
        let (Some(f3), _) = server.plan_at(
            wrap(
                2,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: small_rect,
                    bgra: make_pattern(127, 128, 2),
                }],
            ),
            None,
            f2.stamp,
            false,
            progressive::PreviewSignal {
                congested: true,
                high_churn: false,
            },
            t0 + Duration::from_millis(200),
        )?
        else {
            panic!("expected frame 3");
        };
        assert!(matches!(f3.ops.as_slice(), [Op::Patch { .. }]));
        assert!(server.preview.pending().is_empty());
        client.apply(&f3)?;

        // Frame 4: Congested large odd patch (>= 128x128) emits Op::PreviewPatch immediately.
        let full_bgra = make_pattern(161, 135, 99);
        let t_prev = t0 + Duration::from_millis(300);
        let (Some(f4), _) = server.plan_at(
            wrap(
                3,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: large_rect,
                    bgra: full_bgra.clone(),
                }],
            ),
            None,
            f3.stamp,
            false,
            progressive::PreviewSignal {
                congested: true,
                high_churn: false,
            },
            t_prev,
        )?
        else {
            panic!("expected frame 4");
        };
        match f4.ops.as_slice() {
            [
                Op::PreviewPatch {
                    dst: ROOT,
                    rect,
                    sample_size,
                    data,
                },
            ] => {
                assert_eq!(*rect, large_rect);
                assert_eq!(*sample_size, Size { w: 81, h: 68 });
                assert!(data.len() < full_bgra.len());
            }
            other => panic!("expected single PreviewPatch, got {other:?}"),
        }
        client.apply(&f4)?;
        assert_ne!(
            client.image().unwrap().1,
            server.shadow.as_ref().unwrap().image().unwrap().1
        );

        // Frame 5: Copy reading from pending preview region propagates pending to destination.
        let copied_dst = Rect {
            x: 220,
            y: 20,
            size: Size { w: 64, h: 64 },
        };
        let (Some(f5), _) = server.plan_at(
            wrap(
                4,
                vec![Op::Copy {
                    src: ROOT,
                    dst: ROOT,
                    rects: vec![Blit {
                        sx: 20,
                        sy: 20,
                        to: copied_dst,
                    }],
                }],
            ),
            None,
            f4.stamp,
            false,
            progressive::PreviewSignal::default(),
            t_prev + Duration::from_millis(10),
        )?
        else {
            panic!("expected frame 5");
        };
        client.apply(&f5)?;
        assert!(server.preview.pending().len() >= 2);

        // Frame 6: Partial Fill inside large_rect stays safe and leaves pending non-empty.
        let fill_rect = Rect {
            x: 20,
            y: 20,
            size: Size { w: 50, h: 50 },
        };
        let t_fill = t_prev + Duration::from_millis(20);
        let (Some(f6), _) = server.plan_at(
            wrap(
                5,
                vec![Op::Fill {
                    dst: ROOT,
                    rect: fill_rect,
                    rgb: 0x336699,
                }],
            ),
            None,
            f5.stamp,
            false,
            progressive::PreviewSignal::default(),
            t_fill,
        )?
        else {
            panic!("expected frame 6");
        };
        client.apply(&f6)?;

        // Idle at +79 ms after original preview (Copy must NOT reset the timer!):
        // no premature convergence yet.
        let (early, _) = server.plan_at(
            wrap(6, Vec::new()),
            None,
            f6.stamp,
            false,
            progressive::PreviewSignal::default(),
            t_prev + Duration::from_millis(79),
        )?;
        assert!(early.is_none());

        // Idle at +80 ms: emits exact lossless Op::Patch converging client bit-exact!
        let (Some(conv), _) = server.plan_at(
            wrap(6, Vec::new()),
            None,
            f6.stamp,
            false,
            progressive::PreviewSignal::default(),
            t_prev + Duration::from_millis(80),
        )?
        else {
            panic!("expected 80 ms lossless convergence frame");
        };
        assert!(
            conv.ops
                .iter()
                .all(|op| matches!(op, Op::Patch { dst: ROOT, .. }))
        );
        client.apply(&conv)?;
        assert!(server.preview.pending().is_empty());
        assert_eq!(
            client.image().unwrap().1,
            server.shadow.as_ref().unwrap().image().unwrap().1
        );

        // High churn (4 fast frames <= 50ms) triggers PreviewPatch without congestion flag.
        let mut prev = conv.stamp;
        let mut saw_preview = false;
        let churn_start = t_prev + Duration::from_millis(200);
        for i in 0..4u32 {
            let (Some(f), _) = server.plan_at(
                wrap(
                    prev.frame,
                    vec![Op::Patch {
                        dst: ROOT,
                        rect: large_rect,
                        bgra: make_pattern(161, 135, 10 + i as u8),
                    }],
                ),
                None,
                prev,
                false,
                progressive::PreviewSignal::default(),
                churn_start + Duration::from_millis(u64::from(i) * 16),
            )?
            else {
                panic!("expected churn frame {i}");
            };
            if matches!(f.ops.as_slice(), [Op::PreviewPatch { .. }]) {
                saw_preview = true;
            }
            client.apply(&f)?;
            prev = f.stamp;
        }
        assert!(saw_preview, "expected high-churn PreviewPatch trigger");
        let (Some(conv2), _) = server.plan_at(
            wrap(prev.frame, Vec::new()),
            None,
            prev,
            false,
            progressive::PreviewSignal::default(),
            churn_start + Duration::from_millis(3 * 16 + 80),
        )?
        else {
            panic!("expected second 80 ms convergence frame");
        };
        client.apply(&conv2)?;
        assert_eq!(
            client.image().unwrap().1,
            server.shadow.as_ref().unwrap().image().unwrap().1
        );
        Ok(())
    }

    #[test]
    fn server_layer_fallback_small_max_body_never_emits_dangling_deltas() -> Result<()> {
        use xb_capture::composite::{LAYER_FLAG_ACTIVE, LayerDef, LayerPatch, LayerPlacement};
        use xb_protocol::{Handle, Op, ROOT, Rect, Size};

        let mut server = RenderCore::new(
            31,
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
        server.max_body = 4 * 1024 * 1024;
        // Smaller canvas fits easily on frame 1 with a live layer.
        let small = Size { w: 64, h: 64 };
        let l1 = Handle {
            id: 1,
            generation: 2,
        };
        let f1 = phase2_capture(
            31,
            1,
            0,
            small,
            vec![Op::Patch {
                dst: ROOT,
                rect: small.full(),
                bgra: vec![255u8; small.pixels()? * 4],
            }],
            Vec::new(),
            Vec::new(),
            Some(LayerFrame {
                drops: Vec::new(),
                defs: vec![LayerDef {
                    layer: l1,
                    size: small,
                    opaque: true,
                }],
                patches: vec![LayerPatch {
                    layer: l1,
                    rect: small.full(),
                    bgra: vec![255u8; small.pixels()? * 4],
                }],
                scene: vec![LayerPlacement {
                    layer: l1,
                    x: 0,
                    y: 0,
                    size: small,
                    opacity: 255,
                    opaque: true,
                    clip: vec![small.full()],
                }],
            }),
            LAYER_FLAG_ACTIVE,
        );
        let (Some(out1), _) = server
            .plan(
                f1,
                None,
                Stamp {
                    epoch: 31,
                    frame: 0,
                },
                false,
            )
            .context("f1")?
        else {
            panic!("expected frame 1");
        };
        assert!(!server.server_layer_fallback);

        // Frame 2: Overflow on negotiated 4 MiB max_body triggers server_layer_fallback.
        // Use a 64x64 root with two ~2.4 MiB layers (> 4 MiB total, root fits in 4 MiB).
        let mid = Size { w: 1024, h: 600 };
        let f2_mid = phase2_capture(
            31,
            2,
            1,
            small,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some(LayerFrame {
                drops: Vec::new(),
                defs: vec![
                    LayerDef {
                        layer: Handle {
                            id: 2,
                            generation: 3,
                        },
                        size: mid,
                        opaque: true,
                    },
                    LayerDef {
                        layer: Handle {
                            id: 3,
                            generation: 4,
                        },
                        size: mid,
                        opaque: true,
                    },
                ],
                patches: vec![
                    LayerPatch {
                        layer: Handle {
                            id: 2,
                            generation: 3,
                        },
                        rect: mid.full(),
                        bgra: vec![255u8; mid.pixels()? * 4],
                    },
                    LayerPatch {
                        layer: Handle {
                            id: 3,
                            generation: 4,
                        },
                        rect: mid.full(),
                        bgra: vec![255u8; mid.pixels()? * 4],
                    },
                ],
                scene: vec![
                    LayerPlacement {
                        layer: Handle {
                            id: 2,
                            generation: 3,
                        },
                        x: 0,
                        y: 0,
                        size: mid,
                        opacity: 255,
                        opaque: true,
                        clip: vec![small.full()],
                    },
                    LayerPlacement {
                        layer: Handle {
                            id: 3,
                            generation: 4,
                        },
                        x: 0,
                        y: 0,
                        size: mid,
                        opacity: 255,
                        opaque: true,
                        clip: vec![small.full()],
                    },
                ],
            }),
            LAYER_FLAG_ACTIVE,
        );
        let (Some(out2), _) = server.plan(f2_mid, None, out1.stamp, false).context("f2")? else {
            panic!("expected composited fallback reset");
        };
        assert_eq!(out2.base, 0);
        assert!(server.server_layer_fallback);

        // Frame 3: Root-only Fill MUST NOT clear server_layer_fallback.
        let f3 = phase2_capture(
            31,
            3,
            2,
            small,
            vec![Op::Fill {
                dst: ROOT,
                rect: Rect {
                    x: 0,
                    y: 0,
                    size: Size { w: 8, h: 8 },
                },
                rgb: 0x123456,
            }],
            Vec::new(),
            Vec::new(),
            None,
            LAYER_FLAG_ACTIVE,
        );
        let (Some(out3), _) = server.plan(f3, None, out2.stamp, false).context("f3")? else {
            panic!("expected root-only fill");
        };
        assert!(server.server_layer_fallback);

        // Frame 4: Incremental old-layer delta MUST require baseline reset instead of dangling delta.
        let f4 = phase2_capture(
            31,
            4,
            3,
            small,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some(LayerFrame {
                drops: Vec::new(),
                defs: Vec::new(),
                patches: vec![LayerPatch {
                    layer: l1,
                    rect: Rect {
                        x: 0,
                        y: 0,
                        size: Size { w: 4, h: 4 },
                    },
                    bgra: vec![255u8; 4 * 4 * 4],
                }],
                scene: vec![LayerPlacement {
                    layer: l1,
                    x: 0,
                    y: 0,
                    size: small,
                    opacity: 255,
                    opaque: true,
                    clip: vec![small.full()],
                }],
            }),
            LAYER_FLAG_ACTIVE,
        );
        assert!(needs_server_fallback_baseline(
            server.server_layer_fallback,
            &f4
        ));
        assert!(server.plan(f4, None, out3.stamp, false).is_err());

        // Frame 5: Fresh base=0 baseline fitting in max_body clears server_layer_fallback cleanly.
        let f5 = phase2_capture(
            31,
            5,
            0,
            small,
            vec![Op::Patch {
                dst: ROOT,
                rect: small.full(),
                bgra: vec![255u8; small.pixels()? * 4],
            }],
            Vec::new(),
            Vec::new(),
            None,
            0,
        );
        let (Some(_out5), _) = server.plan(f5, None, out3.stamp, false).context("f5")? else {
            panic!("expected clean reset baseline");
        };
        assert!(!server.server_layer_fallback);
        Ok(())
    }

    #[test]
    fn preview_readback_barrier_protects_residual_cache_and_prior_pending_saves() -> Result<()> {
        use xb_protocol::{Blit, Handle, Op, ROOT, Rect, Size};

        let size = Size { w: 400, h: 300 };
        let make_pattern = |w: u32, h: u32, seed: u8| -> Vec<u8> {
            let mut buf = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                for x in 0..w {
                    buf.extend([
                        seed.wrapping_add(x as u8),
                        seed.wrapping_mul(5).wrapping_add(y as u8),
                        ((x.wrapping_mul(3) ^ y) as u8).wrapping_add(seed),
                        255,
                    ]);
                }
            }
            buf
        };
        let wrap = |base: u64, ops: Vec<Op>| -> Capture {
            phase2_capture(
                40,
                base + 1,
                base,
                size,
                ops,
                Vec::new(),
                Vec::new(),
                None,
                0,
            )
        };

        // Case 1: ResidualCache turns Patch(ROOT) into Patch(ROOT) -> Create -> Copy(ROOT -> cache).
        // The barrier MUST keep Patch(ROOT) lossless so client's offscreen cache never holds preview pixels.
        let mut server = RenderCore::new(
            40,
            &RenderOptions::new(
                true,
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
        let mut client = Desktop::new(40)?;
        let t0 = Instant::now();
        let (Some(f1), _) = server.plan_at(
            wrap(
                0,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: vec![255u8; size.pixels()? * 4],
                }],
            ),
            None,
            Stamp {
                epoch: 40,
                frame: 0,
            },
            false,
            progressive::PreviewSignal::default(),
            t0,
        )?
        else {
            panic!("expected reset");
        };
        client.apply(&f1)?;

        let big = Rect {
            x: 16,
            y: 16,
            size: Size { w: 160, h: 140 },
        };
        let (Some(f2), _) = server.plan_at(
            wrap(
                1,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: big,
                    bgra: make_pattern(160, 140, 7),
                }],
            ),
            None,
            f1.stamp,
            false,
            progressive::PreviewSignal {
                congested: true,
                high_churn: false,
            },
            t0 + Duration::from_millis(10),
        )?
        else {
            panic!("expected cached patch frame");
        };
        // Must have stayed lossless Op::Patch (never PreviewPatch) because of trailing Copy(ROOT -> cache)!
        assert!(
            f2.ops
                .iter()
                .any(|op| matches!(op, Op::Copy { src: ROOT, dst, .. } if *dst != ROOT))
        );
        assert!(
            !f2.ops
                .iter()
                .any(|op| matches!(op, Op::PreviewPatch { .. }))
        );
        assert!(server.preview.pending().is_empty());
        client.apply(&f2)?;
        assert_eq!(
            client.image().unwrap().1,
            server.shadow.as_ref().unwrap().image().unwrap().1
        );

        // Case 2: Prior-frame PreviewPatch region saved into an offscreen surface via Copy(ROOT -> non-ROOT).
        // Pre-frame lossless repair Op::Patch MUST be prepended before the Copy so the saved copy is bit-exact!
        let mut s2 = RenderCore::new(
            41,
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
        let mut c2 = Desktop::new(41)?;
        let w2 = |base: u64, ops: Vec<Op>| -> Capture {
            phase2_capture(
                41,
                base + 1,
                base,
                size,
                ops,
                Vec::new(),
                Vec::new(),
                None,
                0,
            )
        };
        let (Some(r1), _) = s2.plan_at(
            w2(
                0,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: vec![255u8; size.pixels()? * 4],
                }],
            ),
            None,
            Stamp {
                epoch: 41,
                frame: 0,
            },
            false,
            progressive::PreviewSignal::default(),
            t0,
        )?
        else {
            panic!("expected reset");
        };
        c2.apply(&r1)?;
        let (Some(p2), _) = s2.plan_at(
            w2(
                1,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: big,
                    bgra: make_pattern(160, 140, 33),
                }],
            ),
            None,
            r1.stamp,
            false,
            progressive::PreviewSignal {
                congested: true,
                high_churn: false,
            },
            t0 + Duration::from_millis(10),
        )?
        else {
            panic!("expected preview");
        };
        assert!(matches!(p2.ops.as_slice(), [Op::PreviewPatch { .. }]));
        c2.apply(&p2)?;

        let saved = Handle {
            id: 1,
            generation: 2,
        };
        let save_rect = Rect {
            x: 32,
            y: 32,
            size: Size { w: 64, h: 64 },
        };
        let (Some(p3), _) = s2.plan_at(
            w2(
                2,
                vec![
                    Op::Create {
                        dst: saved,
                        size: save_rect.size,
                    },
                    Op::Copy {
                        src: ROOT,
                        dst: saved,
                        rects: vec![Blit {
                            sx: save_rect.x,
                            sy: save_rect.y,
                            to: save_rect.size.full(),
                        }],
                    },
                ],
            ),
            None,
            p2.stamp,
            false,
            progressive::PreviewSignal::default(),
            t0 + Duration::from_millis(20),
        )?
        else {
            panic!("expected save frame");
        };
        assert!(matches!(
            p3.ops.first(),
            Some(Op::Patch { dst: ROOT, rect, .. }) if *rect == big
        ));
        c2.apply(&p3)?;
        // Copy saved surface back onto a blank area and prove it is 100% bit-exact lossless!
        let restored = Rect {
            x: 220,
            y: 120,
            size: save_rect.size,
        };
        let (Some(p4), _) = s2.plan_at(
            w2(
                3,
                vec![Op::Copy {
                    src: saved,
                    dst: ROOT,
                    rects: vec![Blit {
                        sx: 0,
                        sy: 0,
                        to: restored,
                    }],
                }],
            ),
            None,
            p3.stamp,
            false,
            progressive::PreviewSignal::default(),
            t0 + Duration::from_millis(30),
        )?
        else {
            panic!("expected restore frame");
        };
        c2.apply(&p4)?;
        // Conservative full-repair-before-save already cleared `pending`.
        assert!(s2.preview.pending().is_empty());
        let (conv, _) = s2.plan_at(
            w2(4, Vec::new()),
            None,
            p4.stamp,
            false,
            progressive::PreviewSignal::default(),
            t0 + Duration::from_millis(100),
        )?;
        assert!(conv.is_none());
        assert_eq!(
            c2.image().unwrap().1,
            s2.shadow.as_ref().unwrap().image().unwrap().1
        );
        Ok(())
    }

    #[test]
    fn scroll_propagation_shifts_pending_bounds_and_preserves_earliest_deadline() -> Result<()> {
        use xb_protocol::{Op, ROOT, Rect, Scroll, Size};

        let mut st = progressive::PreviewState::default();
        let t0 = Instant::now();
        let canvas = Size { w: 400, h: 300 };
        let preview_rect = Rect {
            x: 40,
            y: 40,
            size: Size { w: 140, h: 140 },
        };
        let mut init = Frame {
            stamp: Stamp {
                epoch: 50,
                frame: 2,
            },
            base: 1,
            size: canvas,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: preview_rect,
                bgra: vec![255u8; preview_rect.size.pixels()? * 4],
            }],
        };
        assert!(st.apply_to_frame(
            &mut init,
            progressive::PreviewSignal {
                congested: true,
                high_churn: false,
            },
            t0,
            true,
            Vec::new(),
            MAX_BODY,
        ));
        assert_eq!(st.pending().len(), 1);
        assert_eq!(st.pending()[0].since, t0);

        // Scroll source `(x + 0, y + 20)` inside `(20, 20, 200, 200)` shifts pending UP by 20 px
        // and preserves the original `t0` timestamp (no deadline reset / starvation).
        let scroll_area = Rect {
            x: 20,
            y: 20,
            size: Size { w: 200, h: 200 },
        };
        let mut s_frame = Frame {
            stamp: Stamp {
                epoch: 50,
                frame: 3,
            },
            base: 2,
            size: canvas,
            ops: vec![Op::Scroll(Scroll::new(
                scroll_area,
                0,
                20,
                0x00ff_ffff,
                vec![255u8; scroll_area.size.pixels()? * 4],
            )?)],
        };
        assert!(st.apply_to_frame(
            &mut s_frame,
            progressive::PreviewSignal::default(),
            t0 + Duration::from_millis(50),
            true,
            Vec::new(),
            MAX_BODY,
        ));
        assert_eq!(st.pending().len(), 1);
        assert_eq!(
            st.pending()[0].rect,
            Rect {
                x: 40,
                y: 20,
                size: Size { w: 140, h: 140 },
            }
        );
        assert_eq!(st.pending()[0].since, t0);

        // A scroll whose source box is completely disjoint from pending clears pending completely.
        // Scroll area y: 20..220 with dy=199 has source box y: 219..220 (disjoint from y: 20..160).
        let mut big_scroll = Frame {
            stamp: Stamp {
                epoch: 50,
                frame: 4,
            },
            base: 3,
            size: canvas,
            ops: vec![Op::Scroll(Scroll::new(
                Rect {
                    x: 20,
                    y: 20,
                    size: Size { w: 200, h: 200 },
                },
                0,
                199,
                0x00ff_ffff,
                vec![255u8; 200 * 200 * 4],
            )?)],
        };
        assert!(st.apply_to_frame(
            &mut big_scroll,
            progressive::PreviewSignal::default(),
            t0 + Duration::from_millis(60),
            true,
            Vec::new(),
            MAX_BODY,
        ));
        assert!(st.pending().is_empty());
        Ok(())
    }

    #[test]
    fn continuous_small_updates_do_not_starve_80ms_convergence() -> Result<()> {
        use xb_protocol::{Op, ROOT, Rect, Size};

        let size = Size { w: 400, h: 300 };
        let make_pattern = |w: u32, h: u32, seed: u8| -> Vec<u8> {
            let mut buf = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                for x in 0..w {
                    buf.extend([
                        seed.wrapping_add(x as u8),
                        seed.wrapping_mul(3).wrapping_add(y as u8),
                        ((x ^ y) as u8).wrapping_add(seed),
                        255,
                    ]);
                }
            }
            buf
        };
        let wrap = |base: u64, ops: Vec<Op>| -> Capture {
            phase2_capture(
                42,
                base + 1,
                base,
                size,
                ops,
                Vec::new(),
                Vec::new(),
                None,
                0,
            )
        };
        let mut server = RenderCore::new(
            42,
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
        let mut client = Desktop::new(42)?;
        let t0 = Instant::now();
        let (Some(f1), _) = server.plan_at(
            wrap(
                0,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: vec![255u8; size.pixels()? * 4],
                }],
            ),
            None,
            Stamp {
                epoch: 42,
                frame: 0,
            },
            false,
            progressive::PreviewSignal::default(),
            t0,
        )?
        else {
            panic!("expected reset");
        };
        client.apply(&f1)?;

        let big = Rect {
            x: 10,
            y: 10,
            size: Size { w: 160, h: 140 },
        };
        let (Some(f2), _) = server.plan_at(
            wrap(
                1,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: big,
                    bgra: make_pattern(160, 140, 19),
                }],
            ),
            None,
            f1.stamp,
            false,
            progressive::PreviewSignal {
                congested: true,
                high_churn: false,
            },
            t0,
        )?
        else {
            panic!("expected preview");
        };
        assert!(matches!(f2.ops.as_slice(), [Op::PreviewPatch { .. }]));
        client.apply(&f2)?;

        // Blinking 4x4 cursor updates every 16 ms (never idle!) must NOT starve 80 ms convergence.
        let mut prev = f2.stamp;
        for step in 1..=6u64 {
            let (Some(f), _) = server.plan_at(
                wrap(
                    prev.frame,
                    vec![Op::Fill {
                        dst: ROOT,
                        rect: Rect {
                            x: 350,
                            y: 250,
                            size: Size { w: 4, h: 4 },
                        },
                        rgb: (step as u32 * 0x111111) & 0xffffff,
                    }],
                ),
                None,
                prev,
                false,
                progressive::PreviewSignal::default(),
                t0 + Duration::from_millis(step * 16),
            )?
            else {
                panic!("expected cursor frame {step}");
            };
            client.apply(&f)?;
            prev = f.stamp;
        }
        // At step 5 (80 ms), convergence appended onto the active frame and cleared pending!
        assert!(server.preview.pending().is_empty());
        assert_eq!(
            client.image().unwrap().1,
            server.shadow.as_ref().unwrap().image().unwrap().1
        );
        Ok(())
    }

    #[test]
    fn review_progressive_cache() -> Result<()> {
        use xb_protocol::{Op, ROOT, Rect, Size};

        let size = Size { w: 400, h: 300 };
        let make_pattern = |w: u32, h: u32, seed: u8| -> Vec<u8> {
            let mut buf = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                for x in 0..w {
                    buf.extend([
                        seed.wrapping_add(x as u8),
                        seed.wrapping_mul(3).wrapping_add(y as u8),
                        ((x ^ y) as u8).wrapping_add(seed),
                        255,
                    ]);
                }
            }
            buf
        };
        let wrap = |base: u64, ops: Vec<Op>| -> Capture {
            phase2_capture(
                30,
                base + 1,
                base,
                size,
                ops,
                Vec::new(),
                Vec::new(),
                None,
                0,
            )
        };
        let mut server = RenderCore::new(
            30,
            &RenderOptions::new(
                true,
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
        let mut client = Desktop::new(30)?;
        let t0 = Instant::now();
        let img = make_pattern(160, 132, 55);
        let r = Rect {
            x: 5,
            y: 8,
            size: Size { w: 160, h: 132 },
        };
        let shifted = Rect {
            x: 175,
            y: 8,
            size: r.size,
        };
        let mut stamp = Stamp {
            epoch: 30,
            frame: 0,
        };
        for (tick, ops) in [
            (
                0,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: vec![255; size.pixels()? * 4],
                }],
            ),
            (
                100,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: r,
                    bgra: img.clone(),
                }],
            ),
            (200, vec![]),
            (
                300,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: shifted,
                    bgra: img.clone(),
                }],
            ),
            (500, vec![]),
        ] {
            let (f, _) = server.plan_at(
                wrap(stamp.frame, ops),
                None,
                stamp,
                false,
                progressive::PreviewSignal {
                    congested: tick == 100,
                    high_churn: false,
                },
                t0 + Duration::from_millis(tick),
            )?;
            if let Some(f) = f {
                stamp = client.apply(&f)?;
            }
            let diff = client
                .image()
                .unwrap()
                .1
                .as_chunks::<4>()
                .0
                .iter()
                .zip(
                    server
                        .shadow
                        .as_ref()
                        .unwrap()
                        .image()
                        .unwrap()
                        .1
                        .as_chunks::<4>()
                        .0,
                )
                .filter(|(a, b)| a != b)
                .count();
            if tick == 500 {
                assert_eq!(diff, 0);
            }
        }
        Ok(())
    }

    #[test]
    fn review_progressive_saved() -> Result<()> {
        use xb_protocol::{Blit, Op, ROOT, Rect, Size};

        let size = Size { w: 400, h: 300 };
        let make_pattern = |w: u32, h: u32, seed: u8| -> Vec<u8> {
            let mut buf = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                for x in 0..w {
                    buf.extend([
                        seed.wrapping_add(x as u8),
                        seed.wrapping_mul(3).wrapping_add(y as u8),
                        ((x ^ y) as u8).wrapping_add(seed),
                        255,
                    ]);
                }
            }
            buf
        };
        let wrap = |base: u64, ops: Vec<Op>| -> Capture {
            phase2_capture(
                30,
                base + 1,
                base,
                size,
                ops,
                Vec::new(),
                Vec::new(),
                None,
                0,
            )
        };
        let mut server = RenderCore::new(
            30,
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
        let mut client = Desktop::new(30)?;
        let t0 = Instant::now();
        let img = make_pattern(160, 132, 55);
        let r = Rect {
            x: 5,
            y: 8,
            size: Size { w: 160, h: 132 },
        };
        let shifted = Rect {
            x: 175,
            y: 8,
            size: r.size,
        };
        let tmp = xb_protocol::Handle {
            id: 1,
            generation: 3,
        };
        let mut stamp = Stamp {
            epoch: 30,
            frame: 0,
        };
        for (tick, ops) in [
            (
                0,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: vec![255; size.pixels()? * 4],
                }],
            ),
            (
                100,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: r,
                    bgra: img.clone(),
                }],
            ),
            (
                120,
                vec![
                    Op::Create {
                        dst: tmp,
                        size: r.size,
                    },
                    Op::Copy {
                        src: ROOT,
                        dst: tmp,
                        rects: vec![Blit {
                            sx: r.x,
                            sy: r.y,
                            to: r.size.full(),
                        }],
                    },
                ],
            ),
            (210, vec![]),
            (
                300,
                vec![Op::Copy {
                    src: tmp,
                    dst: ROOT,
                    rects: vec![Blit {
                        sx: 0,
                        sy: 0,
                        to: shifted,
                    }],
                }],
            ),
            (500, vec![]),
        ] {
            let (f, _) = server.plan_at(
                wrap(stamp.frame, ops),
                None,
                stamp,
                false,
                progressive::PreviewSignal {
                    congested: tick == 100,
                    high_churn: false,
                },
                t0 + Duration::from_millis(tick),
            )?;
            if let Some(f) = f {
                stamp = client.apply(&f)?;
            }
            let diff = client
                .image()
                .unwrap()
                .1
                .as_chunks::<4>()
                .0
                .iter()
                .zip(
                    server
                        .shadow
                        .as_ref()
                        .unwrap()
                        .image()
                        .unwrap()
                        .1
                        .as_chunks::<4>()
                        .0,
                )
                .filter(|(a, b)| a != b)
                .count();
            if tick == 500 {
                assert_eq!(diff, 0);
            }
        }
        Ok(())
    }

    #[test]
    fn review_progressive_underlay() -> Result<()> {
        use xb_protocol::{Op, ROOT, Rect, Size};

        let size = Size { w: 400, h: 300 };
        let make_pattern = |w: u32, h: u32, seed: u8| -> Vec<u8> {
            let mut buf = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                for x in 0..w {
                    buf.extend([
                        seed.wrapping_add(x as u8),
                        seed.wrapping_mul(3).wrapping_add(y as u8),
                        ((x ^ y) as u8).wrapping_add(seed),
                        255,
                    ]);
                }
            }
            buf
        };
        let wrap = |base: u64, ops: Vec<Op>| -> Capture {
            let mut c = phase2_capture(
                30,
                base + 1,
                base,
                size,
                ops,
                Vec::new(),
                Vec::new(),
                None,
                0,
            );
            c.scene = Some(scene::Scene {
                nodes: vec![scene::Node {
                    id: scene::Identity {
                        xid: 77,
                        generation: 1,
                    },
                    parent: None,
                    geometry: size.full(),
                    border: 0,
                    popup: false,
                    shaped: false,
                    visible: vec![size.full()],
                }],
            });
            c
        };
        let mut server = RenderCore::new(
            30,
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
        let mut client = Desktop::new(30)?;
        let t0 = Instant::now();
        let img = make_pattern(160, 132, 55);
        let r = Rect {
            x: 5,
            y: 8,
            size: Size { w: 160, h: 132 },
        };
        let shifted = Rect {
            x: 175,
            y: 8,
            size: r.size,
        };
        let mut stamp = Stamp {
            epoch: 30,
            frame: 0,
        };
        for (tick, ops) in [
            (
                0,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: vec![255; size.pixels()? * 4],
                }],
            ),
            (
                100,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: r,
                    bgra: img.clone(),
                }],
            ),
            (200, vec![]),
            (
                300,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: shifted,
                    bgra: img.clone(),
                }],
            ),
            (500, vec![]),
        ] {
            let (f, _) = server.plan_at(
                wrap(stamp.frame, ops),
                None,
                stamp,
                false,
                progressive::PreviewSignal {
                    congested: tick == 100,
                    high_churn: false,
                },
                t0 + Duration::from_millis(tick),
            )?;
            if let Some(f) = f {
                stamp = client.apply(&f)?;
            }
            let diff = client
                .image()
                .unwrap()
                .1
                .as_chunks::<4>()
                .0
                .iter()
                .zip(
                    server
                        .shadow
                        .as_ref()
                        .unwrap()
                        .image()
                        .unwrap()
                        .1
                        .as_chunks::<4>()
                        .0,
                )
                .filter(|(a, b)| a != b)
                .count();
            if tick == 500 {
                assert_eq!(diff, 0);
            }
        }
        Ok(())
    }

    #[test]
    fn review_progressive_chain() -> Result<()> {
        use xb_protocol::{Blit, Op, ROOT, Rect, Size};

        let size = Size { w: 400, h: 300 };
        let make_pattern = |w: u32, h: u32, seed: u8| -> Vec<u8> {
            let mut buf = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                for x in 0..w {
                    buf.extend([
                        seed.wrapping_add(x as u8),
                        seed.wrapping_mul(3).wrapping_add(y as u8),
                        ((x ^ y) as u8).wrapping_add(seed),
                        255,
                    ]);
                }
            }
            buf
        };
        let wrap = |base: u64, ops: Vec<Op>| -> Capture {
            phase2_capture(
                30,
                base + 1,
                base,
                size,
                ops,
                Vec::new(),
                Vec::new(),
                None,
                0,
            )
        };

        let mut server = RenderCore::new(
            30,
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
        let mut client = Desktop::new(30)?;
        let t0 = Instant::now();

        let img = make_pattern(160, 132, 55);
        let r = Rect {
            x: 5,
            y: 8,
            size: Size { w: 160, h: 132 },
        };
        let shifted = Rect {
            x: 175,
            y: 8,
            size: r.size,
        };
        let via = Rect {
            x: 175,
            y: 155,
            size: r.size,
        };
        let tmp = xb_protocol::Handle {
            id: 1,
            generation: 3,
        };
        let mut stamp = Stamp {
            epoch: 30,
            frame: 0,
        };
        for (tick, ops) in [
            (
                0,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: vec![255; size.pixels()? * 4],
                }],
            ),
            (
                100,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: r,
                    bgra: img.clone(),
                }],
            ),
            (
                120,
                vec![
                    Op::Create {
                        dst: tmp,
                        size: r.size,
                    },
                    Op::Copy {
                        src: ROOT,
                        dst: ROOT,
                        rects: vec![Blit {
                            sx: r.x,
                            sy: r.y,
                            to: via,
                        }],
                    },
                    Op::Copy {
                        src: ROOT,
                        dst: tmp,
                        rects: vec![Blit {
                            sx: via.x,
                            sy: via.y,
                            to: r.size.full(),
                        }],
                    },
                ],
            ),
            (210, vec![]),
            (
                300,
                vec![Op::Copy {
                    src: tmp,
                    dst: ROOT,
                    rects: vec![Blit {
                        sx: 0,
                        sy: 0,
                        to: shifted,
                    }],
                }],
            ),
            (500, vec![]),
        ] {
            let (f, _) = server.plan_at(
                wrap(stamp.frame, ops),
                None,
                stamp,
                false,
                progressive::PreviewSignal {
                    congested: tick == 100,
                    high_churn: false,
                },
                t0 + Duration::from_millis(tick),
            )?;
            if let Some(f) = f {
                stamp = client.apply(&f)?;
            }
            let diff = client
                .image()
                .unwrap()
                .1
                .as_chunks::<4>()
                .0
                .iter()
                .zip(
                    server
                        .shadow
                        .as_ref()
                        .unwrap()
                        .image()
                        .unwrap()
                        .1
                        .as_chunks::<4>()
                        .0,
                )
                .filter(|(a, b)| a != b)
                .count();
            if tick == 500 {
                assert_eq!(diff, 0);
            }
        }
        Ok(())
    }

    #[test]
    fn review_progressive_chain_inline() -> Result<()> {
        use xb_protocol::{Blit, Op, ROOT, Rect, Size};

        let size = Size { w: 400, h: 300 };
        let make_pattern = |w: u32, h: u32, seed: u8| -> Vec<u8> {
            let mut buf = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                for x in 0..w {
                    buf.extend([
                        seed.wrapping_add(x as u8),
                        seed.wrapping_mul(3).wrapping_add(y as u8),
                        ((x ^ y) as u8).wrapping_add(seed),
                        255,
                    ]);
                }
            }
            buf
        };
        let wrap = |base: u64, ops: Vec<Op>| -> Capture {
            phase2_capture(
                30,
                base + 1,
                base,
                size,
                ops,
                Vec::new(),
                Vec::new(),
                None,
                0,
            )
        };

        let mut server = RenderCore::new(
            30,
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
        let mut client = Desktop::new(30)?;
        let t0 = Instant::now();

        let img = make_pattern(160, 132, 55);
        let r = Rect {
            x: 5,
            y: 8,
            size: Size { w: 160, h: 132 },
        };
        let shifted = Rect {
            x: 175,
            y: 8,
            size: r.size,
        };
        let via = Rect {
            x: 175,
            y: 155,
            size: r.size,
        };
        let tmp = xb_protocol::Handle {
            id: 1,
            generation: 3,
        };
        let mut stamp = Stamp {
            epoch: 30,
            frame: 0,
        };
        for (tick, ops) in [
            (
                0,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: vec![255; size.pixels()? * 4],
                }],
            ),
            (
                100,
                vec![
                    Op::Patch {
                        dst: ROOT,
                        rect: r,
                        bgra: img.clone(),
                    },
                    Op::Create {
                        dst: tmp,
                        size: r.size,
                    },
                    Op::Copy {
                        src: ROOT,
                        dst: ROOT,
                        rects: vec![Blit {
                            sx: r.x,
                            sy: r.y,
                            to: via,
                        }],
                    },
                    Op::Copy {
                        src: ROOT,
                        dst: tmp,
                        rects: vec![Blit {
                            sx: via.x,
                            sy: via.y,
                            to: r.size.full(),
                        }],
                    },
                ],
            ),
            (210, vec![]),
            (
                300,
                vec![Op::Copy {
                    src: tmp,
                    dst: ROOT,
                    rects: vec![Blit {
                        sx: 0,
                        sy: 0,
                        to: shifted,
                    }],
                }],
            ),
            (500, vec![]),
        ] {
            let (f, _) = server.plan_at(
                wrap(stamp.frame, ops),
                None,
                stamp,
                false,
                progressive::PreviewSignal {
                    congested: tick == 100,
                    high_churn: false,
                },
                t0 + Duration::from_millis(tick),
            )?;
            if let Some(f) = f {
                stamp = client.apply(&f)?;
            }
            let diff = client
                .image()
                .unwrap()
                .1
                .as_chunks::<4>()
                .0
                .iter()
                .zip(
                    server
                        .shadow
                        .as_ref()
                        .unwrap()
                        .image()
                        .unwrap()
                        .1
                        .as_chunks::<4>()
                        .0,
                )
                .filter(|(a, b)| a != b)
                .count();
            if tick == 500 {
                assert_eq!(diff, 0);
            }
        }
        Ok(())
    }

    #[test]
    fn review_progressive_redundant_patch() -> Result<()> {
        use xb_protocol::{Blit, Op, ROOT, Rect, Size};

        let size = Size { w: 400, h: 300 };
        let make_pattern = |w: u32, h: u32, seed: u8| -> Vec<u8> {
            let mut buf = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                for x in 0..w {
                    buf.extend([
                        seed.wrapping_add(x as u8),
                        seed.wrapping_mul(3).wrapping_add(y as u8),
                        ((x ^ y) as u8).wrapping_add(seed),
                        255,
                    ]);
                }
            }
            buf
        };
        let wrap = |base: u64, ops: Vec<Op>| -> Capture {
            phase2_capture(
                30,
                base + 1,
                base,
                size,
                ops,
                Vec::new(),
                Vec::new(),
                None,
                0,
            )
        };

        let mut server = RenderCore::new(
            30,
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
        let mut client = Desktop::new(30)?;
        let t0 = Instant::now();

        let img = make_pattern(160, 132, 55);
        let r = Rect {
            x: 5,
            y: 8,
            size: Size { w: 160, h: 132 },
        };
        let shifted = Rect {
            x: 175,
            y: 8,
            size: r.size,
        };
        let tmp = xb_protocol::Handle {
            id: 1,
            generation: 3,
        };
        let mut stamp = Stamp {
            epoch: 30,
            frame: 0,
        };
        for (tick, ops) in [
            (
                0,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: vec![255; size.pixels()? * 4],
                }],
            ),
            (
                100,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: r,
                    bgra: img.clone(),
                }],
            ),
            (
                120,
                vec![
                    Op::Patch {
                        dst: ROOT,
                        rect: r,
                        bgra: img.clone(),
                    },
                    Op::Create {
                        dst: tmp,
                        size: r.size,
                    },
                    Op::Copy {
                        src: ROOT,
                        dst: tmp,
                        rects: vec![Blit {
                            sx: r.x,
                            sy: r.y,
                            to: r.size.full(),
                        }],
                    },
                ],
            ),
            (210, vec![]),
            (
                300,
                vec![Op::Copy {
                    src: tmp,
                    dst: ROOT,
                    rects: vec![Blit {
                        sx: 0,
                        sy: 0,
                        to: shifted,
                    }],
                }],
            ),
            (500, vec![]),
        ] {
            let (f, _) = server.plan_at(
                wrap(stamp.frame, ops),
                None,
                stamp,
                false,
                progressive::PreviewSignal {
                    congested: tick == 100,
                    high_churn: false,
                },
                t0 + Duration::from_millis(tick),
            )?;
            if let Some(f) = f {
                stamp = client.apply(&f)?;
            }
            let diff = client
                .image()
                .unwrap()
                .1
                .as_chunks::<4>()
                .0
                .iter()
                .zip(
                    server
                        .shadow
                        .as_ref()
                        .unwrap()
                        .image()
                        .unwrap()
                        .1
                        .as_chunks::<4>()
                        .0,
                )
                .filter(|(a, b)| a != b)
                .count();
            if tick == 500 {
                assert_eq!(diff, 0);
            }
        }
        Ok(())
    }

    #[test]
    fn review_progressive_renewed() -> Result<()> {
        use xb_protocol::{Blit, Op, ROOT, Rect, Size};

        let size = Size { w: 400, h: 300 };
        let make_pattern = |w: u32, h: u32, seed: u8| -> Vec<u8> {
            let mut buf = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                for x in 0..w {
                    buf.extend([
                        seed.wrapping_add(x as u8),
                        seed.wrapping_mul(3).wrapping_add(y as u8),
                        ((x ^ y) as u8).wrapping_add(seed),
                        255,
                    ]);
                }
            }
            buf
        };
        let wrap = |base: u64, ops: Vec<Op>| -> Capture {
            phase2_capture(
                30,
                base + 1,
                base,
                size,
                ops,
                Vec::new(),
                Vec::new(),
                None,
                0,
            )
        };

        let mut server = RenderCore::new(
            30,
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
        let mut client = Desktop::new(30)?;
        let t0 = Instant::now();

        let img = make_pattern(160, 132, 55);
        let r = Rect {
            x: 5,
            y: 8,
            size: Size { w: 160, h: 132 },
        };
        let shifted = Rect {
            x: 175,
            y: 8,
            size: r.size,
        };
        let tmp = xb_protocol::Handle {
            id: 1,
            generation: 3,
        };
        let mut stamp = Stamp {
            epoch: 30,
            frame: 0,
        };
        for (tick, ops) in [
            (
                0,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: vec![255; size.pixels()? * 4],
                }],
            ),
            (
                100,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: r,
                    bgra: img.clone(),
                }],
            ),
            (
                120,
                vec![
                    Op::Create {
                        dst: tmp,
                        size: r.size,
                    },
                    Op::Copy {
                        src: ROOT,
                        dst: tmp,
                        rects: vec![Blit {
                            sx: r.x,
                            sy: r.y,
                            to: r.size.full(),
                        }],
                    },
                    Op::Patch {
                        dst: ROOT,
                        rect: r,
                        bgra: make_pattern(160, 132, 92),
                    },
                ],
            ),
            (210, vec![]),
            (
                300,
                vec![Op::Copy {
                    src: tmp,
                    dst: ROOT,
                    rects: vec![Blit {
                        sx: 0,
                        sy: 0,
                        to: shifted,
                    }],
                }],
            ),
            (500, vec![]),
        ] {
            let (f, _) = server.plan_at(
                wrap(stamp.frame, ops),
                None,
                stamp,
                false,
                progressive::PreviewSignal {
                    congested: tick < 150,
                    high_churn: false,
                },
                t0 + Duration::from_millis(tick),
            )?;
            if let Some(f) = f {
                stamp = client.apply(&f)?;
            }
            let diff = client
                .image()
                .unwrap()
                .1
                .as_chunks::<4>()
                .0
                .iter()
                .zip(
                    server
                        .shadow
                        .as_ref()
                        .unwrap()
                        .image()
                        .unwrap()
                        .1
                        .as_chunks::<4>()
                        .0,
                )
                .filter(|(a, b)| a != b)
                .count();
            if tick == 500 {
                assert_eq!(diff, 0);
            }
        }
        Ok(())
    }

    #[test]
    fn review_progressive_oversized_repair() -> Result<()> {
        use xb_protocol::{Blit, Op, ROOT, Rect, Size};

        let size = Size { w: 1280, h: 800 };
        let make_pattern = |w: u32, h: u32, seed: u8| -> Vec<u8> {
            let mut buf = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                for x in 0..w {
                    buf.extend([
                        seed.wrapping_add(x as u8),
                        seed.wrapping_mul(3).wrapping_add(y as u8),
                        ((x ^ y) as u8).wrapping_add(seed),
                        255,
                    ]);
                }
            }
            buf
        };
        let wrap = |base: u64, ops: Vec<Op>| -> Capture {
            phase2_capture(
                30,
                base + 1,
                base,
                size,
                ops,
                Vec::new(),
                Vec::new(),
                None,
                0,
            )
        };

        let mut server = RenderCore::new(
            30,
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
        let mut client = Desktop::new(30)?;
        let t0 = Instant::now();

        server.max_body = 4 * 1024 * 1024;
        let img = make_pattern(200, 160, 55);
        let r = Rect {
            x: 5,
            y: 8,
            size: Size { w: 200, h: 160 },
        };
        let shifted = Rect {
            x: 255,
            y: 8,
            size: r.size,
        };
        let tmp = xb_protocol::Handle {
            id: 1,
            generation: 3,
        };
        let mut stamp = Stamp {
            epoch: 30,
            frame: 0,
        };
        let (Some(f0), _) = server.plan_at(
            wrap(
                0,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: vec![255; size.pixels()? * 4],
                }],
            ),
            None,
            stamp,
            false,
            progressive::PreviewSignal::default(),
            t0,
        )?
        else {
            panic!("expected initial reset");
        };
        stamp = client.apply(&f0)?;

        let (Some(f1), _) = server.plan_at(
            wrap(
                stamp.frame,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: r,
                    bgra: img,
                }],
            ),
            None,
            stamp,
            false,
            progressive::PreviewSignal {
                congested: true,
                high_churn: false,
            },
            t0 + Duration::from_millis(100),
        )?
        else {
            panic!("expected preview");
        };
        assert!(matches!(f1.ops.as_slice(), [Op::PreviewPatch { .. }]));
        stamp = client.apply(&f1)?;

        // Repair budget exceeded on 4 MiB max_body: emits synthetic ROOT-only RESET
        // AND arms `force_next_capture_reset` so X capture must rebuild too.
        let (Some(f2), _) = server.plan_at(
            wrap(
                stamp.frame,
                vec![
                    Op::Create {
                        dst: tmp,
                        size: r.size,
                    },
                    Op::Copy {
                        src: ROOT,
                        dst: tmp,
                        rects: vec![Blit {
                            sx: r.x,
                            sy: r.y,
                            to: r.size.full(),
                        }],
                    },
                    Op::Patch {
                        dst: ROOT,
                        rect: size.full(),
                        bgra: make_pattern(1280, 800, 101),
                    },
                ],
            ),
            None,
            stamp,
            false,
            progressive::PreviewSignal::default(),
            t0 + Duration::from_millis(120),
        )?
        else {
            panic!("expected synthetic reset");
        };
        assert_eq!(f2.base, 0);
        assert!(server.force_next_capture_reset);
        stamp = client.apply(&f2)?;

        // Stale incremental delta referencing dropped `tmp` must be rejected with Error::Reset.
        let stale = wrap(
            stamp.frame,
            vec![Op::Copy {
                src: tmp,
                dst: ROOT,
                rects: vec![Blit {
                    sx: 0,
                    sy: 0,
                    to: shifted,
                }],
            }],
        );
        let err = server
            .plan_at(
                stale,
                None,
                stamp,
                false,
                progressive::PreviewSignal::default(),
                t0 + Duration::from_millis(300),
            )
            .unwrap_err();
        assert!(matches!(err.downcast_ref::<Error>(), Some(Error::Reset)));

        // Forced base=0 capture clears `force_next_capture_reset` and converges bit-exact.
        let (Some(f3), _) = server.plan_at(
            wrap(
                0,
                vec![Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: make_pattern(1280, 800, 101),
                }],
            ),
            None,
            stamp,
            false,
            progressive::PreviewSignal::default(),
            t0 + Duration::from_millis(310),
        )?
        else {
            panic!("expected forced reset baseline");
        };
        assert!(!server.force_next_capture_reset);
        let _ = client.apply(&f3)?;
        assert_eq!(
            client.image().unwrap().1,
            server.shadow.as_ref().unwrap().image().unwrap().1
        );
        Ok(())
    }

    #[test]
    fn streaming_zstd_tier_transitions_and_reset_round_trip_bit_exact() -> Result<()> {
        use xb_protocol::live::{ZSTD_STREAM, ZSTD_STREAM_RESET, decode_live_with_scratch};
        use xb_protocol::{Op, ROOT, Size};

        let size = Size { w: 128, h: 96 };
        let make_frame = |frame: u64, base: u64, seed: u8| -> Frame {
            let mut bgra = Vec::with_capacity(size.pixels().unwrap() * 4);
            for y in 0..size.h {
                for x in 0..size.w {
                    let stripe = ((x / 8 + y / 4) as u8).wrapping_mul(29);
                    let val = stripe.wrapping_add(seed);
                    bgra.extend([val, val.wrapping_add(17), val.wrapping_add(53), 255]);
                }
            }
            Frame {
                stamp: Stamp { epoch: 21, frame },
                base,
                size,
                ops: vec![Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra,
                }],
            }
        };

        let mut core = RenderCore::new(
            21,
            &RenderOptions::new(
                false,
                false,
                true,
                false,
                CompressionMode::Lz4,
                false,
                false,
                None,
            )?,
            None,
        )?;
        let mut view_scratch = LiveCodecScratch::new();
        let mut client = Desktop::new(21)?;

        let sequence = [
            (CompressionMode::Lz4, 1u64, 0u64, 1u8),
            (CompressionMode::Zstd1, 2, 1, 2),
            (CompressionMode::Zstd1, 3, 2, 3),
            (CompressionMode::Zstd4, 4, 3, 4),
            (CompressionMode::Zstd4, 5, 0, 5),
        ];

        let mut seen_flags = Vec::new();
        for (mode, fnum, base, seed) in sequence {
            core.compression = mode;
            let frame = make_frame(fnum, base, seed);
            let pkt = core.encode_reliable_frame(&frame)?;
            seen_flags.push(pkt.flags);
            let decoded = decode_live_with_scratch(&pkt, &mut view_scratch)?;
            assert_eq!(decoded, frame);
            client.apply(&decoded)?;
            assert_eq!(
                client.image().unwrap().1,
                match &frame.ops[0] {
                    Op::Patch { bgra, .. } => bgra.as_slice(),
                    _ => unreachable!(),
                }
            );
            view_scratch.recycle(decoded);
        }

        // Lz4: stateless (no stream flags).
        assert_eq!(seen_flags[0] & ZSTD_STREAM, 0);
        // Zstd1 first frame: stream + reset.
        assert_ne!(seen_flags[1] & ZSTD_STREAM, 0);
        assert_ne!(seen_flags[1] & ZSTD_STREAM_RESET, 0);
        // Zstd1 second frame: stream continuation (no reset).
        assert_ne!(seen_flags[2] & ZSTD_STREAM, 0);
        assert_eq!(seen_flags[2] & ZSTD_STREAM_RESET, 0);
        // Tier switch to Zstd4: stream + reset.
        assert_ne!(seen_flags[3] & ZSTD_STREAM, 0);
        assert_ne!(seen_flags[3] & ZSTD_STREAM_RESET, 0);
        // base=0 reset in same tier: stream + reset.
        assert_ne!(seen_flags[4] & ZSTD_STREAM, 0);
        assert_ne!(seen_flags[4] & ZSTD_STREAM_RESET, 0);

        // Ephemeral preview helper stays stateless and does not disturb the active stream.
        let preview = Frame {
            stamp: Stamp {
                epoch: 21,
                frame: 6,
            },
            base: 5,
            size,
            ops: vec![Op::PreviewPatch {
                dst: ROOT,
                rect: size.full(),
                sample_size: Size { w: 64, h: 48 },
                data: [12, 34, 56, 255].repeat(64 * 48),
            }],
        };
        let preview_pkt = core.encode_ephemeral_preview(&preview)?;
        assert_eq!(preview_pkt.tag, xb_protocol::PREVIEW_FRAME);
        assert_eq!(preview_pkt.flags & (ZSTD_STREAM | ZSTD_STREAM_RESET), 0);

        let cont = make_frame(6, 5, 6);
        let cont_pkt = core.encode_reliable_frame(&cont)?;
        assert_ne!(cont_pkt.flags & ZSTD_STREAM, 0);
        assert_eq!(cont_pkt.flags & ZSTD_STREAM_RESET, 0);
        let decoded_cont = decode_live_with_scratch(&cont_pkt, &mut view_scratch)?;
        assert_eq!(decoded_cont, cont);

        // Pure-preview split helper encodes ephemeral tag=4 plus zero-op reliable marker FRAME.
        let (pv_opt, slices, img_pkt) =
            core.encode_update_packets(&preview, /* ephemeral_preview */ true)?;
        assert!(slices.is_empty());
        let pv_pkt = pv_opt.expect("pure preview over multistream QUIC emits tag=4");
        assert_eq!(pv_pkt.tag, xb_protocol::PREVIEW_FRAME);
        let marker_decoded = decode_live_with_scratch(&img_pkt, &mut view_scratch)?;
        assert!(marker_decoded.ops.is_empty());
        assert_eq!(marker_decoded.stamp, preview.stamp);
        assert_eq!(marker_decoded.base, preview.base);
        view_scratch.recycle(marker_decoded);

        // Non-QUIC / single-stream keeps pure preview inside the reliable FRAME only.
        let (pv_none, slices_none, single_pkt) =
            core.encode_update_packets(&preview, /* ephemeral_preview */ false)?;
        assert!(pv_none.is_none());
        assert!(slices_none.is_empty());
        let single_decoded = decode_live_with_scratch(&single_pkt, &mut view_scratch)?;
        assert_eq!(single_decoded.ops, preview.ops);
        view_scratch.recycle(single_decoded);

        // Mixed frames always stay reliable-only even when multistream QUIC is active.
        let mixed = Frame {
            stamp: Stamp {
                epoch: 21,
                frame: 7,
            },
            base: 6,
            size,
            ops: vec![
                Op::Fill {
                    dst: ROOT,
                    rect: Rect {
                        x: 0,
                        y: 0,
                        size: Size { w: 4, h: 4 },
                    },
                    rgb: 0x010203,
                },
                Op::PreviewPatch {
                    dst: ROOT,
                    rect: size.full(),
                    sample_size: Size { w: 64, h: 48 },
                    data: [12, 34, 56, 255].repeat(64 * 48),
                },
            ],
        };
        let (mixed_pv, mixed_slices, mixed_pkt) =
            core.encode_update_packets(&mixed, /* ephemeral_preview */ true)?;
        assert!(mixed_pv.is_none());
        assert!(mixed_slices.is_empty());
        let mixed_decoded = decode_live_with_scratch(&mixed_pkt, &mut view_scratch)?;
        assert_eq!(mixed_decoded.ops.len(), 2);
        view_scratch.recycle(mixed_decoded);
        Ok(())
    }

    #[test]
    fn xbr3_slices_split_large_frames_and_stream_zstd_continuously_across_bands() -> Result<()> {
        use xb_protocol::live::{
            ZSTD_STREAM, ZSTD_STREAM_RESET, decode_live_slice_with_scratch,
            decode_live_with_scratch,
        };

        let size = Size { w: 1920, h: 1080 };
        let mut bgra = Vec::with_capacity(size.pixels()? * 4);
        let mut st = 0x243f_6a88_85a3_08d3u64;
        for y in 0..size.h {
            for x in 0..size.w {
                if (x + y) % 9 == 0 {
                    st = st
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    bgra.extend_from_slice(&[st as u8, (st >> 16) as u8, (st >> 32) as u8, 255]);
                } else {
                    bgra.extend_from_slice(&[
                        ((x / 8) ^ (y / 8)) as u8,
                        (y / 4) as u8,
                        (x / 4) as u8,
                        255,
                    ]);
                }
            }
        }
        let baseline = Frame {
            stamp: Stamp {
                epoch: 33,
                frame: 1,
            },
            base: 0,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra,
            }],
        };

        let split = split_frame_into_slices(&baseline).expect("1080p baseline >= 2 MiB must split");
        // 1080 rows -> 256 + 256 + 256 + 312 = 4 slices, all 64-row aligned interior splits.
        assert_eq!(split.len(), 4);
        let heights: Vec<u32> = split
            .iter()
            .map(|sf| match &sf.ops[0] {
                Op::Patch { rect, .. } => rect.size.h,
                _ => panic!("expected Patch"),
            })
            .collect();
        assert_eq!(heights, vec![256, 256, 256, 312]);

        for mode in [CompressionMode::Auto, CompressionMode::Zstd1] {
            let rate = Arc::new(Mutex::new(RateEstimator::default()));
            if mode == CompressionMode::Zstd1 {
                let mut r = rate.lock().unwrap();
                r.observe(512, 1_000);
                r.observe(125_000, 101_000);
            }
            let opts = RenderOptions::new(false, false, true, false, mode, true, false, None)?;
            let mut core = RenderCore::new_with_flags(33, &opts, Some(rate), true, true)?;
            core.slices_enabled = true;
            core.codec_scratch.set_lz4_blocks(true);
            core.codec_scratch.set_lz4_fine_blocks(true);

            let (pv, slices, tail) = core.encode_update_packets(&baseline, false)?;
            assert!(pv.is_none());
            assert_eq!(slices.len(), 3);
            assert!(slices.iter().all(|p| p.tag == xb_protocol::FRAME_SLICE));
            assert_eq!(tail.tag, xb_protocol::FRAME);

            if mode == CompressionMode::Zstd1 {
                assert_ne!(slices[0].flags & ZSTD_STREAM, 0);
                assert_ne!(slices[0].flags & ZSTD_STREAM_RESET, 0);
                for cont in [&slices[1], &slices[2], &tail] {
                    assert_ne!(cont.flags & ZSTD_STREAM, 0);
                    assert_eq!(
                        cont.flags & ZSTD_STREAM_RESET,
                        0,
                        "subsequent slices of base=0 baseline must continue 512 KiB Zstd stream"
                    );
                }
            }

            let mut dec_scratch = LiveCodecScratch::new();
            let mut total_rows = 0u32;
            let mut reassembled = Vec::with_capacity(size.pixels()? * 4);
            for sp in &slices {
                let sf = decode_live_slice_with_scratch(sp, &mut dec_scratch)?;
                let Op::Patch { rect, bgra, .. } = &sf.ops[0] else {
                    panic!("expected Patch slice");
                };
                assert_eq!(rect.y, total_rows as i32);
                total_rows += rect.size.h;
                reassembled.extend_from_slice(bgra);
            }
            let tf = decode_live_with_scratch(&tail, &mut dec_scratch)?;
            let Op::Patch { rect, bgra, .. } = &tf.ops[0] else {
                panic!("expected tail Patch");
            };
            assert_eq!(rect.y, total_rows as i32);
            total_rows += rect.size.h;
            reassembled.extend_from_slice(bgra);
            assert_eq!(total_rows, 1080);
            let Op::Patch {
                bgra: ref orig_bgra,
                ..
            } = baseline.ops[0]
            else {
                unreachable!()
            };
            assert_eq!(reassembled, *orig_bgra);

            if mode == CompressionMode::Auto {
                let upd = Update {
                    preview: None,
                    slices,
                    image: tail,
                    cursor: None,
                    assist: None,
                    reset: true,
                    move_groups: 0,
                    motion: false,
                };
                core.finish_frame_telemetry(
                    None,
                    Some(&baseline),
                    &upd,
                    stats::Flow::default(),
                    Instant::now(),
                )?;
                assert_eq!(
                    core.shadow_predictor.as_ref().map(|p| p.probes_done()),
                    Some(1),
                    "shadow predictor must still calibrate on sliced cold baseline"
                );
            }
        }
        Ok(())
    }
}
