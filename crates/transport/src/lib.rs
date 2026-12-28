//! Framing shared by an authenticated TLS stream, Unix stream or SSH subsystem.
#![forbid(unsafe_code)]
pub mod cert;
mod endpoint;
#[cfg(feature = "portable-ssh")]
pub mod portable;
pub mod transfer;
pub use endpoint::{
    ClientEndpoint, ClientServerTrust, DynamicTlsGate, TlsGate, UntrustedServerCert,
};

use anyhow::{Result, bail, ensure};
use std::{sync::Arc, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::process::Child;
use tokio::sync::Mutex;
use tokio::time::{Instant, timeout, timeout_at};
use xb_protocol::{
    HEADER, MAX_BODY, Packet,
    control::{
        Control, Denial, FEAT_V07_INPUT_CLIP, MAX_CONTROL, NEGOTIATE, Negotiated, Requirements,
    },
    live::{INPUT, LegacyInput, POLL},
};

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
pub trait ByteStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> ByteStream for T {}

pub struct Wire {
    reader: ReadHalf<Box<dyn ByteStream>>,
    incoming: Incoming,
    writer: Writer,
    child: Option<Child>,
    negotiated: Option<Negotiated>,
    #[cfg(feature = "portable-ssh")]
    hops: Vec<portable::Connection>,
}

/// A gateway may switch directions, or a desktop may check a timer, while
/// only part of a packet is available. The bytes and their bounds belong
/// to the connection, not to the temporary future polled by select!.
#[derive(Default)]
struct Incoming {
    header: [u8; HEADER],
    packet: Option<Packet>,
    filled: usize,
    partial: Option<(Instant, usize)>,
    failed: bool,
}

impl Incoming {
    async fn read(
        &mut self,
        reader: &mut (impl AsyncRead + Unpin),
        limit: usize,
        allow_idle: bool,
    ) -> Result<Packet> {
        ensure!(!self.failed, "packet reader already failed");
        // A subscription may have no data for hours. Only the wait for
        // the first byte is exempt from the normal packet deadline.
        if allow_idle && self.partial.is_none() {
            let n = reader.read(&mut self.header).await?;
            if n == 0 {
                return Err(
                    std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "early eof").into(),
                );
            }
            self.filled = n;
            self.partial = Some((Instant::now() + TRANSFER, limit));
        }
        let (deadline, limit) = match &mut self.partial {
            Some((deadline, cap)) => {
                ensure!(Instant::now() < *deadline, "packet read timed out");
                *cap = limit.min(*cap);
                (*deadline, *cap)
            }
            None => (Instant::now() + TRANSFER, limit),
        };
        if let Some(pkt) = &self.packet {
            ensure!(pkt.body.len() <= limit, "partial packet exceeds read limit");
        }
        timeout_at(deadline, async {
            loop {
                let buf: &mut [u8] = match &mut self.packet {
                    Some(pkt) => &mut pkt.body,
                    None => &mut self.header,
                };
                if self.filled < buf.len() {
                    // AsyncReadExt::read is cancellation safe. Commit each
                    // successful read before the next possible suspension.
                    let n = reader.read(&mut buf[self.filled..]).await?;
                    if n == 0 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            if self.partial.is_some() {
                                "truncated packet"
                            } else {
                                "early eof"
                            },
                        )
                        .into());
                    }
                    self.filled += n;
                    self.partial = Some((deadline, limit));
                    if self.filled < buf.len() {
                        continue;
                    }
                }
                self.filled = 0;
                if let Some(pkt) = self.packet.take() {
                    self.partial = None;
                    return Ok(pkt);
                }
                self.packet = Some(Packet::from_header(&self.header, limit)?);
            }
        })
        .await?
    }
}

/// A single framed writing lane, independent of any pending read. The lock
/// covers a complete packet, including flush. Cancelling a write is fatal:
/// callers must discard the whole connection, never retry a partial packet.
#[derive(Clone)]
pub struct Writer(Arc<Mutex<Outbound>>);

struct Outbound {
    stream: WriteHalf<Box<dyn ByteStream>>,
    legacy_input: Option<LegacyInput>,
    interrupted: bool,
}

