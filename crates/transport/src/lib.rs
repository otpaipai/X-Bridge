//! Framing shared by an authenticated TLS or QUIC stream, Unix stream or SSH subsystem.
#![forbid(unsafe_code)]
pub mod cert;
mod endpoint;
mod quic;
pub use quic::{NativeIncoming, NativeListener, NativeStream, QuicMode};
#[cfg(feature = "portable-ssh")]
pub mod portable;
pub mod transfer;
pub use endpoint::{
    ClientEndpoint, ClientServerTrust, DEFAULT_TLS_PORT, DynamicTlsGate, TlsGate,
    UntrustedServerCert,
};

use anyhow::{Result, bail, ensure};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex as StdMutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::process::Child;
use tokio::sync::{Mutex, Notify};
use tokio::time::{Instant, timeout, timeout_at};
use xb_protocol::{
    Error, HEADER, MAGIC, MAX_BODY, MICRO_HEADER, MICRO_MAGIC, Packet,
    control::{Control, Denial, MAX_CONTROL, NEGOTIATE, Negotiated, Requirements},
};

/// Maximum payload bytes carried in a single multiplexed wire chunk.
pub const WIRE_CHUNK_SIZE: usize = 48 * 1024;
/// Wire header length flag indicating more chunks follow for this lane's packet.
pub const WIRE_CHUNK_MORE: u32 = 1 << 30;
/// Wire header length flag routing this chunk to the Bulk lane instead of High.
pub const WIRE_LANE_BULK: u32 = 1 << 31;
const WIRE_LEN_MASK: u32 = !(WIRE_CHUNK_MORE | WIRE_LANE_BULK);

/// Unreliable overlay. Never advances the reliable frame base or earns credit.
pub const PREVIEW_FRAME_TAG: u16 = xb_protocol::PREVIEW_FRAME;

// Hop-local only. A gateway owning an actual multi-stream downlink can
// consume a separate preview + marker from its trusted session service.
const RELAY_PREVIEW: u32 = 1 << 30;
const _: () = assert!(RELAY_PREVIEW & (NEGOTIATE | quic::MULTISTREAM) == 0);

#[derive(Clone, Copy)]
pub struct RelayOffer {
    max_body: u32,
    previews: bool,
    features: u32,
}

/// Bulk includes frames, frame slices, file messages and single-stream preview overlays.
/// Keeping all messages of a single channel on one lane preserves strict FIFO order.
pub fn is_bulk_tag(tag: u16) -> bool {
    matches!(
        tag,
        xb_protocol::FRAME
            | xb_protocol::FRAME_SLICE
            | PREVIEW_FRAME_TAG
            | 48..=63
            | 66..=74
    )
}

fn bad(e: Error) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, e)
}

#[derive(Debug, thiserror::Error)]
pub enum ProtocolFailure {
    #[error("{0}")]
    Denied(Denial),
    #[error(
        "X-Bridge version mismatch. Client {local}, server {peer}. Install both programs from the same release."
    )]
    Incompatible {
        local: Requirements,
        peer: Requirements,
    },
}

pub fn as_denial(err: &anyhow::Error) -> Option<Denial> {
    err.chain()
        .find_map(|cause| match cause.downcast_ref::<ProtocolFailure>() {
            Some(ProtocolFailure::Denied(d)) => Some(*d),
            _ => None,
        })
}

pub fn is_incompatible(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<ProtocolFailure>(),
            Some(ProtocolFailure::Incompatible { .. })
        )
    })
}

pub const HANDSHAKE: Duration = Duration::from_secs(10);
pub const TRANSFER: Duration = Duration::from_secs(30);
pub const MAX_PACKET_TRANSFER: Duration = Duration::from_secs(180);
pub trait ByteStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> ByteStream for T {}

