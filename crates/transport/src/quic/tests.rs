use super::*;
use crate::{
    ClientEndpoint, ClientServerTrust, DynamicTlsGate, PREVIEW_FRAME_TAG, UntrustedServerCert,
    Wire,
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
        let (client, server) = tokio::try_join!(ep.connect(), self.accept(quic, paired))?;
        for wire in [&client, &server] {
            assert_eq!(wire.lanes.is_some(), quic);
            assert_eq!(wire.negotiated().features, xb_protocol::control::NEGOTIATE);
        }
        Ok((client, server))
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
        assert!(!writer.send_ephemeral_preview(&preview(19)).await?);
        assert_eq!(wire.read(MAX_BODY).await?, frame(4096));
        writer.send(&frame(128 * 1024)).await?;
        Ok::<_, anyhow::Error>(())
    };
    let client = async {
        let mut wire = f.endpoint(true, false).connect().await?;
        assert!(
            wire.lanes.is_none(),
            "legacy Welcome must retain one stream"
        );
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

fn connection(w: &Wire) -> Connection {
    w.writer.0.lanes.get().unwrap().preview.connection().clone()
}

fn preview(bytes: usize) -> Packet {
    Packet {
        tag: PREVIEW_FRAME_TAG,
        ..frame(bytes)
    }
}

#[tokio::test]
async fn backpressured_bulk_can_remain_unpolled_until_high_arrives() -> Result<()> {
    let f = Fixture::new(true).await?;
    let (mut client, mut server) = f.pair(true, false).await?;
    let (down, up) = (server.writer(), client.writer());
    for (sender, receiver) in [(down, &mut client), (up, &mut server)] {
        let bulk = frame(STREAM_WINDOW as usize * 3);
        let mut blocked = Box::pin(sender.send(&bulk));
        tokio::select! {
            biased;
            r = &mut blocked => panic!("Bulk did not reach backpressure {r:?}"),
            _ = std::future::ready(()) => {}
        }
        // Deliberately do not poll the pending write. With a shared stream
        // even the next 12-byte packet cannot pass this unfinished chunk.
        timeout(HANDSHAKE, async {
            for tag in [
                xb_protocol::live::INPUT,
                xb_protocol::live::CURSOR,
                xb_protocol::window::RECEIPT,
            ] {
                let p = Packet { tag, ..frame(12) };
                sender.send(&p).await?;
                assert_eq!(receiver.read(MAX_BODY).await?, p);
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        tokio::try_join!(blocked, async {
            assert_eq!(receiver.read(MAX_BODY).await?, bulk);
            Ok(())
        })?;
    }
    Ok(())
}

#[tokio::test]
async fn cross_stream_fences_preserve_cursor_frame_idle_order() -> Result<()> {
    let f = Fixture::new(true).await?;
    let (mut client, server) = f.pair(true, false).await?;
    let wr = server.writer();
    let a = frame(WIRE_CHUNK_SIZE * 3);
    let b = Packet {
        stamp: Stamp { epoch: 8, frame: 2 },
        ..frame(65)
    };
    let messages = [
        Packet {
            tag: xb_protocol::live::ASSIST,
            ..frame(10)
        },
        a.clone(),
        Packet {
            tag: xb_protocol::live::CURSOR,
            ..frame(10)
        },
        xb_protocol::live::idle(a.stamp),
        b.clone(),
        xb_protocol::live::idle(b.stamp),
    ];
    for p in &messages {
        wr.send(p).await?;
    }
    for p in messages {
        assert_eq!(client.read_stream(MAX_BODY).await?, p);
    }
    Ok(())
}

#[tokio::test]
async fn newer_preview_and_reliable_frame_reset_inflight_streams() -> Result<()> {
    let f = Fixture::new(true).await?;
    let (mut client, server) = f.pair(true, false).await?;
    let wr = server.writer();
    let incoming = connection(&client);
    let big = preview(STREAM_WINDOW as usize * 2);
    let new = preview(41);
    let reliable = frame(91);
    for replacement in [&new, &reliable] {
        let mut old = Box::pin(wr.send_ephemeral_preview(&big));
        tokio::select! {
            biased;
            r = &mut old => panic!("expected flow-control stall {r:?}"),
            _ = std::future::ready(()) => {}
        }
        let mut stream = timeout(HANDSHAKE, incoming.accept_uni()).await??;
        wr.send(replacement).await?;
        // Verify the peer sees the application reset before polling the
        // cancelled sender. Merely dropping the sender would send FIN.
        assert_eq!(
            timeout(HANDSHAKE, stream.received_reset()).await??,
            Some(1u32.into())
        );
        assert!(!old.await?);
        assert_eq!(
            timeout(HANDSHAKE, client.read(MAX_BODY)).await??,
            *replacement
        );
    }
    // Also reset a finished but not yet acknowledged record.
    assert!(wr.send_ephemeral_preview(&preview(89)).await?);
    assert!(wr.send_ephemeral_preview(&new).await?);
    assert_eq!(client.read(MAX_BODY).await?, new);
    wr.send(&reliable).await?;
    assert_eq!(client.read(MAX_BODY).await?, reliable);
    Ok(())
}

#[tokio::test]
async fn cancelled_preview_does_not_poison_and_uni_credit_is_one_way() -> Result<()> {
    let f = Fixture::new(true).await?;
    let (mut client, server) = f.pair(true, false).await?;
    let conn = connection(&client);
    let wr = server.writer();
    let big = preview(STREAM_WINDOW as usize * 2);
    assert!(client.writer().send_ephemeral_preview(&big).await.is_err());
    tokio::select! {
        biased;
        r = conn.open_uni() => panic!("unexpected client uni credit {r:?}"),
        _ = std::future::ready(()) => {}
    }
    tokio::select! {
        biased;
        r = wr.send_ephemeral_preview(&big) => panic!("expected blocked preview {r:?}"),
        _ = std::future::ready(()) => {}
    }
    let mut cancelled = timeout(HANDSHAKE, conn.accept_uni()).await??;
    assert_eq!(
        timeout(HANDSHAKE, cancelled.received_reset()).await??,
        Some(1u32.into())
    );
    let msg = frame(1024);
    wr.send(&msg).await?;
    assert_eq!(client.read(MAX_BODY).await?, msg);
    // Quinn can batch replacement grants after a reset. Check the exact
    // initial stream budget on a fresh connection, not a partially spent one.
    let (mut client, server) = f.pair(true, false).await?;
    let wr = server.writer();
    let mut held = Vec::new();
    for _ in 0..PREVIEWS {
        held.push(timeout(HANDSHAKE, connection(&server).open_uni()).await??);
    }
    assert!(!wr.send_ephemeral_preview(&preview(12)).await?);
    wr.send(&msg).await?;
    assert_eq!(client.read(MAX_BODY).await?, msg);
    Ok(())
}

#[tokio::test]
async fn quic_preview_reassembly_drops_bad_records_without_losing_reliable_state() -> Result<()> {
    let f = Fixture::new(true).await?;
    let (mut client, server) = f.pair(true, false).await?;
    let wr = server.writer();
    let conn = connection(&server);
    let initial = preview(24);
    assert!(wr.send_ephemeral_preview(&initial).await?);
    assert_eq!(client.read(256).await?, initial);

    // Withhold FIN for these records. The server must get STOP_SENDING(1)
    // before sending the High marker, not merely have its bytes ACKed.
    for (seq, packet) in [
        (1u64, preview(32)),
        (0, preview(8)),
        (2, frame(16)),
        (3, preview(512)),
    ] {
        let mut stream = conn.open_uni().await?;
        stream.write_all(&seq.to_le_bytes()).await?;
        stream.write_all(&packet.header()?).await?;
        let high = xb_protocol::live::idle(packet.stamp);
        let drain = async {
            assert_eq!(stream.stopped().await?, Some(1u32.into()));
            wr.send(&high).await
        };
        let ((), p) = timeout(HANDSHAKE, async {
            tokio::try_join!(drain, client.read(256))
        })
        .await??;
        assert_eq!(p, high);
    }
    for (seq, bytes) in [(4u64, 10), (5, 12)] {
        let mut stream = conn.open_uni().await?;
        stream.write_all(&seq.to_le_bytes()).await?;
        stream.write_all(&preview(11).header()?).await?;
        stream.write_all(&[0; 12][..bytes]).await?;
        stream.finish()?;
        let high = xb_protocol::live::idle(initial.stamp);
        let drain = async {
            stream.stopped().await?;
            wr.send(&high).await
        };
        let ((), p) = timeout(HANDSHAKE, async {
            tokio::try_join!(drain, client.read(256))
        })
        .await??;
        assert_eq!(p, high);
    }

    let expected = preview(STREAM_WINDOW as usize * 2);
    let mut stream = conn.open_uni().await?;
    stream.write_all(&6u64.to_le_bytes()).await?;
    stream.write_all(&expected.header()?).await?;
    let marker = xb_protocol::live::idle(expected.stamp);
    let split = STREAM_WINDOW as usize + 17;
    let interrupt = async {
        // More than one window cannot be written until the receiver has
        // consumed some of this body. High then cancels the pending read.
        stream.write_all(&expected.body[..split]).await?;
        wr.send(&marker).await
    };
    let ((), p) = timeout(HANDSHAKE, async {
        tokio::try_join!(interrupt, client.read(MAX_BODY))
    })
    .await??;
    assert_eq!(p, marker);
    let finish = async {
        stream.write_all(&expected.body[split..]).await?;
        stream.finish()?;
        Ok::<_, anyhow::Error>(())
    };
    let ((), p) = timeout(HANDSHAKE, async {
        tokio::try_join!(finish, client.read(MAX_BODY))
    })
    .await??;
    assert_eq!(p, expected);
    let reliable = frame(37);
    wr.send(&reliable).await?;
    assert_eq!(client.read(MAX_BODY).await?, reliable);
    Ok(())
}

#[tokio::test]
async fn relayed_hello_limits_all_three_streams_and_keeps_quic_local() -> Result<()> {
    let f = Fixture::new(true).await?;
    let cap = 4 * 1024 * 1024;
    let (a, b) = tokio::io::duplex(1024);
    let mut backend = Wire::new(a);
    let mut service = Wire::new(b);
    let server = async {
        let (incoming, _) = f.listener.accept().await?;
        let (stream, _) = f.gate.accept(incoming).await?;
        let mut front = Wire::new(stream);
        let writer = front.writer();
        front.relay_hello(&mut backend).await?;
        assert!(front.lanes.is_some() && backend.lanes.is_none());
        assert_eq!(front.negotiated(), backend.negotiated());
        assert_eq!(front.negotiated().max_body as usize, cap);
        for tag in [FRAME, xb_protocol::live::CURSOR, PREVIEW_FRAME_TAG] {
            assert!(
                writer
                    .send(&Packet {
                        tag,
                        ..frame(cap + 1)
                    })
                    .await
                    .is_err()
            );
        }
        let p = backend.read(MAX_BODY).await?;
        assert!(writer.send_ephemeral_preview(&p).await?);
        assert_eq!(front.read(MAX_BODY).await?, frame(77));
        writer.send(&frame(81)).await?;
        Ok::<_, anyhow::Error>(())
    };
    let app = async {
        let Control::Hello(hello) = service.recv().await? else {
            anyhow::bail!("expected Hello")
        };
        assert_eq!(
            hello.features,
            xb_protocol::control::NEGOTIATE | crate::RELAY_PREVIEW
        );
        service
            .control(Control::Welcome(Requirements {
                max_body: cap as u32,
                ..hello
            }))
            .await?;
        service.send(&preview(70)).await
    };
    let client = async {
        let mut wire = f.endpoint(true, false).connect().await?;
        assert_eq!(wire.negotiated().max_body as usize, cap);
        assert!(wire.send(&frame(cap + 1)).await.is_err());
        assert_eq!(wire.read(MAX_BODY).await?, preview(70));
        wire.send(&frame(77)).await?;
        assert_eq!(wire.read(MAX_BODY).await?, frame(81));
        Ok(())
    };
    timeout(HANDSHAKE, async { tokio::try_join!(server, app, client) }).await??;
    Ok(())
}

#[tokio::test]
async fn single_stream_preview_is_opportunistic_on_both_locks() -> Result<()> {
    let (a, b) = tokio::io::duplex(1024);
    let writer = Wire::new(a).writer();
    let mut receiver = Wire::new(b);
    let p = preview(127);
    for lane in [crate::Lane::High, crate::Lane::Bulk] {
        let lock = match lane {
            crate::Lane::High => None,
            crate::Lane::Bulk => Some(writer.0.bulk_lane.lock().await),
        };
        let write = if lock.is_none() {
            Some(writer.acquire_chunk(lane, false).await)
        } else {
            None
        };
        tokio::select! {
            biased;
            res = writer.send_ephemeral_preview(&p) => assert!(!res?),
            _ = std::future::ready(()) => panic!("preview waited for {lane:?}"),
        }
        drop(write);
        drop(lock);
    }
    assert!(writer.send_ephemeral_preview(&frame(14)).await.is_err());
    assert!(writer.send_ephemeral_preview(&p).await?);
    assert_eq!(receiver.read(MAX_BODY).await?, p);
    let big = preview(WIRE_CHUNK_SIZE * 2 + 10);
    let (sent, got) =
        tokio::try_join!(writer.send_ephemeral_preview(&big), receiver.read(MAX_BODY))?;
    assert!(sent);
    assert_eq!(got, big);
    Ok(())
}

#[tokio::test]
async fn delayed_preview_after_reliable_frame_is_stopped_even_if_reset_was_too_late() -> Result<()>
{
    let f = Fixture::new(true).await?;
    let (mut client, server) = f.pair(true, false).await?;
    let wr = server.writer();
    let conn = connection(&server);
    let big = preview(STREAM_WINDOW as usize * 2);
    let mut pending = Box::pin(wr.send_ephemeral_preview(&big));
    tokio::select! {
        biased;
        r = &mut pending => panic!("expected blocked preview {r:?}"),
        _ = std::future::ready(()) => {}
    }
    let reliable = frame(67);
    wr.send(&reliable).await?;
    assert!(!pending.await?);
    assert_eq!(client.read(MAX_BODY).await?, reliable);
    // Sequencing is separate from RESET_STREAM: a late record from
    // before that frame must be thrown away on the sequence alone.
    let mut late = conn.open_uni().await?;
    late.write_all(&1u64.to_le_bytes()).await?;
    let send = async {
        assert_eq!(late.stopped().await?, Some(1u32.into()));
        assert!(wr.send_ephemeral_preview(&preview(16)).await?);
        Ok::<_, anyhow::Error>(())
    };
    let ((), p) = timeout(HANDSHAKE, async {
        tokio::try_join!(send, client.read(MAX_BODY))
    })
    .await??;
    assert_eq!(p, preview(16));
    Ok(())
}

#[tokio::test]
async fn wrong_reliable_lane_and_wrong_body_budget_are_rejected() -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let f = Fixture::new(true).await?;
    for tag in [xb_protocol::live::CURSOR, PREVIEW_FRAME_TAG, FRAME] {
        let (mut client, server) = f.pair(true, false).await?;
        let mut cap = client.negotiated();
        cap.max_body = 4096;
        client.apply_negotiated(cap);
        let tx = server.writer.0.lanes.get().unwrap();
        let mut bulk = tx.bulk.lock().await;
        let n = if tag == FRAME { cap.max_body + 1 } else { 0 };
        let hdr = Packet::encode_full_header(tag, crate::WIRE_LANE_BULK | n, 0, frame(0).stamp);
        bulk.write_all(&[0u8; 16]).await?;
        bulk.write_all(&hdr).await?;
        let err = timeout(HANDSHAKE, client.read(MAX_BODY))
            .await?
            .unwrap_err();
        if tag == FRAME {
            assert!(
                err.to_string()
                    .contains(&xb_protocol::Error::Limit.to_string()),
                "{err}"
            );
        } else {
            assert!(err.to_string().contains("invalid QUIC lane"), "{err}");
        }
        assert!(client.read(MAX_BODY).await.is_err());
    }
    Ok(())
}

#[tokio::test]
async fn paired_preview_delivers_tag4_intact_without_self_cancel() -> Result<()> {
    let f = Fixture::new(true).await?;
    let (mut client, server) = f.pair(true, false).await?;
    let wr = server.writer();
    let conn = connection(&client);
    let before_resets = conn.stats().frame_rx.reset_stream;

    let pv = preview(8192);
    let marker = frame(20);
    let opened = wr.send_paired_preview(&pv, &marker).await?;
    assert!(opened);

    let mut got_preview = None;
    let mut got_marker = None;
    for _ in 0..2 {
        let p = timeout(HANDSHAKE, client.read(MAX_BODY)).await??;
        if p.tag == PREVIEW_FRAME_TAG {
            got_preview = Some(p);
        } else {
            got_marker = Some(p);
        }
    }
    assert_eq!(got_preview, Some(pv));
    assert_eq!(got_marker, Some(marker));
    assert_eq!(conn.stats().frame_rx.reset_stream - before_resets, 0);
    Ok(())
}

#[tokio::test]
async fn unconsumed_768k_paired_preview_does_not_stall_reliable_frame() -> Result<()> {
    let f = Fixture::new(true).await?;
    let (mut client, server) = f.pair(true, false).await?;
    let wr = server.writer();
    let conn = connection(&client);

    // 768 KiB exceeds Quinn's default per-stream send window.
    let big = preview(768 * 1024);
    let marker = frame(20);
    let (opened, got_marker) = timeout(Duration::from_millis(150), async {
        tokio::try_join!(wr.send_paired_preview(&big, &marker), client.read(MAX_BODY),)
    })
    .await
    .expect("paired preview must not stall reliable marker > 150ms")?;
    assert!(opened);
    assert_eq!(got_marker, marker);

    // Peer opens uni-stream WITHOUT reading/draining it.
    let mut uni = timeout(HANDSHAKE, conn.accept_uni()).await??;

    // Subsequent reliable FRAME must finish promptly and reset the stalled preview.
    let reliable = frame(8192);
    let ((), got_reliable) = timeout(Duration::from_millis(150), async {
        tokio::try_join!(wr.send(&reliable), client.read(MAX_BODY))
    })
    .await
    .expect("stalled 768 KiB preview must not stall following reliable FRAME > 150ms")?;
    assert_eq!(got_reliable, reliable);
    assert_eq!(
        timeout(HANDSHAKE, uni.received_reset()).await??,
        Some(1u32.into())
    );
    Ok(())
}

#[tokio::test]
async fn cancel_ephemeral_preview_leaves_no_dangling_uni_stream_on_drain() -> Result<()> {
    let f = Fixture::new(true).await?;
    let (mut client, server) = f.pair(true, false).await?;
    let wr = server.writer();
    let conn = connection(&client);

    let big = preview(768 * 1024);
    let marker = frame(20);
    assert!(wr.send_paired_preview(&big, &marker).await?);
    assert_eq!(timeout(HANDSHAKE, client.read(MAX_BODY)).await??, marker);
    let mut uni = timeout(HANDSHAKE, conn.accept_uni()).await??;

    // Transition out of window back to resize/control.
    wr.cancel_ephemeral_preview();
    assert_eq!(
        timeout(HANDSHAKE, uni.received_reset()).await??,
        Some(1u32.into())
    );
    Ok(())
}

#[tokio::test]
async fn draining_receipts_retire_delivered_previews_before_control_reads() -> Result<()> {
    use xb_protocol::{
        Size,
        control::{MAX_CONTROL, ShadowAccess},
    };
    let f = Fixture::new(true).await?;
    let stamp = frame(0).stamp;
    let size = Size { w: 1920, h: 1080 };
    let access = ShadowAccess::SharedInput;
    for (request, reply) in [
        (Control::Resize(stamp, size), Control::Resized(stamp, size)),
        (Control::Detach(stamp), Control::Detached(stamp)),
        (
            Control::SetShadowAccess(stamp, access),
            Control::ShadowAccessChanged(stamp, access),
        ),
    ] {
        let (mut client, mut server) = f.pair(true, false).await?;
        // Reproduce marker-first delivery. Its fence keeps sequence 1 alive.
        let marker = frame(20);
        server.send(&marker).await?;
        assert_eq!(client.read(MAX_BODY).await?, marker);
        // Hold off application reads until Quinn has ACKed the entire
        // preview, including FIN. RESET_STREAM can no longer withdraw it.
        let p = preview(66);
        let mut uni = connection(&server).open_uni().await?;
        uni.write_all(&1u64.to_le_bytes()).await?;
        uni.write_all(&p.header()?).await?;
        uni.write_all(&p.body).await?;
        uni.finish()?;
        assert_eq!(timeout(HANDSHAKE, uni.stopped()).await??, None);
        let ack = Receipt::new(stamp, 1, true, false).encode()?;
        client.send(&ack).await?;
        assert_eq!(server.read(MAX_BODY).await?, ack);
        let (response, ()) = timeout(HANDSHAKE, async {
            tokio::try_join!(
                async {
                    if matches!(request, Control::SetShadowAccess(..)) {
                        client.control(request.clone()).await?;
                        // Shadow access handles policy denials itself.
                        Ok(Control::decode(&client.read(MAX_CONTROL).await?)?)
                    } else {
                        client.request(request.clone()).await
                    }
                },
                async {
                    assert_eq!(server.recv().await?, request);
                    server.control(reply.clone()).await
                }
            )
        })
        .await??;
        assert_eq!(response, reply);
    }
    Ok(())
}

#[tokio::test]
async fn retiring_previews_preserves_renewed_and_newer_stamps() -> Result<()> {
    let f = Fixture::new(true).await?;
    let (mut client, mut server) = f.pair(true, false).await?;
    let mut p = preview(66);
    let stamp = p.stamp;
    for (serial, renew) in [(1, true), (2, false)] {
        let ack = Receipt::new(stamp, serial, true, renew).encode()?;
        client.writer().send(&ack).await?;
        assert_eq!(server.read(MAX_BODY).await?, ack);
        // A marker may arrive before its paired preview during normal playback.
        // Draining that marker must still allow the next outstanding credit.
        if !renew {
            p.stamp.frame += 1;
        }
        assert!(server.writer().send_ephemeral_preview(&p).await?);
        assert_eq!(timeout(HANDSHAKE, client.read(MAX_BODY)).await??, p);
    }
    Ok(())
}

#[tokio::test]
async fn default_listener_preserves_tcp_when_udp_is_busy() -> Result<()> {
    let f = Fixture::new(true).await?;
    let bind = || TcpListener::bind("127.0.0.1:0");
    let tcp = bind().await?;
    let addr = tcp.local_addr()?;
    let busy = std::net::UdpSocket::bind(addr)?;
    let listener = f.gate.listen(tcp, QuicMode::default())?;
    assert!(!listener.quic_enabled());
    let (socket, (_, peer)) = tokio::try_join!(
        async { Ok::<_, anyhow::Error>(tokio::net::TcpStream::connect(addr).await?) },
        listener.accept()
    )?;
    assert_eq!(peer, socket.local_addr()?);
    drop(listener);
    assert!(
        f.gate
            .listen(TcpListener::bind(addr).await?, QuicMode::Required)
            .is_err()
    );
    drop(busy);
    let tcp_only = f.gate.listen(bind().await?, QuicMode::Disabled)?;
    assert!(!tcp_only.quic_enabled());
    let _free = std::net::UdpSocket::bind(tcp_only.local_addr()?)?;
    assert!(
        f.gate
            .listen(bind().await?, QuicMode::default())?
            .quic_enabled()
    );
    Ok(())
}

#[tokio::test]
async fn gateway_preview_needs_both_quic_and_relay_support() -> Result<()> {
    let f = Fixture::new(true).await?;
    for (quic, trusted) in [(true, true), (true, false), (false, true)] {
        let (_client, front) = f.pair(quic, false).await?;
        let (a, b) = tokio::io::duplex(1024);
        let (mut relay, mut service) = (Wire::new(a), Wire::new(b));
        let mut downstream = front.relay_offer();
        downstream.max_body = 4 * 1024 * 1024;
        tokio::try_join!(
            relay.hello_for_relay(Some(downstream)),
            service.accept_relay_hello(trusted)
        )?;
        for hop in [&relay, &service] {
            assert_eq!(hop.writer().supports_ephemeral_preview(), quic && trusted);
            assert_eq!(hop.negotiated().max_body, downstream.max_body);
            assert_eq!(hop.negotiated().features, xb_protocol::control::NEGOTIATE);
        }
    }
    Ok(())
}

#[tokio::test]
async fn gateway_preserves_paired_preview_until_replacement_or_drain() -> Result<()> {
    let f = Fixture::new(true).await?;
    for drain in [false, true] {
        let (mut client, mut front) = f.pair(true, false).await?;
        let (a, b) = tokio::io::duplex(4096);
        let (mut backend, mut service) = (Wire::new(a), Wire::new(b));
        tokio::try_join!(
            backend.hello_for_relay(Some(front.relay_offer())),
            service.accept_relay_hello(true)
        )?;
        let wr = front.writer();
        let app = service.writer();
        let mut big = preview(768 * 1024);
        let mut marker = frame(20);
        big.stamp.frame = 2;
        marker.stamp = big.stamp;
        // Hold the QUIC stream unread, even as the Unix socket drains.
        let (opened, ()) = timeout(HANDSHAKE, async {
            tokio::try_join!(app.send_paired_preview(&big, &marker), async {
                for _ in 0..2 {
                    let pkt = backend.read(MAX_BODY).await?;
                    wr.forward(&pkt).await?;
                    if pkt.tag == PREVIEW_FRAME_TAG {
                        // The peer's preview lane overtook an earlier FRAME.
                        wr.forward(&frame(16)).await?;
                    }
                }
                Ok(())
            })
        })
        .await??;
        assert!(opened);
        let mut uni = timeout(HANDSHAKE, connection(&client).accept_uni()).await??;
        wr.forward(&preview(80)).await?; // Too old to cancel preview 2.
        assert_eq!(timeout(HANDSHAKE, client.read(MAX_BODY)).await??, frame(16));
        assert_eq!(timeout(HANDSHAKE, client.read(MAX_BODY)).await??, marker);
        assert!(
            timeout(Duration::from_millis(20), uni.received_reset())
                .await
                .is_err()
        );
        if drain {
            let ack = Receipt::new(marker.stamp, 1, true, false).encode()?;
            client.send(&ack).await?;
            assert_eq!(front.read(MAX_BODY).await?, ack);
        } else {
            let mut next = frame(128);
            next.stamp.frame = marker.stamp.frame + 1;
            wr.forward(&next).await?;
            assert_eq!(timeout(HANDSHAKE, client.read(MAX_BODY)).await??, next);
        }
        assert_eq!(
            timeout(HANDSHAKE, uni.received_reset()).await??,
            Some(1u32.into())
        );
        // No stream is active now. A late preview must still respect the
        // remembered FRAME 3 or non-renewing receipt for FRAME 2.
        wr.forward(&big).await?;
        assert!(
            timeout(Duration::from_millis(50), connection(&client).accept_uni())
                .await
                .is_err()
        );
    }
    Ok(())
}

#[tokio::test]
async fn gateway_supports_marker_first_delivery() -> Result<()> {
    let f = Fixture::new(true).await?;
    let (mut client, front) = f.pair(true, false).await?;
    let wr = front.writer();
    let marker = frame(20);
    let pv = preview(96);
    wr.forward(&marker).await?;
    assert_eq!(client.read(MAX_BODY).await?, marker);
    wr.forward(&pv).await?;
    assert_eq!(timeout(HANDSHAKE, client.read(MAX_BODY)).await??, pv);
    Ok(())
}

#[tokio::test]
async fn routed_quic_respects_the_final_viewer_transport() -> Result<()> {
    let f = Fixture::new(true).await?;
    for quic in [true, false] {
        let (_client, front) = f.pair(quic, false).await?;
        let endpoint = format!("quic://{}", f.listener.local_addr()?);
        let peer = async {
            let (incoming, _) = f.listener.accept().await?;
            let (stream, _) = f.gate.accept(incoming).await?;
            let mut wire = Wire::new(stream);
            wire.accept_relay_hello(true).await?;
            Ok::<_, anyhow::Error>(wire)
        };
        let cert = f.dir.join("client.pem");
        let key = f.dir.join("client.key");
        let (routed, peer) = tokio::try_join!(
            ClientEndpoint::connect_relay(
                &endpoint,
                ClientServerTrust::Fingerprint(f.server.fingerprint.clone()),
                Some((&cert, &key)),
                front.relay_offer(),
            ),
            peer
        )?;
        for wire in [routed, peer] {
            assert!(wire.is_quic());
            assert_eq!(wire.writer().supports_ephemeral_preview(), quic);
            assert_eq!(wire.negotiated().features, xb_protocol::control::NEGOTIATE);
        }
    }
    Ok(())
}

#[tokio::test]
async fn auto_prefers_quic_and_explicit_tcp_uses_the_same_identity() -> Result<()> {
    let f = Fixture::new(false).await?;
    let mut ep = f.endpoint(false, true);
    ep.auto = ep.tls.take();
    assert!(ep.uses_auto());
    let (client, _server) = tokio::try_join!(ep.connect(), f.accept(true, true))?;
    assert!(client.is_quic());
    for (scheme, quic) in [("auto", true), ("tcp", false), ("quic", true)] {
        ep.tls = Some(format!("{scheme}://{}", f.listener.local_addr()?));
        ep.auto = None;
        assert_eq!(
            ep.native_address().unwrap(),
            f.listener.local_addr()?.to_string()
        );
        let (wire, _server) = tokio::try_join!(ep.connect(), f.accept(quic, true))?;
        assert_eq!(wire.is_quic(), quic);
    }
    Ok(())
}

#[tokio::test]
async fn auto_falls_back_on_silent_udp_before_any_application_request() -> Result<()> {
    let f = Fixture::new(true).await?;
    let tcp = TcpListener::bind("127.0.0.1:0").await?;
    let addr = tcp.local_addr()?;
    // Bind a UDP sink so ICMP cannot end the probe prematurely.
    let sink = tokio::net::UdpSocket::bind(addr).await?;
    let listener = f.gate.listen(tcp, QuicMode::Disabled)?;
    let mut ep = f.endpoint(false, true);
    ep.tls = None;
    ep.auto = Some(addr.to_string());
    let serve = async {
        let mut buf = [0; 2048];
        assert!(sink.recv_from(&mut buf).await?.0 > 0);
        let (stream, _) = listener.accept().await?;
        let (stream, route) = f.gate.accept(stream).await?;
        assert!(route.is_some());
        let mut wire = Wire::new(stream);
        wire.accept_hello().await?;
        Ok::<_, anyhow::Error>(wire)
    };
    let (mut client, mut server) = timeout(Duration::from_secs(2), async {
        tokio::try_join!(ep.connect(), serve)
    })
    .await??;
    assert!(!client.is_quic());
    client.control(Control::WhoAmI).await?;
    assert_eq!(server.recv().await?, Control::WhoAmI);
    Ok(())
}

#[tokio::test]
async fn auto_never_retries_untrusted_or_denied_quic_over_tcp() -> Result<()> {
    let f = Fixture::new(true).await?;
    let addr = format!("auto://{}", f.listener.local_addr()?);
    for trust in [
        ClientServerTrust::Prompt,
        ClientServerTrust::Fingerprint(f.client.fingerprint.clone()),
        ClientServerTrust::CaDer(f.client.cert_der.clone()),
    ] {
        let pin = !matches!(trust, ClientServerTrust::CaDer(_));
        let (client, server) = timeout(Duration::from_secs(3), async {
            tokio::join!(
                ClientEndpoint::connect_tls_custom(&addr, trust, None),
                f.accept(true, false)
            )
        })
        .await?;
        let err = client.err().context("untrusted QUIC succeeded")?;
        if pin {
            assert!(
                err.downcast_ref::<UntrustedServerCert>().is_some(),
                "{err:?}"
            );
        }
        assert!(server.is_err());
    }
    let reject = async {
        let (incoming, _) = f.listener.accept().await?;
        let (stream, _) = f.gate.accept(incoming).await?;
        let mut wire = Wire::new(stream);
        assert!(matches!(wire.recv().await?, Control::Hello(_)));
        wire.control(Control::Denied(xb_protocol::control::Denial::Forbidden))
            .await?;
        Ok::<_, anyhow::Error>(wire)
    };
    let (client, server) = timeout(Duration::from_secs(3), async {
        tokio::join!(
            ClientEndpoint::connect_tls_custom(&addr, ClientServerTrust::Tofu, None),
            reject
        )
    })
    .await?;
    let _server = server?;
    assert!(
        client
            .err()
            .unwrap()
            .downcast_ref::<crate::ProtocolFailure>()
            .is_some()
    );
    assert!(
        timeout(Duration::from_millis(50), f.listener.accept())
            .await
            .is_err()
    );
    Ok(())
}
