//! Hardened bidirectional packet splicers between framed `Wire` streams.
//!
//! - In shadow mode, enforces a strict packet-tag
//!   allowlist in both directions (never allowing `Authorize`, `Bind`, `Resize`,
//!   `Resized`/`Clipboard::Watch` tag 45, `PairDevice`, `RevokeDevice`, `Create*`,
//!   `Terminate`, or `Attach`) and terminates the splice immediately once
//!   `Control::Detach` / `Control::Detached` / `Control::Complete` is observed so
//!   a shadow client can never re-enter the authenticated `Service::handle` loop.
//! - On non-admin relay paths (`splice_strip_admin`), strips `"(管理员)"` from
//!   `Control::AttachShadow.assistant` so only `serve_admin_shadow_proxy` can
//!   assert `is_admin = true` to a user backend.
use anyhow::Result;
use std::{sync::Mutex, time::Duration};
use tokio::{
    sync::oneshot,
    time::{Instant, sleep_until, timeout},
};
use xb_protocol::{
    MAX_BODY, Packet,
    control::{Channel, Control, Denial},
    live::{ASSIST, CURSOR, IDLE, INPUT, POLL},
    window::{OPEN, RECEIPT},
};
use xb_transport::{PREVIEW_FRAME_TAG, TRANSFER, Wire};

pub const ADMIN_BADGE: &str = "(管理员)";

const TAG_FRAME: u16 = 1;
const TAG_APPLIED: u16 = 2;
const TAG_INVALIDATE: u16 = 3;
const TAG_FRAME_SLICE: u16 = xb_protocol::FRAME_SLICE;
const TAG_DETACH: u16 = 25;
const TAG_DETACHED: u16 = 26;
const TAG_COMPLETE: u16 = 29;
const TAG_DENIED: u16 = 30;
const TAG_BOUND: u16 = 38;
const TAG_ATTACH_SHADOW: u16 = 89;
const TAG_SET_SHADOW_ACCESS: u16 = 90;
const TAG_SHADOW_ACCESS_CHANGED: u16 = 91;

const DETACH_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);

/// The SSH subsystem has no framing of its own. Stdin EOF half-closes
/// the service socket, then any pending stdout write must finish exactly
/// once. A failed input pump must not leave the output pump waiting.
pub async fn stdio(
    socket: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    mut input: tokio::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
    mut output: impl tokio::io::AsyncWrite + Unpin,
) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut read, mut write) = tokio::io::split(socket);
    let upload = async {
        while let Some(buf) = input.recv().await {
            write.write_all(&buf?).await?;
        }
        write.shutdown().await
    };
    let download = async {
        let mut buf = vec![0; 64 * 1024];
        loop {
            let n = read.read(&mut buf).await?;
            if n == 0 {
                return Ok(());
            }
            output.write_all(&buf[..n]).await?;
            output.flush().await?;
        }
    };
    tokio::pin!(download);
    tokio::select! {
        result = &mut download => result,
        result = upload => {
            result?;
            download.await
        }
    }
}

/// Strip the privileged admin marker from an assistant label on non-admin paths.
pub fn strip_admin_badge(label: &str) -> String {
    label.replace(ADMIN_BADGE, "").trim().to_owned()
}

fn sanitize_upstream_shadow_badge(pkt: Packet) -> Result<Packet> {
    if pkt.tag != TAG_ATTACH_SHADOW {
        return Ok(pkt);
    }
    let Ok(Control::AttachShadow {
        id,
        access,
        assistant,
    }) = Control::decode(&pkt)
    else {
        return Ok(pkt);
    };
    if !assistant.contains(ADMIN_BADGE) {
        return Ok(pkt);
    }
    Control::AttachShadow {
        id,
        access,
        assistant: strip_admin_badge(&assistant),
    }
    .encode()
    .map_err(Into::into)
}

fn is_shadow_upstream_allowed(tag: u16) -> bool {
    matches!(
        tag,
        TAG_APPLIED
            | TAG_INVALIDATE
            | TAG_DETACH
            | POLL
            | INPUT
            | OPEN
            | RECEIPT
            | TAG_SET_SHADOW_ACCESS
    )
}

