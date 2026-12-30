//! Best-effort overlays on separate server-initiated uni streams. A stalled
//! overlay never owns a reliable lane lock or poisons the reliable writers.
use crate::{PREVIEW_FRAME_TAG, TRANSFER};
use anyhow::{Result, ensure};
use quinn::{Connection, RecvStream, SendStream, WriteError};
use std::{
    future::poll_fn,
    pin::{Pin, pin},
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};
use tokio::time::{Instant, timeout, timeout_at};
use xb_protocol::{HEADER, MICRO_HEADER, MICRO_MAGIC, Packet, Stamp};

const OBSOLETE: u32 = 1;

#[derive(Default)]
struct Slot {
    seq: u64,
    stamp: Option<Stamp>,
    // Keep watermarks when the active stream finishes or is reset. A
    // matching marker still permits delivery, a drain retires it inclusively.
    latest: Option<Stamp>,
    retired: Option<Stamp>,
    stream: Option<SendStream>,
    waiter: Option<Waker>,
}

impl Slot {
    fn advance(watermark: &mut Option<Stamp>, stamp: Stamp) {
        if watermark.is_none_or(|s| s.epoch != stamp.epoch || s.frame < stamp.frame) {
            *watermark = Some(stamp);
        }
    }

    fn cancel(&mut self) {
        self.stamp = None;
        if let Some(mut stream) = self.stream.take() {
            // Also works after finish while unacknowledged data remains.
            let _ = stream.reset(OBSOLETE.into());
        }
        if let Some(waker) = self.waiter.take() {
            waker.wake();
        }
    }
}

pub(crate) struct Sender {
    conn: Connection,
    slot: Arc<Mutex<Slot>>,
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.cancel();
    }
}

// The stream stays in the slot, even while blocked on flow control. Another
// writer can RESET_STREAM immediately without waiting for this task to run.
struct Attempt {
    slot: Arc<Mutex<Slot>>,
    seq: u64,
    finished: bool,
}

impl Drop for Attempt {
    fn drop(&mut self) {
        if !self.finished {
            let mut slot = self.slot.lock().unwrap();
            if slot.seq == self.seq {
                slot.cancel();
            }
        }
    }
}

impl Sender {
    pub(super) fn new(conn: Connection) -> Self {
        Self {
            conn,
            slot: Arc::default(),
        }
    }

    #[cfg(test)]
    pub(super) fn connection(&self) -> &Connection {
        &self.conn
    }

    pub(crate) fn cancel(&self) -> u64 {
        let mut slot = self.slot.lock().unwrap();
        slot.cancel();
        slot.seq
    }

    /// A QUIC relay can see the preview before its own marker and even
    /// before earlier reliable frames. Only a newer frame supersedes it.
    pub(crate) fn relay_floor(&self, stamp: Stamp) -> u64 {
        let mut slot = self.slot.lock().unwrap();
        Slot::advance(&mut slot.latest, stamp);
        if slot
            .stamp
            .is_some_and(|s| s.epoch == stamp.epoch && s.frame >= stamp.frame)
        {
            // A stamp is published only after assigning the (nonzero) sequence.
            return slot.seq - 1;
        }
        slot.cancel();
        slot.seq
    }

    pub(crate) fn retire(&self, stamp: Stamp) {
        let mut slot = self.slot.lock().unwrap();
        Slot::advance(&mut slot.retired, stamp);
        if slot
            .stamp
            .is_some_and(|s| s.epoch == stamp.epoch && s.frame <= stamp.frame)
        {
            slot.cancel();
        }
    }

