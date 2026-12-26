//! One private datagram pair per desktop. A single reader task broadcasts
//! coalesced wake hints over a `watch` channel so every co-viewer receives
//! wake signals without stealing datagrams from peers. Hints never carry
//! client state or own the slot.
use anyhow::{Result, bail, ensure};
use rustix::net::{RecvFlags, SendAncillaryBuffer, SendAncillaryMessage, SendFlags, recv, sendmsg};
use std::{
    io::{ErrorKind, IoSlice},
    mem::MaybeUninit,
    os::{fd::AsFd, unix::net::UnixStream},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::{
    io::Interest,
    net::{UnixDatagram, UnixStream as EventStream},
    sync::watch,
};

pub struct Wake {
    damage: watch::Receiver<u64>,
    seen: AtomicU64,
    events: Option<Arc<EventStream>>,
}

impl Clone for Wake {
    fn clone(&self) -> Self {
        let current = *self.damage.borrow();
        Self {
            damage: self.damage.clone(),
            seen: AtomicU64::new(current),
            events: self.events.clone(),
        }
    }
}

fn spawn_damage_reader(damage: UnixDatagram) -> watch::Receiver<u64> {
    let (tx, rx) = watch::channel(0u64);
    let mut seq = 0u64;
    tokio::spawn(async move {
        let mut byte = [0u8; 64];
        loop {
            tokio::select! {
                biased;
                _ = tx.closed() => break,
                res = damage.recv(&mut byte) => {
                    if res.is_err() {
                        break;
                    }
                    // Drain stale hints together. The server can only arm again after
                    // the next publication on the separate control channel.
                    loop {
                        match damage.try_recv(&mut byte) {
                            Ok(_) => {}
                            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                            Err(_) => return,
                        }
                    }
                    seq = seq.wrapping_add(1);
                    if tx.send(seq).is_err() {
                        break;
                    }
                }
            }
        }
    });
    rx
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
            damage: spawn_damage_reader(receiver),
            seen: AtomicU64::new(0),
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
        let mut rx = self.damage.clone();
        let seen = self.seen.load(Ordering::Acquire);
        loop {
            let cur = *rx.borrow_and_update();
            if cur != seen {
                self.seen.store(cur, Ordering::Release);
                return Ok(());
            }
            if rx.changed().await.is_err() {
                bail!("closed wake channel");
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
            damage: spawn_damage_reader(damage),
            seen: AtomicU64::new(0),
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

    #[tokio::test]
    async fn multi_viewer_broadcast_delivers_damage_to_all_clones() -> Result<()> {
        let (damage, producer) = UnixDatagram::pair()?;
        let root = Wake {
            damage: spawn_damage_reader(damage),
            seen: AtomicU64::new(0),
            events: None,
        };
        let v1 = root.clone();
        let v2 = root.clone();
        let v3 = root.clone();

        let t1 = tokio::spawn(async move { timeout(Duration::from_secs(1), v1.changed()).await });
        let t2 = tokio::spawn(async move { timeout(Duration::from_secs(1), v2.changed()).await });
        let t3 = tokio::spawn(async move { timeout(Duration::from_secs(1), v3.changed()).await });
        tokio::task::yield_now().await;

        // A single datagram must wake all three co-viewers.
        producer.send(&[1]).await?;
        assert!(t1.await?.is_ok_and(|r| r.is_ok()));
        assert!(t2.await?.is_ok_and(|r| r.is_ok()));
        assert!(t3.await?.is_ok_and(|r| r.is_ok()));

        // A burst sent before calling changed() is still observed once without spinning.
        let v4 = root.clone();
        producer.send(&[2]).await?;
        producer.send(&[3]).await?;
        tokio::time::sleep(Duration::from_millis(10)).await;
        timeout(Duration::from_secs(1), v4.changed()).await??;
        assert!(
            timeout(Duration::from_millis(15), v4.changed())
                .await
                .is_err()
        );
        Ok(())
    }
}
