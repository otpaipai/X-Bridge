//! A bounded file stream on a separately authenticated connection. No
//! application path or clipboard content is included in a transport error.
use super::*;
use sha2::{Digest, Sha256};
use tokio::{fs::File, io::AsyncSeekExt, time::Instant};
use xb_protocol::{
    control::{Channel, FEAT_FILE_RESUME, Ticket},
    exchange::{CHUNK, FILE_LIMIT, FileMessage, check_chunk},
};

pub async fn bind(endpoint: &ClientEndpoint, ticket: &Ticket, channel: Channel) -> Result<Wire> {
    let mut wire = endpoint.connect().await?;
    let reply = wire.request(Control::Bind(ticket.clone(), channel)).await?;
    ensure!(
        reply == Control::Bound(ticket.epoch, channel),
        "incorrect session binding"
    );
    Ok(wire)
}

/// Reserve at most four milliseconds of payload per write. Carry the
/// deadline forward across late timer wakes, with a bounded allowance so
/// neither a slow disk nor a blocked socket builds a long burst of credit.
struct Pacer {
    rate: u64,
    next: Instant,
    chunk: usize,
}

impl Pacer {
    fn new(mbps: u16, now: Instant) -> Self {
        let rate = u64::from(mbps) * 125_000;
        let chunk = if rate == 0 {
            CHUNK
        } else {
            rate.div_ceil(250).min(CHUNK as u64) as usize
        };
        Self {
            rate,
            next: now,
            chunk,
        }
    }
    fn reserve(&mut self, now: Instant, bytes: usize) -> Option<Instant> {
        if self.rate == 0 {
            return None;
        }
        let credit = Duration::from_millis(12);
        let due = self.next.max(now.checked_sub(credit).unwrap_or(now));
        self.next = due + Duration::from_nanos((bytes as u64 * 1_000_000_000).div_ceil(self.rate));
        (due > now).then_some(due)
    }
}

/// A component safe for either filesystem, independent of connection epochs.
/// No temporary pathname is ever chosen by the other endpoint.
pub fn partial_name(key: &[u8]) -> String {
    use std::fmt::Write;
    let mut name = String::from(".xbridge-");
    for byte in &Sha256::digest(key)[..16] {
        write!(name, "{byte:02x}").unwrap();
    }
    name.push_str(".resume");
    name
}

// Bound a single verification step so slow disks need not finish an 8 GiB
// scan within the per-packet timeout. Neither side transmits cached bytes.
const VERIFY_STEP: u64 = 16 * 1024 * 1024;

#[derive(Default)]
pub struct Verified {
    pub offset: u64,
    pub hash: Sha256,
}

impl Verified {
    async fn advance(
        &mut self,
        file: &mut File,
        end: u64,
        buf: &mut [u8],
        mut copy: Option<&mut File>,
    ) -> Result<[u8; 32]> {
        while self.offset < end {
            let len = (end - self.offset).min(buf.len() as u64) as usize;
            file.read_exact(&mut buf[..len]).await?;
            if let Some(out) = copy.as_mut() {
                out.write_all(&buf[..len]).await?;
            }
            self.hash.update(&buf[..len]);
            self.offset += len as u64;
        }
        Ok(self.hash.clone().finalize().into())
    }
}

