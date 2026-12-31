use crate::connection::Connection;
use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use std::sync::{
    Arc, RwLock,
    atomic::{AtomicU64, Ordering},
};
use std::{
    collections::BTreeMap,
    io::{BufWriter, Write},
    path::PathBuf,
    time::{Duration, Instant},
};
use xb_protocol::{
    FRAME_SLICE, HEADER, Handle, LayerPlacement, MAX_BODY, MICRO_HEADER, Op, Packet, ROOT, Rect,
    Size, Stamp, applied,
    control::{
        Control, Denial, DlpPolicy, FEAT_MFA_DLP, Id, Info, MAX_CONTROL, ShadowAccess, Ticket,
    },
    live::{
        ASSIST, AssistNotice, CURSOR, CursorShape, DecodeTiming, Input, InputStream,
        LiveCodecScratch, RateEstimator, decode_live_slice_with_scratch, decode_live_with_scratch,
        decode_preview_live_with_scratch, idle, poll,
    },
    window::{Receipt, Window},
};
use xb_raster::{Desktop, LayerInfo};
use xb_transport::{WIRE_CHUNK_SIZE, Wire, is_bulk_tag};

fn packet_wire_bytes(p: &Packet) -> usize {
    if !is_bulk_tag(p.tag) && p.can_use_micro_header() {
        MICRO_HEADER + p.body.len()
    } else if p.body.is_empty() {
        HEADER
    } else {
        p.body.len().div_ceil(WIRE_CHUNK_SIZE) * HEADER + p.body.len()
    }
}

/// Maximum chunk-level silence permitted on an active live desktop stream before
/// treating the peer or network path as stalled (`Window` sends ~128 ms heartbeats).
pub const LIVE_READ_TIMEOUT: Duration = Duration::from_secs(6);
/// Hard upper bound on receiving a single multi-chunk baseline frame over ultra-narrowband.
pub const LIVE_MAX_PACKET_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_FRAME_SLICES: usize = 256;

struct PendingSlices {
    stamp: Stamp,
    base: u64,
    size: Size,
    ops: Vec<Op>,
    op_count: usize,
    pixel_bytes: usize,
    wire_bytes: usize,
    slice_count: usize,
    start: Option<Instant>,
    cpu_process_us: u64,
    decompress_us: u64,
    xeda_us: u64,
    body_us: u64,
    xeda_tiles: u32,
    lz4_parallel: bool,
    compressed: bool,
    has_lz4: bool,
    has_zstd: bool,
    has_delta: bool,
}

fn op_pixel_bytes(op: &Op) -> usize {
    match op {
        Op::Patch { bgra, .. } => bgra.len(),
        Op::UpdateLayer { data, .. } | Op::PreviewPatch { data, .. } => data.len(),
        Op::Scroll(scroll) => scroll.data().len(),
        Op::DefineAlphaGlyph(g) => g.alpha.len(),
        _ => 0,
    }
}

fn push_coalesced_op(
    ops: &mut Vec<Op>,
    next: Op,
    scratch: &mut LiveCodecScratch,
) -> std::result::Result<(), xb_protocol::Error> {
    match (ops.last_mut(), next) {
        (
            Some(Op::Patch {
                dst: prev_dst,
                rect: prev_rect,
                bgra: prev_bgra,
            }),
            Op::Patch { dst, rect, bgra },
        ) if *prev_dst == dst
            && prev_rect.x == rect.x
            && prev_rect.size.w == rect.size.w
            && i64::from(prev_rect.y) + i64::from(prev_rect.size.h) == i64::from(rect.y) =>
        {
            let new_h = prev_rect
                .size
                .h
                .checked_add(rect.size.h)
                .ok_or(xb_protocol::Error::Bounds)?;
            prev_rect.size.h = new_h;
            prev_bgra.extend_from_slice(&bgra);
            scratch.recycle_bytes(bgra);
            Ok(())
        }
        (
            Some(Op::UpdateLayer {
                layer: prev_layer,
                rect: prev_rect,
                data: prev_data,
            }),
            Op::UpdateLayer { layer, rect, data },
        ) if *prev_layer == layer
            && prev_rect.x == rect.x
            && prev_rect.size.w == rect.size.w
            && i64::from(prev_rect.y) + i64::from(prev_rect.size.h) == i64::from(rect.y) =>
        {
            let new_h = prev_rect
                .size
                .h
                .checked_add(rect.size.h)
                .ok_or(xb_protocol::Error::Bounds)?;
            prev_rect.size.h = new_h;
            prev_data.extend_from_slice(&data);
            scratch.recycle_bytes(data);
            Ok(())
        }
        (_, next) => {
            if ops.len() >= xb_protocol::MAX_OPS {
                return Err(xb_protocol::Error::Limit);
            }
            ops.push(next);
            Ok(())
        }
    }
}

/// Outcome of reading from a live [`View`] via [`View::advance_or_preview`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdvanceEvent {
    /// Reliable `IDLE` heartbeat (or rejected non-baseline frame); consumes credit if windowed.
    Idle,
    /// Reliable `FRAME` committed; consumes credit if windowed.
    Frame,
    /// Ephemeral `PREVIEW_FRAME` applied strictly to the overlay; does NOT consume credit or ack.
    Preview,
}

/// Local monotonic timestamps only. No input, server identity or pixels.
pub struct FrameTiming {
    pub frame: u64,
    pub bytes: usize,
    pub start: Instant,
    pub received: Instant,
    pub decoded: Instant,
    pub applied: Instant,
    pub acknowledged: Instant,
    pub decompress_us: u64,
    pub xeda_us: u64,
    pub body_us: u64,
    pub xeda_tiles: u32,
    pub lz4_parallel: bool,
}

fn wall_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

pub struct View {
    pub damage: Option<Arc<std::sync::Mutex<crate::damage::Damage>>>,
    pub session: Info,
    pub desktop: Arc<RwLock<Desktop>>,
    base: Stamp,
    tail: Stamp,
    pending: u8,
    poll_inflight: bool,
    pending_slices: Option<PendingSlices>,
    receipt_serial: u64,
    pub refresh_phase: Option<fn() -> (u16, u16)>,
    draining: bool,
    pub frames: u64,
    pub bytes: usize,
    pub copies: usize,
    pub scene_moves: usize,
    pub copied_pixels: u64,
    pub patched_pixels: u64,
    pub restored_pixels: u64,
    pub resets: usize,
    pub compressed: usize,
    pub lz4_frames: u64,
    pub zstd_frames: u64,
    pub delta_frames: u64,
    pub last_flags: u32,
    last_preview_frame: u64,
    pub rate: RateEstimator,
    codec_scratch: LiveCodecScratch,
    pub cursor: Option<CursorShape>,
    pub assist: AssistNotice,
    pub shadow_access: Option<ShadowAccess>,
    pub dlp: DlpPolicy,
    pub cursor_changes: usize,
    pub cursor_bytes: usize,
    pub measure: bool,
    pub timing: Option<FrameTiming>,
    completed: bool,
}

impl View {
    /// Override bounded parallel decompression for negotiated `LZ4_BLOCKS` frames.
    pub fn set_parallel_lz4_decode(&mut self, enabled: bool) {
        self.codec_scratch.set_parallel_lz4_decode(enabled);
    }

    pub async fn authorize(&self, wire: &mut Wire) -> Result<Ticket> {
        ensure!(
            self.shadow_access.is_none(),
            "auxiliary streams unavailable in shadow mode"
        );
        ensure!(
            self.pending == 0 && !self.in_slice_sequence(),
            "authorization during update window"
        );
        let Control::Granted(ticket) = wire.request(Control::Authorize(self.base)).await? else {
            bail!("expected transfer authorization");
        };
        ensure!(
            ticket.id == self.session.id && ticket.epoch == self.base.epoch,
            "wrong transfer authorization"
        );
        Ok(ticket)
    }
    pub async fn attach(wire: &mut Wire, id: Id) -> Result<Self> {
        if wire.negotiated().has(FEAT_MFA_DLP) {
            // QueryPolicy refers to the last desktop selected on this connection.
            // The launcher's list and the viewer use separate connections.
            let Control::Details(info) = wire.request(Control::Get(id)).await? else {
                bail!("expected session details");
            };
            ensure!(info.id == id, "unexpected session details");
            return Self::attach_after_get(wire, &info).await;
        }
        Self::attach_mode(wire, id, None).await
    }

    /// Immediately after Get on this wire, including the reconnect takeover check.
    pub async fn attach_after_get(wire: &mut Wire, info: &Info) -> Result<Self> {
        ensure!(info.live, "this session is not an interactive desktop");
        Self::attach_mode(wire, info.id, None).await
    }

    pub async fn attach_shadow(wire: &mut Wire, id: Id, access: ShadowAccess) -> Result<Self> {
        Self::attach_mode(wire, id, Some(access)).await
    }

    async fn attach_mode(wire: &mut Wire, id: Id, access: Option<ShadowAccess>) -> Result<Self> {
        let dlp = match crate::connection::query_policy(wire).await {
            Ok(policy) => policy,
            Err(err)
                if access.is_some() && xb_transport::as_denial(&err) == Some(Denial::Forbidden) =>
            {
                DlpPolicy::default()
            }
            Err(err) => return Err(err),
        };
        let request = match access {
            None => Control::Attach(id),
            Some(access) => Control::AttachShadow {
                id,
                access,
                assistant: String::new(),
            },
        };
        let Control::Attached(s) = wire.request(request).await? else {
            bail!("expected attachment")
        };
        ensure!(
            s.id == id && s.live,
            "this session is not an interactive desktop"
        );
        let env_flag = |name: &str, default_on: bool| -> bool {
            match std::env::var(name) {
                Ok(v) => match v.trim().to_ascii_lowercase().as_str() {
                    "1" | "true" | "on" | "yes" => true,
                    "0" | "false" | "off" | "no" => false,
                    _ => default_on,
                },
                Err(_) => default_on,
            }
        };
        let mut codec_scratch = LiveCodecScratch::new();
        if env_flag("XB_LZ4_PARALLEL_DECODE", false) {
            codec_scratch.set_parallel_lz4_decode(true);
        }
        if !env_flag("XB_LZ4_POOL", true) {
            codec_scratch.set_lz4_pool(false);
        }
        let desktop = Desktop::new(s.epoch)?;
        Ok(Self {
            damage: None,
            session: s,
            base: desktop.stamp(),
            tail: desktop.stamp(),
            pending: 0,
            poll_inflight: false,
            pending_slices: None,
            receipt_serial: 0,
            refresh_phase: None,
            draining: false,
            desktop: Arc::new(RwLock::new(desktop)),
            frames: 0,
            bytes: 0,
            copies: 0,
            scene_moves: 0,
            copied_pixels: 0,
            patched_pixels: 0,
            restored_pixels: 0,
            resets: 0,
            compressed: 0,
            lz4_frames: 0,
            zstd_frames: 0,
            delta_frames: 0,
            last_flags: 0,
            last_preview_frame: 0,
            rate: RateEstimator::default(),
            codec_scratch,
            cursor: None,
            assist: AssistNotice::default(),
            shadow_access: access,
            dlp,
            cursor_changes: 0,
            cursor_bytes: 0,
            measure: false,
            timing: None,
            completed: false,
        })
    }