pub struct Wire {
    reader: ReadHalf<Box<dyn ByteStream>>,
    conn: Option<quinn::Connection>,
    lanes: Option<Box<quic::Rx>>,
    incoming: Incoming,
    writer: Writer,
    child: Option<Child>,
    negotiated: Option<Negotiated>,
    #[cfg(feature = "portable-ssh")]
    hops: Vec<portable::Connection>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lane {
    High,
    Bulk,
}

struct Assembly {
    tag: u16,
    flags: u32,
    stamp: xb_protocol::Stamp,
    body: Vec<u8>,
    cap: usize,
    started_at: Instant,
}

#[derive(Debug, Clone, Copy)]
enum ActiveRead {
    Prefix,
    Header(usize),
    Body {
        lane: Lane,
        start: usize,
        end: usize,
        has_more: bool,
    },
}

/// A gateway may switch directions, or a desktop may check a timer, while
/// only part of a header or chunk is available. Two independent lane
/// assemblies let High-priority packets complete mid-stream inside a Bulk frame.
struct Incoming {
    header: [u8; HEADER],
    active: ActiveRead,
    filled: usize,
    high_assembly: Option<Assembly>,
    bulk_assembly: Option<Assembly>,
    partial: Option<(Instant, usize)>,
    max_body: usize,
    failed: bool,
    dedicated: Option<Lane>,
}

impl Default for Incoming {
    fn default() -> Self {
        Self {
            header: [0; HEADER],
            active: ActiveRead::Prefix,
            filled: 0,
            high_assembly: None,
            bulk_assembly: None,
            partial: None,
            max_body: MAX_BODY,
            failed: false,
            dedicated: None,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ReadPolicy<'a> {
    pub allow_idle: bool,
    pub idle_timeout: Duration,
    pub max_packet_timeout: Duration,
    pub on_progress: Option<&'a (dyn Fn() + Send + Sync)>,
}

impl Incoming {
    fn check_lane(&self, tag: u16, lane: Lane) -> Result<()> {
        if let Some(expected) = self.dedicated {
            ensure!(
                lane == expected
                    && is_bulk_tag(tag) == (lane == Lane::Bulk)
                    && tag != PREVIEW_FRAME_TAG,
                "invalid QUIC lane"
            );
        }
        Ok(())
    }

    fn slot(&self, lane: Lane) -> &Option<Assembly> {
        match lane {
            Lane::High => &self.high_assembly,
            Lane::Bulk => &self.bulk_assembly,
        }
    }

    fn slot_mut(&mut self, lane: Lane) -> &mut Option<Assembly> {
        match lane {
            Lane::High => &mut self.high_assembly,
            Lane::Bulk => &mut self.bulk_assembly,
        }
    }

    pub(crate) async fn read_with_deadlines(
        &mut self,
        reader: &mut (impl AsyncRead + Unpin),
        limit: usize,
        policy: ReadPolicy<'_>,
    ) -> Result<Packet> {
        ensure!(!self.failed, "packet reader already failed");
        let max_body = self.max_body.min(MAX_BODY);
        let idle_timeout = policy.idle_timeout;
        let eff_max = policy.max_packet_timeout.max(idle_timeout);
        // A subscription may have no data for hours. Only the wait for
        // the first byte of a chunk is exempt from the normal deadline.
        if policy.allow_idle && self.partial.is_none() && matches!(self.active, ActiveRead::Prefix)
        {
            let n = reader.read(&mut self.header[..MICRO_HEADER]).await?;
            if n == 0 {
                return Err(
                    std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "early eof").into(),
                );
            }
            self.filled = n;
            self.partial = Some((Instant::now() + idle_timeout, limit));
        }
        let call_hard_deadline = Instant::now() + eff_max;
        let (mut deadline, mut cap) = match &mut self.partial {
            Some((deadline, cap)) => {
                ensure!(Instant::now() < *deadline, "packet read timed out");
                *cap = limit.min(*cap);
                (*deadline, *cap)
            }
            None => (Instant::now() + idle_timeout, limit),
        };
        if let ActiveRead::Body { lane, end, .. } = self.active {
            let lane_cap = self
                .slot(lane)
                .as_ref()
                .map_or(cap, |asm| asm.cap.min(cap))
                .min(max_body);
            if let Some(asm) = self.slot_mut(lane).as_mut() {
                asm.cap = lane_cap;
            }
            ensure!(end <= lane_cap, "partial packet exceeds read limit");
        }
        loop {
            match self.active {
                ActiveRead::Prefix => {
                    if self.filled < 2 {
                        let n = timeout_at(
                            deadline,
                            reader.read(&mut self.header[self.filled..MICRO_HEADER]),
                        )
                        .await??;
                        if n == 0 {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::UnexpectedEof,
                                if self.partial.is_some()
                                    || self.high_assembly.is_some()
                                    || self.bulk_assembly.is_some()
                                {
                                    "truncated packet"
                                } else {
                                    "early eof"
                                },
                            )
                            .into());
                        }
                        self.filled += n;
                        self.partial = Some((deadline, cap));
                        if self.filled < 2 {
                            continue;
                        }
                    }
                    let prefix = &self.header[..2];
                    if prefix == MICRO_MAGIC {
                        self.active = ActiveRead::Header(MICRO_HEADER);
                    } else if prefix == &MAGIC[..2] {
                        self.active = ActiveRead::Header(HEADER);
                    } else {
                        return Err(bad(Error::Unsupported).into());
                    }
                }
                ActiveRead::Header(target) => {
                    if self.filled < target {
                        let n = timeout_at(
                            deadline,
                            reader.read(&mut self.header[self.filled..target]),
                        )
                        .await??;
                        if n == 0 {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::UnexpectedEof,
                                "truncated packet",
                            )
                            .into());
                        }
                        self.filled += n;
                        self.partial = Some((deadline, cap));
                        if self.filled < target {
                            continue;
                        }
                    }
                    let max_allowed = cap.min(max_body);
                    if target == MICRO_HEADER {
                        let micro: [u8; MICRO_HEADER] =
                            self.header[..MICRO_HEADER].try_into().unwrap();
                        let pkt = Packet::from_micro_header(&micro, max_allowed)?;
                        self.check_lane(pkt.tag, Lane::High)?;
                        if self.high_assembly.is_some() {
                            return Err(bad(Error::Sequence).into());
                        }
                        let chunk_len = pkt.body.len();
                        self.filled = 0;
                        if chunk_len == 0 {
                            self.active = ActiveRead::Prefix;
                            self.partial = None;
                            return Ok(pkt);
                        }
                        self.high_assembly = Some(Assembly {
                            tag: pkt.tag,
                            flags: 0,
                            stamp: pkt.stamp,
                            body: pkt.body,
                            cap: max_allowed,
                            started_at: Instant::now(),
                        });
                        self.active = ActiveRead::Body {
                            lane: Lane::High,
                            start: 0,
                            end: chunk_len,
                            has_more: false,
                        };
                    } else {
                        let (tag, raw_len, flags, stamp) =
                            Packet::parse_header_fields(&self.header)?;
                        let has_more = (raw_len & WIRE_CHUNK_MORE) != 0;
                        let is_bulk = (raw_len & WIRE_LANE_BULK) != 0;
                        let chunk_len = (raw_len & WIRE_LEN_MASK) as usize;
                        let lane = if is_bulk { Lane::Bulk } else { Lane::High };
                        self.check_lane(tag, lane)?;
                        if self.dedicated.is_some() && chunk_len > WIRE_CHUNK_SIZE {
                            return Err(bad(Error::Limit).into());
                        }
                        if has_more && chunk_len == 0 {
                            return Err(bad(Error::Length).into());
                        }
                        if has_more && chunk_len > WIRE_CHUNK_SIZE {
                            return Err(bad(Error::Limit).into());
                        }
                        self.filled = 0;
                        let slot = self.slot_mut(lane);
                        if let Some(asm) = slot {
                            if asm.tag != tag || asm.flags != flags || asm.stamp != stamp {
                                return Err(bad(Error::Sequence).into());
                            }
                            if chunk_len == 0 || chunk_len > WIRE_CHUNK_SIZE {
                                return Err(bad(Error::Limit).into());
                            }
                            let total = asm
                                .body
                                .len()
                                .checked_add(chunk_len)
                                .ok_or_else(|| bad(Error::Limit))?;
                            // Persist the tightest budget seen on this lane across
                            // chunk boundaries and intervening reads on the other lane.
                            asm.cap = asm.cap.min(max_allowed);
                            if total > asm.cap {
                                return Err(bad(Error::Limit).into());
                            }
                            let start = asm.body.len();
                            asm.body.resize(total, 0);
                            self.active = ActiveRead::Body {
                                lane,
                                start,
                                end: total,
                                has_more,
                            };
                        } else {
                            if chunk_len > max_allowed {
                                return Err(bad(Error::Limit).into());
                            }
                            if chunk_len == 0 {
                                self.active = ActiveRead::Prefix;
                                self.partial = None;
                                return Ok(Packet {
                                    tag,
                                    flags,
                                    stamp,
                                    body: Vec::new(),
                                });
                            }
                            *slot = Some(Assembly {
                                tag,
                                flags,
                                stamp,
                                body: vec![0; chunk_len],
                                cap: max_allowed,
                                started_at: Instant::now(),
                            });
                            self.active = ActiveRead::Body {
                                lane,
                                start: 0,
                                end: chunk_len,
                                has_more,
                            };
                        }
                    }
                }
                ActiveRead::Body {
                    lane,
                    start,
                    end,
                    has_more,
                } => {
                    let lane_cap = self.slot(lane).as_ref().unwrap().cap.min(cap).min(max_body);
                    self.slot_mut(lane).as_mut().unwrap().cap = lane_cap;
                    ensure!(end <= lane_cap, "partial packet exceeds read limit");
                    let pos = start + self.filled;
                    if pos < end {
                        let buf = &mut self.slot_mut(lane).as_mut().unwrap().body[pos..end];
                        let n = timeout_at(deadline, reader.read(buf)).await??;
                        if n == 0 {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::UnexpectedEof,
                                "truncated packet",
                            )
                            .into());
                        }
                        self.filled += n;
                        self.partial = Some((deadline, cap));
                        if start + self.filled < end {
                            continue;
                        }
                    }
                    self.filled = 0;
                    self.active = ActiveRead::Prefix;
                    self.partial = None;
                    if let Some(cb) = policy.on_progress {
                        cb();
                    }
                    let lane_hard = self
                        .slot(lane)
                        .as_ref()
                        .map_or(call_hard_deadline, |asm| asm.started_at + eff_max)
                        .min(call_hard_deadline);
                    let step_now = Instant::now();
                    if !has_more {
                        ensure!(step_now <= lane_hard, "packet read timed out");
                        let asm = self.slot_mut(lane).take().unwrap();
                        return Ok(Packet {
                            tag: asm.tag,
                            flags: asm.flags,
                            stamp: asm.stamp,
                            body: asm.body,
                        });
                    }
                    ensure!(step_now < lane_hard, "packet read timed out");
                    deadline = (step_now + idle_timeout).min(lane_hard);
                    cap = limit;
                }
            }
        }
    }
}

/// Priority-scheduled framed writer. Each lane serializes packets FIFO, while
/// the underlying stream guard is held for at most one 48 KiB chunk so
/// High-priority packets preempt in-flight Bulk frames at chunk boundaries.
/// Cancelling an active chunk write permanently poisons the stream.
#[derive(Clone)]
pub struct Writer(Arc<WriterInner>);

struct WriterInner {
    high_lane: Mutex<()>,
    bulk_lane: Mutex<()>,
    poisoned: AtomicBool,
    max_body: AtomicUsize,
    gate: StdMutex<Gate>,
    quic: bool,
    relay_preview: AtomicBool,
    lanes: OnceLock<quic::Tx>,
}

impl WriterInner {
    fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire)
    }

    fn poison(&self) {
        self.poisoned.store(true, Ordering::Release);
    }
}

struct Gate {
    outbound: Option<Outbound>,
    reserved_for: Option<u64>,
    next_id: u64,
    high_waiters: VecDeque<(u64, Arc<Notify>)>,
    bulk_waiters: VecDeque<(u64, Arc<Notify>)>,
}

impl Gate {
    fn handoff(&mut self) {
        let next = self
            .high_waiters
            .pop_front()
            .or_else(|| self.bulk_waiters.pop_front());
        if let Some((id, notify)) = next {
            self.reserved_for = Some(id);
            notify.notify_one();
        } else {
            self.reserved_for = None;
        }
    }
}

struct Outbound {
    stream: WriteHalf<Box<dyn ByteStream>>,
}

struct ChunkGuard {
    inner: Arc<WriterInner>,
    outbound: Option<Outbound>,
    poison_on_drop: bool,
}

impl Drop for ChunkGuard {
    fn drop(&mut self) {
        // Poison before returning `outbound` / waking any waiter so another
        // task cannot observe `poisoned == false` after a failed or cancelled write.
        if self.poison_on_drop {
            self.inner.poison();
        }
        if let Some(outbound) = self.outbound.take()
            && let Ok(mut gate) = self.inner.gate.lock()
        {
            gate.outbound = Some(outbound);
            gate.handoff();
        }
    }
}

struct WaiterGuard<'a> {
    inner: &'a WriterInner,
    lane: Lane,
    id: u64,
    poison_on_drop: bool,
    disarmed: bool,
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        // If this packet already began chunk 0, poison before releasing the
        // reservation or waking another waiter.
        if self.poison_on_drop {
            self.inner.poison();
        }
        if let Ok(mut gate) = self.inner.gate.lock() {
            if gate.reserved_for == Some(self.id) {
                gate.handoff();
            } else {
                let queue = match self.lane {
                    Lane::High => &mut gate.high_waiters,
                    Lane::Bulk => &mut gate.bulk_waiters,
                };
                queue.retain(|(wid, _)| *wid != self.id);
            }
        }
    }
}

struct PacketGuard<'a> {
    inner: &'a WriterInner,
    completed: bool,
}

impl Drop for PacketGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.inner.poison();
        }
    }
}