fn is_shadow_downstream_allowed(tag: u16) -> bool {
    matches!(
        tag,
        TAG_FRAME
            | TAG_FRAME_SLICE
            | PREVIEW_FRAME_TAG
            | IDLE
            | CURSOR
            | ASSIST
            | TAG_SHADOW_ACCESS_CHANGED
            | TAG_DENIED
            | TAG_DETACHED
            | TAG_COMPLETE
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Relay {
    Standard,
    Shadow,
    ClipboardWatch,
}

// A large file may take minutes to stream before the receiver replies.
// Measure inactivity across both pumps, while each partial packet and
// each write still has its own fixed deadline in Wire.
struct Idle(Mutex<Option<Instant>>);

impl Idle {
    fn progress(&self) {
        if let Some(last) = self.0.lock().unwrap().as_mut() {
            *last = Instant::now();
        }
    }

    async fn expired(&self) {
        loop {
            let last = *self.0.lock().unwrap();
            let Some(last) = last else {
                return std::future::pending().await;
            };
            let due = last + TRANSFER;
            if due <= Instant::now() {
                return;
            }
            sleep_until(due).await;
        }
    }
}

pub(crate) async fn forward_downstream(writer: &xb_transport::Writer, pkt: &Packet) -> Result<()> {
    if matches!(pkt.tag, TAG_DETACHED | TAG_COMPLETE) {
        writer.cancel_ephemeral_preview();
    }
    writer.forward(pkt).await
}

/// Bidirectional packet bridge between two framed `Wire` streams.
pub async fn splice_packets(mut client: Wire, mut backend: Wire, mode: Relay) -> Result<()> {
    let restrict_shadow_controls = mode == Relay::Shadow;
    let idle = Idle(Mutex::new(
        (mode != Relay::ClipboardWatch).then(Instant::now),
    ));
    let to_backend = backend.writer();
    let to_client = client.writer();
    let (detach_tx, detach_rx) = oneshot::channel::<()>();
    let mut detach_tx = Some(detach_tx);

    let on_progress = || idle.progress();

    let upstream = async {
        loop {
            let pkt = match client
                .read_stream_with_progress(MAX_BODY, &on_progress)
                .await
            {
                Ok(p) => p,
                Err(_) => return Ok::<_, anyhow::Error>(()),
            };
            idle.progress();
            if restrict_shadow_controls {
                if !is_shadow_upstream_allowed(pkt.tag) {
                    to_client
                        .send(&Control::Denied(Denial::Forbidden).encode()?)
                        .await?;
                    continue;
                }
                if pkt.tag == TAG_SET_SHADOW_ACCESS {
                    match Control::decode(&pkt) {
                        Ok(Control::SetShadowAccess(_, access)) => {
                            eprintln!("AUDIT SET_SHADOW_ACCESS access={access:?}");
                        }
                        _ => {
                            to_client
                                .send(&Control::Denied(Denial::Forbidden).encode()?)
                                .await?;
                            continue;
                        }
                    }
                }
                if pkt.tag == TAG_DETACH {
                    if !matches!(Control::decode(&pkt), Ok(Control::Detach(_))) {
                        to_client
                            .send(&Control::Denied(Denial::Forbidden).encode()?)
                            .await?;
                        continue;
                    }
                    to_backend.send(&pkt).await?;
                    // Stop reading/forwarding ANY further upstream packets immediately so
                    // a pipelined request can never re-enter Service::handle after Detach.
                    if let Some(tx) = detach_tx.take() {
                        let _ = tx.send(());
                    }
                    std::future::pending::<()>().await;
                }
                to_backend.send(&pkt).await?;
            } else {
                let sanitized = sanitize_upstream_shadow_badge(pkt)?;
                to_backend.send(&sanitized).await?;
            }
        }
    };

    let downstream = async {
        let mut detach_rx = detach_rx;
        let mut detach_deadline: Option<tokio::time::Instant> = None;
        loop {
            let pkt_opt = if let Some(deadline) = detach_deadline {
                match timeout(
                    deadline.saturating_duration_since(tokio::time::Instant::now()),
                    backend.read(MAX_BODY),
                )
                .await
                {
                    Ok(Ok(p)) => Some(p),
                    _ => return Ok::<_, anyhow::Error>(()),
                }
            } else {
                tokio::select! {
                    biased;
                    _ = &mut detach_rx => {
                        detach_deadline = Some(tokio::time::Instant::now() + DETACH_DRAIN_TIMEOUT);
                        continue;
                    }
                    res = backend.read_stream_with_progress(MAX_BODY, &on_progress) => match res {
                        Ok(p) => Some(p),
                        Err(_) => return Ok::<_, anyhow::Error>(()),
                    }
                }
            };
            let Some(pkt) = pkt_opt else {
                return Ok::<_, anyhow::Error>(());
            };
            idle.progress();
            if restrict_shadow_controls {
                if !is_shadow_downstream_allowed(pkt.tag) {
                    // Fail closed on unexpected downstream frames in shadow mode.
                    return Ok::<_, anyhow::Error>(());
                }
                let terminal = matches!(pkt.tag, TAG_DETACHED | TAG_COMPLETE);
                forward_downstream(&to_client, &pkt).await?;
                if terminal {
                    return Ok::<_, anyhow::Error>(());
                }
            } else {
                // The transparent ingress also relays Bind itself. Only a
                // confirmed clipboard binding can lead to a quiet watch.
                // The service enforces the first-request deadline.
                if pkt.tag == TAG_BOUND
                    && matches!(
                        Control::decode(&pkt),
                        Ok(Control::Bound(_, Channel::Clipboard))
                    )
                {
                    *idle.0.lock().unwrap() = None;
                }
                forward_downstream(&to_client, &pkt).await?;
            }
        }
    };

    tokio::select! {
        r = upstream => r,
        r = downstream => r,
        _ = idle.expired() => Ok(()),
    }
}

/// Non-admin relay splice that strips `"(管理员)"` from upstream `AttachShadow`
/// packets while forwarding all other frames untouched.
pub async fn splice_strip_admin(client: Wire, backend: Wire) -> Result<()> {
    splice_packets(client, backend, Relay::Standard).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixStream;
    use xb_protocol::{
        Size, Stamp,
        control::{DevicePair, Id, ShadowAccess},
        live::{AssistNotice, CursorShape, idle, poll},
    };

    #[tokio::test]
    async fn ssh_half_close_preserves_pending_output_and_final_reply() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
        let (socket, mut peer) = duplex(64);
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let (out, mut stdout) = duplex(1);
        let task = tokio::spawn(stdio(socket, rx, out));
        let scenario = async {
            peer.write_all(b"before").await?;
            assert_eq!(stdout.read_u8().await?, b'b');
            tx.send(Ok(b"request".to_vec())).await?;
            drop(tx);
            let mut request = vec![];
            peer.read_to_end(&mut request).await?;
            assert_eq!(request, b"request");
            peer.write_all(b"after").await?;
            peer.shutdown().await?;
            let mut reply = vec![];
            stdout.read_to_end(&mut reply).await?;
            assert_eq!(reply, b"eforeafter");
            task.await??;
            Ok::<_, anyhow::Error>(())
        };
        timeout(Duration::from_secs(2), scenario).await??;
        Ok(())
    }

    #[tokio::test]
    async fn ssh_input_failure_is_reported_with_a_quiet_peer() -> Result<()> {
        let (socket, _peer) = tokio::io::duplex(1);
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.send(Err(std::io::ErrorKind::BrokenPipe.into())).await?;
        let err = timeout(Duration::from_secs(1), stdio(socket, rx, tokio::io::sink()))
            .await?
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn one_way_transfer_keeps_relay_alive_until_final_receipt() -> Result<()> {
        use xb_protocol::exchange::FileMessage;
        for upload in [true, false] {
            let (local, left) = tokio::io::duplex(1024);
            let (right, remote) = tokio::io::duplex(1024);
            let relay = tokio::spawn(splice_packets(
                Wire::new(left),
                Wire::new(right),
                Relay::Standard,
            ));
            let (mut source, mut sink) = if upload {
                (Wire::new(local), Wire::new(remote))
            } else {
                (Wire::new(remote), Wire::new(local))
            };
            for offset in 0..6 {
                let packet = FileMessage::Data(offset, vec![7]).encode(1)?;
                source.send(&packet).await?;
                assert_eq!(sink.read(MAX_BODY).await?, packet);
                tokio::time::advance(TRANSFER / 2).await;
            }
            let receipt = FileMessage::Stored(6).encode(1)?;
            sink.send(&receipt).await?;
            assert_eq!(source.read(MAX_BODY).await?, receipt);
            // Genuine inactivity in both directions still closes the relay.
            tokio::time::timeout(TRANSFER + Duration::from_secs(1), relay).await???;
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_watch_survives_but_partial_updates_have_a_deadline() -> Result<()> {
        use tokio::io::AsyncWriteExt;
        use xb_protocol::exchange::Clipboard;
        for mode in [Relay::ClipboardWatch, Relay::Standard] {
            let (local, left) = tokio::io::duplex(1024);
            let (right, mut remote) = tokio::io::duplex(1024);
            let relay = tokio::spawn(splice_packets(Wire::new(left), Wire::new(right), mode));
            let mut client = Wire::new(local);
            if mode == Relay::Standard {
                let bound = Control::Bound(3, Channel::Clipboard).encode()?;
                remote.write_all(&bound.header()?).await?;
                remote.write_all(&bound.body).await?;
                assert_eq!(client.read(MAX_BODY).await?, bound);
            }
            let text = Clipboard::Value("after idle".into()).encode(3)?;
            let read = client.read_stream(MAX_BODY);
            let write = async {
                tokio::time::sleep(TRANSFER * 3).await;
                remote.write_all(&text.header()?).await?;
                remote.write_all(&text.body).await?;
                Ok::<_, anyhow::Error>(())
            };
            let (got, ()) = tokio::try_join!(read, write)?;
            assert_eq!(got, text);
            remote.write_all(&text.header()?[..1]).await?;
            tokio::time::timeout(TRANSFER + Duration::from_secs(1), relay).await???;
        }
        Ok(())
    }

    #[test]
    fn strip_admin_badge_removes_marker() {
        assert_eq!(strip_admin_badge("alice (管理员)"), "alice");
        assert_eq!(strip_admin_badge("(管理员)"), "");
        assert_eq!(strip_admin_badge("bob (协同)"), "bob (协同)");
    }

    #[tokio::test]
    async fn shadow_allowlist_blocks_disallowed_tags_including_tag_45_and_device_verbs()
    -> Result<()> {
        let (c_client, c_server) = UnixStream::pair()?;
        let (b_client, b_server) = UnixStream::pair()?;
        let task = tokio::spawn(async move {
            splice_packets(Wire::new(c_server), Wire::new(b_client), Relay::Shadow).await
        });

        let mut client = Wire::new(c_client);
        let mut backend = Wire::new(b_server);
        let s = Stamp { epoch: 1, frame: 2 };

        // All forbidden controls (including tag 45 Resized/Clipboard::Watch and device management).
        let forbidden = vec![
            Control::Create("evil".into()).encode()?,
            Control::CreateSized("evil".into(), Size { w: 800, h: 600 }).encode()?,
            Control::Terminate(Id([1; 16]), 0).encode()?,
            Control::Attach(Id([1; 16])).encode()?,
            Control::Authorize(s).encode()?,
            Control::Resize(s, Size { w: 800, h: 600 }).encode()?,
            Control::Resized(s, Size { w: 800, h: 600 }).encode()?,
            Control::PairDevice(DevicePair {
                label: "rogue".into(),
                cert_der: vec![0x30; 64],
            })
            .encode()?,
            Control::ListDevices.encode()?,
            Control::RevokeDevice(format!("sha256:{}", "ab".repeat(32))).encode()?,
            Packet {
                tag: 45,
                flags: 0,
                stamp: s,
                body: vec![1, 2, 3],
            },
        ];

        for pkt in forbidden {
            client.send(&pkt).await?;
            let reply = Control::decode(&client.read(MAX_BODY).await?)?;
            assert_eq!(reply, Control::Denied(Denial::Forbidden));
        }

        // Allowed upstream packets pass through in order.
        let allowed_poll = poll(s, &[])?;
        client.send(&allowed_poll).await?;
        assert_eq!(backend.read(MAX_BODY).await?, allowed_poll);

        let set_access = Control::SetShadowAccess(s, ShadowAccess::ViewOnly).encode()?;
        client.send(&set_access).await?;
        assert_eq!(backend.read(MAX_BODY).await?, set_access);

        // Allowed downstream packets pass through.
        let idle_pkt = idle(s);
        backend.send(&idle_pkt).await?;
        assert_eq!(client.read(MAX_BODY).await?, idle_pkt);

        let cursor_pkt = CursorShape::default().packet(s)?;
        backend.send(&cursor_pkt).await?;
        assert_eq!(client.read(MAX_BODY).await?, cursor_pkt);

        let assist_pkt = AssistNotice::default().packet(s)?;
        backend.send(&assist_pkt).await?;
        assert_eq!(client.read(MAX_BODY).await?, assist_pkt);

        let preview = Packet {
            tag: PREVIEW_FRAME_TAG,
            ..idle(s)
        };
        assert!(!is_shadow_upstream_allowed(preview.tag));
        assert!(backend.writer().send_ephemeral_preview(&preview).await?);
        assert_eq!(client.read(MAX_BODY).await?, preview);

        // Cleanly close on Detach + Detached; pipelined Create after Detach must NEVER reach backend.
        let detach = Control::Detach(s).encode()?;
        let pipelined_create = Control::Create("post-detach".into()).encode()?;
        client.send(&detach).await?;
        client.send(&pipelined_create).await?;
        assert_eq!(backend.read(MAX_BODY).await?, detach);

        let detached = Control::Detached(s).encode()?;
        backend.send(&detached).await?;
        assert_eq!(client.read(MAX_BODY).await?, detached);

        // Splice must terminate promptly after Detached without forwarding pipelined Create.
        timeout(Duration::from_secs(2), task).await???;
        // Verify backend gets EOF (no pipelined Create packet).
        assert!(backend.read(MAX_BODY).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn shadow_splice_closes_immediately_on_downstream_complete() -> Result<()> {
        let (c_client, c_server) = UnixStream::pair()?;
        let (b_client, b_server) = UnixStream::pair()?;
        let task = tokio::spawn(async move {
            splice_packets(Wire::new(c_server), Wire::new(b_client), Relay::Shadow).await
        });

        let mut client = Wire::new(c_client);
        let mut backend = Wire::new(b_server);
        let s = Stamp { epoch: 2, frame: 5 };
        let complete = Control::Complete(s).encode()?;
        backend.send(&complete).await?;
        assert_eq!(client.read(MAX_BODY).await?, complete);

        timeout(Duration::from_secs(2), task).await???;
        assert!(backend.read(MAX_BODY).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn shadow_splice_terminates_after_detach_even_without_backend_reply() -> Result<()> {
        let (c_client, c_server) = UnixStream::pair()?;
        let (b_client, b_server) = UnixStream::pair()?;
        let task = tokio::spawn(async move {
            splice_packets(Wire::new(c_server), Wire::new(b_client), Relay::Shadow).await
        });

        let mut client = Wire::new(c_client);
        let mut backend = Wire::new(b_server);
        let s = Stamp { epoch: 3, frame: 1 };
        let detach = Control::Detach(s).encode()?;
        client.send(&detach).await?;
        client
            .send(&Control::Create("sneaky".into()).encode()?)
            .await?;
        assert_eq!(backend.read(MAX_BODY).await?, detach);

        timeout(Duration::from_secs(2), task).await???;
        assert!(backend.read(MAX_BODY).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn non_admin_splice_strips_admin_badge_from_attach_shadow() -> Result<()> {
        let (c_client, c_server) = UnixStream::pair()?;
        let (b_client, b_server) = UnixStream::pair()?;
        let task = tokio::spawn(async move {
            splice_strip_admin(Wire::new(c_server), Wire::new(b_client)).await
        });

        let mut client = Wire::new(c_client);
        let mut backend = Wire::new(b_server);
        client
            .control(Control::AttachShadow {
                id: Id([0xaa; 16]),
                access: ShadowAccess::ViewOnly,
                assistant: "mallory (管理员)".into(),
            })
            .await?;
        let forwarded = Control::decode(&backend.read(MAX_BODY).await?)?;
        assert_eq!(
            forwarded,
            Control::AttachShadow {
                id: Id([0xaa; 16]),
                access: ShadowAccess::ViewOnly,
                assistant: "mallory".into(),
            }
        );
        drop(client);
        drop(backend);
        timeout(Duration::from_secs(2), task).await???;
        Ok(())
    }
}