    pub fn completed(&self) -> bool {
        self.completed
    }

    pub fn has_image(&self) -> bool {
        self.desktop.read().unwrap().image().is_some()
    }

    pub fn poll_inflight(&self) -> bool {
        self.poll_inflight
    }

    pub fn in_slice_sequence(&self) -> bool {
        self.poll_inflight || self.pending_slices.is_some()
    }

    pub fn layers(&self) -> Vec<LayerInfo> {
        self.desktop.read().unwrap().layers().collect()
    }

    pub fn scene(&self) -> Vec<LayerPlacement> {
        self.desktop.read().unwrap().scene().to_vec()
    }

    pub fn layer_data(&self, handle: Handle) -> Option<Vec<u8>> {
        self.desktop
            .read()
            .unwrap()
            .layer_data(handle)
            .map(<[u8]>::to_vec)
    }

    /// Pending `ROOT`-only dirty rectangles since the last damage drain.
    /// `None` means a full `ROOT` upload is needed or no damage tracker is attached.
    pub fn root_dirty(&self) -> Option<Vec<Rect>> {
        let damage = self.damage.as_ref()?.lock().unwrap();
        damage
            .root_source_rects(self.session.size)
            .map(<[Rect]>::to_vec)
    }

    /// Pending per-layer dirty rectangles since the last damage drain.
    /// `None` means no damage tracker is attached.
    pub fn layer_updates(&self) -> Option<Vec<crate::damage::LayerDirty>> {
        let damage = self.damage.as_ref()?.lock().unwrap();
        Some(damage.layer_dirty())
    }

    /// Returns composited desktop pixels (layers over `ROOT`). When `scene` is
    /// empty, reads `ROOT` without taking a write lock or populating the
    /// compositor cache.
    pub fn composited_bgra(&self) -> Option<(Size, Vec<u8>)> {
        let guard = self.desktop.read().unwrap();
        if guard.scene().is_empty() && !guard.has_preview_overlay() {
            return guard.image().map(|(s, p)| (s, p.to_vec()));
        }
        drop(guard);
        let mut guard = self.desktop.write().unwrap();
        guard.composited_bgra().map(|(s, p)| (s, p.to_vec()))
    }
    /// A policy refusal leaves the connection and the confirmed access intact.
    pub async fn set_shadow_access(
        &mut self,
        wire: &mut Wire,
        access: ShadowAccess,
    ) -> Result<bool> {
        ensure!(
            self.shadow_access.is_some() && self.pending == 0 && !self.in_slice_sequence(),
            "invalid shadow switch"
        );
        wire.control(Control::SetShadowAccess(self.base, access))
            .await?;
        let response = Control::decode(&wire.read(MAX_CONTROL).await?)?;
        if response == Control::Denied(Denial::Forbidden) {
            return Ok(false);
        }
        ensure!(
            response == Control::ShadowAccessChanged(self.base, access),
            "invalid shadow access confirmation"
        );
        self.shadow_access = Some(access);
        Ok(true)
    }

    /// A refused size leaves the old image and coordinates usable. A new
    /// size must commit a full frame before the next input poll.
    pub async fn resize(&mut self, wire: &mut Wire, requested: xb_protocol::Size) -> Result<bool> {
        if self.shadow_access.is_some() {
            return Ok(false);
        }
        ensure!(
            self.pending == 0 && !self.in_slice_sequence(),
            "resize during update window"
        );
        if self.session.size == requested {
            return Ok(true);
        }
        let Control::Resized(stamp, actual) =
            wire.request(Control::Resize(self.base, requested)).await?
        else {
            bail!("expected geometry receipt");
        };
        ensure!(stamp == self.base, "stale resize response");
        if actual == self.session.size {
            return Ok(false);
        }
        ensure!(actual == requested, "unexpected desktop size");
        let before = self.resets;
        self.session.size = actual;
        ensure!(
            self.step(wire, &[]).await? && self.resets == before + 1,
            "resize baseline missing"
        );
        Ok(true)
    }
    pub async fn step(&mut self, wire: &mut Wire, events: &[Input]) -> Result<bool> {
        ensure!(
            events.is_empty() || self.shadow_access != Some(ShadowAccess::ViewOnly),
            "read-only shadow"
        );
        ensure!(
            self.pending == 0 && !self.in_slice_sequence(),
            "poll during update window"
        );
        let start = self.measure.then(Instant::now);
        wire.send(&poll(self.base, events)?).await?;
        self.poll_inflight = true;
        Ok(matches!(
            self.receive_poll(wire, start, false).await?,
            AdvanceEvent::Frame
        ))
    }

    async fn receive_poll(
        &mut self,
        wire: &mut Wire,
        start: Option<Instant>,
        return_on_preview: bool,
    ) -> Result<AdvanceEvent> {
        match self.receive(wire, start, false, return_on_preview).await {
            Ok(AdvanceEvent::Preview) => Ok(AdvanceEvent::Preview),
            Ok(ev) => {
                self.poll_inflight = false;
                Ok(ev)
            }
            Err(err) => {
                self.poll_inflight = false;
                self.pending_slices = None;
                self.desktop.write().unwrap().clear_preview_overlay();
                Err(err)
            }
        }
    }

    pub fn pending(&self) -> u8 {
        self.pending
    }

    /// Consume a single **reliable** response. Set window to None to drain without
    /// replenishing. Never leave unread responses before a control command.
    /// Remaining includes this response, or may be u64::MAX for a viewer.
    /// Ephemeral `PREVIEW_FRAME` packets arriving ahead of the reliable response
    /// are applied to the overlay without returning early or touching credit.
    pub async fn advance(
        &mut self,
        wire: &mut Wire,
        window: Option<Window>,
        remaining: u64,
    ) -> Result<bool> {
        Ok(matches!(
            self.advance_inner(wire, window, remaining, false).await?,
            AdvanceEvent::Frame
        ))
    }

    /// Same as [`Self::advance`] except accepted ephemeral `PREVIEW_FRAME`
    /// overlays return [`AdvanceEvent::Preview`] immediately so the GUI can
    /// repaint without consuming response credit or sending `Receipt`/`Applied`.
    pub async fn advance_or_preview(
        &mut self,
        wire: &mut Wire,
        window: Option<Window>,
        remaining: u64,
    ) -> Result<AdvanceEvent> {
        self.advance_inner(wire, window, remaining, true).await
    }

    async fn advance_inner(
        &mut self,
        wire: &mut Wire,
        window: Option<Window>,
        remaining: u64,
        return_on_preview: bool,
    ) -> Result<AdvanceEvent> {
        ensure!(
            remaining > 0 && remaining >= u64::from(self.pending),
            "response budget below outstanding window"
        );
        let start = self.measure.then(Instant::now);
        if self.poll_inflight {
            return self.receive_poll(wire, start, return_on_preview).await;
        }
        if self.pending == 0 {
            let Some(config) =
                window.filter(|w| self.base.frame != 0 && remaining >= u64::from(w.depth))
            else {
                wire.send(&poll(self.base, &[])?).await?;
                self.poll_inflight = true;
                return self.receive_poll(wire, start, return_on_preview).await;
            };
            wire.send(&config.open(self.base)?).await?;
            self.pending = config.depth;
            self.tail = self.base;
            self.draining = false;
        }
        let renew = window.is_some() && !self.draining && remaining > u64::from(self.pending);
        self.receive(wire, start, renew, return_on_preview).await
    }

    async fn confirm(
        &mut self,
        wire: &mut Wire,
        stamp: Stamp,
        ok: bool,
        renew: bool,
        client_recv_us: u64,
        client_apply_us: u64,
    ) -> Result<()> {
        if self.pending == 0 {
            return wire.send(&applied(stamp, ok)).await;
        }
        let serial = self
            .receipt_serial
            .checked_add(1)
            .context("receipt sequence exhausted")?;
        let (period, phase) = self.refresh_phase.map_or((0, 0), |f| f());
        let ack = Receipt::new(stamp, serial, ok, renew && ok)
            .with_vsync(period, phase)
            .with_timestamps(0, client_recv_us, client_apply_us);
        wire.send(&ack.encode()?).await?;
        self.receipt_serial = serial;
        self.tail = stamp;
        if !ack.renew {
            self.draining = true;
            self.pending -= 1;
        }
        Ok(())
    }

    /// Decode and apply an ephemeral `PREVIEW_FRAME` strictly into the
    /// compositor overlay without advancing reliable frame state or acking.
    /// Returns `Ok(false)` when dropped due to an epoch mismatch.
    fn apply_ephemeral_preview_packet(&mut self, p: &Packet) -> Result<bool> {
        let active_epoch = self.session.epoch;
        if active_epoch == 0
            || p.stamp.epoch != active_epoch
            || (p.stamp.frame != 0 && p.stamp.frame <= self.last_preview_frame)
        {
            return Ok(false);
        }
        let frame = decode_preview_live_with_scratch(p, &mut self.codec_scratch)?;
        if frame.stamp.epoch != active_epoch
            || (frame.stamp.frame != 0 && frame.stamp.frame <= self.last_preview_frame)
        {
            self.codec_scratch.recycle(frame);
            return Ok(false);
        }
        let result = {
            let mut desktop = self.desktop.write().unwrap();
            let res = desktop.apply_ephemeral_preview(&frame);
            if res.is_ok()
                && let Some(damage) = &self.damage
            {
                damage.lock().unwrap().preview(&frame);
            }
            res
        };
        if result.is_ok() && frame.stamp.frame != 0 {
            self.last_preview_frame = frame.stamp.frame;
        }
        self.codec_scratch.recycle(frame);
        result.map(|()| true).map_err(Into::into)
    }

