use super::*;
use crate::{
    ClientEndpoint, ClientServerTrust, DynamicTlsGate, UntrustedServerCert, Wire,
    cert::{GeneratedIdentity, generate_client_identity, generate_server_identity},
};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};
use xb_protocol::{
    FRAME, MAX_BODY, Packet, Stamp,
    control::{Control, Requirements},
    window::Receipt,
};

struct Fixture {
    dir: PathBuf,
    server: GeneratedIdentity,
    client: GeneratedIdentity,
    paired: Arc<AtomicBool>,
    gate: DynamicTlsGate<&'static str>,
    listener: NativeListener,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Fixture {
    async fn new(optional: bool) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!(
            "xb-quic-{}",
            getrandom::u64().expect("test randomness")
        ));
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut fs::DirBuilder::new(), 0o700).create(&dir)?;
        #[cfg(not(unix))]
        fs::create_dir(&dir)?;
        let server = generate_server_identity(&["127.0.0.1".into()], 7)?;
        let client = generate_client_identity("laptop", 7)?;
        for (name, id) in [("server", &server), ("client", &client)] {
            fs::write(dir.join(format!("{name}.pem")), &id.cert_pem)?;
            fs::write(dir.join(format!("{name}.key")), &id.key_pem)?;
        }
        let paired = Arc::new(AtomicBool::new(true));
        let enabled = paired.clone();
        let der = client.cert_der.clone();
        let gate = DynamicTlsGate::new(
            None,
            &dir.join("server.pem"),
            &dir.join("server.key"),
            optional,
            move |leaf| (enabled.load(Ordering::Acquire) && leaf == der).then_some("laptop"),
        )?;
        let listener = gate.listen(TcpListener::bind("127.0.0.1:0").await?, true)?;
        Ok(Self {
            dir,
            server,
            client,
            paired,
            gate,
            listener,
        })
    }

    fn endpoint(&self, quic: bool, paired: bool) -> ClientEndpoint {
        let addr = self.listener.local_addr().unwrap().to_string();
        ClientEndpoint {
            tls: (!quic).then(|| addr.clone()),
            quic: quic.then_some(addr),
            server_fingerprint: Some(self.server.fingerprint.clone()),
            cert: paired.then(|| self.dir.join("client.pem")),
            key: paired.then(|| self.dir.join("client.key")),
            ..Default::default()
        }
    }

    async fn accept(&self, quic: bool, paired: bool) -> Result<Wire> {
        let (incoming, peer) = self.listener.accept().await?;
        assert!(peer.ip().is_loopback());
        assert_eq!(matches!(&incoming.0, Pending::Quic(..)), quic);
        let (stream, route) = self.gate.accept(incoming).await?;
        assert_eq!(
            route,
            paired.then(|| ("laptop", self.client.fingerprint.clone()))
        );
        let mut wire = Wire::new(stream);
        wire.accept_hello().await?;
        Ok(wire)
    }

    async fn pair(&self, quic: bool, paired: bool) -> Result<(Wire, Wire)> {
        let ep = self.endpoint(quic, paired);
        tokio::try_join!(ep.connect(), self.accept(quic, paired))
    }
}

#[tokio::test]
async fn same_port_tcp_and_quic_pin_tofu_and_password_prelogin() -> Result<()> {
    let f = Fixture::new(true).await?;
    let (_tcp, _server) = f.pair(false, true).await?;
    let (_quic, _server) = f.pair(true, true).await?;
    let url = format!("quic://{}", f.listener.local_addr()?);
    for trust in [
        ClientServerTrust::Tofu,
        ClientServerTrust::CaDer(f.server.cert_der.clone()),
    ] {
        let ((_, fp, der), _) = tokio::try_join!(
            ClientEndpoint::connect_tls_custom(&url, trust, None),
            f.accept(true, false)
        )?;
        assert_eq!(
            (fp, der),
            (f.server.fingerprint.clone(), f.server.cert_der.clone())
        );
    }
    for expected in [None, Some(f.client.fingerprint.clone())] {
        let trust = expected
            .clone()
            .map_or(ClientServerTrust::Prompt, ClientServerTrust::Fingerprint);
        let (client, server) = tokio::join!(
            ClientEndpoint::connect_tls_custom(&url, trust, None),
            f.accept(true, false)
        );
        assert!(server.is_err());
        let e = client.err().context("untrusted certificate accepted")?;
        let rejected = e
            .downcast_ref::<UntrustedServerCert>()
            .context("missing certificate prompt")?;
        assert_eq!(rejected.fingerprint, f.server.fingerprint);
        assert_eq!(rejected.mismatch_expected, expected);
        assert_eq!(rejected.endpoint, url);
    }
    Ok(())
}

#[tokio::test]
async fn required_client_identity_and_live_revocation() -> Result<()> {
    let f = Fixture::new(false).await?;
    let (_client, _server) = f.pair(true, true).await?;
    for paired in [false, true] {
        f.paired.store(false, Ordering::Release);
        let endpoint = f.endpoint(true, paired);
        let (client, server) = tokio::join!(endpoint.connect(), f.accept(true, false));
        assert!(client.is_err() && server.is_err());
    }
    f.paired.store(true, Ordering::Release);
    f.pair(true, true).await?;
    Ok(())
}