impl Writer {
    pub async fn send(&self, p: &Packet) -> Result<()> {
        timeout(TRANSFER, async {
            let mut lane = self.0.lock().await;
            ensure!(!lane.interrupted, "previous packet write interrupted");
            let translated;
            let p = if matches!(p.tag, POLL | INPUT)
                && let Some(legacy) = &mut lane.legacy_input
            {
                let Some(packet) = legacy.translate(p)? else {
                    return Ok(());
                };
                translated = packet;
                &translated
            } else {
                p
            };
            let header = p.header()?;
            // Cancellation releases the mutex, but cannot roll back bytes
            // already sent. All writer clones must reject later packets,
            // including best-effort Complete / Rejected on error paths.
            lane.interrupted = true;
            lane.stream.write_all(&header).await?;
            lane.stream.write_all(&p.body).await?;
            lane.stream.flush().await?;
            lane.interrupted = false;
            Ok(())
        })
        .await?
    }
}

impl Wire {
    pub fn new(stream: impl ByteStream + 'static) -> Self {
        let stream: Box<dyn ByteStream> = Box::new(stream);
        let (reader, writer) = tokio::io::split(stream);
        Self {
            reader,
            incoming: Incoming::default(),
            writer: Writer(Arc::new(Mutex::new(Outbound {
                stream: writer,
                legacy_input: None,
                interrupted: false,
            }))),
            child: None,
            negotiated: None,
            #[cfg(feature = "portable-ssh")]
            hops: Vec::new(),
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
    /// Cancellation preserves a partial packet. An error (including timeout)
    /// is fatal to the stream.
    pub async fn read(&mut self, limit: usize) -> Result<Packet> {
        self.read_packet(limit, false).await
    }
    /// For subscriptions and relays with their own idle policy. Once a
    /// packet starts it has exactly the same limits as a normal read.
    pub async fn read_stream(&mut self, limit: usize) -> Result<Packet> {
        self.read_packet(limit, true).await
    }
    async fn read_packet(&mut self, limit: usize, allow_idle: bool) -> Result<Packet> {
        let result = self
            .incoming
            .read(&mut self.reader, limit, allow_idle)
            .await;
        self.incoming.failed = result.is_err();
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
        if matches!(m, Control::Attached(_)) && !self.negotiated().has(FEAT_V07_INPUT_CLIP) {
            // Input serials belong to an attachment, not the transport. Even
            // two different desktops can both start at epoch 1 on one wire.
            self.writer.0.lock().await.legacy_input = Some(LegacyInput::default());
        }
        Ok(m)
    }
    pub async fn request(&mut self, m: Control) -> Result<Control> {
        self.control(m).await?;
        self.recv().await
    }
    pub async fn hello(&mut self) -> Result<()> {
        self.negotiate(Requirements::local(), false).await?;
        Ok(())
    }

    /// The original 0.6 and 0.7 responders require an exact Hello and close
    /// the stream on mismatch. Retry only those published contracts, on a
    /// fresh verified transport, before any X-Bridge application request.
    pub async fn connect_compatible<F: Future<Output = Result<Self>>>(
        mut open: impl FnMut() -> F,
    ) -> Result<Self> {
        let (wire, ()) = Self::connect_verified(|| {
            let connection = open();
            async move { Ok((connection.await?, ())) }
        })
        .await?;
        Ok(wire)
    }

    async fn connect_verified<T: PartialEq, F: Future<Output = Result<(Self, T)>>>(
        mut open: impl FnMut() -> F,
    ) -> Result<(Self, T)> {
        let (mut wire, identity) = open().await?;
        if let Some(legacy) = wire.negotiate(Requirements::local(), true).await? {
            drop(wire);
            let (mut fresh, verified) = open().await?;
            ensure!(
                identity == verified,
                "server identity changed during negotiation"
            );
            fresh.negotiate(legacy, false).await?;
            wire = fresh;
        }
        Ok((wire, identity))
    }

    async fn negotiate(
        &mut self,
        offer: Requirements,
        retry: bool,
    ) -> Result<Option<Requirements>> {
        const V06_LIMIT: u32 = 36 * 1024 * 1024;
        const V07_LIMIT: u32 = 72 * 1024 * 1024;
        let response = timeout(HANDSHAKE, self.request(Control::Hello(offer.clone()))).await??;
        let local = Requirements::local();
        match response {
            Control::Welcome(peer) => {
                let Some(neg) = local
                    .negotiate(&peer)
                    .filter(|_| offer == local || offer == peer)
                else {
                    return Err(anyhow::Error::new(ProtocolFailure::Incompatible {
                        local,
                        peer,
                    }));
                };
                if !neg.has(FEAT_V07_INPUT_CLIP) {
                    self.writer.0.lock().await.legacy_input = Some(LegacyInput::default());
                }
                self.negotiated = Some(neg);
                Ok(None)
            }
            Control::Incompatible(peer)
                if retry
                    && matches!(
                        (peer.version.as_str(), peer.features, peer.max_body),
                        ("0.6.0", 0x7fff, V06_LIMIT) | ("0.7.0", 0xffff, V07_LIMIT)
                    )
                    && local.negotiate(&peer).is_some() =>
            {
                Ok(Some(peer))
            }
            Control::Incompatible(peer) => Err(anyhow::Error::new(ProtocolFailure::Incompatible {
                local,
                peer,
            })),
            _ => bail!("expected X-Bridge welcome"),
        }
    }
    pub async fn accept_hello(&mut self) -> Result<()> {
        let Control::Hello(peer) = timeout(HANDSHAKE, self.recv()).await?? else {
            bail!("expected X-Bridge hello")
        };
        let local = Requirements::local();
        let Some(neg) = local.negotiate(&peer) else {
            self.control(Control::Incompatible(local.clone())).await?;
            return Err(anyhow::Error::new(ProtocolFailure::Incompatible {
                local,
                peer,
            }));
        };
        self.negotiated = Some(neg);
        let reply = if (local.features & peer.features) == peer.features
            && local.max_body >= peer.max_body
        {
            // Echo peer's requirements so strict 0.6.0/0.7.0 initiators continue to connect.
            Requirements {
                features: peer.features,
                max_body: peer.max_body,
                version: peer.version,
            }
        } else {
            Requirements {
                features: neg.features,
                max_body: neg.max_body,
                version: local.version,
            }
        };
        self.control(Control::Welcome(reply)).await
    }
    pub async fn finish(mut self) -> Result<()> {
        timeout(HANDSHAKE, async {
            let mut lane = self.writer.0.lock().await;
            ensure!(!lane.interrupted, "previous packet write interrupted");
            lane.interrupted = true;
            lane.stream.shutdown().await?;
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
        let ack = Receipt {
            stamp,
            serial: 1,
            applied: true,
            renew: true,
        }
        .encode()?;
        let idle = idle(stamp);
        for packet in [&ack, &idle] {
            let mut bytes = Vec::new();
            packet.write(&mut bytes)?;
            let (mut tx, rx) = tokio::io::duplex(256);
            let mut wire = Wire::new(rx);
            let mut deadline = None;
            for byte in &bytes[..bytes.len() - 1] {
                tx.write_all(&[*byte]).await?;
                interrupt_read(&mut wire, 16).await;
                let (current, _) = wire.incoming.partial.unwrap();
                assert_eq!(*deadline.get_or_insert(current), current);
                tokio::task::yield_now().await;
            }
            tx.write_all(&bytes[bytes.len() - 1..]).await?;
            tx.write_all(&bytes).await?;
            assert_eq!(wire.read(16).await?, *packet);
            assert!(wire.incoming.partial.is_none());
            assert_eq!(wire.read(16).await?, *packet);
        }
        Ok(())
    }

    #[tokio::test]
    async fn interrupted_packet_respects_both_limits_and_rejects_truncation() -> Result<()> {
        let mut data = Vec::new();
        Control::Hello(Requirements::local())
            .encode()?
            .write(&mut data)?;
        for (prefix, initial, resumed) in [(HEADER - 1, 1, MAX_BODY), (HEADER + 1, MAX_BODY, 1)] {
            let (mut tx, rx) = tokio::io::duplex(256);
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
            let (mut tx, rx) = tokio::io::duplex(256);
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
        let (mut tx, rx) = tokio::io::duplex(256);
        let mut wire = Wire::new(rx);
        tx.write_all(&data[..HEADER + 1]).await?;
        interrupt_read(&mut wire, MAX_BODY).await;
        drop(tx);
        let err = wire.read(MAX_BODY).await.unwrap_err();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        Ok(())
    }

    #[tokio::test]
    async fn interrupted_write_cannot_append_another_header() -> Result<()> {
        let packet = Control::Hello(Requirements::local()).encode()?;
        let mut bytes = Vec::new();
        packet.write(&mut bytes)?;
        for cut in [1, HEADER - 1, HEADER, HEADER + 1, bytes.len() - 1] {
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
        let held = writer.0.lock().await;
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

    #[tokio::test]
    async fn handshake_negotiates_v06_v07_v08_and_rejects_missing_baseline() -> Result<()> {
        use xb_protocol::control::{FEAT_DEVICE_MGMT, FEAT_V07_INPUT_CLIP};

        // 0.8.0 <-> 0.8.0
        let (mut left, mut right) = pair();
        tokio::try_join!(left.hello(), right.accept_hello())?;
        let local = Requirements::local();
        assert_eq!(left.negotiated().features, local.features);
        assert_eq!(right.negotiated().features, local.features);
        assert!(left.negotiated().has(FEAT_DEVICE_MGMT));

        // Legacy 0.6.0 and 0.7.0 initiators connecting to 0.8.0 server
        for legacy in [
            Requirements {
                features: 0x7fff,
                max_body: 36 * 1024 * 1024,
                version: "0.6.0".into(),
            },
            Requirements {
                features: 0xffff,
                max_body: 72 * 1024 * 1024,
                version: "0.7.0".into(),
            },
        ] {
            let (mut client, mut server) = pair();
            let (reply, srv) = tokio::join!(
                client.request(Control::Hello(legacy.clone())),
                server.accept_hello()
            );
            srv?;
            // Server echoes exact legacy requirements so strict `peer == local` clients succeed.
            assert_eq!(reply?, Control::Welcome(legacy.clone()));
            assert_eq!(server.negotiated().features, legacy.features);
            assert_eq!(server.negotiated().max_body, legacy.max_body);
            assert!(!server.negotiated().has(FEAT_DEVICE_MGMT));
        }

        // 0.8.0 initiator connecting to capability-negotiated 0.6.0 / 0.7.0 server
        for peer in [
            Requirements {
                features: 0x7fff,
                max_body: 36 * 1024 * 1024,
                version: "0.6.0".into(),
            },
            Requirements {
                features: 0xffff,
                max_body: 72 * 1024 * 1024,
                version: "0.7.0".into(),
            },
        ] {
            let (mut client, mut server) = pair();
            let (cli, srv) = tokio::join!(client.hello(), async {
                assert_eq!(server.recv().await?, Control::Hello(local.clone()));
                server.control(Control::Welcome(peer.clone())).await
            });
            srv?;
            cli?;
            assert_eq!(client.negotiated().features, peer.features);
            assert_eq!(client.negotiated().max_body, peer.max_body);
            assert_eq!(
                client.negotiated().has(FEAT_V07_INPUT_CLIP),
                peer.features >= 0xffff
            );
        }

        // Missing baseline feature bit or max_body < 4 MiB is rejected with typed Incompatible
        for bad_peer in [
            Requirements {
                features: local.features ^ 128,
                ..local.clone()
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
    async fn strict_responders_retry_once_on_a_fresh_verified_stream() -> Result<()> {
        let local = Requirements::local();
        for (version, features, mib) in [("0.6.0", 0x7fff, 36), ("0.7.0", 0xffff, 72)] {
            let legacy = Requirements {
                version: version.into(),
                features,
                max_body: mib * 1024 * 1024,
            };
            for second in [
                Control::Welcome(legacy.clone()),
                Control::Incompatible(legacy.clone()),
                Control::Welcome(local.clone()),
            ] {
                let (first, mut a) = pair();
                let (retry, mut b) = pair();
                let mut connections = [first, retry].into_iter();
                let (result, server) = tokio::join!(
                    Wire::connect_compatible(|| std::future::ready(Ok(connections
                        .next()
                        .unwrap()))),
                    async {
                        assert_eq!(a.recv().await?, Control::Hello(local.clone()));
                        a.control(Control::Incompatible(legacy.clone())).await?;
                        drop(a);
                        assert_eq!(b.recv().await?, Control::Hello(legacy.clone()));
                        b.control(second.clone()).await
                    }
                );
                server?;
                assert_eq!(connections.len(), 0);
                if second == Control::Welcome(legacy.clone()) {
                    assert_eq!(result?.negotiated(), local.negotiate(&legacy).unwrap());
                } else {
                    assert!(is_incompatible(&result.err().unwrap()));
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn v06_auto_lock_sync_preserves_polls_input_serials_and_geometry() -> Result<()> {
        use xb_protocol::{
            Size,
            live::{Input, InputStream, poll},
        };
        let (mut client, mut server) = pair();
        let writer = client.writer();
        let legacy = Requirements {
            version: "0.6.0".into(),
            features: 0x7fff,
            max_body: 36 * 1024 * 1024,
        };
        tokio::try_join!(client.hello(), async {
            assert_eq!(server.recv().await?, Control::Hello(Requirements::local()));
            server.control(Control::Welcome(legacy)).await
        })?;
        let stamp = Stamp { epoch: 3, frame: 7 };
        let sync = Input::SyncLocks {
            caps: true,
            num: false,
        };
        let motion = Input::Motion { x: 12, y: 19 };
        let key = Input::Key {
            code: 45,
            down: false,
        };
        let (mut tx, mut rx) = (InputStream::new(3), InputStream::new(3));
        let size = Size { w: 640, h: 480 };
        tokio::try_join!(
            async {
                client.send(&poll(stamp, &[sync])?).await?;
                writer.send(&tx.encode(&[sync])?).await?;
                writer.send(&tx.encode(&[sync, motion, key])?).await?;
                tx.resized()?;
                client.send(&tx.encode(&[sync, sync])?).await?;
                writer.send(&tx.encode(&[motion])?).await
            },
            async {
                assert_eq!(server.read(256).await?, poll(stamp, &[])?);
                assert_eq!(rx.decode(&server.read(256).await?, size)?, [motion, key]);
                rx.resized()?;
                assert_eq!(rx.decode(&server.read(256).await?, size)?, [motion]);
                Ok(())
            }
        )?;
        // A later attachment can have the same numeric epoch and a
        // freshly initialized input lane, including a cloned Writer.
        let attached = Control::Attached(xb_protocol::control::Info {
            id: xb_protocol::control::Id([7; 16]),
            name: "second".into(),
            size,
            epoch: 3,
            busy: true,
            live: true,
        });
        tokio::try_join!(
            async {
                assert_eq!(client.recv().await?, attached);
                writer.send(&InputStream::new(3).encode(&[motion])?).await
            },
            async {
                server.control(attached.clone()).await?;
                assert_eq!(
                    InputStream::new(3).decode(&server.read(256).await?, size)?,
                    [motion]
                );
                Ok(())
            }
        )?;
        Ok(())
    }

    #[tokio::test]
    async fn unrelated_failures_and_identity_changes_never_replay_hello() -> Result<()> {
        let legacy = Requirements {
            version: "0.6.0".into(),
            features: 0x7fff,
            max_body: 36 * 1024 * 1024,
        };
        for response in [
            Control::Incompatible(Requirements {
                version: "0.6.1".into(),
                ..legacy.clone()
            }),
            Control::Incompatible(Requirements {
                features: 0xffff,
                ..legacy.clone()
            }),
            Control::Incompatible(Requirements {
                max_body: 72 * 1024 * 1024,
                ..legacy.clone()
            }),
            Control::Welcome(Requirements {
                features: 0,
                ..legacy.clone()
            }),
            Control::Denied(Denial::Forbidden),
        ] {
            let (first, mut a) = pair();
            let mut only = Some(first);
            let (result, server) = tokio::join!(
                Wire::connect_compatible(|| std::future::ready(Ok(only.take().unwrap()))),
                async {
                    assert_eq!(a.recv().await?, Control::Hello(Requirements::local()));
                    a.control(response).await
                }
            );
            server?;
            assert!(result.is_err());
        }
        let (first, mut a) = pair();
        let (retry, mut b) = pair();
        let mut connections = [(first, 1), (retry, 2)].into_iter();
        let (result, server) = tokio::join!(
            Wire::connect_verified(|| std::future::ready(Ok(connections.next().unwrap()))),
            async {
                assert_eq!(a.recv().await?, Control::Hello(Requirements::local()));
                a.control(Control::Incompatible(legacy)).await
            }
        );
        server?;
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("identity changed")
        );
        assert!(b.recv().await.is_err());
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