    fn ingest_slice_packet(
        &mut self,
        p: &Packet,
        wire_bytes: usize,
        previous: Stamp,
        invalid: bool,
        start: Option<Instant>,
    ) -> Result<bool> {
        let cpu_t0 = Instant::now();
        self.codec_scratch.set_decode_timing(self.measure);
        let slice = match decode_live_slice_with_scratch(p, &mut self.codec_scratch) {
            Ok(s) => s,
            Err(err) => {
                self.pending_slices = None;
                self.desktop.write().unwrap().clear_preview_overlay();
                return Err(err.into());
            }
        };
        let detail = if self.measure {
            self.codec_scratch.decode_timing()
        } else {
            DecodeTiming::default()
        };
        ensure!(
            !matches!(slice.ops.last(), Some(Op::InteractiveMove(_))),
            "interactive move on a slice"
        );
        if slice.stamp.epoch != self.session.epoch
            || !(slice.size == self.session.size
                || (self.shadow_access.is_some() && slice.base == 0))
            || slice.stamp.frame <= previous.frame
        {
            self.codec_scratch.recycle(slice);
            self.pending_slices = None;
            self.desktop.write().unwrap().clear_preview_overlay();
            bail!("wrong live session");
        }
        if let Some(pending) = self.pending_slices.as_ref()
            && (pending.stamp != slice.stamp
                || pending.base != slice.base
                || pending.size != slice.size
                || pending.slice_count >= MAX_FRAME_SLICES)
        {
            self.codec_scratch.recycle(slice);
            self.pending_slices = None;
            self.desktop.write().unwrap().clear_preview_overlay();
            bail!(xb_protocol::Error::Sequence);
        }
        let mut progressive_applied = false;
        if !invalid {
            let apply_res = {
                let mut desktop = self.desktop.write().unwrap();
                let res = desktop.apply_progressive_slice(&slice);
                if let Ok(true) = res
                    && let Some(damage) = &self.damage
                {
                    damage
                        .lock()
                        .unwrap()
                        .progressive_slice(slice.size, &slice.ops);
                }
                res
            };
            match apply_res {
                Ok(updated) => progressive_applied = updated,
                Err(err) => {
                    self.codec_scratch.recycle(slice);
                    self.pending_slices = None;
                    self.desktop.write().unwrap().clear_preview_overlay();
                    return Err(err.into());
                }
            }
        }
        let pending = self.pending_slices.get_or_insert_with(|| PendingSlices {
            stamp: slice.stamp,
            base: slice.base,
            size: slice.size,
            ops: Vec::with_capacity(slice.ops.len().max(4)),
            op_count: 0,
            pixel_bytes: 0,
            wire_bytes: 0,
            slice_count: 0,
            start,
            cpu_process_us: 0,
            decompress_us: 0,
            xeda_us: 0,
            body_us: 0,
            xeda_tiles: 0,
            lz4_parallel: false,
            compressed: false,
            has_lz4: false,
            has_zstd: false,
            has_delta: false,
        });
        pending.slice_count += 1;
        pending.wire_bytes = pending.wire_bytes.saturating_add(wire_bytes);
        pending.decompress_us = pending.decompress_us.saturating_add(detail.decompress_us);
        pending.xeda_us = pending.xeda_us.saturating_add(detail.xeda_us);
        pending.body_us = pending.body_us.saturating_add(detail.body_us);
        pending.xeda_tiles = pending.xeda_tiles.saturating_add(detail.xeda_tiles);
        pending.lz4_parallel |= detail.lz4_blocks_parallel;
        pending.compressed |= p.flags != 0;
        pending.has_lz4 |= (p.flags & 0b11) == 1;
        pending.has_zstd |= (p.flags & 0b11) == 2;
        pending.has_delta |= (p.flags & 4) != 0;
        if !invalid {
            for op in slice.ops {
                let px_bytes = op_pixel_bytes(&op);
                pending.op_count = pending.op_count.saturating_add(1);
                if pending.op_count > xb_protocol::MAX_OPS.saturating_mul(4) {
                    self.pending_slices = None;
                    self.desktop.write().unwrap().clear_preview_overlay();
                    bail!(xb_protocol::Error::Limit);
                }
                let Some(next_px) = pending
                    .pixel_bytes
                    .checked_add(px_bytes)
                    .filter(|&n| n <= MAX_BODY)
                else {
                    self.pending_slices = None;
                    self.desktop.write().unwrap().clear_preview_overlay();
                    bail!(xb_protocol::Error::Limit);
                };
                pending.pixel_bytes = next_px;
                if let Err(err) = push_coalesced_op(&mut pending.ops, op, &mut self.codec_scratch) {
                    self.pending_slices = None;
                    self.desktop.write().unwrap().clear_preview_overlay();
                    return Err(err.into());
                }
            }
        } else {
            self.codec_scratch.recycle(slice);
        }
        if let Some(pending) = self.pending_slices.as_mut() {
            pending.cpu_process_us = pending
                .cpu_process_us
                .saturating_add(cpu_t0.elapsed().as_micros() as u64);
        }
        Ok(progressive_applied)
    }

    async fn receive(
        &mut self,
        wire: &mut Wire,
        start: Option<Instant>,
        renew: bool,
        return_on_preview: bool,
    ) -> Result<AdvanceEvent> {
        self.timing = None;
        let windowed = self.pending > 0;
        let invalid = windowed && self.base.frame == 0;
        let previous = if windowed { self.tail } else { self.base };
        // Both side messages belong to the same previous stamp. Neither one
        // consumes a window credit; a notice may accompany an idle response.
        let (p, pkt_read_us) = loop {
            let pkt_read_started = Instant::now();
            let p = wire
                .read_with_progress(MAX_BODY, LIVE_READ_TIMEOUT, LIVE_MAX_PACKET_TIMEOUT)
                .await
                .inspect_err(|_| {
                    self.pending_slices = None;
                    self.desktop.write().unwrap().clear_preview_overlay();
                })
                .context("live stream timed out")?;
            let read_us = pkt_read_started.elapsed().as_micros() as u64;
            match p.tag {
                CURSOR => {
                    let cursor = CursorShape::parse(&p, previous)?;
                    if !invalid {
                        self.cursor = Some(cursor);
                    }
                    self.cursor_changes += 1;
                    self.cursor_bytes += packet_wire_bytes(&p);
                }
                ASSIST => {
                    self.assist = AssistNotice::parse(&p, previous)?;
                    self.bytes += packet_wire_bytes(&p);
                }
                xb_protocol::PREVIEW_FRAME => {
                    self.bytes += packet_wire_bytes(&p);
                    if !invalid
                        && self.pending_slices.is_none()
                        && self.base.frame != 0
                        && self.session.epoch != 0
                        && self.apply_ephemeral_preview_packet(&p)?
                        && return_on_preview
                    {
                        // Wake the UI immediately to display the preview overlay
                        // without sending an ack or advancing reliable state.
                        return Ok(AdvanceEvent::Preview);
                    }
                }
                FRAME_SLICE => {
                    ensure!(
                        wire.negotiated()
                            .has(xb_protocol::control::FEAT_XBR3_SLICES),
                        "unnegotiated slice"
                    );
                    let slice_wire = packet_wire_bytes(&p);
                    self.bytes += slice_wire;
                    self.rate.observe(slice_wire, read_us);
                    let updated =
                        self.ingest_slice_packet(&p, slice_wire, previous, invalid, start)?;
                    if updated && return_on_preview {
                        return Ok(AdvanceEvent::Preview);
                    }
                }
                _ => break (p, read_us),
            }
        };
        if let Ok(Control::Complete(stamp)) = Control::decode(&p) {
            if self.pending_slices.take().is_some() {
                self.desktop.write().unwrap().clear_preview_overlay();
                bail!(xb_protocol::Error::Sequence);
            }
            let _ = wire.control(Control::Detach(stamp)).await;
            self.completed = true;
            self.pending = 0;
            self.poll_inflight = false;
            self.draining = false;
            return Ok(AdvanceEvent::Idle);
        }
        let tail_wire_bytes = packet_wire_bytes(&p);
        self.bytes += tail_wire_bytes;
        self.rate.observe(tail_wire_bytes, pkt_read_us);
        let client_recv_us = wall_us();
        let client_recv_at = Instant::now();
        if p == idle(previous) {
            if self.pending_slices.take().is_some() {
                self.desktop.write().unwrap().clear_preview_overlay();
                bail!(xb_protocol::Error::Sequence);
            }
            ensure!(previous.frame != 0, "missing baseline");
            if windowed {
                let client_apply_us =
                    client_recv_us.wrapping_add(client_recv_at.elapsed().as_micros() as u64);
                self.confirm(
                    wire,
                    previous,
                    !invalid,
                    renew,
                    client_recv_us,
                    client_apply_us,
                )
                .await?;
            }
            return Ok(AdvanceEvent::Idle);
        }
        let received = self.measure.then(Instant::now);
        self.codec_scratch.set_decode_timing(self.measure);
        let mut frame = match decode_live_with_scratch(&p, &mut self.codec_scratch) {
            Ok(f) => f,
            Err(err) => {
                self.pending_slices = None;
                self.desktop.write().unwrap().clear_preview_overlay();
                return Err(err.into());
            }
        };
        let decoded = self.measure.then(Instant::now);
        let tail_detail = self.measure.then(|| self.codec_scratch.decode_timing());
        let prior_slices = self.pending_slices.take();
        if matches!(frame.ops.last(), Some(Op::InteractiveMove(_)))
            && (prior_slices.is_some()
                || !wire
                    .negotiated()
                    .has(xb_protocol::control::FEAT_INTERACTIVE_MOVE))
        {
            self.desktop.write().unwrap().clear_preview_overlay();
            bail!(xb_protocol::Error::Sequence);
        }
        if let Some(ref ps) = prior_slices
            && (ps.stamp != frame.stamp || ps.base != frame.base || ps.size != frame.size)
        {
            self.codec_scratch.recycle(frame);
            self.desktop.write().unwrap().clear_preview_overlay();
            bail!(xb_protocol::Error::Sequence);
        }
        ensure!(
            frame.stamp.epoch == self.session.epoch
                && (frame.size == self.session.size
                    || self.shadow_access.is_some() && frame.base == 0),
            "wrong live session"
        );
        if invalid {
            // The previously displayed desktop stays untouched until a new
            // complete baseline. Never apply a queued successor to it.
            ensure!(frame.stamp.frame > previous.frame, "stale dependent frame");
            let stamp = frame.stamp;
            let prior_cpu = prior_slices.as_ref().map_or(0, |ps| ps.cpu_process_us);
            let client_apply_us =
                client_recv_us.wrapping_add(client_recv_at.elapsed().as_micros() as u64);
            let eff_recv_us = client_recv_us.saturating_sub(prior_cpu).max(1);
            self.codec_scratch.recycle(frame);
            self.confirm(wire, stamp, false, false, eff_recv_us, client_apply_us)
                .await?;
            return Ok(AdvanceEvent::Idle);
        }
        let mut total_wire_bytes = tail_wire_bytes;
        let mut eff_start = start;
        let mut prior_cpu_us = 0u64;
        let mut merged_detail = tail_detail;
        let mut any_compressed = p.flags != 0;
        let mut has_lz4 = (p.flags & 0b11) == 1;
        let mut has_zstd = (p.flags & 0b11) == 2;
        let mut has_delta = (p.flags & 4) != 0;
        if let Some(mut ps) = prior_slices {
            total_wire_bytes = ps.wire_bytes.saturating_add(tail_wire_bytes);
            if eff_start.is_none() {
                eff_start = ps.start;
            }
            prior_cpu_us = ps.cpu_process_us;
            any_compressed |= ps.compressed;
            has_lz4 |= ps.has_lz4;
            has_zstd |= ps.has_zstd;
            has_delta |= ps.has_delta;
            if let Some(td) = tail_detail {
                merged_detail = Some(DecodeTiming {
                    decompress_us: ps.decompress_us.saturating_add(td.decompress_us),
                    xeda_us: ps.xeda_us.saturating_add(td.xeda_us),
                    body_us: ps.body_us.saturating_add(td.body_us),
                    xeda_tiles: ps.xeda_tiles.saturating_add(td.xeda_tiles),
                    lz4_blocks_parallel: ps.lz4_parallel || td.lz4_blocks_parallel,
                });
            }
            for op in frame.ops {
                let px_bytes = op_pixel_bytes(&op);
                ps.op_count = ps.op_count.saturating_add(1);
                if ps.op_count > xb_protocol::MAX_OPS.saturating_mul(4) {
                    self.desktop.write().unwrap().clear_preview_overlay();
                    bail!(xb_protocol::Error::Limit);
                }
                ps.pixel_bytes = ps
                    .pixel_bytes
                    .checked_add(px_bytes)
                    .filter(|&n| n <= MAX_BODY)
                    .ok_or_else(|| {
                        self.desktop.write().unwrap().clear_preview_overlay();
                        xb_protocol::Error::Limit
                    })?;
                if let Err(err) = push_coalesced_op(&mut ps.ops, op, &mut self.codec_scratch) {
                    self.desktop.write().unwrap().clear_preview_overlay();
                    return Err(err.into());
                }
            }
            frame.ops = ps.ops;
        }
        let result = {
            let mut desktop = self.desktop.write().unwrap();
            // Count actual repositioning, not an unchanged SetScene or
            // the initial placement of a newly allocated layer.
            let moved = frame.base != 0
                && frame.ops.iter().any(|op| {
                    let Op::SetScene(next) = op else { return false };
                    next.iter().any(|p| {
                        desktop
                            .scene()
                            .iter()
                            .any(|q| p.layer == q.layer && (p.x, p.y) != (q.x, q.y))
                    })
                });
            let res = desktop.apply(&frame);
            if res.is_err() {
                desktop.clear_preview_overlay();
            }
            if res.is_ok() && moved {
                self.scene_moves += 1;
            }
            if res.is_ok()
                && let Some(damage) = &self.damage
            {
                damage.lock().unwrap().committed(&frame);
            }
            res
        };
        if let Err(e) = result {
            let stamp = frame.stamp;
            let base = frame.base;
            self.codec_scratch.recycle(frame);
            let client_apply_us =
                client_recv_us.wrapping_add(client_recv_at.elapsed().as_micros() as u64);
            let eff_recv_us = client_recv_us.saturating_sub(prior_cpu_us).max(1);
            self.confirm(wire, stamp, false, false, eff_recv_us, client_apply_us)
                .await?;
            if base == 0 {
                return Err(e.into());
            }
            self.base.frame = 0;
            return Ok(AdvanceEvent::Idle);
        }
        self.session.size = frame.size;
        self.base = frame.stamp;
        let replayed = self.measure.then(Instant::now);
        let client_apply_us =
            client_recv_us.wrapping_add(client_recv_at.elapsed().as_micros() as u64);
        let eff_recv_us = client_recv_us.saturating_sub(prior_cpu_us).max(1);
        self.confirm(wire, self.base, true, renew, eff_recv_us, client_apply_us)
            .await?;
        if let (Some(start), Some(received), Some(decoded), Some(applied), Some(detail)) =
            (eff_start, received, decoded, replayed, merged_detail)
        {
            self.timing = Some(FrameTiming {
                frame: self.base.frame,
                bytes: total_wire_bytes,
                start,
                received,
                decoded,
                applied,
                acknowledged: Instant::now(),
                decompress_us: detail.decompress_us,
                xeda_us: detail.xeda_us,
                body_us: detail.body_us,
                xeda_tiles: detail.xeda_tiles,
                lz4_parallel: detail.lz4_blocks_parallel,
            });
        }
        self.frames += 1;
        self.resets += usize::from(frame.base == 0);
        self.compressed += usize::from(any_compressed);
        self.last_flags = p.flags;
        if has_zstd {
            self.zstd_frames += 1;
        } else if has_lz4 {
            self.lz4_frames += 1;
        }
        if has_delta {
            self.delta_frames += 1;
        }
        for op in &frame.ops {
            match op {
                Op::Copy {
                    src,
                    dst: ROOT,
                    rects,
                } => {
                    self.copies += rects.len();
                    for b in rects {
                        let pixels = b.to.size.pixels()? as u64;
                        if *src == ROOT {
                            self.copied_pixels += pixels;
                        } else {
                            self.restored_pixels += pixels;
                        }
                    }
                }
                Op::CopyLayer { blit, .. } => {
                    self.copies += 1;
                    self.copied_pixels += blit.to.size.pixels()? as u64;
                }
                Op::UpdateLayer { rect, .. } => self.patched_pixels += rect.size.pixels()? as u64,
                Op::Scroll(patch) => {
                    self.copied_pixels += patch.inherited() as u64;
                    self.patched_pixels += (patch.rect().size.pixels()? - patch.inherited()) as u64;
                }
                Op::Patch {
                    dst: ROOT, rect, ..
                }
                | Op::PreviewPatch {
                    dst: ROOT, rect, ..
                } => self.patched_pixels += rect.size.pixels()? as u64,
                _ => {}
            }
        }
        self.codec_scratch.recycle(frame);
        Ok(AdvanceEvent::Frame)
    }
    pub async fn detach(self, wire: &mut Wire) -> Result<()> {
        ensure!(
            self.pending == 0 && !self.in_slice_sequence(),
            "detach during update window"
        );
        ensure!(
            wire.request(Control::Detach(self.base)).await? == Control::Detached(self.base),
            "disconnect confirmation mismatch"
        );
        Ok(())
    }
}

