//! Corrupt one resource on a synthetic authenticated stream, then check the
//! actual client drains every dependent response before it requests a reset.
use anyhow::Result;
use std::time::Duration;
use xb_client::live::View;
use xb_protocol::{
    Frame, Handle, Op, ROOT, Rect, Size, Stamp, applied,
    control::{ClipboardPolicy, Control, DlpPolicy, FilePolicy, Id, Info, Requirements},
    live::{encode_live, idle, poll},
    window::{Receipt, Window},
};
use xb_transport::Wire;

const ID: Id = Id([0x34; 16]);
const SIZE: Size = Size { w: 320, h: 240 };
const RECT: Rect = Rect {
    x: 0,
    y: 0,
    size: SIZE,
};
const CONFIG: Window = Window {
    depth: 4,
    period_ms: 16,
};

fn stamp(frame: u64) -> Stamp {
    Stamp { epoch: 2, frame }
}

fn full(frame: u64, color: u8) -> Frame {
    Frame {
        stamp: stamp(frame),
        base: 0,
        size: SIZE,
        ops: vec![Op::Patch {
            dst: ROOT,
            rect: RECT,
            bgra: [color, 0, 0, 255].repeat(320 * 240),
        }],
    }
}

async fn select_desktop(wire: &mut Wire, id: Id) -> Result<()> {
    assert_eq!(wire.recv().await?, Control::Get(id));
    wire.control(Control::Details(Info {
        id,
        name: "desktop".into(),
        size: SIZE,
        epoch: 1,
        busy: false,
        live: true,
    }))
    .await
}

async fn server(mut wire: Wire) -> Result<()> {
    select_desktop(&mut wire, ID).await?;
    assert_eq!(wire.recv().await?, Control::QueryPolicy);
    wire.control(Control::Policy(DlpPolicy::default())).await?;
    assert_eq!(wire.recv().await?, Control::Attach(ID));
    wire.control(Control::Attached(Info {
        id: ID,
        name: "test".into(),
        size: SIZE,
        epoch: 2,
        busy: true,
        live: true,
    }))
    .await?;
    assert_eq!(wire.read(8192).await?, poll(stamp(0), &[])?);
    wire.send(&encode_live(&full(1, 40))?).await?;
    assert_eq!(wire.read(8192).await?, applied(stamp(1), true));
    assert_eq!(wire.read(8192).await?, CONFIG.open(stamp(1))?);
    for n in 2..=4 {
        let mut f = Frame {
            stamp: stamp(n),
            base: n - 1,
            size: SIZE,
            ops: vec![Op::Fill {
                dst: ROOT,
                rect: RECT,
                rgb: n as u32,
            }],
        };
        if n == 3 {
            // No part of the preceding Fill may commit.
            f.ops.push(Op::Drop(Handle {
                id: 33,
                generation: 9,
            }));
        }
        wire.send(&encode_live(&f)?).await?;
    }
    wire.send(&idle(stamp(4))).await?;
    // The credit from the first successful reply is also owed.
    wire.send(&idle(stamp(4))).await?;
    for (serial, frame) in [(1, 2), (2, 3), (3, 4), (4, 4), (5, 4)] {
        let ack = Receipt::parse(&wire.read(8192).await?)?;
        assert_eq!(
            ack,
            Receipt {
                stamp: stamp(frame),
                serial,
                applied: serial == 1,
                renew: serial == 1
            }
        );
    }
    assert_eq!(wire.read(8192).await?, poll(stamp(0), &[])?);
    wire.send(&encode_live(&full(5, 92))?).await?;
    assert_eq!(wire.read(8192).await?, applied(stamp(5), true));
    assert_eq!(wire.read(8192).await?, CONFIG.open(stamp(5))?);
    for serial in 6..=9 {
        wire.send(&idle(stamp(5))).await?;
        assert_eq!(
            Receipt::parse(&wire.read(8192).await?)?,
            Receipt {
                stamp: stamp(5),
                serial,
                applied: true,
                renew: false
            }
        );
    }
    assert_eq!(wire.recv().await?, Control::Detach(stamp(5)));
    wire.control(Control::Detached(stamp(5))).await
}

