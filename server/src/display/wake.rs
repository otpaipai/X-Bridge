//! One private datagram pair per desktop. Hints never carry client state or own the slot.
use anyhow::{Result, ensure};
use rustix::net::{RecvFlags, SendAncillaryBuffer, SendAncillaryMessage, SendFlags, recv, sendmsg};
use std::{
    io::{ErrorKind, IoSlice},
    mem::MaybeUninit,
    os::{fd::AsFd, unix::net::UnixStream},
    sync::Arc,
};
use tokio::{
    io::Interest,
    net::{UnixDatagram, UnixStream as EventStream},
};

#[derive(Clone)]
pub struct Wake {
    damage: Arc<UnixDatagram>,
    events: Option<Arc<EventStream>>,
}

impl Wake {
    pub fn new(channel: &UnixStream) -> Result<Self> {
        let (receiver, sender) = UnixDatagram::pair()?;
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let fds = [sender.as_fd()];
        let mut control = SendAncillaryBuffer::new(&mut space);
        ensure!(
            control.push(SendAncillaryMessage::ScmRights(&fds)),
            "missing wake descriptor"
        );
        ensure!(
            sendmsg(
                channel,
                &[IoSlice::new(b"W")],
                &mut control,
                SendFlags::NOSIGNAL
            )? == 1,
            "failed to pass wake descriptor"
        );
        Ok(Self {
            damage: Arc::new(receiver),
            events: None,
        })
    }

    pub fn watch_events(&mut self, stream: &impl AsFd) -> Result<()> {
        let fd = stream.as_fd().try_clone_to_owned()?;
        // connect() uses a nonblocking UnixStream for this X connection.
        self.events = Some(Arc::new(EventStream::from_std(UnixStream::from(fd))?));
        Ok(())
    }

    pub async fn changed(&self) -> Result<()> {
        let Some(events) = &self.events else {
            return self.damaged().await;
        };
        tokio::select! {
            result = self.damaged() => result,
            result = event_pending(events) => result,
        }
    }

    async fn damaged(&self) -> Result<()> {
        let mut byte = [0];
        self.damage.recv(&mut byte).await?;
        // Drain stale hints together. The server can only arm again after
        // the next publication on the separate control channel.
        loop {
            match self.damage.try_recv(&mut byte) {
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }
}

// XFixes can change the pointer on a completely idle desktop. x11rb owns
// all reads. Peeking here lets Tokio clear stale readiness after x11rb has
// already read the event or the reply to a synchronous request.
async fn event_pending(events: &EventStream) -> Result<()> {
    let count = events
        .async_io(Interest::READABLE, || {
            let mut byte = [0u8];
            recv(events, &mut byte[..], RecvFlags::PEEK | RecvFlags::DONTWAIT)
                .map(|(count, _)| count)
                .map_err(Into::into)
        })
        .await?;
    ensure!(count > 0, "closed X11 connection");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        time::Duration,
    };
    use tokio::time::timeout;

    #[tokio::test]
    async fn idle_cursor_events_are_hints_only() -> Result<()> {
        let (mut client, mut server) = UnixStream::pair()?;
        client.set_nonblocking(true)?;
        let (damage, producer) = UnixDatagram::pair()?;
        let mut signal = Wake {
            damage: Arc::new(damage),
            events: None,
        };
        signal.watch_events(&client)?;
        let wait = || timeout(Duration::from_secs(1), signal.changed());
        for byte in [1, 2] {
            server.write_all(&[byte])?;
            wait().await??;
            let mut packet = [0];
            client.read_exact(&mut packet)?;
            assert_eq!(packet, [byte]);
            assert!(
                timeout(Duration::from_millis(10), signal.changed())
                    .await
                    .is_err()
            );
            producer.send(&[0]).await?;
            wait().await??;
        }
        drop(server);
        assert!(wait().await?.is_err());
        Ok(())
    }
}
