//! Hardened bidirectional packet splicers between framed `Wire` streams.
//!
//! - When `restrict_shadow_controls` is `true`, enforces a strict packet-tag
//!   allowlist in both directions (never allowing `Authorize`, `Bind`, `Resize`,
//!   `Resized`/`Clipboard::Watch` tag 45, `PairDevice`, `RevokeDevice`, `Create*`,
//!   `Terminate`, or `Attach`) and terminates the splice immediately once
//!   `Control::Detach` / `Control::Detached` / `Control::Complete` is observed so
//!   a shadow client can never re-enter the authenticated `Service::handle` loop.
//! - On non-admin relay paths (`splice_strip_admin`), strips `"(管理员)"` from
//!   `Control::AttachShadow.assistant` so only `serve_admin_shadow_proxy` can
//!   assert `is_admin = true` to a user backend.
use anyhow::Result;
use std::time::Duration;
use tokio::{sync::oneshot, time::timeout};
use xb_protocol::{
    MAX_BODY, Packet,
    control::{Control, Denial},
    live::{ASSIST, CURSOR, IDLE, INPUT, POLL},
    window::{OPEN, RECEIPT},
};
use xb_transport::Wire;

pub const ADMIN_BADGE: &str = "(管理员)";

const TAG_FRAME: u16 = 1;
const TAG_APPLIED: u16 = 2;
const TAG_INVALIDATE: u16 = 3;
const TAG_DETACH: u16 = 25;
const TAG_DETACHED: u16 = 26;
const TAG_COMPLETE: u16 = 29;
const TAG_DENIED: u16 = 30;
const TAG_ATTACH_SHADOW: u16 = 89;
const TAG_SET_SHADOW_ACCESS: u16 = 90;
const TAG_SHADOW_ACCESS_CHANGED: u16 = 91;

const DETACH_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);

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
            | IDLE
            | CURSOR
            | ASSIST
            | TAG_SHADOW_ACCESS_CHANGED
            | TAG_DENIED
            | TAG_DETACHED
            | TAG_COMPLETE
    )
}

/// Bidirectional packet bridge between two framed `Wire` streams.
///
/// When `restrict_shadow_controls` is `true`, only the strict shadow allowlist
/// is forwarded and any `Detach` / `Detached` / `Complete` closes the splice.
/// When `false`, upstream `AttachShadow.assistant` has `"(管理员)"` stripped so
/// non-admin callers can never spoof administrator privileges.
pub async fn splice_packets(
    mut client: Wire,
    mut backend: Wire,
    restrict_shadow_controls: bool,
) -> Result<()> {
    let to_backend = backend.writer();
    let to_client = client.writer();
    let (detach_tx, detach_rx) = oneshot::channel::<()>();
    let mut detach_tx = Some(detach_tx);

    let upstream = async {
        loop {
            let pkt = match client.read(MAX_BODY).await {
                Ok(p) => p,
                Err(_) => return Ok::<_, anyhow::Error>(()),
            };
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
                    res = backend.read(MAX_BODY) => match res {
                        Ok(p) => Some(p),
                        Err(_) => return Ok::<_, anyhow::Error>(()),
                    }
                }
            };
            let Some(pkt) = pkt_opt else {
                return Ok::<_, anyhow::Error>(());
            };
            if restrict_shadow_controls {
                if !is_shadow_downstream_allowed(pkt.tag) {
                    // Fail closed on unexpected downstream frames in shadow mode.
                    return Ok::<_, anyhow::Error>(());
                }
                let terminal = matches!(pkt.tag, TAG_DETACHED | TAG_COMPLETE);
                to_client.send(&pkt).await?;
                if terminal {
                    return Ok::<_, anyhow::Error>(());
                }
            } else {
                to_client.send(&pkt).await?;
            }
        }
    };

    tokio::select! {
        r = upstream => r,
        r = downstream => r,
    }
}

/// Non-admin relay splice that strips `"(管理员)"` from upstream `AttachShadow`
/// packets while forwarding all other frames untouched.
pub async fn splice_strip_admin(client: Wire, backend: Wire) -> Result<()> {
    splice_packets(client, backend, false).await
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
            splice_packets(Wire::new(c_server), Wire::new(b_client), true).await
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
            splice_packets(Wire::new(c_server), Wire::new(b_client), true).await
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
            splice_packets(Wire::new(c_server), Wire::new(b_client), true).await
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