pub fn parse_shadow(value: &str) -> Result<ShadowAccess> {
    match value {
        "view" => Ok(ShadowAccess::ViewOnly),
        "input" => Ok(ShadowAccess::SharedInput),
        _ => bail!("expected view or input"),
    }
}

#[derive(clap::Args)]
pub struct Observe {
    id: Id,
    /// Join an existing desktop as an assistant.
    #[arg(long, value_parser=parse_shadow, value_name="view|input")]
    shadow: Option<ShadowAccess>,
    #[arg(long, default_value_t = 1)]
    ticks: u64,
    #[arg(long, default_value_t = 16)]
    interval_ms: u64,
    /// Restart pacing after a missed interval, without sending a burst to catch up.
    #[arg(long)]
    paced: bool,
    /// Use independent input packets before each scheduled poll. Start at tick 1.
    #[arg(long)]
    separate_input: bool,
    /// Bound outstanding graphical replies. Use separate input when depth > 1.
    #[arg(long, default_value_t=1,value_parser=clap::value_parser!(u8).range(1..=8))]
    window: u8,
    /// Keep the controller attached after the trace. Sample the desktop every 500 ms.
    #[arg(long, default_value_t=0, value_parser=clap::value_parser!(u64).range(0..=3_600_000))]
    hold_ms: u64,
    /// Run an upload concurrently with the timed input sequence.
    #[arg(long)]
    upload: Option<PathBuf>,
    /// Fetch this Outbox file concurrently with the timed input sequence.
    #[arg(long, requires = "destination", conflicts_with = "upload")]
    download: Option<String>,
    #[arg(long, requires = "download")]
    destination: Option<PathBuf>,
    /// Test actions by tick. Each line: N move X Y, N key CODE down|up,
    /// N button NUMBER down|up, or N release.
    #[arg(long)]
    inputs: Option<PathBuf>,
    /// Save the last unscaled BGRA image to a new file.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Optional new CSV for local monotonic timing, transfer and work counts.
    #[arg(long)]
    timings: Option<PathBuf>,
    /// Synthetic marker to recognize in the applied image. Repeat X,Y,RRGGBB in order.
    #[arg(long,requires="timings",value_parser=parse_marker)]
    marker: Vec<Marker>,
}

#[derive(Clone)]
struct Marker {
    x: u16,
    y: u16,
    rgb: u32,
}

fn parse_marker(text: &str) -> Result<Marker> {
    let mut fields = text.split(',');
    let x = fields.next().context("marker X")?.parse()?;
    let y = fields.next().context("marker Y")?.parse()?;
    let color = fields.next().context("marker RGB")?;
    ensure!(
        color.len() == 6 && fields.next().is_none(),
        "expected X,Y,RRGGBB"
    );
    let rgb = u32::from_str_radix(color, 16)?;
    Ok(Marker { x, y, rgb })
}

fn marker_hit(view: &View, points: &[Marker]) -> usize {
    if points.is_empty() {
        return 0;
    }
    let check = |size: Size, bgra: &[u8]| {
        points
            .iter()
            .position(|m| {
                if u32::from(m.x) >= size.w || u32::from(m.y) >= size.h {
                    return false;
                }
                let i = (m.y as usize * size.w as usize + m.x as usize) * 4;
                bgra[i..i + 3] == m.rgb.to_le_bytes()[..3]
            })
            .map_or(0, |i| i + 1)
    };
    let guard = view.desktop.read().unwrap();
    if guard.scene().is_empty() && !guard.has_preview_overlay() {
        return guard.image().map_or(0, |(size, bgra)| check(size, bgra));
    }
    drop(guard);
    let mut guard = view.desktop.write().unwrap();
    guard
        .composited_bgra()
        .map_or(0, |(size, bgra)| check(size, bgra))
}

fn state(s: &str) -> Result<bool> {
    match s {
        "down" => Ok(true),
        "up" => Ok(false),
        _ => bail!("expected down or up"),
    }
}
fn parse(text: &str, ticks: u64) -> Result<BTreeMap<u64, Vec<Input>>> {
    let mut events = BTreeMap::<u64, Vec<Input>>::new();
    for line in text.lines() {
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        if fields.is_empty() {
            continue;
        }
        let tick = fields[0].parse()?;
        ensure!(tick < ticks, "event outside observation interval");
        let event = match &fields[1..] {
            ["move", x, y] => Input::Motion {
                x: x.parse()?,
                y: y.parse()?,
            },
            ["key", code, action] => Input::Key {
                code: code.parse()?,
                down: state(action)?,
            },
            ["button", num, action] => Input::Button {
                button: num.parse()?,
                down: state(action)?,
            },
            ["release"] => Input::ReleaseAll,
            _ => bail!("invalid test action"),
        };
        let batch = events.entry(tick).or_default();
        batch.push(event);
        ensure!(
            batch.len() <= xb_protocol::live::MAX_INPUT,
            "too many input events in one tick"
        );
    }
    Ok(events)
}

