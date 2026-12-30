//! Optional QUIC carrier for XBR2. The first client-initiated stream always
//! starts with the ordinary XBR2 handshake. Both peers must opt into lanes.
use super::{ByteStream, HANDSHAKE, WIRE_CHUNK_SIZE, endpoint::configure_tcp};
use anyhow::{Context, Result, ensure};
pub(super) use lanes::{MULTISTREAM, Rx, Tx};
use quinn::{
    Connection, Endpoint, RecvStream, SendStream, TransportConfig,
    crypto::rustls::{HandshakeData, QuicClientConfig, QuicServerConfig},
};
use std::{
    io,
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context as TaskContext, Poll, ready},
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream, lookup_host},
    time::timeout,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{self, pki_types::CertificateDer},
};

mod lanes;
mod preview;

const ALPN: &[u8] = b"xbr2";

#[cfg(any(windows, test))]
mod basic_udp;

fn client_endpoint(bind: SocketAddr) -> io::Result<Endpoint> {
    match Endpoint::client(bind) {
        // Some Windows socket providers (including Wine) lack the optional
        // control-message socket options used by quinn-udp. Retry only local
        // initialization, never handshake or certificate failures.
        #[cfg(windows)]
        Err(e) if e.kind() == io::ErrorKind::Unsupported || e.raw_os_error() == Some(10045) => {
            basic_udp::client(bind)
        }
        result => result,
    }
}

// Keep flow-control credit for High even when Bulk and all previews stall.
// A spent stream slot is returned only after a round trip. Give each
// outstanding frame one grant, even when older streams are being reset.
// The receiver still assembles a single overlay, and the server grants zero.
const PREVIEWS: u32 = xb_protocol::window::MAX_DEPTH as u32;
const STREAM_WINDOW: u32 = (WIRE_CHUNK_SIZE * 8) as u32;

fn transport(server: bool) -> Arc<TransportConfig> {
    let mut config = TransportConfig::default();
    config
        .max_concurrent_bidi_streams(if server { 2u32 } else { 0 }.into())
        .max_concurrent_uni_streams(if server { 0 } else { PREVIEWS }.into())
        .stream_receive_window(STREAM_WINDOW.into())
        .receive_window((STREAM_WINDOW * (2 + PREVIEWS)).into())
        .datagram_receive_buffer_size(None)
        .keep_alive_interval(Some(Duration::from_secs(10)))
        .send_window(u64::from(STREAM_WINDOW * (2 + PREVIEWS)));
    Arc::new(config)
}

/// UDP policy for a native listener. The default keeps TCP available on
/// machines where the matching UDP port is already in use or unavailable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum QuicMode {
    #[default]
    Auto,
    Required,
    Disabled,
}

impl From<bool> for QuicMode {
    fn from(enabled: bool) -> Self {
        if enabled {
            Self::Required
        } else {
            Self::Disabled
        }
    }
}

/// TCP is always available. The UDP socket uses the *bound* TCP
/// address, even for a request for an ephemeral port.
pub struct NativeListener {
    tcp: TcpListener,
    udp: Option<(Endpoint, Arc<rustls::ServerConfig>)>,
}

impl NativeListener {
    pub(crate) fn new(tcp: TcpListener, tls: &TlsAcceptor, quic: QuicMode) -> Result<Self> {
        let udp = if quic != QuicMode::Disabled {
            let addr = tcp.local_addr()?;
            let mut config = (**tls.config()).clone();
            config.alpn_protocols = vec![ALPN.to_vec()];
            config.max_early_data_size = 0;
            config.send_tls13_tickets = 0;
            let crypto = QuicServerConfig::try_from(config)?;
            let mut server = quinn::ServerConfig::with_crypto(Arc::new(crypto));
            server.transport_config(transport(true));
            server.migration(false);
            match Endpoint::server(server, addr) {
                Ok(ep) => Some((ep, tls.config().clone())),
                Err(e) if quic == QuicMode::Auto => {
                    eprintln!(
                        "warning: QUIC UDP unavailable at {addr}: {e}; TCP/TLS remains active"
                    );
                    None
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("bind QUIC UDP listener at {addr}"));
                }
            }
        } else {
            None
        };
        Ok(Self { tcp, udp })
    }

    pub fn quic_enabled(&self) -> bool {
        self.udp.is_some()
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.tcp.local_addr()
    }

    /// No handshake is started until the caller has acquired its usual
    /// admission permit and refreshed the device authorization index.
    pub async fn accept(&self) -> Result<(NativeIncoming, SocketAddr)> {
        let tcp = async {
            let (stream, addr) = self.tcp.accept().await?;
            Ok((stream.into(), addr))
        };
        let Some((endpoint, config)) = &self.udp else {
            return tcp.await;
        };
        tokio::select! {
            result = tcp => result,
            incoming = endpoint.accept() => {
                let incoming = incoming.context("QUIC listener closed")?;
                let addr = incoming.remote_address();
                Ok((NativeIncoming(Pending::Quic(Box::new(incoming), config.clone())), addr))
            }
        }
    }
}

enum Pending {
    Tcp(TcpStream),
    Quic(Box<quinn::Incoming>, Arc<rustls::ServerConfig>),
}

/// Preserve the native connection through certificate checks and routing.
/// Ordinary byte streams carry no QUIC state.
pub struct NativeStream {
    pub(super) io: Box<dyn ByteStream>,
    pub(super) conn: Option<Connection>,
}

impl<T: ByteStream + 'static> From<T> for NativeStream {
    fn from(io: T) -> Self {
        Self {
            io: Box::new(io),
            conn: None,
        }
    }
}