impl Writer {
    async fn acquire_chunk(&self, lane: Lane, started: bool) -> ChunkGuard {
        let (id, notify) = {
            let mut gate = self.0.gate.lock().unwrap();
            if gate.reserved_for.is_none()
                && let Some(outbound) = gate.outbound.take()
            {
                return ChunkGuard {
                    inner: self.0.clone(),
                    outbound: Some(outbound),
                    poison_on_drop: false,
                };
            }
            let id = gate.next_id;
            gate.next_id = gate.next_id.wrapping_add(1);
            let notify = Arc::new(Notify::new());
            match lane {
                Lane::High => gate.high_waiters.push_back((id, notify.clone())),
                Lane::Bulk => gate.bulk_waiters.push_back((id, notify.clone())),
            }
            (id, notify)
        };
        let mut waiter = WaiterGuard {
            inner: &self.0,
            lane,
            id,
            poison_on_drop: started,
            disarmed: false,
        };
        loop {
            notify.notified().await;
            let mut gate = self.0.gate.lock().unwrap();
            if gate.reserved_for == Some(id) {
                gate.reserved_for = None;
                let outbound = gate
                    .outbound
                    .take()
                    .expect("outbound present when reserved");
                waiter.disarmed = true;
                return ChunkGuard {
                    inner: self.0.clone(),
                    outbound: Some(outbound),
                    poison_on_drop: false,
                };
            }
        }
    }

    #[cfg(test)]
    fn has_high_waiter(&self) -> bool {
        !self.0.gate.lock().unwrap().high_waiters.is_empty()
    }

    fn check_send(&self, p: &Packet) -> Result<()> {
        ensure!(
            p.body.len() <= self.0.max_body.load(Ordering::Acquire).min(MAX_BODY),
            Error::Limit
        );
        ensure!(!self.0.is_poisoned(), "previous packet write interrupted");
        Ok(())
    }

    /// True on a multi-stream connection or a negotiated feed to such a gateway.
    pub fn supports_ephemeral_preview(&self) -> bool {
        self.0.lanes.get().is_some() || self.0.relay_preview.load(Ordering::Acquire)
    }

    /// Cancel any in-flight ephemeral preview uni-stream (e.g. when a window
    /// drains before transitioning to resize/control).
    pub fn cancel_ephemeral_preview(&self) {
        if let Some(tx) = self.0.lanes.get() {
            tx.preview.cancel();
        }
    }

    /// Downstream half of a relay. The marker can arrive before or after
    /// its preview. Never await UDP flow control while forwarding tag 4.
    pub async fn forward(&self, p: &Packet) -> Result<()> {
        if let Some(tx) = self.0.lanes.get() {
            match p.tag {
                PREVIEW_FRAME_TAG => {
                    self.check_send(p)?;
                    tx.preview.start(p)?;
                    return Ok(());
                }
                xb_protocol::FRAME | xb_protocol::FRAME_SLICE => {
                    self.check_send(p)?;
                    let floor = tx.preview.relay_floor(p.stamp);
                    return self.send_reliable(p, floor).await;
                }
                _ => {}
            }
        }
        self.send(p).await
    }

    /// Send an ephemeral `PREVIEW_FRAME` paired with a reliable `FRAME` (such
    /// as a zero-op marker carrying the same `stamp` & `base`). On multi-stream
    /// QUIC the preview is started non-blockingly and the paired `FRAME` fence
    /// preserves it while still discarding any older preview.
    pub async fn send_paired_preview(&self, preview: &Packet, frame: &Packet) -> Result<bool> {
        ensure!(
            preview.tag == PREVIEW_FRAME_TAG,
            "expected a preview packet"
        );
        ensure!(
            frame.tag == xb_protocol::FRAME,
            "expected a reliable frame packet"
        );
        self.check_send(preview)?;
        self.check_send(frame)?;
        if let Some(tx) = self.0.lanes.get() {
            let (sent, floor) = tx.preview.start(preview)?;
            self.send_reliable(frame, floor).await?;
            return Ok(sent);
        }
        let sent = self.send_ephemeral_preview(preview).await?;
        self.send_reliable(frame, 0).await?;
        Ok(sent)
    }

    /// An overlay may be skipped, even on success. It must never participate
    /// in the reliable frame, compression or acknowledgement history.
    pub async fn send_ephemeral_preview(&self, p: &Packet) -> Result<bool> {
        ensure!(p.tag == PREVIEW_FRAME_TAG, "expected a preview packet");
        self.check_send(p)?;
        if let Some(tx) = self.0.lanes.get() {
            return tx.preview.send(p).await;
        }
        if self.0.quic {
            // A single-stream QUIC peer predates ephemeral overlays.
            return Ok(false);
        }
        // No bytes on the wire yet: never enqueue behind a file or a High
        // write. Once started we have to finish, just like a normal packet.
        let Ok(_lane) = self.0.bulk_lane.try_lock() else {
            return Ok(false);
        };
        let guard = {
            let mut gate = self.0.gate.lock().unwrap();
            if gate.reserved_for.is_some() {
                return Ok(false);
            }
            let Some(outbound) = gate.outbound.take() else {
                return Ok(false);
            };
            ChunkGuard {
                inner: self.0.clone(),
                outbound: Some(outbound),
                poison_on_drop: false,
            }
        };
        timeout(TRANSFER, self.send_locked(p, Lane::Bulk, Some(guard), 0)).await??;
        Ok(true)
    }

    pub async fn send(&self, p: &Packet) -> Result<()> {
        // Standalone overlays stay off the reliable QUIC lanes. Relays
        // must use forward() to preserve a matching marker's stream.
        if p.tag == PREVIEW_FRAME_TAG {
            self.send_ephemeral_preview(p).await?;
            return Ok(());
        }
        self.check_send(p)?;
        // Capture the floor now. A preview issued while this frame waits
        // for Bulk credit is newer and must not be reset by a second cancel.
        let floor = if matches!(p.tag, xb_protocol::FRAME | xb_protocol::FRAME_SLICE) {
            self.0.lanes.get().map_or(0, |tx| tx.preview.cancel())
        } else {
            0
        };
        self.send_reliable(p, floor).await
    }

    async fn send_reliable(&self, p: &Packet, floor: u64) -> Result<()> {
        let lane = if is_bulk_tag(p.tag) {
            Lane::Bulk
        } else {
            Lane::High
        };
        let _lane_guard = timeout(TRANSFER, async {
            match lane {
                Lane::High => self.0.high_lane.lock().await,
                Lane::Bulk => self.0.bulk_lane.lock().await,
            }
        })
        .await?;
        self.send_locked(p, lane, None, floor).await
    }

    async fn send_locked(
        &self,
        p: &Packet,
        lane: Lane,
        mut first: Option<ChunkGuard>,
        floor: u64,
    ) -> Result<()> {
        self.check_send(p)?;
        let hard_deadline = Instant::now() + MAX_PACKET_TRANSFER;
        let tx = self.0.lanes.get();
        let mut dedicated = match (tx, lane) {
            (Some(tx), Lane::Bulk) => Some(timeout(TRANSFER, tx.bulk.lock()).await?),
            _ => None,
        };
        let mut packet_guard = None;
        let mut offset = 0;
        loop {
            let now = Instant::now();
            ensure!(now < hard_deadline, "packet write timed out");
            let chunk_deadline = (now + TRANSFER).min(hard_deadline);
            let end = (offset + WIRE_CHUNK_SIZE).min(p.body.len());
            let chunk = &p.body[offset..end];
            let has_more = end < p.body.len();
            let mut guard = None;
            let stream = if let Some(bulk) = &mut dedicated {
                &mut **bulk
            } else {
                let mut g = match first.take() {
                    Some(g) => g,
                    None => {
                        timeout_at(
                            chunk_deadline,
                            self.acquire_chunk(lane, packet_guard.is_some()),
                        )
                        .await?
                    }
                };
                g.poison_on_drop = true;
                &mut guard.insert(g).outbound.as_mut().unwrap().stream
            };
            // Poison both reliable lanes if cancelled anywhere after the
            // first byte, including between chunks or midway through a fence.
            ensure!(!self.0.is_poisoned(), "previous packet write interrupted");
            if offset == 0 {
                packet_guard = Some(PacketGuard {
                    inner: &self.0,
                    completed: false,
                });
                if let Some(tx) = tx {
                    timeout_at(chunk_deadline, tx.write_fence(stream, lane, p, floor)).await??;
                }
            }
            timeout_at(chunk_deadline, async {
                if lane == Lane::High
                    && let Some(micro) = p.micro_header()
                {
                    stream.write_all(&micro).await?;
                } else {
                    let mut len = chunk.len() as u32;
                    if has_more {
                        len |= WIRE_CHUNK_MORE;
                    }
                    if lane == Lane::Bulk {
                        len |= WIRE_LANE_BULK;
                    }
                    stream
                        .write_all(&Packet::encode_full_header(p.tag, len, p.flags, p.stamp))
                        .await?;
                }
                stream.write_all(chunk).await?;
                stream.flush().await
            })
            .await??;
            if let Some(g) = &mut guard {
                g.poison_on_drop = false;
            }
            if !has_more {
                if let Some(tx) = tx {
                    tx.commit(lane, p)?;
                }
                packet_guard.as_mut().unwrap().completed = true;
                return Ok(());
            }
            offset = end;
        }
    }
}

