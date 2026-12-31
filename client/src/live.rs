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
    HEADER, Handle, LayerPlacement, MAX_BODY, MICRO_HEADER, Op, Packet, ROOT, Rect, Size, Stamp,
    applied,
    control::{
        Control, Denial, DlpPolicy, FEAT_MFA_DLP, Id, Info, MAX_CONTROL, ShadowAccess, Ticket,
    },
    live::{
        ASSIST, AssistNotice, CURSOR, CursorShape, Input, InputStream, LiveCodecScratch,
        RateEstimator, decode_live_with_scratch, decode_preview_live_with_scratch, idle, poll,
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
    receipt_serial: u64,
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
        ensure!(self.pending == 0, "authorization during update window");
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
            receipt_serial: 0,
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
            self.shadow_access.is_some() && self.pending == 0,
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
        ensure!(self.pending == 0, "resize during update window");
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
        ensure!(self.pending == 0, "poll during update window");
        let start = self.measure.then(Instant::now);
        wire.send(&poll(self.base, events)?).await?;
        Ok(matches!(
            self.receive(wire, start, false, false).await?,
            AdvanceEvent::Frame
        ))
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
        if self.pending == 0 {
            let Some(config) =
                window.filter(|w| self.base.frame != 0 && remaining >= u64::from(w.depth))
            else {
                return if self.step(wire, &[]).await? {
                    Ok(AdvanceEvent::Frame)
                } else {
                    Ok(AdvanceEvent::Idle)
                };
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
        let ack = Receipt::new(stamp, serial, ok, renew && ok).with_timestamps(
            0,
            client_recv_us,
            client_apply_us,
        );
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

    async fn receive(
        &mut self,
        wire: &mut Wire,
        start: Option<Instant>,
        renew: bool,
        return_on_preview: bool,
    ) -> Result<AdvanceEvent> {
        self.timing = None;
        let read_started = Instant::now();
        let windowed = self.pending > 0;
        let invalid = windowed && self.base.frame == 0;
        let previous = if windowed { self.tail } else { self.base };
        // Both side messages belong to the same previous stamp. Neither one
        // consumes a window credit; a notice may accompany an idle response.
        let p = loop {
            let p = wire
                .read_with_progress(MAX_BODY, LIVE_READ_TIMEOUT, LIVE_MAX_PACKET_TIMEOUT)
                .await
                .context("live stream timed out")?;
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
                _ => break p,
            }
        };
        if let Ok(Control::Complete(stamp)) = Control::decode(&p) {
            let _ = wire.control(Control::Detach(stamp)).await;
            self.completed = true;
            self.pending = 0;
            self.draining = false;
            return Ok(AdvanceEvent::Idle);
        }
        let wire_bytes = packet_wire_bytes(&p);
        self.bytes += wire_bytes;
        self.rate
            .observe(wire_bytes, read_started.elapsed().as_micros() as u64);
        let client_recv_us = wall_us();
        let client_recv_at = Instant::now();
        if p == idle(previous) {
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
        let frame = decode_live_with_scratch(&p, &mut self.codec_scratch)?;
        let decoded = self.measure.then(Instant::now);
        let decode_detail = self.measure.then(|| self.codec_scratch.decode_timing());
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
            let client_apply_us =
                client_recv_us.wrapping_add(client_recv_at.elapsed().as_micros() as u64);
            self.codec_scratch.recycle(frame);
            self.confirm(wire, stamp, false, false, client_recv_us, client_apply_us)
                .await?;
            return Ok(AdvanceEvent::Idle);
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
            self.confirm(wire, stamp, false, false, client_recv_us, client_apply_us)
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
        self.confirm(
            wire,
            self.base,
            true,
            renew,
            client_recv_us,
            client_apply_us,
        )
        .await?;
        if let (Some(start), Some(received), Some(decoded), Some(applied), Some(detail)) =
            (start, received, decoded, replayed, decode_detail)
        {
            self.timing = Some(FrameTiming {
                frame: self.base.frame,
                bytes: wire_bytes,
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
        self.compressed += usize::from(p.flags != 0);
        self.last_flags = p.flags;
        match p.flags & 0b11 {
            1 => self.lz4_frames += 1,
            2 => self.zstd_frames += 1,
            _ => {}
        }
        if p.flags & 4 != 0 {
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
        ensure!(self.pending == 0, "detach during update window");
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
            receipt_serial: 0,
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
            receipt_serial: 0,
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
            draining: false,
            receipt_serial: 0,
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
            draining: false,
            receipt_serial: 0,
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
}