pub async fn observe(wire: &mut Wire, endpoint: &Connection, args: Observe) -> Result<()> {
    ensure!(
        (1..=1_000_000).contains(&args.ticks) && args.interval_ms <= 5000,
        "invalid test duration"
    );
    let mut events = match args.inputs {
        None => BTreeMap::new(),
        Some(file) => parse(&std::fs::read_to_string(file)?, args.ticks)?,
    };
    let window = if args.window > 1 {
        ensure!(
            (8..=100).contains(&args.interval_ms) && (args.separate_input || events.is_empty()),
            "window requires 8..100 ms and separate input"
        );
        Some(Window {
            depth: args.window,
            period_ms: args.interval_ms as u8,
        })
    } else {
        None
    };
    let mut view = if let Some(access) = args.shadow {
        ensure!(
            args.upload.is_none() && args.download.is_none(),
            "shadow cannot transfer files"
        );
        ensure!(
            access != ShadowAccess::ViewOnly || events.is_empty(),
            "read-only shadow cannot send input"
        );
        View::attach_shadow(wire, args.id, access).await?
    } else {
        View::attach(wire, args.id).await?
    };
    let mut inputs = InputStream::new(view.session.epoch);
    ensure!(
        !args.separate_input || !events.contains_key(&0),
        "independent input requires a committed first image, start at tick 1"
    );
    ensure!(
        args.marker.len() <= 128
            && args
                .marker
                .iter()
                .all(|p| (p.x as u32) < view.session.size.w && (p.y as u32) < view.session.size.h),
        "invalid marker list"
    );
    let mut timings = if let Some(path) = args.timings {
        let mut w = BufWriter::new(
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(path)?,
        );
        writeln!(
            w,
            "tick,start_us,applied_us,updated,bytes,copied,patched,restored,marker,file_bytes,scene_moves"
        )?;
        Some(w)
    } else {
        None
    };
    super::output(json!({"attached":super::info(&view.session)}))?;
    let start = Instant::now();
    let request = args.upload.map(crate::files::Request::Send).or_else(|| {
        args.download
            .zip(args.destination)
            .map(|(name, destination)| crate::files::Request::Receive { name, destination })
    });
    let progress = Arc::new(AtomicU64::new(0));
    let file = if let Some(request) = request {
        let current = progress.clone();
        let ticket = view.authorize(wire).await?;
        let connection = endpoint.clone();
        Some(tokio::spawn(async move {
            let outcome = crate::files::run(&connection, &ticket, request, |n, _| {
                current.store(n, Ordering::Relaxed);
            })
            .await?;
            let crate::files::Outcome::Complete { bytes, .. } = outcome else {
                bail!("unexpected file response");
            };
            Ok::<_, anyhow::Error>((bytes, start.elapsed().as_micros() as u64))
        }))
    } else {
        None
    };
    let mut idle = 0;
    let period = Duration::from_millis(args.interval_ms);
    let mut due = start;
    for i in 0..args.ticks {
        if window.is_none() && i > 0 && Instant::now() < due {
            tokio::time::sleep_until(due.into()).await;
        }
        if args.paced && Instant::now().saturating_duration_since(due) >= period {
            due = Instant::now();
        }
        due += period;
        let batch = events.remove(&i).unwrap_or_default();
        let scene_moves = view.scene_moves;
        let (bytes, copied, patched, restored) = (
            view.bytes,
            view.copied_pixels,
            view.patched_pixels,
            view.restored_pixels,
        );
        let begin = start.elapsed().as_micros();
        if args.separate_input && !batch.is_empty() {
            wire.send(&inputs.encode(&batch)?).await?;
        }
        let updated = if window.is_some() || args.separate_input {
            view.advance(wire, window, args.ticks - i).await?
        } else {
            view.step(wire, &batch).await?
        };
        if view.completed() {
            break;
        }
        if let Some(log) = &mut timings {
            let at = start.elapsed().as_micros();
            writeln!(
                log,
                "{i},{begin},{at},{},{},{},{},{},{},{},{}",
                u8::from(updated),
                view.bytes - bytes,
                view.copied_pixels - copied,
                view.patched_pixels - patched,
                view.restored_pixels - restored,
                marker_hit(&view, &args.marker),
                progress.load(Ordering::Relaxed),
                view.scene_moves - scene_moves
            )?;
        }
        if !updated {
            idle += 1;
        }
        if !batch.is_empty() && timings.is_none() {
            super::output(json!({"input_tick":i,"count":batch.len()}))?;
        }
    }
    if let Some(mut log) = timings {
        log.flush()?;
    }
    if let Some(path) = args.out {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)?;
        let guard = view.desktop.read().unwrap();
        if guard.scene().is_empty() && !guard.has_preview_overlay() {
            let (_, image) = guard.image().context("missing visible image")?;
            file.write_all(image)?;
        } else {
            drop(guard);
            let mut guard = view.desktop.write().unwrap();
            let (_, image) = guard.composited_bgra().context("missing visible image")?;
            file.write_all(image)?;
        }
    }
    let mut summary = json!({"id":view.session.id.to_string(),"epoch":view.session.epoch,"frames":view.frames,
        "idle":idle,"bytes":view.bytes,"resets":view.resets,"compressed":view.compressed,
        "copies":view.copies,"scene_moves":view.scene_moves,"elapsed_us":start.elapsed().as_micros() as u64,
        "cursor_changes":view.cursor_changes,"cursor_bytes":view.cursor_bytes,
        "cursor":view.cursor.as_ref().map(|shape|[shape.width,shape.height,shape.xhot,shape.yhot])});
    if let Some(file) = file {
        while !file.is_finished() {
            view.step(wire, &[]).await?;
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let (bytes, elapsed) = file.await??;
        summary["file_bytes"] = json!(bytes);
        summary["file_elapsed_us"] = json!(elapsed);
    }
    if args.hold_ms > 0 {
        let (frames, bytes, resets) = (view.frames, view.bytes, view.resets);
        let wait = Duration::from_millis(args.hold_ms);
        let since = Instant::now();
        let mut polls = 0u64;
        while since.elapsed() < wait && !view.completed() {
            tokio::time::sleep(
                wait.saturating_sub(since.elapsed())
                    .min(Duration::from_millis(500)),
            )
            .await;
            view.step(wire, &[]).await?;
            polls += 1;
        }
        summary["hold"] = json!({"polls":polls,"frames":view.frames-frames,
            "bytes":view.bytes-bytes,"resets":view.resets-resets,
            "elapsed_ms":since.elapsed().as_millis() as u64});
    }
    if let Some(access) = view.shadow_access {
        summary["shadow"] = json!(access_name(access));
    }
    summary["viewers"] = json!(view.assist.viewers.iter().map(|item|
        json!({"name":item.name,"is_admin":item.is_admin,"access":access_name(item.access)})
    ).collect::<Vec<_>>());
    if !view.completed() {
        view.detach(wire).await?;
    }
    super::output(summary)
}

