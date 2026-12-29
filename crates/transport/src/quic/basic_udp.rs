//! Client-only UDP fallback for socket providers without ancillary data.
//! Use a dedicated socket for one connection, one datagram at a time.
//! Quinn's default segment counts of one and may_fragment=true disable GSO
//! and path MTU probes. QUIC and the rustls configuration are unchanged.
use quinn::{
    AsyncUdpSocket, Endpoint, EndpointConfig, TokioRuntime, UdpPoller,
    udp::{RecvMeta, Transmit},
};
use std::{
    io::{self, IoSliceMut},
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
};
use tokio::{io::ReadBuf, net::UdpSocket};

pub(super) fn client(bind: SocketAddr) -> io::Result<Endpoint> {
    let socket = std::net::UdpSocket::bind(bind)?;
    socket.set_nonblocking(true)?;
    Endpoint::new_with_abstract_socket(
        EndpointConfig::default(),
        None,
        Arc::new(BasicUdp(Arc::new(UdpSocket::from_std(socket)?))),
        Arc::new(TokioRuntime),
    )
}

#[derive(Debug, Clone)]
struct BasicUdp(Arc<UdpSocket>);

impl UdpPoller for BasicUdp {
    fn poll_writable(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.0.poll_send_ready(cx)
    }
}

impl AsyncUdpSocket for BasicUdp {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin((*self).clone())
    }

    fn try_send(&self, tx: &Transmit<'_>) -> io::Result<()> {
        let n = self.0.try_send_to(tx.contents, tx.destination)?;
        if n != tx.contents.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        Ok(())
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let mut buf = ReadBuf::new(&mut bufs[0]);
        let addr = ready!(self.0.poll_recv_from(cx, &mut buf))?;
        let len = buf.filled().len();
        meta[0] = RecvMeta {
            addr,
            len,
            stride: len,
            ecn: None,
            dst_ip: None,
        };
        Poll::Ready(Ok(1))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }
}