async fn client(mut wire: Wire) -> Result<()> {
    let mut view = View::attach(&mut wire, ID).await?;
    for _ in 0..2 {
        assert!(view.advance(&mut wire, Some(CONFIG), u64::MAX).await?);
    }
    assert_eq!(view.pending(), 4);
    assert!(view.step(&mut wire, &[]).await.is_err());
    assert!(view.resize(&mut wire, SIZE).await.is_err());
    assert!(view.authorize(&mut wire).await.is_err());
    for n in (0..4).rev() {
        assert!(!view.advance(&mut wire, Some(CONFIG), u64::MAX).await?);
        assert_eq!(view.pending(), n);
        let d = view.desktop.read().unwrap();
        assert!(d.needs_reset());
        assert_eq!(d.stamp(), stamp(2));
        assert!(
            d.image()
                .unwrap()
                .1
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| *p == [2, 0, 0, 255])
        );
    }
    assert!(view.advance(&mut wire, Some(CONFIG), u64::MAX).await?);
    assert_eq!((view.frames, view.resets), (3, 2));
    assert_eq!(view.desktop.read().unwrap().image().unwrap().1[0], 92);
    for n in (1..=4).rev() {
        assert!(!view.advance(&mut wire, Some(CONFIG), n).await?);
    }
    assert_eq!(view.pending(), 0);
    view.detach(&mut wire).await
}

