//! A bounded file stream on a separately authenticated connection. No
//! application path or clipboard content is included in a transport error.
use super::*;
use tokio::time::Instant;
use xb_protocol::{
    control::{Channel, Ticket},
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
    pub async fn transmit(
        &mut self,
        reader: &mut (impl AsyncRead + Unpin),
        size: u64,
        mbps: u16,
        progress: impl Fn(u64, u64),
    ) -> Result<()> {
        ensure!(size <= FILE_LIMIT, "file too large");
        let mut pacer = Pacer::new(mbps, Instant::now());
        let mut offset = 0;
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
        ensure!(size <= FILE_LIMIT, "file too large");
        let mut received = 0;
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