fn frame(bytes: usize) -> Packet {
    Packet {
        tag: FRAME,
        flags: 0,
        stamp: Stamp { epoch: 8, frame: 1 },
        body: vec![0x42; bytes],
    }
}

#[tokio::test]
async fn quic_high_preempts_bulk_and_cancel_poison_survives_stream_adapter() -> Result<()> {
    let f = Fixture::new(true).await?;
    let (mut client, server) = f.pair(true, false).await?;
    let wr = server.writer();
    let bulk = frame(WIRE_CHUNK_SIZE * 24);
    let high = Receipt::new(bulk.stamp, 7, true, false).encode()?;
    // On this current-thread runtime no QUIC driver runs between these
    // two initial polls. A whole frame exceeds the bounded send window.
    let mut sending = Box::pin(wr.send(&bulk));
    tokio::select! {biased; r=&mut sending=>panic!("unexpected send {r:?}"),_=std::future::ready(())=>{}}
    tokio::try_join!(sending, wr.send(&high), async {
        assert_eq!(client.read(MAX_BODY).await?, high);
        assert_eq!(client.read(MAX_BODY).await?, bulk);
        Ok(())
    })?;
    let other = server.writer();
    tokio::select! {biased; r=wr.send(&bulk)=>panic!("unexpected send {r:?}"),_=std::future::ready(())=>{}}
    assert!(other.send(&high).await.is_err());
    Ok(())
}

#[tokio::test]
async fn quic_negotiation_limits_both_directions_and_last_reply_drains() -> Result<()> {
    let f = Fixture::new(true).await?;
    let cap = 4 * 1024 * 1024;
    let server = async {
        let (incoming, _) = f.listener.accept().await?;
        let (stream, _) = f.gate.accept(incoming).await?;
        let mut wire = Wire::new(stream);
        let writer = wire.writer();
        let Control::Hello(_) = wire.recv().await? else {
            anyhow::bail!("expected Hello")
        };
        let req = Requirements {
            max_body: cap as u32,
            ..Requirements::local()
        };
        wire.apply_negotiated(Requirements::local().negotiate(&req).unwrap());
        wire.control(Control::Welcome(req)).await?;
        assert!(writer.send(&frame(cap + 1)).await.is_err());
        assert_eq!(wire.read(MAX_BODY).await?, frame(4096));
        writer.send(&frame(128 * 1024)).await?;
        Ok::<_, anyhow::Error>(())
    };
    let client = async {
        let mut wire = f.endpoint(true, false).connect().await?;
        assert_eq!(wire.negotiated().max_body as usize, cap);
        assert!(wire.send(&frame(cap + 1)).await.is_err());
        wire.send(&frame(4096)).await?;
        assert_eq!(wire.read(MAX_BODY).await?, frame(128 * 1024));
        wire.finish().await
    };
    tokio::try_join!(server, client)?;
    Ok(())
}

#[tokio::test]
async fn explicit_finish_waits_for_the_last_quic_write() -> Result<()> {
    let f = Fixture::new(false).await?;
    let (mut client, mut server) = f.pair(true, true).await?;
    let last = frame(96 * 1024);
    client.send(&last).await?;
    let mut closing = Box::pin(client.finish());
    // Without a turn of the runtime the peer cannot have acked the FIN.
    tokio::select! {
        biased;
        result = &mut closing => panic!("early shutdown {result:?}"),
        _ = std::future::ready(()) => {}
    }
    tokio::try_join!(closing, async {
        assert_eq!(server.read(MAX_BODY).await?, last);
        Ok(())
    })?;
    Ok(())
}

#[tokio::test]
async fn basic_udp_client_carries_authenticated_multichunk_quic() -> Result<()> {
    let f = Fixture::new(true).await?;
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from(f.server.cert_der.clone()))?;
    let mut tls = rustls::ClientConfig::builder_with_provider(crate::endpoint::provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let crypto = QuicClientConfig::try_from(tls)?;
    let config = quinn::ClientConfig::new(Arc::new(crypto));
    let socket = basic_udp::client("127.0.0.1:0".parse()?)?;
    let message = frame(11 * WIRE_CHUNK_SIZE);
    let client = async {
        let conn = socket
            .connect_with(config, f.listener.local_addr()?, "127.0.0.1")?
            .await?;
        assert_eq!(peer_leaf(&conn)?.unwrap().as_ref(), f.server.cert_der);
        let (tx, rx) = conn.open_bi().await?;
        let mut wire = Wire::new(stream(conn, tx, rx));
        wire.hello().await?;
        wire.send(&message).await?;
        assert_eq!(wire.read(MAX_BODY).await?, message);
        wire.finish().await
    };
    let server = async {
        let mut wire = f.accept(true, false).await?;
        assert_eq!(wire.read(MAX_BODY).await?, message);
        wire.send(&message).await
    };
    timeout(HANDSHAKE, async { tokio::try_join!(client, server) }).await??;
    Ok(())
}
