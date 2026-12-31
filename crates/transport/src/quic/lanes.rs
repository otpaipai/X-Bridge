//! Negotiated only on the external QUIC hop. High and Bulk keep ordinary
//! chunk framing. Each *packet* starts with a LE u64 count of prerequisite
//! packets on the other stream. Bulk adds a LE u64 obsolete-preview floor.
//! Only completed writes count: an in-progress file or frame cannot hold up
//! independent input. Fences preserve e.g. Bound -> Frame -> Idle even when
//! the streams arrive in the opposite order.
use super::{preview, stream};
use crate::{ByteStream, Incoming, Lane, ReadPolicy};
use anyhow::{Result, ensure};
use quinn::Connection;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf},
    sync::Mutex,
    time::{Instant, timeout_at},
};
use xb_protocol::{
    APPLIED, FRAME, FRAME_SLICE, INVALIDATE, MAX_BODY, Packet, Stamp,
    live::{ASSIST, CURSOR, INPUT, POLL},
    window::{RECEIPT, Receipt},
};

pub(crate) const MULTISTREAM: u32 = 1 << 31;
const _: () = assert!(MULTISTREAM & xb_protocol::control::NEGOTIATE == 0);
const BULK_MAGIC: &[u8; 4] = b"XBL3";
type Reader = ReadHalf<Box<dyn ByteStream>>;
type Writer = WriteHalf<Box<dyn ByteStream>>;

#[derive(Default)]
struct Sent {
    high: u64,
    bulk: u64,
    frame: Option<(Stamp, u64)>,
    retired_preview: Option<Stamp>,
}

pub(crate) struct Tx {
    pub(crate) bulk: Mutex<Writer>,
    pub(crate) preview: preview::Sender,
    sent: Arc<StdMutex<Sent>>,
}

impl Tx {
    pub(crate) async fn write_fence(
        &self,
        out: &mut Writer,
        lane: Lane,
        p: &Packet,
        floor: u64,
    ) -> Result<()> {
        let dependency = {
            let sent = self.sent.lock().unwrap();
            match (lane, p.tag) {
                (Lane::Bulk, _) => sent.high,
                (Lane::High, INPUT | POLL | APPLIED | INVALIDATE | RECEIPT) => 0,
                // Side messages refer to the *previous* image. Only that
                // exact stamp has to be delivered first, never a file.
                (Lane::High, CURSOR | ASSIST) => sent
                    .frame
                    .filter(|(stamp, _)| *stamp == p.stamp)
                    .map_or(0, |(_, n)| n),
                (Lane::High, _) => sent.bulk,
            }
        };
        out.write_all(&dependency.to_le_bytes()).await?;
        if lane == Lane::Bulk {
            out.write_all(&floor.to_le_bytes()).await?;
        }
        Ok(())
    }

    pub(crate) fn commit(&self, lane: Lane, p: &Packet) -> Result<()> {
        let mut sent = self.sent.lock().unwrap();
        let count = match lane {
            Lane::High => &mut sent.high,
            Lane::Bulk => &mut sent.bulk,
        };
        *count = count.checked_add(1).ok_or(xb_protocol::Error::Sequence)?;
        if matches!(p.tag, FRAME | FRAME_SLICE) {
            sent.frame = Some((p.stamp, sent.bulk));
        } else if p.tag == RECEIPT && Receipt::parse(p).is_ok_and(|ack| !ack.renew) {
            // A drained marker can leave its preview buffered in Quinn even
            // after the sender resets the stream. Retire only through this
            // receipt, never a newer preview from a still outstanding credit.
            sent.retired_preview = Some(p.stamp);
        } else if p.tag == APPLIED {
            // A new single-frame baseline has its own reliable sequence
            // fence. Do not carry a previous attachment's stamp across it.
            sent.retired_preview = None;
        }
        Ok(())
    }
}

/// Keep partial fences and parser state across select cancellation. Leave a
/// dependent packet in Quinn until its prerequisite is delivered: a caller
/// waiting for a small Bound must not read ahead into a multi-MiB Frame.
/// FIN on one lane is not EOF on the other.
struct Fence {
    header: [u8; 16],
    filled: usize,
    deadline: Option<Instant>,
    cap: usize,
    delivered: u64,
    fin: bool,
}

impl Default for Fence {
    fn default() -> Self {
        Self {
            header: [0; 16],
            filled: 0,
            deadline: None,
            cap: MAX_BODY,
            delivered: 0,
            fin: false,
        }
    }
}

impl Fence {
    fn needs(&self) -> u64 {
        u64::from_le_bytes(self.header[..8].try_into().unwrap())
    }

    fn preview_floor(&self) -> u64 {
        u64::from_le_bytes(self.header[8..].try_into().unwrap())
    }

    fn waiting(&self, len: usize, other: u64) -> bool {
        self.filled == len && self.needs() > other
    }