impl Wire {
    pub fn new(stream: impl Into<NativeStream>) -> Self {
        let NativeStream { io, conn } = stream.into();
        let (reader, writer) = tokio::io::split(io);
        Self {
            reader,
            lanes: None,
            incoming: Incoming::default(),
            writer: Writer(Arc::new(WriterInner {
                high_lane: Mutex::new(()),
                bulk_lane: Mutex::new(()),
                poisoned: AtomicBool::new(false),
                max_body: AtomicUsize::new(MAX_BODY),
                quic: conn.is_some(),
                relay_preview: AtomicBool::new(false),
                lanes: OnceLock::new(),
                gate: StdMutex::new(Gate {
                    outbound: Some(Outbound { stream: writer }),
                    reserved_for: None,
                    next_id: 0,
                    high_waiters: VecDeque::new(),
                    bulk_waiters: VecDeque::new(),
                }),
            })),
            conn,
            child: None,
            negotiated: None,
            #[cfg(feature = "portable-ssh")]
            hops: Vec::new(),
        }
    }
    fn requirements(&self) -> Requirements {
        let mut local = Requirements::local();
        if self.conn.is_some() {
            local.features |= quic::MULTISTREAM;
        }
        local
    }

    fn apply_negotiated(&mut self, mut neg: Negotiated) {
        self.writer
            .0
            .relay_preview
            .store(neg.has(RELAY_PREVIEW), Ordering::Release);
        neg.features &= !(quic::MULTISTREAM | RELAY_PREVIEW);
        let max_body = (neg.max_body as usize).min(MAX_BODY);
        self.negotiated = Some(neg);
        self.incoming.max_body = max_body;
        self.writer.0.max_body.store(max_body, Ordering::Release);
    }
    /// The established carrier, including single-stream QUIC before lane negotiation.
    pub fn is_quic(&self) -> bool {
        self.writer.0.quic
    }

    pub fn relay_offer(&self) -> RelayOffer {
        RelayOffer {
            max_body: self.negotiated().max_body,
            previews: self.writer.supports_ephemeral_preview(),
            features: self.negotiated().features,
        }
    }

    pub fn negotiated(&self) -> Negotiated {
        self.negotiated.unwrap_or(Negotiated {
            features: NEGOTIATE,
            max_body: MAX_BODY as u32,
        })
    }
    pub fn writer(&self) -> Writer {
        self.writer.clone()
    }
    pub async fn send(&mut self, p: &Packet) -> Result<()> {
        self.writer.send(p).await
    }
    /// Cancellation preserves a partial header or chunk. An error (including
    /// timeout) is fatal to the stream.
    pub async fn read(&mut self, limit: usize) -> Result<Packet> {
        self.read_packet(limit, false, TRANSFER, MAX_PACKET_TRANSFER, None)
            .await
    }
    /// Read a packet with an inactivity timeout refreshed on every completed
    /// `48 KiB` chunk, bounded by `max_packet_timeout` across the whole packet.
    pub async fn read_with_progress(
        &mut self,
        limit: usize,
        idle_timeout: Duration,
        max_packet_timeout: Duration,
    ) -> Result<Packet> {
        self.read_packet(limit, false, idle_timeout, max_packet_timeout, None)
            .await
    }
    /// For subscriptions and relays with their own idle policy. Once a
    /// chunk starts it has exactly the same limits as a normal read.
    pub async fn read_stream(&mut self, limit: usize) -> Result<Packet> {
        self.read_packet(limit, true, TRANSFER, MAX_PACKET_TRANSFER, None)
            .await
    }
    /// Same as [`Self::read_stream`], invoking `on_progress` after each completed
    /// `48 KiB` chunk so relay inactivity timers stay alive on narrowband streams.
    pub async fn read_stream_with_progress(
        &mut self,
        limit: usize,
        on_progress: &(dyn Fn() + Send + Sync),
    ) -> Result<Packet> {
        self.read_packet(
            limit,
            true,
            TRANSFER,
            MAX_PACKET_TRANSFER,
            Some(on_progress),
        )
        .await
    }
    async fn read_packet(
        &mut self,
        limit: usize,
        allow_idle: bool,
        idle_timeout: Duration,
        max_packet_timeout: Duration,
        on_progress: Option<&(dyn Fn() + Send + Sync)>,
    ) -> Result<Packet> {
        ensure!(!self.incoming.failed, "packet reader already failed");
        let policy = ReadPolicy {
            allow_idle,
            idle_timeout,
            max_packet_timeout,
            on_progress,
        };
        let result = if let Some(lanes) = &mut self.lanes {
            lanes
                .read(&mut self.reader, &mut self.incoming, limit, policy)
                .await
        } else {
            self.incoming
                .read_with_deadlines(&mut self.reader, limit, policy)
                .await
        };
        self.incoming.failed = result.is_err();
        if let Ok(p) = &result
            && p.tag == xb_protocol::window::RECEIPT
            && let Some(tx) = self.writer.0.lanes.get()
            && xb_protocol::window::Receipt::parse(p).is_ok_and(|ack| !ack.renew)
        {
            tx.preview.retire(p.stamp);
        }
        result
    }
    pub async fn control(&mut self, m: Control) -> Result<()> {
        self.send(&m.encode()?).await
    }
    pub async fn recv(&mut self) -> Result<Control> {
        let m = Control::decode(&self.read(MAX_CONTROL).await?)?;
        if let Control::Denied(reason) = m {
            return Err(anyhow::Error::new(ProtocolFailure::Denied(reason)));
        }
        Ok(m)
    }
    pub async fn request(&mut self, m: Control) -> Result<Control> {
        self.control(m).await?;
        self.recv().await
    }
    async fn start_lanes(&mut self, neg: Negotiated) -> Result<()> {
        if neg.has(quic::MULTISTREAM) {
            ensure!(
                self.incoming.bulk_assembly.is_none() && self.incoming.high_assembly.is_none(),
                "incomplete packet across QUIC negotiation"
            );
            let conn = self
                .conn
                .take()
                .ok_or_else(|| anyhow::anyhow!("missing QUIC connection"))?;
            let (tx, rx) = timeout(HANDSHAKE, quic::Rx::open(conn)).await??;
            ensure!(
                self.writer.0.lanes.set(tx).is_ok(),
                "duplicate QUIC negotiation"
            );
            self.incoming.dedicated = Some(Lane::High);
            self.lanes = Some(Box::new(rx));
        }
        Ok(())
    }

    pub async fn hello(&mut self) -> Result<()> {
        self.hello_for_relay(None).await
    }

    /// A terminating gateway can re-negotiate stream layout on each hop, but
    /// must never add a graphics feature the downstream viewer cannot decode.
    pub async fn hello_for_relay(&mut self, downstream: Option<RelayOffer>) -> Result<()> {
        let mut local = self.requirements();
        if let Some(offer) = downstream {
            local.max_body = local.max_body.min(offer.max_body);
            // Never offer a graphics feature the downstream viewer cannot decode.
            // Apply this mask before enabling the hop-local RELAY_PREVIEW bit.
            local.features &= offer.features | quic::MULTISTREAM;
            if offer.previews {
                local.features |= RELAY_PREVIEW;
            } else {
                // Even an older peer will split pure previews for a QUIC
                // multi-stream caller. Keep reliable images if the final
                // viewer uses TCP or a single-stream QUIC connection.
                local.features &= !quic::MULTISTREAM;
            }
        }
        let response = timeout(HANDSHAKE, self.request(Control::Hello(local.clone()))).await??;
        match response {
            Control::Welcome(peer) => {
                let Some(neg) = local.negotiate(&peer) else {
                    return Err(anyhow::Error::new(ProtocolFailure::Incompatible {
                        local,
                        peer,
                    }));
                };
                self.apply_negotiated(neg);
                self.start_lanes(neg).await
            }
            Control::Incompatible(peer) => Err(anyhow::Error::new(ProtocolFailure::Incompatible {
                local,
                peer,
            })),
            _ => bail!("expected X-Bridge welcome"),
        }
    }
    pub async fn accept_hello(&mut self) -> Result<()> {
        self.accept_relay_hello(false).await
    }

    /// Only the service's credential-checked gateway socket and an identified
    /// upstream gateway may request split previews on a reliable byte stream.
    pub async fn accept_relay_hello(&mut self, from_gateway: bool) -> Result<()> {
        let Control::Hello(peer) = timeout(HANDSHAKE, self.recv()).await?? else {
            bail!("expected X-Bridge hello")
        };
        let mut local = self.requirements();
        if from_gateway {
            local.features |= RELAY_PREVIEW;
        }
        self.welcome(local, peer).await
    }

    /// Transparent ingress keeps the backend's version and body budget, but
    /// negotiates the optional QUIC stream layout only on the external hop.
    pub async fn relay_hello(&mut self, backend: &mut Wire) -> Result<()> {
        let Control::Hello(peer) = timeout(HANDSHAKE, self.recv()).await?? else {
            bail!("expected X-Bridge hello")
        };
        let mut offer = peer.clone();
        offer.features &= !(quic::MULTISTREAM | RELAY_PREVIEW);
        if self.conn.is_some() && peer.features & quic::MULTISTREAM != 0 {
            offer.features |= RELAY_PREVIEW;
        }
        offer.max_body = offer.max_body.min(MAX_BODY as u32);
        backend.control(Control::Hello(offer.clone())).await?;
        let reply = timeout(HANDSHAKE, backend.read(MAX_CONTROL)).await??;
        let Control::Welcome(mut local) = Control::decode(&reply)? else {
            self.send(&reply).await?;
            bail!("backend rejected X-Bridge hello")
        };
        let Some(neg) = offer.negotiate(&local) else {
            bail!("invalid backend welcome")
        };
        backend.apply_negotiated(neg);
        local.features &= !(quic::MULTISTREAM | RELAY_PREVIEW);
        if self.conn.is_some() {
            local.features |= quic::MULTISTREAM;
        }
        local.max_body = neg.max_body;
        self.welcome(local, peer).await
    }