pub struct Stream<'a> {
    pub wire: &'a mut Wire,
    pub epoch: u64,
}
impl Stream<'_> {
    pub async fn send(&mut self, m: FileMessage) -> Result<()> {
        self.wire.send(&m.encode(self.epoch)?).await
    }
    pub async fn receive(&mut self) -> Result<FileMessage> {
        let msg = FileMessage::decode(self.wire.read(CHUNK).await?, self.epoch)?;
        match msg {
            FileMessage::Rejected => {
                bail!("remote file unavailable, already exists, or transfer refused")
            }
            FileMessage::Cancel => bail!("file transfer cancelled"),
            _ => Ok(msg),
        }
    }
    /// Only the first request on a bound channel is extended. A new gateway
    /// may translate it to an ordinary request for an older backend.
    pub async fn start_file(&mut self, msg: FileMessage, opening: bool) -> Result<(u64, bool)> {
        let supported = self.wire.negotiated().has(FEAT_FILE_RESUME);
        self.wire
            .send(&msg.encode_open(self.epoch, opening && supported)?)
            .await?;
        match self.receive().await? {
            FileMessage::ResumeReady(n) if supported => Ok((n, true)),
            FileMessage::Ready(n) => Ok((n, false)),
            _ => bail!("missing file header"),
        }
    }

    /// The sender proves that the source still has the proposed prefix. The
    /// receiver can only accept the exact checkpoint or request byte zero.
    pub async fn sender_prefix(&mut self, source: &mut File, size: u64) -> Result<Verified> {
        use FileMessage::*;
        let Offset(length) = self.receive().await? else {
            bail!("missing resume offset")
        };
        ensure!(
            length <= size && size <= FILE_LIMIT,
            "invalid resume offset"
        );
        let mut state = Verified::default();
        if length != 0 {
            let mut buf = vec![0; 256 * 1024];
            while state.offset < length {
                let end = (state.offset + VERIFY_STEP).min(length);
                let digest = state.advance(source, end, &mut buf, None).await?;
                self.send(Prefix(end, digest)).await?;
                match self.receive().await? {
                    Offset(0) => {
                        source.rewind().await?;
                        return Ok(Verified::default());
                    }
                    Offset(n) if n == end => (),
                    _ => bail!("invalid resume confirmation"),
                }
            }
        }
        Ok(state)
    }

    /// Set copy for a read-only checkpoint. Only the new file is ever
    /// modified in this mode, even if another application linked the old one.
    pub async fn receiver_prefix(
        &mut self,
        dest: &mut File,
        size: u64,
        mut copy: Option<&mut File>,
    ) -> Result<Verified> {
        use FileMessage::*;
        ensure!(size <= FILE_LIMIT, "file too large");
        let length = dest.metadata().await?.len();
        if length > size {
            copy.unwrap_or(dest).set_len(0).await?;
            self.send(Offset(0)).await?;
            return Ok(Verified::default());
        }
        self.send(Offset(length)).await?;
        let mut state = Verified::default();
        if length != 0 {
            let mut buf = vec![0; 256 * 1024];
            while state.offset < length {
                let end = (state.offset + VERIFY_STEP).min(length);
                let local = state
                    .advance(dest, end, &mut buf, copy.as_deref_mut())
                    .await?;
                let Prefix(pos, digest) = self.receive().await? else {
                    bail!("missing resume checksum")
                };
                ensure!(pos == end, "wrong resume checkpoint");
                if digest != local {
                    let dest = copy.unwrap_or(dest);
                    dest.rewind().await?;
                    dest.set_len(0).await?;
                    self.send(Offset(0)).await?;
                    return Ok(Verified::default());
                }
                self.send(Offset(end)).await?;
            }
        }
        Ok(state)
    }

    pub async fn transmit(
        &mut self,
        reader: &mut (impl AsyncRead + Unpin),
        size: u64,
        mbps: u16,
        progress: impl Fn(u64, u64),
    ) -> Result<()> {
        self.transmit_from(reader, size, 0, mbps, progress).await
    }
    pub async fn transmit_from(
        &mut self,
        reader: &mut (impl AsyncRead + Unpin),
        size: u64,
        mut offset: u64,
        mbps: u16,
        progress: impl Fn(u64, u64),
    ) -> Result<()> {
        ensure!(offset <= size && size <= FILE_LIMIT, "invalid file extent");
        if offset > 0 {
            progress(offset, size);
        }
        let mut pacer = Pacer::new(mbps, Instant::now());
        while offset < size {
            let len = (size - offset).min(pacer.chunk as u64) as usize;
            let mut bytes = vec![0; len];
            reader.read_exact(&mut bytes).await?;
            if mbps != 0
                && let Some(due) = pacer.reserve(Instant::now(), len)
            {
                tokio::time::sleep_until(due).await;
            }
            self.send(FileMessage::Data(offset, bytes)).await?;
            offset += len as u64;
            progress(offset, size);
        }
        ensure!(
            reader.read(&mut [0]).await? == 0,
            "file grew during transfer"
        );
        self.send(FileMessage::End(size)).await?;
        ensure!(
            self.receive().await? == FileMessage::Stored(size),
            "missing completion receipt"
        );
        Ok(())
    }

    /// Only the caller can commit the staged file and return Stored.
    pub async fn collect(
        &mut self,
        writer: &mut (impl AsyncWrite + Unpin),
        size: u64,
        progress: impl Fn(u64, u64),
    ) -> Result<()> {
        self.collect_from(writer, size, 0, progress).await
    }
    pub async fn collect_from(
        &mut self,
        writer: &mut (impl AsyncWrite + Unpin),
        size: u64,
        mut received: u64,
        progress: impl Fn(u64, u64),
    ) -> Result<()> {
        ensure!(
            received <= size && size <= FILE_LIMIT,
            "invalid file extent"
        );
        if received > 0 {
            progress(received, size);
        }
        while received < size {
            let FileMessage::Data(offset, bytes) = self.receive().await? else {
                bail!("unexpected file message");
            };
            received = check_chunk(size, received, offset, bytes.len())?;
            writer.write_all(&bytes).await?;
            progress(received, size);
        }
        ensure!(
            self.receive().await? == FileMessage::End(size),
            "missing end of file"
        );
        writer.flush().await?;
        Ok(())
    }
}

#[cfg(test)]
mod pacing {
    use super::*;

    #[test]
    fn unpaced_and_extreme_settings() {
        let start = Instant::now();
        let mut unpaced = Pacer::new(0, start);
        assert_eq!(unpaced.chunk, CHUNK);
        assert_eq!(unpaced.reserve(start, CHUNK), None);
        assert_eq!(unpaced.next, start);
        let mut fastest = Pacer::new(u16::MAX, start);
        assert_eq!(fastest.chunk, CHUNK);
        assert_eq!(fastest.reserve(start, 1), None);
        assert!(fastest.next > start);
        assert_eq!(Pacer::new(1, start).chunk, 500);
    }

    #[test]
    fn payload_rate_and_late_wake_credit() {
        let t = Instant::now() + Duration::from_secs(2);
        let mut pacer = Pacer::new(6, t);
        assert_eq!(pacer.chunk, 3000);
        for i in 0..250 {
            let due = pacer.reserve(t, pacer.chunk);
            assert_eq!(due, (i != 0).then_some(t + Duration::from_millis(i * 4)));
        }
        assert_eq!(pacer.next, t + Duration::from_secs(1));
        let wake = t + Duration::from_secs(10);
        for _ in 0..4 {
            assert_eq!(pacer.reserve(wake, 3000), None);
        }
        assert_eq!(
            pacer.reserve(wake, 750),
            Some(wake + Duration::from_millis(4))
        );
        assert_eq!(pacer.next, wake + Duration::from_millis(5));
    }
}
