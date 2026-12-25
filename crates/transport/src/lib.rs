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
    HEADER, Packet,
    control::{Control, MAX_CONTROL, Requirements},
};

pub const HANDSHAKE: Duration = Duration::from_secs(10);
pub const TRANSFER: Duration = Duration::from_secs(30);
pub trait ByteStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> ByteStream for T {}

pub struct Wire {
    reader: ReadHalf<Box<dyn ByteStream>>,
    writer: Writer,
    child: Option<Child>,
    #[cfg(feature = "portable-ssh")]
    hops: Vec<portable::Connection>,
}

/// A single framed writing lane, independent of any pending read. The lock
/// covers a complete packet, including flush. Cancelling a write is fatal:
/// callers must discard the whole connection, never retry a partial packet.
#[derive(Clone)]
pub struct Writer(Arc<Mutex<WriteHalf<Box<dyn ByteStream>>>>);

impl Writer {
    pub async fn send(&self, p: &Packet) -> Result<()> {
        let head = p.header()?;
        timeout(TRANSFER, async {
            let mut stream = self.0.lock().await;
            stream.write_all(&head).await?;
            stream.write_all(&p.body).await?;
            stream.flush().await
        })
        .await??;
        Ok(())
    }
}

impl Wire {
    pub fn new(stream: impl ByteStream + 'static) -> Self {
        let stream: Box<dyn ByteStream> = Box::new(stream);
        let (reader, writer) = tokio::io::split(stream);
        Self {
            reader,
            writer: Writer(Arc::new(Mutex::new(writer))),
            child: None,
            #[cfg(feature = "portable-ssh")]
            hops: Vec::new(),
        }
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
            bail!("{reason}");
        }
        Ok(m)
    }
    pub async fn request(&mut self, m: Control) -> Result<Control> {
        self.control(m).await?;
        self.recv().await
    }
    pub async fn hello(&mut self) -> Result<()> {
        let local = Requirements::local();
        let response = timeout(HANDSHAKE, self.request(Control::Hello(local.clone()))).await??;
        match response {
            Control::Welcome(peer) if peer == local => Ok(()),
            Control::Welcome(peer) | Control::Incompatible(peer) => bail!(
                "X-Bridge version mismatch. Client {local}, server {peer}. Install both programs from the same release."
            ),
            _ => bail!("expected X-Bridge welcome"),
        }
    }
    pub async fn accept_hello(&mut self) -> Result<()> {
        let Control::Hello(peer) = timeout(HANDSHAKE, self.recv()).await?? else {
            bail!("expected X-Bridge hello")
        };
        let local = Requirements::local();
        if peer != local {
            self.control(Control::Incompatible(local)).await?;
            bail!("incompatible X-Bridge client");
        }
        self.control(Control::Welcome(local)).await
    }
    pub async fn finish(mut self) -> Result<()> {
        timeout(HANDSHAKE, async {
            self.writer.0.lock().await.shutdown().await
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
    async fn handshake_never_continues_with_different_requirements() -> Result<()> {
        let (mut left, mut right) = pair();
        tokio::try_join!(left.hello(), right.accept_hello())?;
        let local = Requirements::local();
        for peer in [
            Requirements {
                version: "0.1.0".into(),
                ..local.clone()
            },
            Requirements {
                features: local.features ^ 128,
                ..local.clone()
            },
            Requirements {
                max_body: local.max_body - 1,
                ..local.clone()
            },
        ] {
            let (mut left, mut right) = pair();
            let (reply, server) = tokio::join!(
                left.request(Control::Hello(peer.clone())),
                right.accept_hello()
            );
            assert!(server.is_err());
            assert_eq!(reply?, Control::Incompatible(local.clone()));
            for response in [
                Control::Incompatible(peer.clone()),
                Control::Welcome(peer.clone()),
            ] {
                let (mut left, mut right) = pair();
                let (client, server) = tokio::join!(left.hello(), async {
                    assert_eq!(right.recv().await?, Control::Hello(local.clone()));
                    right.control(response).await
                });
                server?;
                let message = client.unwrap_err().to_string();
                assert!(message.contains(&peer.to_string()));
                assert!(message.contains(&local.to_string()));
            }
        }
        Ok(())
    }
}