    async fn welcome(&mut self, local: Requirements, peer: Requirements) -> Result<()> {
        let Some(neg) = local.negotiate(&peer) else {
            self.control(Control::Incompatible(local.clone())).await?;
            return Err(anyhow::Error::new(ProtocolFailure::Incompatible {
                local,
                peer,
            }));
        };
        self.apply_negotiated(neg);
        let reply = Requirements {
            features: neg.features,
            max_body: neg.max_body,
            version: local.version,
        };
        self.control(Control::Welcome(reply)).await?;
        self.start_lanes(neg).await
    }
    pub async fn finish(mut self) -> Result<()> {
        timeout(HANDSHAKE, async {
            let mut guard = self.writer.acquire_chunk(Lane::High, false).await;
            ensure!(
                !self.writer.0.is_poisoned(),
                "previous packet write interrupted"
            );
            guard.poison_on_drop = true;
            let outbound = guard.outbound.as_mut().unwrap();
            if let Some(tx) = self.writer.0.lanes.get() {
                tx.preview.cancel();
                let mut bulk = tx.bulk.lock().await;
                tokio::try_join!(outbound.stream.shutdown(), bulk.shutdown())?;
            } else {
                outbound.stream.shutdown().await?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        drop(self.writer);
        drop(self.reader);
        #[cfg(feature = "portable-ssh")]
        for hop in self.hops.drain(..).rev() {
            let _ = timeout(
                HANDSHAKE,
                hop.disconnect(russh::Disconnect::ByApplication, "", ""),
            )
            .await;
        }
        if let Some(mut child) = self.child.take() {
            ensure!(
                timeout(HANDSHAKE, child.wait()).await??.success(),
                "SSH subsystem failed"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use xb_protocol::Stamp;

    fn pair() -> (Wire, Wire) {
        let (left, right) = tokio::io::duplex(7);
        (Wire::new(left), Wire::new(right))
    }

    // Poll once, then let an unrelated ready branch win. No sleeps or
    // assumptions about the relative speed of the two ends of the stream.
    async fn interrupt_read(wire: &mut Wire, limit: usize) {
        tokio::select! {
            biased;
            r = wire.read(limit) => panic!("incomplete packet returned {r:?}"),
            _ = std::future::ready(()) => {}
        }
    }

    #[tokio::test]
    async fn cancelled_reads_keep_header_body_and_next_packet() -> Result<()> {
        use xb_protocol::{live::idle, window::Receipt};
        let stamp = Stamp { epoch: 1, frame: 2 };
        let ack = Receipt::new(stamp, 1, true, true)
            .with_timestamps(100, 250, 400)
            .encode()?;
        let idle = idle(stamp);
        for packet in [&ack, &idle] {
            let mut bytes = Vec::new();
            packet.write(&mut bytes)?;
            assert_eq!(&bytes[..2], MICRO_MAGIC);
            let (mut tx, rx) = tokio::io::duplex(256);
            let mut wire = Wire::new(rx);
            let mut deadline = None;
            for byte in &bytes[..bytes.len() - 1] {
                tx.write_all(&[*byte]).await?;
                interrupt_read(&mut wire, 64).await;
                let (current, _) = wire.incoming.partial.unwrap();
                assert_eq!(*deadline.get_or_insert(current), current);
                tokio::task::yield_now().await;
            }
            tx.write_all(&bytes[bytes.len() - 1..]).await?;
            tx.write_all(&bytes).await?;
            assert_eq!(wire.read(64).await?, *packet);
            assert!(wire.incoming.partial.is_none());
            assert_eq!(wire.read(64).await?, *packet);
        }
        Ok(())
    }

    #[tokio::test]
    async fn interrupted_packet_respects_both_limits_and_rejects_truncation() -> Result<()> {
        let micro_pkt = Control::Hello(Requirements::local()).encode()?;
        let full_pkt = Packet {
            tag: 1,
            flags: 0,
            stamp: Stamp { epoch: 1, frame: 2 },
            body: vec![0x5a; 300],
        };
        for (packet, hdr_len) in [(&micro_pkt, MICRO_HEADER), (&full_pkt, HEADER)] {
            let mut data = Vec::new();
            packet.write(&mut data)?;
            assert_eq!(
                data.len(),
                hdr_len + packet.body.len(),
                "expected header length {hdr_len}"
            );
            for (prefix, initial, resumed) in
                [(hdr_len - 1, 1, MAX_BODY), (hdr_len + 1, MAX_BODY, 1)]
            {
                let (mut tx, rx) = tokio::io::duplex(512);
                let mut wire = Wire::new(rx);
                tx.write_all(&data[..prefix]).await?;
                interrupt_read(&mut wire, initial).await;
                tx.write_all(&data[prefix..]).await?;
                drop(tx);
                assert!(wire.read(resumed).await.is_err());
            }
            // Neither waiting with a tighter limit nor changing direction
            // after the deadline can grant a fresh budget to a partial header.
            for expired in [false, true] {
                let (mut tx, rx) = tokio::io::duplex(512);
                let mut wire = Wire::new(rx);
                tx.write_all(&data[..1]).await?;
                interrupt_read(&mut wire, MAX_BODY).await;
                if expired {
                    wire.incoming.partial.as_mut().unwrap().0 = Instant::now();
                } else {
                    interrupt_read(&mut wire, 1).await;
                }
                tx.write_all(&data[1..]).await?;
                assert!(wire.read(MAX_BODY).await.is_err());
            }
            let (mut tx, rx) = tokio::io::duplex(512);
            let mut wire = Wire::new(rx);
            tx.write_all(&data[..hdr_len + 1]).await?;
            interrupt_read(&mut wire, MAX_BODY).await;
            drop(tx);
            let err = wire.read(MAX_BODY).await.unwrap_err();
            assert_eq!(
                err.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::UnexpectedEof
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn interrupted_write_cannot_append_another_header() -> Result<()> {
        let packet = Control::Hello(Requirements::local()).encode()?;
        let mut bytes = Vec::new();
        packet.write(&mut bytes)?;
        assert_eq!(&bytes[..2], MICRO_MAGIC);
        for cut in [
            1,
            MICRO_HEADER - 1,
            MICRO_HEADER,
            MICRO_HEADER + 1,
            bytes.len() - 1,
        ] {
            let (tx, mut rx) = tokio::io::duplex(cut);
            let mut wire = Wire::new(tx);
            let writer = wire.writer();
            tokio::select! {
                biased;
                result = writer.send(&packet) => panic!("unexpected write: {result:?}"),
                _ = std::future::ready(()) => {}
            }
            let mut prefix = vec![0; cut];
            rx.read_exact(&mut prefix).await?;
            assert_eq!(prefix, bytes[..cut]);
            assert!(wire.control(Control::WhoAmI).await.is_err());
            assert!(writer.send(&packet).await.is_err());
            drop(writer);
            assert!(wire.finish().await.is_err());
            assert_eq!(rx.read(&mut [0; 1]).await?, 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn cancelling_a_queued_write_keeps_the_active_writer_usable() -> Result<()> {
        let (mut sender, mut peer) = pair();
        let writer = sender.writer();
        let held = writer.acquire_chunk(Lane::High, false).await;
        tokio::select! {
            biased;
            result = sender.control(Control::WhoAmI) => panic!("unexpected write: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        drop(held);
        let ((), msg) = tokio::try_join!(sender.control(Control::List), peer.recv())?;
        assert_eq!(msg, Control::List);
        Ok(())
    }

    #[tokio::test]
    async fn bidirectional_frames_remain_whole_with_concurrent_writers() -> Result<()> {
        let (mut left, mut right) = pair();
        let a = left.writer();
        let b = left.writer();
        let large = |n| Packet {
            tag: 1,
            flags: 0,
            stamp: Stamp { epoch: 3, frame: n },
            body: vec![n as u8; 1024],
        };
        let first = large(1);
        let second = large(2);
        let scenario = async {
            tokio::try_join!(
                a.send(&first),
                b.send(&second),
                async {
                    // The underlying buffers cannot hold even one header.
                    // Neither writer can finish until the reverse read works.
                    right.control(Control::List).await?;
                    let x = right.read(1024).await?;
                    let y = right.read(1024).await?;
                    assert!((x == first && y == second) || (x == second && y == first));
                    Ok(())
                },
                async {
                    assert_eq!(left.recv().await?, Control::List);
                    Ok(())
                },
            )
        };
        timeout(Duration::from_secs(3), scenario).await??;
        Ok(())
    }

    /// Gate wrapper that pauses chunk 0's flush until the test confirms a
    /// High-priority message has entered the writer queue.
    struct PauseFirstFlush {
        inner: tokio::io::DuplexStream,
        paused_once: bool,
        on_pause: Arc<Notify>,
        release: Arc<Notify>,
        release_wait: Option<Pin<Box<tokio::sync::futures::OwnedNotified>>>,
    }

    impl AsyncRead for PauseFirstFlush {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for PauseFirstFlush {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if !self.paused_once {
                self.paused_once = true;
                self.on_pause.notify_one();
                self.release_wait = Some(Box::pin(self.release.clone().notified_owned()));
            }
            if let Some(wait) = self.release_wait.as_mut() {
                match wait.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(()) => self.release_wait = None,
                }
            }
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    #[tokio::test]
    async fn high_priority_message_overtakes_inflight_512kib_frame_deterministically() -> Result<()>
    {
        use xb_protocol::window::Receipt;

        let (tx, rx) = tokio::io::duplex(2 * 1024 * 1024);
        let on_pause = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let gated = PauseFirstFlush {
            inner: tx,
            paused_once: false,
            on_pause: on_pause.clone(),
            release: release.clone(),
            release_wait: None,
        };
        let wire_tx = Wire::new(gated);
        let bulk_writer = wire_tx.writer();
        let high_writer = wire_tx.writer();

        let frame_body: Vec<u8> = (0..512 * 1024).map(|i| (i * 31 + 7) as u8).collect();
        let frame = Packet {
            tag: 1,
            flags: 0,
            stamp: Stamp { epoch: 2, frame: 9 },
            body: frame_body,
        };
        let urgent = Receipt::new(Stamp { epoch: 2, frame: 8 }, 42, true, true)
            .with_timestamps(1_000, 2_000, 3_000)
            .encode()?;

        let frame_clone = frame.clone();
        let bulk_task = tokio::spawn(async move { bulk_writer.send(&frame_clone).await });

        // Wait until chunk 0 (48 KiB) has been written and is paused in flush.
        on_pause.notified().await;

        let urgent_clone = urgent.clone();
        let high_task = tokio::spawn(async move { high_writer.send(&urgent_clone).await });
        while !wire_tx.writer.has_high_waiter() {
            tokio::task::yield_now().await;
        }
        // Release chunk 0's flush: ChunkGuard hands the stream to High before chunk 1.
        release.notify_one();

        bulk_task.await??;
        high_task.await??;
        drop(wire_tx);

        // Verify raw wire ordering: chunk 0 of FRAME, then entire XM urgent message, then tail chunks.
        let mut raw = Vec::new();
        let mut rx_reader = rx;
        rx_reader.read_to_end(&mut raw).await?;

        let c0_hdr: [u8; HEADER] = raw[..HEADER].try_into().unwrap();
        let (tag0, len0, flags0, stamp0) = Packet::parse_header_fields(&c0_hdr)?;
        assert_eq!((tag0, flags0, stamp0), (1, 0, frame.stamp));
        assert_eq!(
            len0,
            WIRE_LANE_BULK | WIRE_CHUNK_MORE | (WIRE_CHUNK_SIZE as u32)
        );

        let after_c0 = HEADER + WIRE_CHUNK_SIZE;
        assert_eq!(&raw[after_c0..after_c0 + 2], MICRO_MAGIC);
        let micro_hdr: [u8; MICRO_HEADER] =
            raw[after_c0..after_c0 + MICRO_HEADER].try_into().unwrap();
        let parsed_hdr = Packet::from_micro_header(&micro_hdr, MAX_BODY)?;
        assert_eq!(parsed_hdr.tag, urgent.tag);
        assert_eq!(parsed_hdr.body.len(), urgent.body.len());

        // Verify Wire receiver returns urgent completely BEFORE the 512 KiB FRAME.
        let mut wire_rx = Wire::new(std::io::Cursor::new(raw));
        assert_eq!(wire_rx.read(MAX_BODY).await?, urgent);
        assert_eq!(wire_rx.read(MAX_BODY).await?, frame);
        Ok(())
    }

    #[tokio::test]
    async fn gate1_cancel_between_chunks() -> Result<()> {
        async fn step<F: std::future::Future>(mut fut: Pin<&mut F>) -> Poll<F::Output> {
            std::future::poll_fn(|cx| Poll::Ready(fut.as_mut().poll(cx))).await
        }
        let (tx, rx) = tokio::io::duplex(WIRE_CHUNK_SIZE * 4);
        let release = Arc::new(Notify::new());
        let w = Wire::new(PauseFirstFlush {
            inner: tx,
            paused_once: false,
            on_pause: Arc::new(Notify::new()),
            release: release.clone(),
            release_wait: None,
        });
        let mut reader = Wire::new(rx);
        let wr = w.writer();
        let frame = Packet {
            tag: 1,
            flags: 0,
            stamp: Stamp { epoch: 2, frame: 9 },
            body: vec![3; WIRE_CHUNK_SIZE * 2],
        };
        let urgent =
            xb_protocol::window::Receipt::new(Stamp { epoch: 2, frame: 8 }, 42, true, true)
                .encode()?;
        let mut bulk = Box::pin(wr.send(&frame));
        assert!(step(bulk.as_mut()).await.is_pending());
        let mut high = Box::pin(wr.send(&urgent));
        assert!(step(high.as_mut()).await.is_pending());
        assert!(wr.has_high_waiter());
        release.notify_one();
        assert!(step(bulk.as_mut()).await.is_pending());
        drop(bulk);
        let urgent_sent = high.await.is_ok();
        let mut next = frame.clone();
        next.stamp.frame += 1;
        if w.writer().send(&next).await.is_ok() {
            if urgent_sent {
                assert_eq!(reader.read(MAX_BODY).await?, urgent);
            }
            panic!(
                "accepted next frame after cancelling previous frame between chunks, receiver result = {:?}",
                reader.read(MAX_BODY).await.err()
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn cross_chunk_cancel_lifecycle_and_preemption() -> Result<()> {
        async fn step<F: std::future::Future>(mut fut: Pin<&mut F>) -> Poll<F::Output> {
            std::future::poll_fn(|cx| Poll::Ready(fut.as_mut().poll(cx))).await
        }

        // (a) Cancelling before chunk 0 begins (waiting on initial acquire_chunk
        // or on the Bulk lane lock) leaves the writer usable and unpoisoned.
        let (tx, rx) = tokio::io::duplex(WIRE_CHUNK_SIZE * 8);
        let release = Arc::new(Notify::new());
        let wire = Wire::new(PauseFirstFlush {
            inner: tx,
            paused_once: false,
            on_pause: Arc::new(Notify::new()),
            release: release.clone(),
            release_wait: None,
        });
        let mut reader = Wire::new(rx);
        let wr = wire.writer();
        let other = wire.writer();
        let frame1 = Packet {
            tag: 1,
            flags: 0,
            stamp: Stamp { epoch: 4, frame: 1 },
            body: vec![0x11; WIRE_CHUNK_SIZE * 2],
        };
        let frame2 = Packet {
            tag: 1,
            flags: 0,
            stamp: Stamp { epoch: 4, frame: 2 },
            body: vec![0x22; WIRE_CHUNK_SIZE * 2],
        };
        let urgent = xb_protocol::window::Receipt::new(Stamp { epoch: 4, frame: 3 }, 7, true, true)
            .encode()?;
        let held = wr.acquire_chunk(Lane::High, false).await;
        let mut cancelled_before_start = Box::pin(other.send(&frame1));
        assert!(step(cancelled_before_start.as_mut()).await.is_pending());
        drop(cancelled_before_start);
        drop(held);

        let mut active_bulk = Box::pin(wr.send(&frame1));
        assert!(step(active_bulk.as_mut()).await.is_pending());
        let mut cancelled_lane_wait = Box::pin(other.send(&frame2));
        assert!(step(cancelled_lane_wait.as_mut()).await.is_pending());
        drop(cancelled_lane_wait);

        // (c) Legitimate High preemption still overtakes Bulk and both arrive intact.
        let mut high = Box::pin(other.send(&urgent));
        assert!(step(high.as_mut()).await.is_pending());
        assert!(wr.has_high_waiter());
        release.notify_one();
        let ((), (), (rx_first, rx_second)) = tokio::try_join!(
            async {
                active_bulk.await?;
                Ok::<_, anyhow::Error>(())
            },
            async {
                high.await?;
                Ok::<_, anyhow::Error>(())
            },
            async {
                let first = reader.read(MAX_BODY).await?;
                let second = reader.read(MAX_BODY).await?;
                Ok::<_, anyhow::Error>((first, second))
            },
        )?;
        assert_eq!(rx_first, urgent);
        assert_eq!(rx_second, frame1);
        other.send(&frame2).await?;
        assert_eq!(reader.read(MAX_BODY).await?, frame2);

        // (b) Cancelling a High-lane multi-chunk message between chunks poisons
        // all writer clones and finish().
        let (tx2, rx2) = tokio::io::duplex(WIRE_CHUNK_SIZE * 4);
        let release2 = Arc::new(Notify::new());
        let wire2 = Wire::new(PauseFirstFlush {
            inner: tx2,
            paused_once: false,
            on_pause: Arc::new(Notify::new()),
            release: release2.clone(),
            release_wait: None,
        });
        let wr2 = wire2.writer();
        let clone2 = wire2.writer();
        let high_big = Packet {
            tag: 34,
            flags: 0,
            stamp: Stamp { epoch: 5, frame: 1 },
            body: vec![0x33; WIRE_CHUNK_SIZE * 2],
        };
        let mut high_big_fut = Box::pin(wr2.send(&high_big));
        assert!(step(high_big_fut.as_mut()).await.is_pending());
        let mut bulk_waiter = Box::pin(clone2.send(&frame1));
        assert!(step(bulk_waiter.as_mut()).await.is_pending());
        release2.notify_one();
        assert!(step(high_big_fut.as_mut()).await.is_pending());
        drop(high_big_fut);
        assert!(bulk_waiter.await.is_err());
        assert!(clone2.send(&urgent).await.is_err());
        assert!(wire2.writer().send(&frame2).await.is_err());
        assert!(wire2.finish().await.is_err());
        drop(rx2);
        Ok(())
    }

    #[tokio::test]
    async fn gate1_resume_consistent_packet_budget() -> Result<()> {
        let (tx, rx) = tokio::io::duplex(4 * WIRE_CHUNK_SIZE);
        let mut receiver = Wire::new(rx);
        let release = Arc::new(Notify::new());
        let paused = Arc::new(Notify::new());
        let mut sender = Wire::new(PauseFirstFlush {
            inner: tx,
            paused_once: false,
            on_pause: paused.clone(),
            release: release.clone(),
            release_wait: None,
        });
        let send = tokio::spawn(async move {
            let data =
                xb_protocol::exchange::FileMessage::Data(0, vec![3; xb_protocol::exchange::CHUNK])
                    .encode(3)?;
            sender.send(&data).await
        });
        paused.notified().await;
        interrupt_read(&mut receiver, WIRE_CHUNK_SIZE).await;
        release.notify_one();
        send.await??;
        assert!(
            receiver.read(xb_protocol::exchange::CHUNK).await.is_err(),
            "original per-message budget was lost on cancellation between chunks"
        );
        Ok(())
    }

    #[tokio::test]
    async fn gate1_agreed_body_budget() -> Result<()> {
        let (a, b) = tokio::io::duplex(6 * 1024 * 1024);
        let mut server = Wire::new(a);
        let mut peer = Wire::new(b);
        let mut requirements = Requirements::local();
        requirements.max_body = 4 * 1024 * 1024;
        peer.control(Control::Hello(requirements.clone())).await?;
        let accepted = server.accept_hello().await;
        let agreed = match peer.recv().await? {
            Control::Incompatible(_) => return Ok(()),
            Control::Welcome(r) => r,
            _ => panic!("missing Welcome"),
        };
        accepted?;
        assert_eq!(agreed.max_body, requirements.max_body);
        let frame = xb_protocol::Frame {
            stamp: Stamp { epoch: 3, frame: 1 },
            base: 0,
            size: xb_protocol::Size { w: 1280, h: 1024 },
            ops: vec![xb_protocol::Op::Patch {
                dst: xb_protocol::ROOT,
                rect: xb_protocol::Size { w: 1280, h: 1024 }.full(),
                bgra: vec![255; 1280 * 1024 * 4],
            }],
        };
        let packet = xb_protocol::encode_frame(&frame)?;
        assert!(
            server.writer().send(&packet).await.is_err(),
            "accepted {} bytes with agreed max_body {}",
            packet.body.len(),
            agreed.max_body
        );
        Ok(())
    }

    #[tokio::test]
    async fn lane_caps_are_isolated_and_negotiated_max_body_is_bidirectional() -> Result<()> {
        // 1. Bulk's interrupted chunk-0 budget persists across an interleaved
        // High packet without bleeding into the High lane.
        let stamp_b = Stamp { epoch: 7, frame: 1 };
        let stamp_h = Stamp { epoch: 7, frame: 2 };
        let high_len = WIRE_CHUNK_SIZE + 128;
        let mut raw = Vec::new();
        raw.extend_from_slice(&Packet::encode_full_header(
            1,
            WIRE_LANE_BULK | WIRE_CHUNK_MORE | (WIRE_CHUNK_SIZE as u32),
            0,
            stamp_b,
        ));
        raw.extend(vec![1u8; WIRE_CHUNK_SIZE]);
        raw.extend_from_slice(&Packet::encode_full_header(34, high_len as u32, 0, stamp_h));
        raw.extend(vec![2u8; high_len]);
        raw.extend_from_slice(&Packet::encode_full_header(
            1,
            WIRE_LANE_BULK | 64,
            0,
            stamp_b,
        ));
        raw.extend(vec![3u8; 64]);

        let (mut tx, rx) = tokio::io::duplex(raw.len() + 1024);
        let mut receiver = Wire::new(rx);
        let c0_end = HEADER + WIRE_CHUNK_SIZE;
        tx.write_all(&raw[..c0_end]).await?;
        interrupt_read(&mut receiver, WIRE_CHUNK_SIZE).await;
        tx.write_all(&raw[c0_end..]).await?;
        let high_pkt = receiver.read(MAX_BODY).await?;
        assert_eq!(high_pkt.tag, 34);
        assert_eq!(high_pkt.body.len(), high_len);
        assert!(receiver.read(MAX_BODY).await.is_err());

        // 2. Negotiated max_body applies to pre-handshake cloned writers AND
        // incoming reads (even when peer bypasses its Writer), while payloads
        // at or below the negotiated cap still succeed.
        let cap = 4 * 1024 * 1024;
        let (a, mut b) = tokio::io::duplex(cap + 4096);
        let mut server = Wire::new(a);
        let pre_clone = server.writer();
        let req = Requirements {
            max_body: cap as u32,
            ..Requirements::local()
        };
        let hello = Control::Hello(req).encode()?;
        let mut hello_bytes = Vec::new();
        hello.write(&mut hello_bytes)?;
        b.write_all(&hello_bytes).await?;
        server.accept_hello().await?;

        let ok_pkt = Packet {
            tag: 1,
            flags: 0,
            stamp: Stamp { epoch: 8, frame: 1 },
            body: vec![0x42; cap],
        };
        let over_pkt = Packet {
            tag: 1,
            flags: 0,
            stamp: Stamp { epoch: 8, frame: 2 },
            body: vec![0x42; cap + 1],
        };
        assert!(pre_clone.send(&over_pkt).await.is_err());
        assert!(server.writer().send(&over_pkt).await.is_err());
        let mut ok_bytes = Vec::new();
        ok_pkt.write(&mut ok_bytes)?;
        let _welcome = b.read(&mut vec![0u8; 256]).await?;
        let write_ok = tokio::spawn(async move {
            b.write_all(&ok_bytes).await?;
            let hdr = Packet::encode_full_header(
                1,
                WIRE_LANE_BULK | ((cap + 1) as u32),
                0,
                Stamp { epoch: 8, frame: 3 },
            );
            b.write_all(&hdr).await
        });
        assert_eq!(server.read(MAX_BODY).await?.body.len(), cap);
        assert!(server.read(MAX_BODY).await.is_err());
        write_ok.await??;
        Ok(())
    }

    #[tokio::test]
    async fn malformed_chunk_headers_cannot_bypass_limits() -> Result<()> {
        let stamp = Stamp { epoch: 1, frame: 1 };
        let cases = [
            // Zero-length chunk with WIRE_CHUNK_MORE set
            Packet::encode_full_header(1, WIRE_LANE_BULK | WIRE_CHUNK_MORE, 0, stamp),
            // Oversized chunk (> WIRE_CHUNK_SIZE) with WIRE_CHUNK_MORE set
            Packet::encode_full_header(
                1,
                WIRE_LANE_BULK | WIRE_CHUNK_MORE | ((WIRE_CHUNK_SIZE + 1) as u32),
                0,
                stamp,
            ),
            // Single chunk exceeding MAX_BODY even with lane flag set
            Packet::encode_full_header(1, WIRE_LANE_BULK | ((MAX_BODY + 1) as u32), 0, stamp),
            // Length mask overflow
            Packet::encode_full_header(1, u32::MAX, 0, stamp),
        ];
        for hdr in cases {
            let mut wire = Wire::new(std::io::Cursor::new(hdr.to_vec()));
            assert!(wire.read(MAX_BODY).await.is_err());
        }

        // Reassembly exceeding caller's limit must fail even across valid 48 KiB chunks.
        let mut raw = Vec::new();
        raw.extend_from_slice(&Packet::encode_full_header(
            1,
            WIRE_LANE_BULK | WIRE_CHUNK_MORE | (WIRE_CHUNK_SIZE as u32),
            0,
            stamp,
        ));
        raw.extend(vec![1u8; WIRE_CHUNK_SIZE]);
        raw.extend_from_slice(&Packet::encode_full_header(
            1,
            WIRE_LANE_BULK | 1024,
            0,
            stamp,
        ));
        raw.extend(vec![2u8; 1024]);
        let mut wire = Wire::new(std::io::Cursor::new(raw.clone()));
        assert!(wire.read(WIRE_CHUNK_SIZE + 1023).await.is_err());
        let mut wire_ok = Wire::new(std::io::Cursor::new(raw));
        let pkt = wire_ok.read(WIRE_CHUNK_SIZE + 1024).await?;
        assert_eq!(pkt.body.len(), WIRE_CHUNK_SIZE + 1024);

        // Mismatched stamp on continuation chunk fails with InvalidData.
        let mut mismatch = Vec::new();
        mismatch.extend_from_slice(&Packet::encode_full_header(
            1,
            WIRE_LANE_BULK | WIRE_CHUNK_MORE | 8,
            0,
            stamp,
        ));
        mismatch.extend([0u8; 8]);
        mismatch.extend_from_slice(&Packet::encode_full_header(
            1,
            WIRE_LANE_BULK | 8,
            0,
            Stamp { epoch: 1, frame: 2 },
        ));
        mismatch.extend([0u8; 8]);
        let mut wire_bad = Wire::new(std::io::Cursor::new(mismatch));
        assert!(wire_bad.read(MAX_BODY).await.is_err());

        // High-lane micro-header cannot interrupt an incomplete High-lane chunked message.
        let mut high_interrupt = Vec::new();
        high_interrupt.extend_from_slice(&Packet::encode_full_header(
            34,
            WIRE_CHUNK_MORE | 8,
            0,
            stamp,
        ));
        high_interrupt.extend([0u8; 8]);
        let micro = xb_protocol::live::idle(stamp);
        micro.write(&mut high_interrupt)?;
        let mut wire_hi = Wire::new(std::io::Cursor::new(high_interrupt));
        assert!(wire_hi.read(MAX_BODY).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn gateway_never_upgrades_viewer_graphics_features() -> Result<()> {
        use xb_protocol::control::{
            FEAT_INTERACTIVE_MOVE, FEAT_XBR3_SLICES, MIN_COMPAT_FEATURES, NEGOTIATE,
        };
        for extra in [
            0u32,
            FEAT_XBR3_SLICES,
            FEAT_INTERACTIVE_MOVE,
            FEAT_XBR3_SLICES | FEAT_INTERACTIVE_MOVE,
        ] {
            let advertised = MIN_COMPAT_FEATURES | extra;
            let expected = advertised & NEGOTIATE;
            let (mut gw, mut backend) = pair();
            tokio::try_join!(
                gw.hello_for_relay(Some(RelayOffer {
                    max_body: MAX_BODY as u32,
                    previews: false,
                    features: advertised,
                })),
                backend.accept_hello()
            )?;
            assert_eq!(backend.negotiated().features, expected);
            assert_eq!(gw.negotiated().features, expected);
            assert!(!gw.writer().supports_ephemeral_preview());

            let (mut gw, mut backend) = pair();
            tokio::try_join!(
                gw.hello_for_relay(Some(RelayOffer {
                    max_body: MAX_BODY as u32,
                    previews: true,
                    features: advertised,
                })),
                backend.accept_relay_hello(true)
            )?;
            assert!(gw.writer().supports_ephemeral_preview());
            assert_eq!(backend.negotiated().features, expected);
            assert_eq!(gw.negotiated().features, expected);
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn chunk_progress_refreshes_idle_timeout_while_enforcing_hard_cap_and_stall_timeout()
    -> Result<()> {
        // 1. 12 MiB packet (256 x 48 KiB chunks) arriving at 1 chunk / 50 ms
        // (12.8 s total > 6 s LIVE_READ_TIMEOUT) succeeds cleanly!
        let big = Packet {
            tag: xb_protocol::FRAME,
            flags: 1,
            stamp: Stamp { epoch: 1, frame: 1 },
            body: vec![0x3c; 12 * 1024 * 1024],
        };
        let (a, b) = tokio::io::duplex(WIRE_CHUNK_SIZE + HEADER + 64);
        let mut sender = Wire::new(a);
        let mut receiver = Wire::new(b);
        let expected = big.clone();
        let tx_task = tokio::spawn(async move {
            // Pace reads from receiver side so transfer spans 12.8 virtual seconds.
            sender.send(&expected).await
        });
        let rx_task = tokio::spawn(async move {
            // Yield periodically via duplex backpressure while sender streams.
            receiver
                .read_with_progress(MAX_BODY, Duration::from_secs(6), Duration::from_secs(120))
                .await
        });
        let (tx_res, rx_res) = tokio::join!(tx_task, rx_task);
        tx_res??;
        assert_eq!(rx_res??.body.len(), 12 * 1024 * 1024);

        // 2. Slow multi-second trickle (1 chunk every 1.5 s across 8 chunks = 12 s)
        // succeeds under 6 s chunk-idle timeout + 120 s max packet timeout.
        let (mut raw_tx, raw_rx) = tokio::io::duplex(256 * 1024);
        let mut slow_wire = Wire::new(raw_rx);
        let chunks = 8usize;
        let payload = vec![0xa5u8; chunks * WIRE_CHUNK_SIZE];
        let feeder = tokio::spawn(async move {
            for idx in 0..chunks {
                tokio::time::sleep(Duration::from_millis(1_500)).await;
                let has_more = idx + 1 < chunks;
                let mut len = WIRE_CHUNK_SIZE as u32 | WIRE_LANE_BULK;
                if has_more {
                    len |= WIRE_CHUNK_MORE;
                }
                let hdr = Packet::encode_full_header(
                    xb_protocol::FRAME,
                    len,
                    0,
                    Stamp { epoch: 1, frame: 2 },
                );
                raw_tx.write_all(&hdr).await?;
                raw_tx
                    .write_all(&payload[idx * WIRE_CHUNK_SIZE..(idx + 1) * WIRE_CHUNK_SIZE])
                    .await?;
            }
            Ok::<_, std::io::Error>(())
        });
        let got = slow_wire
            .read_with_progress(MAX_BODY, Duration::from_secs(6), Duration::from_secs(120))
            .await?;
        feeder.await??;
        assert_eq!(got.body.len(), chunks * WIRE_CHUNK_SIZE);

        // 3. Stalling > 6 s mid-packet fails with timeout and permanently marks wire failed.
        let (mut stall_tx, stall_rx) = tokio::io::duplex(256 * 1024);
        let mut stall_wire = Wire::new(stall_rx);
        let len = WIRE_CHUNK_SIZE as u32 | WIRE_LANE_BULK | WIRE_CHUNK_MORE;
        let hdr =
            Packet::encode_full_header(xb_protocol::FRAME, len, 0, Stamp { epoch: 1, frame: 3 });
        stall_tx.write_all(&hdr).await?;
        stall_tx.write_all(&vec![0u8; WIRE_CHUNK_SIZE]).await?;
        assert!(
            stall_wire
                .read_with_progress(MAX_BODY, Duration::from_secs(6), Duration::from_secs(120))
                .await
                .is_err()
        );
        assert!(stall_wire.read(MAX_BODY).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn handshake_requires_unified_xbr2_baseline() -> Result<()> {
        // Matching XBR2 peers succeed.
        let (mut left, mut right) = pair();
        tokio::try_join!(left.hello(), right.accept_hello())?;
        let local = Requirements::local();
        assert_eq!(left.negotiated().features, local.features);
        assert_eq!(right.negotiated().features, local.features);

        // Missing any baseline feature bit or max_body < 4 MiB is rejected with Incompatible.
        for bad_peer in [
            Requirements {
                features: local.features ^ 128,
                ..local.clone()
            },
            Requirements {
                features: 0x7fff,
                max_body: 36 * 1024 * 1024,
                version: "0.6.0".into(),
            },
            Requirements {
                max_body: 4 * 1024 * 1024 - 1,
                ..local.clone()
            },
        ] {
            let (mut left, mut right) = pair();
            let (reply, server) = tokio::join!(
                left.request(Control::Hello(bad_peer.clone())),
                right.accept_hello()
            );
            let srv_err = server.unwrap_err();
            assert!(is_incompatible(&srv_err));
            assert_eq!(reply?, Control::Incompatible(local.clone()));
            for response in [
                Control::Incompatible(bad_peer.clone()),
                Control::Welcome(bad_peer.clone()),
            ] {
                let (mut left, mut right) = pair();
                let (client, server) = tokio::join!(left.hello(), async {
                    assert_eq!(right.recv().await?, Control::Hello(local.clone()));
                    right.control(response).await
                });
                server?;
                let err = client.unwrap_err();
                assert!(is_incompatible(&err));
                let message = err.to_string();
                assert!(message.contains(&bad_peer.to_string()));
                assert!(message.contains(&local.to_string()));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn denial_error_is_preserved_as_typed_protocol_failure() -> Result<()> {
        let (mut left, mut right) = pair();
        let send =
            tokio::spawn(async move { right.control(Control::Denied(Denial::RateLimited)).await });
        let err = left.recv().await.unwrap_err();
        send.await??;
        assert_eq!(as_denial(&err), Some(Denial::RateLimited));
        assert_eq!(err.to_string(), Denial::RateLimited.to_string());
        let wrapped = err.context("outer context");
        assert_eq!(as_denial(&wrapped), Some(Denial::RateLimited));
        assert!(!is_incompatible(&wrapped));
        Ok(())
    }
}