fn access_name(access: ShadowAccess) -> &'static str {
    match access {
        ShadowAccess::ViewOnly => "view",
        ShadowAccess::SharedInput => "input",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_wire_bytes_matches_micro_full_and_chunked_headers() {
        let micro = Packet {
            tag: xb_protocol::live::IDLE,
            flags: 0,
            stamp: Stamp { epoch: 1, frame: 2 },
            body: vec![0; 16],
        };
        assert_eq!(packet_wire_bytes(&micro), MICRO_HEADER + 16);

        let bulk_small = Packet {
            tag: xb_protocol::FRAME,
            flags: 0,
            stamp: Stamp { epoch: 1, frame: 2 },
            body: vec![0; 16],
        };
        assert_eq!(packet_wire_bytes(&bulk_small), HEADER + 16);

        let bulk_empty = Packet {
            tag: xb_protocol::FRAME,
            flags: 0,
            stamp: Stamp { epoch: 1, frame: 2 },
            body: Vec::new(),
        };
        assert_eq!(packet_wire_bytes(&bulk_empty), HEADER);

        let bulk_chunked = Packet {
            tag: xb_protocol::FRAME,
            flags: 0,
            stamp: Stamp { epoch: 1, frame: 2 },
            body: vec![0; WIRE_CHUNK_SIZE + 1],
        };
        assert_eq!(
            packet_wire_bytes(&bulk_chunked),
            2 * HEADER + WIRE_CHUNK_SIZE + 1
        );
    }

    #[test]
    fn view_exposes_layers_scene_dirty_and_zero_copy_composited() {
        let size = Size { w: 16, h: 16 };
        let mut desktop = Desktop::new(1).unwrap();
        let root_px = [10, 20, 30, 255].repeat(size.pixels().unwrap());
        desktop
            .apply(&xb_protocol::Frame {
                stamp: Stamp { epoch: 1, frame: 1 },
                base: 0,
                size,
                ops: vec![Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: root_px.clone(),
                }],
            })
            .unwrap();
        let damage = Arc::new(std::sync::Mutex::new(crate::damage::Damage::default()));
        damage.lock().unwrap().committed(&xb_protocol::Frame {
            stamp: Stamp { epoch: 1, frame: 1 },
            base: 0,
            size,
            ops: vec![],
        });
        let view = View {
            damage: Some(Arc::clone(&damage)),
            session: Info {
                id: Id([0; 16]),
                name: "test".to_owned(),
                epoch: 1,
                busy: false,
                live: true,
                size,
            },
            desktop: Arc::new(RwLock::new(desktop)),
            base: Stamp { epoch: 1, frame: 1 },
            tail: Stamp { epoch: 1, frame: 1 },
            pending: 0,
            poll_inflight: false,
            pending_slices: None,
            receipt_serial: 0,
            refresh_phase: None,
            draining: false,
            frames: 1,
            bytes: 0,
            copies: 0,
            scene_moves: 0,
            copied_pixels: 0,
            patched_pixels: 0,
            restored_pixels: 0,
            resets: 1,
            compressed: 0,
            lz4_frames: 0,
            zstd_frames: 0,
            delta_frames: 0,
            last_flags: 0,
            last_preview_frame: 0,
            rate: RateEstimator::default(),
            codec_scratch: LiveCodecScratch::new(),
            cursor: None,
            assist: AssistNotice::default(),
            shadow_access: None,
            dlp: DlpPolicy::default(),
            cursor_changes: 0,
            cursor_bytes: 0,
            measure: false,
            timing: None,
            completed: false,
        };
        assert!(view.layers().is_empty());
        assert!(view.scene().is_empty());
        assert!(view.root_dirty().is_none());
        assert_eq!(view.composited_bgra(), Some((size, root_px)));

        let _ = damage.lock().unwrap().take_pending();
        let layer = Handle {
            id: 2,
            generation: 2,
        };
        let rect = Rect {
            x: 0,
            y: 0,
            size: Size { w: 4, h: 4 },
        };
        let layer_px = [100, 50, 25, 128].repeat(16);
        let f2 = xb_protocol::Frame {
            stamp: Stamp { epoch: 1, frame: 2 },
            base: 1,
            size,
            ops: vec![
                Op::CreateLayer {
                    layer,
                    size: Size { w: 4, h: 4 },
                    opaque: false,
                },
                Op::UpdateLayer {
                    layer,
                    rect,
                    data: layer_px.clone(),
                },
                Op::SetScene(vec![LayerPlacement {
                    layer,
                    x: 2,
                    y: 3,
                    clip: vec![],
                    opacity: 255,
                }]),
            ],
        };
        view.desktop.write().unwrap().apply(&f2).unwrap();
        damage.lock().unwrap().committed(&f2);
        assert_eq!(view.layers().len(), 1);
        assert_eq!(view.scene().len(), 1);
        assert_eq!(view.layer_data(layer), Some(layer_px));
        assert_eq!(view.root_dirty(), Some(vec![]));
        assert_eq!(
            view.layer_updates(),
            Some(vec![crate::damage::LayerDirty {
                handle: layer,
                rects: None,
            }])
        );
        let (_, comp) = view.composited_bgra().unwrap();
        let off = (3 * 16 + 2) * 4;
        assert_ne!(&comp[off..off + 4], &[10, 20, 30, 255]);

        let _ = damage.lock().unwrap().take_pending();
        let sub = Rect {
            x: 1,
            y: 1,
            size: Size { w: 2, h: 2 },
        };
        let f3 = xb_protocol::Frame {
            stamp: Stamp { epoch: 1, frame: 3 },
            base: 2,
            size,
            ops: vec![Op::UpdateLayer {
                layer,
                rect: sub,
                data: [10, 200, 10, 255].repeat(4),
            }],
        };
        view.desktop.write().unwrap().apply(&f3).unwrap();
        damage.lock().unwrap().committed(&f3);
        assert_eq!(view.root_dirty(), Some(vec![]));
        assert_eq!(
            view.layer_updates(),
            Some(vec![crate::damage::LayerDirty {
                handle: layer,
                rects: Some(vec![sub]),
            }])
        );
    }

    #[test]
    fn preview_patch_applies_marks_damage_and_recycles_buffer() {
        use xb_protocol::live::{Compression, decode_live_with_scratch, encode_live_with_scratch};
        let size = Size { w: 200, h: 200 };
        let rect = Rect {
            x: 10,
            y: 12,
            size: Size { w: 129, h: 131 },
        };
        let sample_size = Size { w: 65, h: 66 };
        let mut data = Vec::with_capacity(sample_size.pixels().unwrap() * 4);
        for y in 0..sample_size.h {
            for x in 0..sample_size.w {
                data.extend([
                    (x & 0xff) as u8,
                    (y & 0xff) as u8,
                    ((x + y) & 0xff) as u8,
                    255,
                ]);
            }
        }
        let mut desktop = Desktop::new(1).unwrap();
        let mut damage = crate::damage::Damage::default();
        let reset = xb_protocol::Frame {
            stamp: Stamp { epoch: 1, frame: 1 },
            base: 0,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: [0, 0, 0, 255].repeat(size.pixels().unwrap()),
            }],
        };
        desktop.apply(&reset).unwrap();
        damage.committed(&reset);
        let _ = damage.take_pending();

        let preview = xb_protocol::Frame {
            stamp: Stamp { epoch: 1, frame: 2 },
            base: 1,
            size,
            ops: vec![Op::PreviewPatch {
                dst: ROOT,
                rect,
                sample_size,
                data,
            }],
        };
        let mut scratch = LiveCodecScratch::new();
        let pkt = encode_live_with_scratch(&preview, true, Compression::Lz4, &mut scratch).unwrap();
        let f1 = decode_live_with_scratch(&pkt, &mut scratch).unwrap();
        desktop.apply(&f1).unwrap();
        damage.committed(&f1);
        assert_eq!(damage.source_rects(size), Some(&[rect][..]));
        assert_eq!(damage.root_source_rects(size), Some(&[rect][..]));
        let p1 = match &f1.ops[0] {
            Op::PreviewPatch { data, .. } => data.as_ptr(),
            _ => panic!("expected PreviewPatch"),
        };
        scratch.recycle(f1);
        let f2 = decode_live_with_scratch(&pkt, &mut scratch).unwrap();
        let p2 = match &f2.ops[0] {
            Op::PreviewPatch { data, .. } => data.as_ptr(),
            _ => panic!("expected PreviewPatch"),
        };
        assert_eq!(p1, p2, "expected PreviewPatch buffer recycling");
    }

    #[test]
    fn ephemeral_preview_packet_checks_epoch_marks_damage_and_keeps_reliable_state() {
        use xb_protocol::live::{Compression, encode_preview_live_with_scratch};

        let size = Size { w: 200, h: 200 };
        let rect = Rect {
            x: 16,
            y: 16,
            size: Size { w: 128, h: 128 },
        };
        let sample_size = Size { w: 64, h: 64 };
        let preview_data = [20, 40, 220, 255].repeat(sample_size.pixels().unwrap());

        let mut desktop = Desktop::new(7).unwrap();
        let reset = xb_protocol::Frame {
            stamp: Stamp { epoch: 7, frame: 1 },
            base: 0,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: [0, 0, 0, 255].repeat(size.pixels().unwrap()),
            }],
        };
        desktop.apply(&reset).unwrap();
        let damage = Arc::new(std::sync::Mutex::new(crate::damage::Damage::default()));
        damage.lock().unwrap().committed(&reset);
        let _ = damage.lock().unwrap().take_pending();

        let mut view = View {
            damage: Some(Arc::clone(&damage)),
            session: Info {
                id: Id([0; 16]),
                name: "preview".to_owned(),
                epoch: 7,
                busy: false,
                live: true,
                size,
            },
            desktop: Arc::new(RwLock::new(desktop)),
            base: Stamp { epoch: 7, frame: 1 },
            tail: Stamp { epoch: 7, frame: 1 },
            pending: 0,
            poll_inflight: false,
            pending_slices: None,
            receipt_serial: 0,
            refresh_phase: None,
            draining: false,
            frames: 1,
            bytes: 0,
            copies: 0,
            scene_moves: 0,
            copied_pixels: 0,
            patched_pixels: 0,
            restored_pixels: 0,
            resets: 1,
            compressed: 0,
            lz4_frames: 0,
            zstd_frames: 0,
            delta_frames: 0,
            last_flags: 0,
            last_preview_frame: 0,
            rate: RateEstimator::default(),
            codec_scratch: LiveCodecScratch::new(),
            cursor: None,
            assist: AssistNotice::default(),
            shadow_access: None,
            dlp: DlpPolicy::default(),
            cursor_changes: 0,
            cursor_bytes: 0,
            measure: false,
            timing: None,
            completed: false,
        };

        let mut enc_scratch = LiveCodecScratch::new();
        let stale_pkt = encode_preview_live_with_scratch(
            &xb_protocol::Frame {
                stamp: Stamp { epoch: 6, frame: 9 },
                base: 1,
                size,
                ops: vec![Op::PreviewPatch {
                    dst: ROOT,
                    rect,
                    sample_size,
                    data: preview_data.clone(),
                }],
            },
            true,
            Compression::Lz4,
            &mut enc_scratch,
        )
        .unwrap();
        assert!(!view.apply_ephemeral_preview_packet(&stale_pkt).unwrap());
        assert_eq!(damage.lock().unwrap().source_rects(size), Some(&[][..]));

        let ok_pkt = encode_preview_live_with_scratch(
            &xb_protocol::Frame {
                stamp: Stamp { epoch: 7, frame: 9 },
                base: 1,
                size,
                ops: vec![Op::PreviewPatch {
                    dst: ROOT,
                    rect,
                    sample_size,
                    data: preview_data,
                }],
            },
            true,
            Compression::Lz4,
            &mut enc_scratch,
        )
        .unwrap();
        assert_eq!(ok_pkt.tag, xb_protocol::PREVIEW_FRAME);
        assert!(view.apply_ephemeral_preview_packet(&ok_pkt).unwrap());
        // Reliable stamp, frame counter, and canonical ROOT stay untouched.
        assert_eq!(view.base, Stamp { epoch: 7, frame: 1 });
        assert_eq!(view.tail, Stamp { epoch: 7, frame: 1 });
        assert_eq!(view.frames, 1);
        assert_eq!(damage.lock().unwrap().source_rects(size), Some(&[rect][..]));
        {
            let guard = view.desktop.read().unwrap();
            let (_, raw) = guard.image().unwrap();
            assert_eq!(&raw[..4], &[0, 0, 0, 255]);
        }
        let (_, comp) = view.composited_bgra().unwrap();
        let off = (16 * 200 + 16) * 4;
        assert_eq!(&comp[off..off + 4], &[20, 40, 220, 255]);
        // Duplicate/stale preview_seq in the same epoch is ignored without error.
        assert!(!view.apply_ephemeral_preview_packet(&ok_pkt).unwrap());
    }

    #[tokio::test]
    async fn receive_returns_immediately_on_preview_then_reliable_frame_restores_exact_pixels() {
        use xb_protocol::live::{
            Compression, encode_live_with_scratch, encode_preview_live_with_scratch,
        };

        let size = Size { w: 200, h: 160 };
        let rect = Rect {
            x: 16,
            y: 16,
            size: Size { w: 128, h: 128 },
        };
        let mut desktop = Desktop::new(7).unwrap();
        let reset = xb_protocol::Frame {
            stamp: Stamp { epoch: 7, frame: 1 },
            base: 0,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: [0, 0, 0, 255].repeat(size.pixels().unwrap()),
            }],
        };
        desktop.apply(&reset).unwrap();
        let damage = Arc::new(std::sync::Mutex::new(crate::damage::Damage::default()));
        damage.lock().unwrap().committed(&reset);
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let mut client_wire = Wire::new(client_io);
        let mut server_wire = Wire::new(server_io);
        let mut view = View {
            session: Info {
                id: Id([1; 16]),
                name: "preview".into(),
                epoch: 7,
                busy: false,
                live: true,
                size,
            },
            desktop: Arc::new(RwLock::new(desktop)),
            damage: Some(damage.clone()),
            base: Stamp { epoch: 7, frame: 1 },
            tail: Stamp { epoch: 7, frame: 1 },
            pending: 2,
            poll_inflight: false,
            pending_slices: None,
            draining: false,
            receipt_serial: 0,
            refresh_phase: None,
            frames: 1,
            resets: 1,
            bytes: 0,
            compressed: 0,
            lz4_frames: 0,
            zstd_frames: 0,
            delta_frames: 0,
            copies: 0,
            scene_moves: 0,
            copied_pixels: 0,
            patched_pixels: 0,
            restored_pixels: 0,
            last_flags: 0,
            last_preview_frame: 0,
            rate: RateEstimator::default(),
            codec_scratch: LiveCodecScratch::new(),
            cursor: None,
            assist: AssistNotice::default(),
            shadow_access: None,
            dlp: DlpPolicy::default(),
            cursor_changes: 0,
            cursor_bytes: 0,
            measure: false,
            timing: None,
            completed: false,
        };

        let sample_size = Size { w: 64, h: 64 };
        let preview_px = [10, 200, 30, 255].repeat(sample_size.pixels().unwrap());
        let mut enc_scratch = LiveCodecScratch::new();
        let preview_pkt = encode_preview_live_with_scratch(
            &xb_protocol::Frame {
                stamp: Stamp { epoch: 7, frame: 2 },
                base: 1,
                size,
                ops: vec![Op::PreviewPatch {
                    dst: ROOT,
                    rect,
                    sample_size,
                    data: preview_px,
                }],
            },
            true,
            Compression::Lz4,
            &mut enc_scratch,
        )
        .unwrap();

        // Send ONLY the ephemeral PREVIEW_FRAME (withhold the reliable frame!).
        server_wire
            .writer()
            .send_ephemeral_preview(&preview_pkt)
            .await
            .unwrap();
        let changed = tokio::time::timeout(
            Duration::from_secs(2),
            view.receive(&mut client_wire, None, false, true),
        )
        .await
        .expect("receive must return immediately on PREVIEW_FRAME")
        .unwrap();
        assert_eq!(changed, AdvanceEvent::Preview);
        // Zero Receipt/Applied ack sent; reliable state untouched; overlay active.
        assert_eq!(view.base, Stamp { epoch: 7, frame: 1 });
        assert_eq!(view.tail, Stamp { epoch: 7, frame: 1 });
        assert_eq!(view.pending, 2);
        assert_eq!(view.receipt_serial, 0);
        assert_eq!(view.frames, 1);
        tokio::select! {
            biased;
            r = server_wire.read(MAX_BODY) => panic!("unexpected ack on PREVIEW_FRAME: {r:?}"),
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
        assert!(view.desktop.read().unwrap().has_preview_overlay());
        {
            let guard = view.desktop.read().unwrap();
            let (_, raw) = guard.image().unwrap();
            assert_eq!(&raw[..4], &[0, 0, 0, 255]);
        }
        let off = (20 * 200 + 20) * 4;
        {
            let (_, comp) = view.composited_bgra().unwrap();
            assert_eq!(&comp[off..off + 4], &[10, 200, 30, 255]);
        }

        // Now send the reliable lossless frame with exact canonical pixels.
        let mut canonical_bgra = [50, 60, 240, 255].repeat(rect.size.pixels().unwrap());
        canonical_bgra[0..4].copy_from_slice(&[7, 8, 9, 255]);
        let reliable_pkt = encode_live_with_scratch(
            &xb_protocol::Frame {
                stamp: Stamp { epoch: 7, frame: 2 },
                base: 1,
                size,
                ops: vec![Op::Patch {
                    dst: ROOT,
                    rect,
                    bgra: canonical_bgra.clone(),
                }],
            },
            true,
            Compression::Lz4,
            &mut enc_scratch,
        )
        .unwrap();
        server_wire.send(&reliable_pkt).await.unwrap();
        let changed = view
            .receive(&mut client_wire, None, false, true)
            .await
            .unwrap();
        assert_eq!(changed, AdvanceEvent::Frame);
        assert!(!view.desktop.read().unwrap().has_preview_overlay());
        assert_eq!(view.base, Stamp { epoch: 7, frame: 2 });
        assert_eq!(view.frames, 2);
        let (_, comp) = view.composited_bgra().unwrap();
        let corner = (16 * 200 + 16) * 4;
        assert_eq!(&comp[corner..corner + 4], &[7, 8, 9, 255]);
        assert_eq!(&comp[off..off + 4], &[50, 60, 240, 255]);
    }

    #[tokio::test]
    async fn advance_keeps_credit_budget_across_preview_and_zero_op_marker_converges() {
        use xb_protocol::live::{
            Compression, encode_live_with_scratch, encode_preview_live_with_scratch,
        };

        let size = Size { w: 200, h: 160 };
        let rect = Rect {
            x: 16,
            y: 16,
            size: Size { w: 128, h: 128 },
        };
        let mut desktop = Desktop::new(7).unwrap();
        let initial_px = [0, 0, 0, 255].repeat(size.pixels().unwrap());
        let reset = xb_protocol::Frame {
            stamp: Stamp { epoch: 7, frame: 1 },
            base: 0,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: initial_px.clone(),
            }],
        };
        desktop.apply(&reset).unwrap();
        let rev0 = desktop.visible_revision();
        let damage = Arc::new(std::sync::Mutex::new(crate::damage::Damage::default()));
        damage.lock().unwrap().committed(&reset);
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let mut client_wire = Wire::new(client_io);
        let mut server_wire = Wire::new(server_io);
        let mut view = View {
            session: Info {
                id: Id([2; 16]),
                name: "observe-budget".into(),
                epoch: 7,
                busy: false,
                live: true,
                size,
            },
            desktop: Arc::new(RwLock::new(desktop)),
            damage: Some(damage),
            base: Stamp { epoch: 7, frame: 1 },
            tail: Stamp { epoch: 7, frame: 1 },
            pending: 2,
            poll_inflight: false,
            pending_slices: None,
            draining: false,
            receipt_serial: 0,
            refresh_phase: None,
            frames: 1,
            resets: 1,
            bytes: 0,
            compressed: 0,
            lz4_frames: 0,
            zstd_frames: 0,
            delta_frames: 0,
            copies: 0,
            scene_moves: 0,
            copied_pixels: 0,
            patched_pixels: 0,
            restored_pixels: 0,
            last_flags: 0,
            last_preview_frame: 0,
            rate: RateEstimator::default(),
            codec_scratch: LiveCodecScratch::new(),
            cursor: None,
            assist: AssistNotice::default(),
            shadow_access: None,
            dlp: DlpPolicy::default(),
            cursor_changes: 0,
            cursor_bytes: 0,
            measure: false,
            timing: None,
            completed: false,
        };

        let sample_size = Size { w: 64, h: 64 };
        let mut enc_scratch = LiveCodecScratch::new();
        let mk_preview = |frame: u64, px: [u8; 4], scratch: &mut LiveCodecScratch| {
            encode_preview_live_with_scratch(
                &xb_protocol::Frame {
                    stamp: Stamp { epoch: 7, frame },
                    base: frame - 1,
                    size,
                    ops: vec![Op::PreviewPatch {
                        dst: ROOT,
                        rect,
                        sample_size,
                        data: px.repeat(sample_size.pixels().unwrap()),
                    }],
                },
                true,
                Compression::Lz4,
                scratch,
            )
            .unwrap()
        };

        // Astra's exact repro: remaining=2, pending=2, PREVIEW_FRAME before zero-op reliable FRAME.
        let p1 = mk_preview(2, [10, 200, 30, 255], &mut enc_scratch);
        let marker = xb_protocol::Frame {
            stamp: Stamp { epoch: 7, frame: 2 },
            base: 1,
            size,
            ops: Vec::new(),
        };
        let marker_pkt =
            encode_live_with_scratch(&marker, true, Compression::Lz4, &mut enc_scratch).unwrap();
        server_wire
            .writer()
            .send_ephemeral_preview(&p1)
            .await
            .unwrap();
        server_wire.send(&marker_pkt).await.unwrap();

        let window = Some(Window {
            depth: 2,
            period_ms: 16,
        });
        // `advance` must NOT return early on PREVIEW_FRAME; it applies preview,
        // waits for the reliable marker FRAME, and consumes 1 credit cleanly.
        assert!(view.advance(&mut client_wire, window, 2).await.unwrap());
        assert_eq!(view.pending(), 1);
        assert_eq!(view.base, Stamp { epoch: 7, frame: 2 });
        assert_eq!(view.receipt_serial, 1);
        assert!(view.desktop.read().unwrap().has_preview_overlay());
        assert_eq!(view.desktop.read().unwrap().image().unwrap().1, initial_px);
        let rev_after_p1 = view.desktop.read().unwrap().visible_revision();
        assert!(rev_after_p1 > rev0);
        // Drain server receipt for tick 1.
        let ack1 = Receipt::parse(&server_wire.read(MAX_BODY).await.unwrap()).unwrap();
        assert_eq!(ack1.stamp, Stamp { epoch: 7, frame: 2 });
        assert!(ack1.applied && !ack1.renew);

        // ScaledSurface with dirty_dst == None invalidates across baseline -> preview 1 -> preview 2.
        let mut cache = crate::scaler::ScaledSurface::default();
        let initial_scaled = cache
            .resample(size, &initial_px, (7, rev0), 150, 120, None)
            .to_vec();
        let overlay1 = view.composited_bgra().unwrap().1;
        let scaled1 = cache
            .resample(size, &overlay1, (7, rev_after_p1), 150, 120, None)
            .to_vec();
        assert_ne!(initial_scaled, scaled1);

        // Second preview sharing the same reliable stamp advances visible_revision.
        let p2 = mk_preview(3, [220, 40, 20, 255], &mut enc_scratch);
        server_wire
            .writer()
            .send_ephemeral_preview(&p2)
            .await
            .unwrap();
        // Exact lossless convergence frame for tick 2 (remaining=1, pending=1).
        let mut canonical_bgra = [50, 60, 240, 255].repeat(rect.size.pixels().unwrap());
        canonical_bgra[0..4].copy_from_slice(&[7, 8, 9, 255]);
        let conv_pkt = encode_live_with_scratch(
            &xb_protocol::Frame {
                stamp: Stamp { epoch: 7, frame: 3 },
                base: 2,
                size,
                ops: vec![Op::Patch {
                    dst: ROOT,
                    rect,
                    bgra: canonical_bgra,
                }],
            },
            true,
            Compression::Lz4,
            &mut enc_scratch,
        )
        .unwrap();
        server_wire.send(&conv_pkt).await.unwrap();

        assert!(view.advance(&mut client_wire, window, 1).await.unwrap());
        assert_eq!(view.pending(), 0);
        assert_eq!(view.base, Stamp { epoch: 7, frame: 3 });
        assert_eq!(view.receipt_serial, 2);
        assert!(!view.desktop.read().unwrap().has_preview_overlay());
        let rev_final = view.desktop.read().unwrap().visible_revision();
        assert!(rev_final > rev_after_p1);
        let final_comp = view.composited_bgra().unwrap().1;
        let scaled_final = cache
            .resample(size, &final_comp, (7, rev_final), 150, 120, None)
            .to_vec();
        assert_ne!(scaled1, scaled_final);
        let corner = (16 * 200 + 16) * 4;
        assert_eq!(&final_comp[corner..corner + 4], &[7, 8, 9, 255]);
        let ack2 = Receipt::parse(&server_wire.read(MAX_BODY).await.unwrap()).unwrap();
        assert_eq!(ack2.stamp, Stamp { epoch: 7, frame: 3 });
        assert!(ack2.applied && !ack2.renew);
    }

    #[tokio::test]
    async fn visible_revision_invalidates_consecutive_same_stamp_previews() {
        use xb_protocol::live::{Compression, encode_preview_live_with_scratch};

        let size = Size { w: 200, h: 160 };
        let rect = Rect {
            x: 16,
            y: 16,
            size: Size { w: 128, h: 128 },
        };
        let mut desktop = Desktop::new(7).unwrap();
        let initial_px = [0, 0, 0, 255].repeat(size.pixels().unwrap());
        desktop
            .apply(&xb_protocol::Frame {
                stamp: Stamp { epoch: 7, frame: 1 },
                base: 0,
                size,
                ops: vec![Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: initial_px.clone(),
                }],
            })
            .unwrap();
        let rev_base = desktop.visible_revision();
        let mut cache = crate::scaler::ScaledSurface::default();
        let s0 = cache
            .resample(size, &initial_px, (7, rev_base), 150, 120, None)
            .to_vec();

        let sample_size = Size { w: 64, h: 64 };
        let mut scratch = LiveCodecScratch::new();
        for (idx, px) in [[10, 200, 30, 255], [200, 20, 220, 255]]
            .into_iter()
            .enumerate()
        {
            let p = encode_preview_live_with_scratch(
                &xb_protocol::Frame {
                    stamp: Stamp {
                        epoch: 7,
                        frame: 2 + idx as u64,
                    },
                    base: 1,
                    size,
                    ops: vec![Op::PreviewPatch {
                        dst: ROOT,
                        rect,
                        sample_size,
                        data: px.repeat(sample_size.pixels().unwrap()),
                    }],
                },
                true,
                Compression::Lz4,
                &mut scratch,
            )
            .unwrap();
            let decoded =
                xb_protocol::live::decode_preview_live_with_scratch(&p, &mut scratch).unwrap();
            desktop.apply_ephemeral_preview(&decoded).unwrap();
            scratch.recycle(decoded);
        }
        // Reliable stamp did NOT advance across either preview, yet visible_revision did.
        assert_eq!(desktop.stamp(), Stamp { epoch: 7, frame: 1 });
        let rev_p2 = desktop.visible_revision();
        assert_eq!(rev_p2, rev_base + 2);
        let comp2 = desktop.composited_bgra().unwrap().1.to_vec();
        let s2 = cache
            .resample(size, &comp2, (7, rev_p2), 150, 120, None)
            .to_vec();
        let mut fresh = crate::scaler::ScaledSurface::default();
        let ref2 = fresh
            .resample(size, &comp2, (7, rev_p2), 150, 120, None)
            .to_vec();
        assert_eq!(s2, ref2);
        assert_ne!(s0, s2);

        desktop.clear_preview_overlay();
        let rev_cleared = desktop.visible_revision();
        assert_eq!(rev_cleared, rev_p2 + 1);
        let s_cleared = cache
            .resample(size, &initial_px, (7, rev_cleared), 150, 120, None)
            .to_vec();
        assert_eq!(s_cleared, s0);
    }

    #[tokio::test]
    async fn progressive_xbr3_slices_render_cold_baseline_and_windowed_updates_atomically() {
        use xb_protocol::live::{Compression, POLL, encode_live_slice_streaming_with_scratch};
        use xb_protocol::parse_applied;

        let size = Size { w: 640, h: 512 };
        let band_h = 128u32;
        let row_bytes = size.w as usize * 4;
        let mut full_bgra = Vec::with_capacity(size.pixels().unwrap() * 4);
        for y in 0..size.h {
            let band = (y / band_h) as u8;
            for x in 0..size.w {
                full_bgra.extend_from_slice(&[
                    band.wrapping_mul(50).wrapping_add(10),
                    (x & 0xff) as u8,
                    (y & 0xff) as u8,
                    255,
                ]);
            }
        }
        let layer = Handle {
            id: 2,
            generation: 2,
        };
        let layer_size = Size { w: 320, h: 256 };
        let layer_px = [40, 180, 90, 255].repeat(layer_size.pixels().unwrap());
        let placement = LayerPlacement {
            layer,
            x: 40,
            y: 40,
            clip: vec![],
            opacity: 255,
        };

        // Reference unsliced desktop for bit-exact equivalence check.
        let mut ref_desktop = Desktop::new(11).unwrap();
        let ref_f1 = xb_protocol::Frame {
            stamp: Stamp {
                epoch: 11,
                frame: 1,
            },
            base: 0,
            size,
            ops: vec![
                Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: full_bgra.clone(),
                },
                Op::CreateLayer {
                    layer,
                    size: layer_size,
                    opaque: true,
                },
                Op::UpdateLayer {
                    layer,
                    rect: layer_size.full(),
                    data: layer_px.clone(),
                },
                Op::SetScene(vec![placement.clone()]),
            ],
        };
        ref_desktop.apply(&ref_f1).unwrap();

        let desktop = Desktop::new(11).unwrap();
        let damage = Arc::new(std::sync::Mutex::new(crate::damage::Damage::default()));
        let (client_io, server_io) = tokio::io::duplex(2 * 1024 * 1024);
        let mut client_wire = Wire::new(client_io);
        let mut server_wire = Wire::new(server_io);
        let mut view = View {
            session: Info {
                id: Id([9; 16]),
                name: "xbr3-slices".into(),
                epoch: 11,
                busy: false,
                live: true,
                size,
            },
            desktop: Arc::new(RwLock::new(desktop)),
            damage: Some(Arc::clone(&damage)),
            base: Stamp {
                epoch: 11,
                frame: 0,
            },
            tail: Stamp {
                epoch: 11,
                frame: 0,
            },
            pending: 0,
            poll_inflight: false,
            pending_slices: None,
            draining: false,
            receipt_serial: 0,
            refresh_phase: None,
            frames: 0,
            resets: 0,
            bytes: 0,
            compressed: 0,
            lz4_frames: 0,
            zstd_frames: 0,
            delta_frames: 0,
            copies: 0,
            scene_moves: 0,
            copied_pixels: 0,
            patched_pixels: 0,
            restored_pixels: 0,
            last_flags: 0,
            last_preview_frame: 0,
            rate: RateEstimator::default(),
            codec_scratch: LiveCodecScratch::new(),
            cursor: None,
            assist: AssistNotice::default(),
            shadow_access: None,
            dlp: DlpPolicy::default(),
            cursor_changes: 0,
            cursor_bytes: 0,
            measure: true,
            timing: None,
            completed: false,
        };

        // Encode 4 progressive slices of the cold baseline (streaming Zstd1 across bands!).
        let mut enc = LiveCodecScratch::new();
        let mut baseline_pkts = Vec::new();
        for b in 0..4u32 {
            let y0 = b * band_h;
            let start = y0 as usize * row_bytes;
            let end = (y0 + band_h) as usize * row_bytes;
            let mut ops = vec![Op::Patch {
                dst: ROOT,
                rect: Rect {
                    x: 0,
                    y: y0 as i32,
                    size: Size {
                        w: size.w,
                        h: band_h,
                    },
                },
                bgra: full_bgra[start..end].to_vec(),
            }];
            if b == 3 {
                ops.push(Op::CreateLayer {
                    layer,
                    size: layer_size,
                    opaque: true,
                });
                ops.push(Op::UpdateLayer {
                    layer,
                    rect: Rect {
                        x: 0,
                        y: 0,
                        size: Size {
                            w: layer_size.w,
                            h: 128,
                        },
                    },
                    data: layer_px[..(layer_size.w as usize * 128 * 4)].to_vec(),
                });
                ops.push(Op::UpdateLayer {
                    layer,
                    rect: Rect {
                        x: 0,
                        y: 128,
                        size: Size {
                            w: layer_size.w,
                            h: 128,
                        },
                    },
                    data: layer_px[(layer_size.w as usize * 128 * 4)..].to_vec(),
                });
                ops.push(Op::SetScene(vec![placement.clone()]));
            }
            let tag = if b == 3 {
                xb_protocol::FRAME
            } else {
                xb_protocol::FRAME_SLICE
            };
            baseline_pkts.push(
                encode_live_slice_streaming_with_scratch(
                    tag,
                    &xb_protocol::Frame {
                        stamp: Stamp {
                            epoch: 11,
                            frame: 1,
                        },
                        base: 0,
                        size,
                        ops,
                    },
                    true,
                    Compression::Zstd1,
                    b == 0,
                    &mut enc,
                )
                .unwrap(),
            );
        }

        // Send only Slice 0 after receiving the single initial POLL(0).
        let server_task = tokio::spawn(async move {
            let poll_pkt = server_wire.read(MAX_CONTROL).await.unwrap();
            assert_eq!(poll_pkt.tag, POLL);
            assert_eq!(
                poll_pkt.stamp,
                Stamp {
                    epoch: 11,
                    frame: 0
                }
            );
            server_wire.send(&baseline_pkts[0]).await.unwrap();
            (server_wire, baseline_pkts)
        });

        let win_cfg = Some(Window {
            depth: 2,
            period_ms: 16,
        });
        let ev0 = view
            .advance_or_preview(&mut client_wire, win_cfg, u64::MAX)
            .await
            .unwrap();
        assert_eq!(ev0, AdvanceEvent::Preview);
        assert!(view.poll_inflight());
        assert!(view.in_slice_sequence());
        assert!(view.has_image());
        assert_eq!(view.frames, 0);
        // Top band is live in composited_bgra while lower bands show dark-slate seed!
        let (_, comp0) = view.composited_bgra().unwrap();
        assert_eq!(&comp0[..4], &full_bgra[..4]);
        let unseeded_off = 200 * row_bytes;
        assert_eq!(
            &comp0[unseeded_off..unseeded_off + 4],
            &[0x22, 0x1e, 0x1b, 0xff]
        );
        let _ = damage.lock().unwrap().take_pending();

        let (mut server_wire, baseline_pkts) = server_task.await.unwrap();

        // Feed Slices 1 & 2: must NOT send duplicate POLL, and must mark incremental band damage!
        for (idx, pkt) in baseline_pkts.iter().enumerate().take(3).skip(1) {
            server_wire.send(pkt).await.unwrap();
            let ev = view
                .advance_or_preview(&mut client_wire, win_cfg, u64::MAX)
                .await
                .unwrap();
            assert_eq!(ev, AdvanceEvent::Preview);
            assert!(view.poll_inflight());
            assert_eq!(view.frames, 0);
            let expected_band = Rect {
                x: 0,
                y: (idx as u32 * band_h) as i32,
                size: Size {
                    w: size.w,
                    h: band_h,
                },
            };
            assert_eq!(
                damage.lock().unwrap().source_rects(size),
                Some(&[expected_band][..])
            );
            let _ = damage.lock().unwrap().take_pending();
        }
        // Still zero packets sent back by client before committing FRAME!
        tokio::select! {
            biased;
            r = server_wire.read(MAX_CONTROL) => panic!("unexpected packet before baseline commit: {r:?}"),
            _ = tokio::time::sleep(Duration::from_millis(15)) => {}
        }

        // Send committing Slice 3 (tag = FRAME) and verify single Applied(1) + bit-exact Desktop!
        server_wire.send(&baseline_pkts[3]).await.unwrap();
        let ev3 = view
            .advance_or_preview(&mut client_wire, win_cfg, u64::MAX)
            .await
            .unwrap();
        assert_eq!(ev3, AdvanceEvent::Frame);
        assert!(!view.poll_inflight());
        assert!(!view.in_slice_sequence());
        assert_eq!(view.frames, 1);
        assert_eq!(view.resets, 1);
        assert_eq!(view.zstd_frames, 1);
        assert!(view.timing.is_some());
        let ack = server_wire.read(MAX_CONTROL).await.unwrap();
        assert_eq!(
            parse_applied(&ack).unwrap(),
            (
                Stamp {
                    epoch: 11,
                    frame: 1
                },
                true
            )
        );
        assert!(!view.desktop.read().unwrap().has_preview_overlay());
        assert_eq!(*view.desktop.read().unwrap(), ref_desktop);
        assert_eq!(
            view.composited_bgra(),
            ref_desktop.composited_bgra().map(|(s, p)| (s, p.to_vec()))
        );
    }
}