    /// Start sending a best-effort preview on a fresh uni-stream without
    /// blocking on QUIC flow control. Returns `(opened, obsolete_floor)` where
    /// `obsolete_floor` discards all prior previews while keeping this one
    /// alive when written into a paired reliable `FRAME` fence.
    pub(crate) fn start(&self, p: &Packet) -> Result<(bool, u64)> {
        ensure!(
            self.conn.side().is_server(),
            "only the server may send QUIC previews"
        );
        let (mut attempt, seq, floor) = {
            let mut slot = self.slot.lock().unwrap();
            // A relay may observe an earlier preview after a newer FRAME or
            // preview. Test before touching the active stream or its sequence.
            if slot
                .latest
                .is_some_and(|s| s.epoch == p.stamp.epoch && p.stamp.frame < s.frame)
                || slot
                    .retired
                    .is_some_and(|s| s.epoch == p.stamp.epoch && p.stamp.frame <= s.frame)
            {
                return Ok((false, slot.seq - u64::from(slot.stamp.is_some())));
            }
            Slot::advance(&mut slot.latest, p.stamp);
            slot.cancel();
            let floor = slot.seq;
            // Never queue a preview waiting for another MAX_STREAMS grant.
            let mut open = pin!(self.conn.open_uni());
            let Poll::Ready(result) = open.as_mut().poll(&mut Context::from_waker(Waker::noop()))
            else {
                return Ok((false, floor));
            };
            let stream = result?;
            stream.set_priority(-1)?;
            slot.seq = slot
                .seq
                .checked_add(1)
                .ok_or(xb_protocol::Error::Sequence)?;
            let seq = slot.seq;
            slot.stamp = Some(p.stamp);
            slot.stream = Some(stream);
            (
                Attempt {
                    slot: Arc::clone(&self.slot),
                    seq,
                    finished: false,
                },
                seq,
                floor,
            )
        };
        let seq_bytes = seq.to_le_bytes();
        let header = p.header()?;
        let parts: [&[u8]; 3] = [seq_bytes.as_slice(), &header, &p.body];
        let mut part_idx = 0usize;
        let mut off = 0usize;
        let pending_tail = {
            let mut slot = self.slot.lock().unwrap();
            if slot.seq != attempt.seq || slot.stream.is_none() {
                return Ok((false, seq));
            }
            let stream = slot.stream.as_mut().unwrap();
            let mut cx = Context::from_waker(Waker::noop());
            loop {
                if part_idx >= parts.len() {
                    stream.finish()?;
                    slot.waiter = None;
                    attempt.finished = true;
                    return Ok((true, floor));
                }
                let buf = &parts[part_idx][off..];
                if buf.is_empty() {
                    part_idx += 1;
                    off = 0;
                    continue;
                }
                match Pin::new(&mut *stream).poll_write(&mut cx, buf) {
                    Poll::Ready(Ok(n)) => off += n,
                    Poll::Ready(Err(WriteError::Stopped(_) | WriteError::ClosedStream)) => {
                        slot.cancel();
                        return Ok((false, seq));
                    }
                    Poll::Ready(Err(e)) => return Err(e.into()),
                    Poll::Pending => {
                        let rem_len: usize = parts[part_idx][off..].len()
                            + parts[part_idx + 1..].iter().map(|s| s.len()).sum::<usize>();
                        let mut rem = Vec::with_capacity(rem_len);
                        rem.extend_from_slice(&parts[part_idx][off..]);
                        for tail in &parts[part_idx + 1..] {
                            rem.extend_from_slice(tail);
                        }
                        break rem;
                    }
                }
            }
        };
        let slot = Arc::clone(&self.slot);
        tokio::spawn(async move {
            let mut attempt = attempt;
            let mut offset = 0usize;
            let writing = poll_fn(|cx| {
                let mut guard = slot.lock().unwrap();
                if guard.seq != attempt.seq || guard.stream.is_none() {
                    return Poll::Ready(Ok::<_, anyhow::Error>(false));
                }
                let stream = guard.stream.as_mut().unwrap();
                loop {
                    let buf = &pending_tail[offset..];
                    if buf.is_empty() {
                        stream.finish()?;
                        guard.waiter = None;
                        attempt.finished = true;
                        return Poll::Ready(Ok(true));
                    }
                    match Pin::new(&mut *stream).poll_write(cx, buf) {
                        Poll::Ready(Ok(n)) => offset += n,
                        Poll::Ready(Err(WriteError::Stopped(_) | WriteError::ClosedStream)) => {
                            return Poll::Ready(Ok(false));
                        }
                        Poll::Ready(Err(e)) => return Poll::Ready(Err(e.into())),
                        Poll::Pending => {
                            guard.waiter = Some(cx.waker().clone());
                            return Poll::Pending;
                        }
                    }
                }
            });
            let _ = timeout(TRANSFER, writing).await;
        });
        Ok((true, floor))
    }

    pub(crate) async fn send(&self, p: &Packet) -> Result<bool> {
        ensure!(
            self.conn.side().is_server(),
            "only the server may send QUIC previews"
        );
        let mut attempt = {
            let mut slot = self.slot.lock().unwrap();
            slot.cancel();
            // Never queue a preview waiting for another MAX_STREAMS grant.
            let mut open = pin!(self.conn.open_uni());
            let Poll::Ready(result) = open.as_mut().poll(&mut Context::from_waker(Waker::noop()))
            else {
                return Ok(false);
            };
            let stream = result?;
            stream.set_priority(-1)?;
            slot.seq = slot
                .seq
                .checked_add(1)
                .ok_or(xb_protocol::Error::Sequence)?;
            slot.stamp = Some(p.stamp);
            slot.stream = Some(stream);
            Attempt {
                slot: Arc::clone(&self.slot),
                seq: slot.seq,
                finished: false,
            }
        };
        let seq = attempt.seq.to_le_bytes();
        let header = p.header()?;
        let mut parts = [seq.as_slice(), &header, &p.body].into_iter();
        let mut buf = parts.next().unwrap();
        let writing = poll_fn(|cx| {
            let mut slot = self.slot.lock().unwrap();
            if slot.seq != attempt.seq || slot.stream.is_none() {
                return Poll::Ready(Ok(false));
            }
            let stream = slot.stream.as_mut().unwrap();
            loop {
                if buf.is_empty() {
                    let Some(next) = parts.next() else {
                        stream.finish()?;
                        slot.waiter = None;
                        attempt.finished = true;
                        return Poll::Ready(Ok(true));
                    };
                    buf = next;
                    continue;
                }
                match Pin::new(&mut *stream).poll_write(cx, buf) {
                    Poll::Ready(Ok(n)) => buf = &buf[n..],
                    Poll::Ready(Err(WriteError::Stopped(_) | WriteError::ClosedStream)) => {
                        return Poll::Ready(Ok(false));
                    }
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e.into())),
                    Poll::Pending => {
                        slot.waiter = Some(cx.waker().clone());
                        return Poll::Pending;
                    }
                }
            }
        });
        timeout(TRANSFER, writing).await.unwrap_or(Ok(false))
    }
}

