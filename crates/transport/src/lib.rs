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
use tokio::time::timeout;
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
    writer: Writer,
    child: Option<Child>,
    negotiated: Option<Negotiated>,
    #[cfg(feature = "portable-ssh")]
    hops: Vec<portable::Connection>,
}

/// A single framed writing lane, independent of any pending read. The lock
/// covers a complete packet, including flush. Cancelling a write is fatal:
/// callers must discard the whole connection, never retry a partial packet.
#[derive(Clone)]
pub struct Writer(Arc<Mutex<Outbound>>);

struct Outbound {
    stream: WriteHalf<Box<dyn ByteStream>>,
    legacy_input: Option<LegacyInput>,
}

impl Writer {
    pub async fn send(&self, p: &Packet) -> Result<()> {
        timeout(TRANSFER, async {
            let mut lane = self.0.lock().await;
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
            lane.stream.write_all(&p.header()?).await?;
            lane.stream.write_all(&p.body).await?;
            lane.stream.flush().await?;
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
            writer: Writer(Arc::new(Mutex::new(Outbound {
                stream: writer,
                legacy_input: None,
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
    /// A timeout or a partial message is fatal to this stream.
    pub async fn read(&mut self, limit: usize) -> Result<Packet> {
        timeout(TRANSFER, async {
            let mut head = [0; HEADER];
            self.reader.read_exact(&mut head).await?;
            let mut packet = Packet::from_header(&head, limit)?;
            self.reader.read_exact(&mut packet.body).await?;
            Ok(packet)
        })
        .await?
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
            self.writer.0.lock().await.stream.shutdown().await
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