fn primary(conn: Connection, send: SendStream, recv: RecvStream) -> Result<NativeStream> {
    ensure!(send.id().index() == 0, "expected QUIC primary stream");
    send.set_priority(1)?;
    Ok(NativeStream {
        io: Box::new(stream(conn.clone(), send, recv)),
        conn: Some(conn),
    })
}

pub struct NativeIncoming(Pending);

impl From<TcpStream> for NativeIncoming {
    fn from(stream: TcpStream) -> Self {
        Self(Pending::Tcp(stream))
    }
}

impl NativeIncoming {
    pub(crate) async fn handshake(
        self,
        tls: &TlsAcceptor,
    ) -> Result<(NativeStream, Option<CertificateDer<'static>>)> {
        match self.0 {
            Pending::Tcp(stream) => {
                configure_tcp(&stream)?;
                let stream = timeout(HANDSHAKE, tls.accept(stream)).await??;
                let peer = stream
                    .get_ref()
                    .1
                    .peer_certificates()
                    .and_then(|chain| chain.first())
                    .cloned();
                Ok((stream.into(), peer))
            }
            Pending::Quic(incoming, config) => {
                // A listener must not authenticate against a different gate.
                ensure!(Arc::ptr_eq(tls.config(), &config), "wrong QUIC listener");
                timeout(HANDSHAKE, async {
                    let conn = (*incoming).await?;
                    let peer = peer_leaf(&conn)?;
                    let (send, recv) = conn.accept_bi().await?;
                    Ok((primary(conn, send, recv)?, peer))
                })
                .await
                .context("QUIC handshake timeout")?
            }
        }
    }
}

fn peer_leaf(conn: &Connection) -> Result<Option<CertificateDer<'static>>> {
    let data = conn
        .handshake_data()
        .and_then(|d| d.downcast::<HandshakeData>().ok())
        .context("missing QUIC handshake data")?;
    ensure!(data.protocol.as_deref() == Some(ALPN), "QUIC ALPN mismatch");
    let Some(peer) = conn.peer_identity() else {
        return Ok(None);
    };
    let chain = peer
        .downcast::<Vec<CertificateDer<'static>>>()
        .ok()
        .context("invalid QUIC certificate chain")?;
    Ok(Some(
        chain
            .into_iter()
            .next()
            .context("empty QUIC certificate chain")?,
    ))
}

// The probe only waits for a QUIC handshake response. Once TLS speaks,
// finish that handshake under the normal deadline, without trying TCP.
const AUTO_PROBE: Duration = Duration::from_millis(500);

pub(crate) async fn connect(
    host: &str,
    port: u16,
    mut tls: rustls::ClientConfig,
    auto: bool,
) -> Result<Option<(NativeStream, Vec<u8>)>> {
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.enable_early_data = false;
    let crypto = QuicClientConfig::try_from(tls)?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    config.transport_config(transport(false));
    let mut addresses: Vec<_> = lookup_host((host, port)).await?.collect();
    ensure!(!addresses.is_empty(), "no QUIC addresses");
    if auto {
        // Bound probing even on hosts with many addresses. Try the other
        // address family too (e.g. localhost may be IPv6-first).
        let first = addresses[0];
        let other = addresses
            .iter()
            .copied()
            .find(|a| a.is_ipv4() != first.is_ipv4());
        addresses.truncate(1);
        addresses.extend(other);
    }
    let deadline = tokio::time::Instant::now() + AUTO_PROBE;
    let mut addresses = addresses.into_iter();
    let conn = loop {
        let Some(remote) = addresses.next() else {
            return Ok(None);
        };
        let any = if remote.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        let ep = match client_endpoint(any.parse()?) {
            Ok(ep) => ep,
            Err(_) if auto || addresses.len() > 0 => continue,
            Err(e) => return Err(e.into()),
        };
        let mut connecting = ep.connect_with(config.clone(), remote, host)?;
        let wait = if auto {
            deadline.saturating_duration_since(tokio::time::Instant::now())
                / (1 + addresses.len() as u32)
        } else {
            Duration::from_secs(2)
        };
        if auto || addresses.len() > 0 {
            match timeout(wait, connecting.handshake_data()).await {
                Err(_) | Ok(Err(quinn::ConnectionError::TimedOut)) => continue,
                Ok(Err(e)) => return Err(e.into()),
                Ok(Ok(_)) => {}
            }
        }
        break connecting.await?;
    };
    let leaf = peer_leaf(&conn)?.context("missing QUIC server certificate")?;
    let (send, recv) = conn.open_bi().await?;
    Ok(Some((primary(conn, send, recv)?, leaf.to_vec())))
}

// An explicit Wire::finish must outlive the final packet even if the client
// runtime exits immediately afterwards. A server can also drop Wire right
// after a response, in which case finish draining off the accept path.
fn stream(conn: Connection, send: SendStream, recv: RecvStream) -> impl ByteStream {
    let stopped = send.stopped();
    let drain = Box::pin(async move {
        // The peer can close normally as soon as it has read the reply.
        let _ = stopped.await;
        drop(conn);
    });
    tokio::io::join(
        recv,
        Sender {
            send,
            drain: Some(drain),
        },
    )
}

struct Sender {
    send: SendStream,
    drain: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl tokio::io::AsyncWrite for Sender {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        tokio::io::AsyncWrite::poll_write(Pin::new(&mut self.send), cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.send).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        let _ = self.send.finish();
        if let Some(drain) = self.drain.as_mut() {
            ready!(drain.as_mut().poll(cx));
            self.drain = None;
        }
        Poll::Ready(Ok(()))
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        if let Some(drain) = self.drain.take()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let _ = self.send.finish();
            rt.spawn(async move {
                let _ = timeout(HANDSHAKE, drain).await;
            });
        }
    }
}

#[cfg(test)]
mod tests;