#[tokio::test]
async fn recovery_drains_without_partial_commit_or_serial_reuse() -> Result<()> {
    let (left, right) = tokio::io::duplex(4096);
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::try_join!(client(Wire::new(left)), server(Wire::new(right)))
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn interleaved_assist_shadow_access_and_remote_resize() -> Result<()> {
    use xb_protocol::{
        control::ShadowAccess::{SharedInput, ViewOnly},
        live::{AssistEntry, AssistNotice, CursorShape, Input},
    };
    let (a, b) = tokio::io::duplex(8192);
    let mut wire = Wire::new(a);
    let mut peer = Wire::new(b);
    let notice = AssistNotice {
        viewers: vec![AssistEntry {
            name: "alice".into(),
            access: SharedInput,
            is_admin: true,
        }],
    };
    let motion = Input::Motion { x: 5, y: 7 };
    let size = Size { w: 400, h: 300 };
    let server = async {
        assert_eq!(peer.recv().await?, Control::QueryPolicy);
        peer.control(Control::Policy(DlpPolicy::default())).await?;
        assert_eq!(
            peer.recv().await?,
            Control::AttachShadow {
                id: ID,
                access: ViewOnly,
                assistant: String::new()
            }
        );
        peer.control(Control::Attached(Info {
            id: ID,
            name: "desktop".into(),
            size: SIZE,
            epoch: 2,
            busy: true,
            live: true,
        }))
        .await?;
        assert_eq!(peer.read(8192).await?, poll(stamp(0), &[])?);
        peer.send(&notice.packet(stamp(0))?).await?;
        peer.send(&CursorShape::default().packet(stamp(0))?).await?;
        peer.send(&encode_live(&full(1, 15))?).await?;
        assert_eq!(peer.read(8192).await?, applied(stamp(1), true));
        // No input, resize, or authorization packets may escape view-only mode.
        assert_eq!(
            peer.recv().await?,
            Control::SetShadowAccess(stamp(1), SharedInput)
        );
        peer.control(Control::Denied(xb_protocol::control::Denial::Forbidden))
            .await?;
        assert_eq!(
            peer.recv().await?,
            Control::SetShadowAccess(stamp(1), SharedInput)
        );
        peer.control(Control::ShadowAccessChanged(stamp(1), SharedInput))
            .await?;
        assert_eq!(peer.read(8192).await?, poll(stamp(1), &[motion])?);
        peer.send(&CursorShape::default().packet(stamp(1))?).await?;
        peer.send(&AssistNotice::default().packet(stamp(1))?)
            .await?;
        peer.send(&idle(stamp(1))).await?;
        assert_eq!(
            peer.recv().await?,
            Control::SetShadowAccess(stamp(1), ViewOnly)
        );
        peer.control(Control::ShadowAccessChanged(stamp(1), ViewOnly))
            .await?;
        assert_eq!(peer.read(8192).await?, poll(stamp(1), &[])?);
        let reset = Frame {
            stamp: stamp(2),
            base: 0,
            size,
            ops: vec![Op::Patch {
                dst: ROOT,
                rect: size.full(),
                bgra: [1, 2, 3, 255].repeat(size.pixels()?),
            }],
        };
        peer.send(&encode_live(&reset)?).await?;
        assert_eq!(peer.read(8192).await?, applied(stamp(2), true));
        assert_eq!(peer.recv().await?, Control::Detach(stamp(2)));
        peer.control(Control::Detached(stamp(2))).await
    };
    let client = async {
        let mut view = View::attach_shadow(&mut wire, ID, ViewOnly).await?;
        assert!(view.step(&mut wire, &[]).await?);
        assert_eq!(view.assist, notice);
        assert_eq!(view.cursor_changes, 1);
        assert!(view.step(&mut wire, &[motion]).await.is_err());
        assert!(!view.resize(&mut wire, size).await?);
        assert!(view.authorize(&mut wire).await.is_err());
        assert!(!view.set_shadow_access(&mut wire, SharedInput).await?);
        assert!(view.step(&mut wire, &[motion]).await.is_err());
        assert!(view.set_shadow_access(&mut wire, SharedInput).await?);
        assert_eq!(view.shadow_access, Some(SharedInput));
        assert!(!view.step(&mut wire, &[motion]).await?);
        assert_eq!(view.cursor_changes, 2);
        assert!(view.assist.viewers.is_empty());
        assert!(!view.resize(&mut wire, size).await?);
        view.set_shadow_access(&mut wire, ViewOnly).await?;
        assert!(view.step(&mut wire, &[]).await?);
        assert_eq!(view.session.size, size);
        assert!(view.step(&mut wire, &[motion]).await.is_err());
        view.detach(&mut wire).await
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::try_join!(server, client)
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn clean_desktop_logout_complete_detaches_without_error() -> Result<()> {
    let (a, b) = tokio::io::duplex(8192);
    let mut wire = Wire::new(a);
    let mut peer = Wire::new(b);
    let server = async {
        select_desktop(&mut peer, ID).await?;
        assert_eq!(peer.recv().await?, Control::QueryPolicy);
        peer.control(Control::Policy(DlpPolicy::default())).await?;
        assert_eq!(peer.recv().await?, Control::Attach(ID));
        peer.control(Control::Attached(Info {
            id: ID,
            name: "logout-test".into(),
            size: SIZE,
            epoch: 2,
            busy: true,
            live: true,
        }))
        .await?;
        assert_eq!(peer.read(8192).await?, poll(stamp(0), &[])?);
        peer.send(&encode_live(&full(1, 55))?).await?;
        assert_eq!(peer.read(8192).await?, applied(stamp(1), true));
        assert_eq!(peer.read(8192).await?, CONFIG.open(stamp(1))?);
        peer.control(Control::Complete(stamp(1))).await?;
        assert_eq!(peer.recv().await?, Control::Detach(stamp(1)));
        Ok::<(), anyhow::Error>(())
    };
    let client = async {
        let mut view = View::attach(&mut wire, ID).await?;
        assert!(!view.completed());
        assert!(view.advance(&mut wire, Some(CONFIG), u64::MAX).await?);
        assert!(!view.completed());
        assert!(!view.advance(&mut wire, Some(CONFIG), u64::MAX).await?);
        assert!(view.completed());
        assert_eq!(view.pending(), 0);
        Ok::<(), anyhow::Error>(())
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::try_join!(server, client)
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn clipboard_watch_streams_remote_updates_until_stopped() -> Result<()> {
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;
    use tokio::sync::watch;
    use xb_client::connection::Connection;
    use xb_protocol::{
        control::{Channel, Ticket},
        exchange::{Clipboard, TEXT_LIMIT},
    };
    use xb_transport::{ClientEndpoint, DynamicTlsGate, cert::generate_server_identity};

    let tls = generate_server_identity(&["localhost".into()], 1)?;
    let dir = std::env::temp_dir().join(format!("xb-clipwatch-{}", &tls.fingerprint[7..]));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let cert = dir.join("cert.pem");
    let key = dir.join("key.pem");
    std::fs::write(&cert, &tls.cert_pem)?;
    std::fs::write(&key, &tls.key_pem)?;
    let gate = DynamicTlsGate::new(None, &cert, &key, true, |_| None::<()>)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?.to_string();
    let ticket = Ticket {
        id: ID,
        epoch: 4,
        key: [0x5a; 32],
    };
    let expected_ticket = ticket.clone();

    let server = async move {
        let (tcp, _) = listener.accept().await?;
        let (stream, _) = gate.accept(tcp).await?;
        let mut wire = Wire::new(stream);
        wire.accept_hello().await?;
        assert_eq!(
            wire.recv().await?,
            Control::Bind(expected_ticket, Channel::Clipboard)
        );
        wire.control(Control::Bound(4, Channel::Clipboard)).await?;
        let req = Clipboard::decode(wire.read(TEXT_LIMIT).await?, 4)?;
        assert_eq!(req, Clipboard::Watch);
        wire.send(&Clipboard::Value("first-selection".into()).encode(4)?)
            .await?;
        wire.send(&Clipboard::Value("second-line\ntext".into()).encode(4)?)
            .await?;
        // Keep connection open until client cancels watch.
        let _ = wire.read(TEXT_LIMIT).await;
        Ok::<(), anyhow::Error>(())
    };

    let received = Arc::new(Mutex::new(Vec::<String>::new()));
    let received_clone = received.clone();
    let (stop_tx, stop_rx) = watch::channel(false);
    let ep = Connection::from(ClientEndpoint {
        tls: Some(addr),
        server_fingerprint: Some(tls.fingerprint),
        ..Default::default()
    });
    let client = async move {
        xb_client::clipboard::watch(&ep, &ticket, stop_rx, move |val| {
            let mut list = received_clone.lock().unwrap();
            list.push(val);
            if list.len() == 2 {
                let _ = stop_tx.send(true);
            }
        })
        .await;
        Ok::<(), anyhow::Error>(())
    };

    let res = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::try_join!(server, client)
    })
    .await;
    let _ = std::fs::remove_dir_all(&dir);
    res??;
    assert_eq!(
        *received.lock().unwrap(),
        vec!["first-selection".to_owned(), "second-line\ntext".to_owned()]
    );
    Ok(())
}

#[tokio::test]
async fn view_attach_discovers_dlp_and_skips_query_on_legacy_servers() -> Result<()> {
    use xb_client::dlp::{DlpGate, summary};
    // Two profiles on one account, then a reconnect to the restricted one.
    // A query on an unselected wire would only see the global defaults.
    let restricted = DlpPolicy {
        clipboard: ClipboardPolicy::ServerToClientOnly,
        files: FilePolicy::Disabled,
    };
    let other = Id([0x56; 16]);
    let mut menus = Vec::new();
    for (id, reconnect) in [(ID, false), (other, false), (ID, true)] {
        let (a, b) = tokio::io::duplex(8192);
        let mut client = Wire::new(a);
        let mut server = Wire::new(b);
        tokio::try_join!(client.hello(), server.accept_hello())?;
        let ((), view) = tokio::try_join!(
            async {
                select_desktop(&mut server, id).await?;
                let policy = if id == ID {
                    restricted
                } else {
                    DlpPolicy::default()
                };
                assert_eq!(server.recv().await?, Control::QueryPolicy);
                server.control(Control::Policy(policy)).await?;
                assert_eq!(server.recv().await?, Control::Attach(id));
                server
                    .control(Control::Attached(Info {
                        id,
                        name: "dlp-test".into(),
                        size: SIZE,
                        epoch: 2,
                        busy: true,
                        live: true,
                    }))
                    .await
            },
            async {
                if reconnect {
                    let Control::Details(info) = client.request(Control::Get(id)).await? else {
                        anyhow::bail!("missing reconnect details");
                    };
                    View::attach_after_get(&mut client, &info).await
                } else {
                    View::attach(&mut client, id).await
                }
            }
        )?;
        let gate = DlpGate::evaluate(view.dlp, false, true, true);
        assert_eq!(gate.menu_upload, id == other);
        assert_eq!(gate.menu_download, id == other);
        assert_eq!(gate.menu_send, id == other);
        assert!(gate.menu_copy && gate.clipboard_watch);
        menus.push((gate, summary(view.dlp, true), summary(view.dlp, false)));
    }
    assert_ne!(menus[0], menus[1]);
    assert_eq!(menus[0], menus[2]);

    // v0.8 server: without FEAT_MFA_DLP, client skips QueryPolicy and defaults to bidirectional
    let (a, b) = tokio::io::duplex(8192);
    let mut client = Wire::new(a);
    let mut server = Wire::new(b);
    let v08 = Requirements {
        features: 0x1ffff,
        max_body: 72 * 1024 * 1024,
        version: "0.8.0".into(),
    };
    tokio::try_join!(client.hello(), async {
        assert!(matches!(server.recv().await?, Control::Hello(_)));
        server.control(Control::Welcome(v08.clone())).await
    })?;
    let ((), view) = tokio::try_join!(
        async {
            assert_eq!(server.recv().await?, Control::Attach(ID));
            server
                .control(Control::Attached(Info {
                    id: ID,
                    name: "legacy-test".into(),
                    size: SIZE,
                    epoch: 2,
                    busy: true,
                    live: true,
                }))
                .await
        },
        View::attach(&mut client, ID)
    )?;
    assert_eq!(view.dlp, DlpPolicy::default());
    Ok(())
}