    async fn receive(
        &mut self,
        reader: &mut Reader,
        parser: &mut Incoming,
        limit: usize,
        other: u64,
        policy: ReadPolicy<'_>,
    ) -> Result<Option<Packet>> {
        let len = if parser.dedicated == Some(Lane::High) {
            8
        } else {
            16
        };
        while self.filled < len {
            let read = reader.read(&mut self.header[self.filled..len]);
            let n = if self.filled == 0 && policy.allow_idle {
                read.await?
            } else {
                let deadline = self
                    .deadline
                    .unwrap_or_else(|| Instant::now() + policy.idle_timeout);
                ensure!(Instant::now() < deadline, "QUIC fence timed out");
                timeout_at(deadline, read).await??
            };
            if n == 0 {
                ensure!(self.filled == 0, "truncated QUIC fence");
                self.fin = true;
                return Ok(None);
            }
            self.filled += n;
            self.deadline
                .get_or_insert_with(|| Instant::now() + policy.idle_timeout);
        }
        if self.needs() > other {
            return Ok(None);
        }
        self.cap = self.cap.min(limit);
        let strict_policy = ReadPolicy {
            allow_idle: false,
            ..policy
        };
        let packet = parser
            .read_with_deadlines(reader, self.cap, strict_policy)
            .await?;
        ensure!(
            matches!(packet.tag, FRAME | FRAME_SLICE) || self.preview_floor() == 0,
            "unexpected preview fence"
        );
        self.delivered = self
            .delivered
            .checked_add(1)
            .ok_or(xb_protocol::Error::Sequence)?;
        self.cap = MAX_BODY;
        self.deadline = None;
        self.filled = 0;
        Ok(Some(packet))
    }
}

pub(crate) struct Rx {
    high: Fence,
    bulk: Fence,
    reader: Reader,
    incoming: Incoming,
    preview: preview::Receiver,
    sent: Arc<StdMutex<Sent>>,
}

impl Rx {
    pub(crate) async fn open(conn: Connection) -> Result<(Tx, Self)> {
        // open_bi is lazy: the client must write before the server can
        // accept it, even for a download-only desktop. Index 1 is ID 4.
        let (send, recv) = if conn.side().is_client() {
            let (mut send, recv) = conn.open_bi().await?;
            send.write_all(BULK_MAGIC).await?;
            (send, recv)
        } else {
            let (send, mut recv) = conn.accept_bi().await?;
            let mut magic = [0; 4];
            recv.read_exact(&mut magic).await?;
            ensure!(&magic == BULK_MAGIC, "invalid QUIC Bulk stream");
            (send, recv)
        };
        ensure!(send.id().index() == 1, "unexpected QUIC Bulk stream");
        let stream: Box<dyn ByteStream> = Box::new(stream(conn.clone(), send, recv));
        let (reader, writer) = tokio::io::split(stream);
        let tx = Tx {
            bulk: Mutex::new(writer),
            sent: Arc::default(),
            preview: preview::Sender::new(conn.clone()),
        };
        let rx = Self {
            high: Fence::default(),
            bulk: Fence::default(),
            reader,
            incoming: Incoming {
                dedicated: Some(Lane::Bulk),
                ..Default::default()
            },
            preview: preview::Receiver::new(conn),
            sent: tx.sent.clone(),
        };
        Ok((tx, rx))
    }

    pub(crate) async fn read(
        &mut self,
        reader: &mut Reader,
        incoming: &mut Incoming,
        limit: usize,
        policy: ReadPolicy<'_>,
    ) -> Result<Packet> {
        let limit = limit.min(incoming.max_body).min(MAX_BODY);
        self.incoming.max_body = incoming.max_body;
        loop {
            let (high_done, bulk_done) = (self.high.delivered, self.bulk.delivered);
            let high_wait = self.high.waiting(8, bulk_done);
            let bulk_wait = self.bulk.waiting(16, high_done);
            let high = !self.high.fin && !high_wait;
            let bulk = !self.bulk.fin && !bulk_wait;
            if self.high.fin && self.bulk.fin {
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
            }
            ensure!(high || bulk, "unsatisfiable QUIC packet dependencies");
            let lane_policy = ReadPolicy {
                allow_idle: policy.allow_idle && !high_wait && !bulk_wait,
                ..policy
            };
            tokio::select! {
                biased;
                r = self.high.receive(reader, incoming, limit, bulk_done, lane_policy), if high => {
                    if let Some(p) = r? { return Ok(p); }
                }
                r = self.bulk.receive(&mut self.reader, &mut self.incoming, limit, high_done, lane_policy), if bulk => {
                    if let Some(p) = r? {
                        self.preview.discard_through(self.bulk.preview_floor());
                        return Ok(p);
                    }
                }
                p = self.preview.receive(limit), if self.preview.enabled() => {
                    let p = p?;
                    let retired = self.sent.lock().unwrap().retired_preview;
                    if !retired.is_some_and(|s| s.epoch == p.stamp.epoch && p.stamp.frame <= s.frame) {
                        return Ok(p);
                    }
                }
            }
        }
    }
}