// Keep offsets in the Wire, not in the read future. Every await can be
// cancelled by High, Bulk, an input timer or the caller's own select.
struct Candidate {
    recv: RecvStream,
    deadline: Instant,
    cap: usize,
    header: [u8; 8 + HEADER],
    filled: usize,
    packet: Option<Packet>,
    body: usize,
}

impl Drop for Candidate {
    fn drop(&mut self) {
        let _ = self.recv.stop(OBSOLETE.into());
    }
}

impl Candidate {
    fn new(recv: RecvStream, cap: usize) -> Self {
        Self {
            recv,
            deadline: Instant::now() + TRANSFER,
            cap,
            header: [0; 8 + HEADER],
            filled: 0,
            packet: None,
            body: 0,
        }
    }

    async fn fill(&mut self, end: usize) -> Option<()> {
        while self.filled < end {
            self.filled += self
                .recv
                .read(&mut self.header[self.filled..end])
                .await
                .ok()??;
        }
        Some(())
    }

    fn sequence(&self) -> u64 {
        u64::from_le_bytes(self.header[..8].try_into().unwrap())
    }

    async fn read(&mut self, floor: u64) -> Option<Packet> {
        self.fill(8).await?;
        if self.sequence() <= floor {
            return None;
        }
        if self.packet.is_none() {
            self.fill(8 + MICRO_HEADER).await?;
            let p = if &self.header[8..10] == MICRO_MAGIC {
                Packet::from_micro_header(
                    self.header[8..8 + MICRO_HEADER].try_into().unwrap(),
                    self.cap,
                )
            } else {
                self.fill(8 + HEADER).await?;
                let h = self.header[8..].try_into().unwrap();
                if Packet::parse_header_fields(h).ok()?.0 != PREVIEW_FRAME_TAG {
                    return None;
                }
                Packet::from_header(h, self.cap)
            }
            .ok()?;
            if p.tag != PREVIEW_FRAME_TAG {
                return None;
            }
            self.packet = Some(p);
        }
        let p = self.packet.as_mut().unwrap();
        if p.body.len() > self.cap {
            return None;
        }
        while self.body < p.body.len() {
            self.body += self.recv.read(&mut p.body[self.body..]).await.ok()??;
        }
        // FIN is part of the record: no truncated, reset or trailing data.
        if self.recv.read(&mut [0]).await.ok()?.is_some() {
            return None;
        }
        self.packet.take()
    }
}

pub(super) struct Receiver {
    conn: Connection,
    last: u64,
    pending: Option<Candidate>,
}

impl Receiver {
    pub(super) fn new(conn: Connection) -> Self {
        Self {
            conn,
            last: 0,
            pending: None,
        }
    }

    pub(super) fn enabled(&self) -> bool {
        self.conn.side().is_client()
    }

    pub(super) fn discard_through(&mut self, floor: u64) {
        self.last = self.last.max(floor);
        if self
            .pending
            .as_ref()
            .is_some_and(|c| c.filled >= 8 && c.sequence() <= self.last)
        {
            self.pending = None;
        }
    }

    pub(super) async fn receive(&mut self, limit: usize) -> Result<Packet> {
        loop {
            let Some(c) = &mut self.pending else {
                self.pending = Some(Candidate::new(self.conn.accept_uni().await?, limit));
                continue;
            };
            c.cap = c.cap.min(limit);
            tokio::select! {
                biased;
                // Quinn exposes peer streams in increasing stream ID order.
                // Keep a single body even if a superseded RESET is delayed.
                stream = self.conn.accept_uni() => {
                    self.pending = Some(Candidate::new(stream?, limit));
                }
                result = timeout_at(c.deadline, c.read(self.last)) => {
                    let seq = c.sequence();
                    self.pending = None;
                    if let Ok(Some(packet)) = result {
                        self.last = seq;
                        return Ok(packet);
                    }
                }
            }
            tokio::task::yield_now().await;
        }
    }
}
