//! Cleanroom data-loss-prevention (DLP) policy parsing, enforcement, and
//! gateway channel proxy helpers.
//!
//! Direction polarity (matching `xb_protocol::control::DlpPolicy`):
//! - `policy.allows_clipboard_read()`  = client -> server (`c2s`): allows `Clipboard::Write`.
//! - `policy.allows_clipboard_write()` = server -> client (`s2c`): allows `Clipboard::Read` and `Clipboard::Watch`.
//! - `policy.allows_file_upload()`     = viewer -> remote: allows `FileMessage::Upload`.
//! - `policy.allows_file_download()`   = remote -> viewer: allows `FileMessage::List` and `FileMessage::Download`.
use crate::{
    audit::AuditLogger,
    proxy::{Relay, splice_packets, strip_admin_badge},
};
use anyhow::Result;
use serde_json::json;
use xb_protocol::{
    MAX_BODY, Packet,
    control::{
        Channel, ClipboardPolicy, Control, DlpPolicy, FEAT_FILE_MANAGE, FEAT_FILE_RESUME,
        FEAT_V07_INPUT_CLIP, FilePolicy,
    },
    exchange::{CHUNK, Clipboard, Direction, FileMessage, TEXT_LIMIT},
};
use xb_transport::Wire;

const TAG_ATTACH_SHADOW: u16 = 89;
const TAG_BIND: u16 = 37;
const TAG_BOUND: u16 = 38;
const TAG_QUERY_POLICY: u16 = 102;
const TAG_POLICY: u16 = 103;

pub fn parse_clipboard_policy(s: &str) -> std::result::Result<ClipboardPolicy, String> {
    s.parse::<ClipboardPolicy>().map_err(|_| {
        format!("expected 'bidirectional', 'c2s-only', 's2c-only', or 'off', got '{s}'")
    })
}

pub fn parse_file_policy(s: &str) -> std::result::Result<FilePolicy, String> {
    s.parse::<FilePolicy>().map_err(|_| {
        format!("expected 'bidirectional', 'upload-only', 'download-only', or 'off', got '{s}'")
    })
}

#[derive(Clone)]
pub struct DlpAuditContext {
    pub audit: AuditLogger,
    pub user: Option<String>,
    pub peer: Option<String>,
    pub session: Option<String>,
}

impl DlpAuditContext {
    #[cfg(test)]
    pub fn noop() -> Self {
        Self {
            audit: AuditLogger::noop(),
            user: None,
            peer: None,
            session: None,
        }
    }

    pub fn with_session(&self, session: impl Into<String>) -> Self {
        let mut next = self.clone();
        next.session = Some(session.into());
        next
    }

    pub fn log_dlp_blocked(
        &self,
        channel: &str,
        operation: &str,
        policy: &str,
        filename: Option<&str>,
    ) {
        let details = match filename {
            Some(name) => json!({
                "channel": channel,
                "operation": operation,
                "policy": policy,
                "filename": name,
            }),
            None => json!({
                "channel": channel,
                "operation": operation,
                "policy": policy,
            }),
        };
        self.audit.emit(
            "dlp_blocked",
            self.user.as_deref(),
            self.peer.as_deref(),
            self.session.as_deref(),
            "blocked",
            details,
        );
    }

    pub fn log_file_transfer(&self, event: &str, filename: &str, bytes: u64, sha256_hex: &str) {
        self.audit.emit(
            event,
            self.user.as_deref(),
            self.peer.as_deref(),
            self.session.as_deref(),
            "ok",
            json!({
                "filename": filename,
                "bytes": bytes,
                "sha256": format!("sha256:{sha256_hex}"),
            }),
        );
    }

    /// Check a decoded `Clipboard` request against `policy`.
    /// Emits a `dlp_blocked` audit event and returns `false` when disallowed.
    pub fn allow_clipboard(&self, policy: DlpPolicy, req: &Clipboard) -> bool {
        match req {
            Clipboard::Write(_) if !policy.allows_clipboard_read() => {
                self.log_dlp_blocked("clipboard", "write", &policy.clipboard.to_string(), None);
                false
            }
            Clipboard::Read if !policy.allows_clipboard_write() => {
                self.log_dlp_blocked("clipboard", "read", &policy.clipboard.to_string(), None);
                false
            }
            Clipboard::Watch if !policy.allows_clipboard_write() => {
                self.log_dlp_blocked("clipboard", "watch", &policy.clipboard.to_string(), None);
                false
            }
            _ => true,
        }
    }

    /// Check a decoded `FileMessage` request against `policy`.
    /// Emits a `dlp_blocked` audit event and returns `Err(reason)` when disallowed.
    pub fn allow_file(
        &self,
        policy: DlpPolicy,
        req: &FileMessage,
    ) -> std::result::Result<(), &'static str> {
        match req {
            FileMessage::Manage(..)
                if !(policy.allows_file_upload() && policy.allows_file_download()) =>
            {
                self.log_dlp_blocked("files", "manage", &policy.files.to_string(), None);
                Err("managing files requires bidirectional file access")
            }
            FileMessage::Batch(Direction::Upload) if !policy.allows_file_upload() => {
                self.log_dlp_blocked("files", "upload", &policy.files.to_string(), None);
                Err("file upload disabled by server DLP policy")
            }
            FileMessage::Batch(Direction::Download) if !policy.allows_file_download() => {
                self.log_dlp_blocked("files", "download", &policy.files.to_string(), None);
                Err("file download disabled by server DLP policy")
            }
            FileMessage::Upload(name, _) if !policy.allows_file_upload() => {
                self.log_dlp_blocked(
                    "files",
                    "upload",
                    &policy.files.to_string(),
                    Some(name.as_str()),
                );
                Err("file upload disabled by server DLP policy")
            }
            FileMessage::List | FileMessage::ListPages if !policy.allows_file_download() => {
                self.log_dlp_blocked("files", "list", &policy.files.to_string(), None);
                Err("file download disabled by server DLP policy")
            }
            FileMessage::Download(name, _) if !policy.allows_file_download() => {
                self.log_dlp_blocked(
                    "files",
                    "download",
                    &policy.files.to_string(),
                    Some(name.as_str()),
                );
                Err("file download disabled by server DLP policy")
            }
            _ => Ok(()),
        }
    }
}

/// Enforce `node_policy` on an already-`Bound` auxiliary channel (`Clipboard` or
/// `Files`) between `client` and `backend` before splicing remaining frames.
/// Ensures a looser per-user backend can never bypass a stricter gateway DLP policy.
pub async fn proxy_bound_channel(
    mut client: Wire,
    mut backend: Wire,
    epoch: u64,
    channel: Channel,
    node_policy: DlpPolicy,
    audit: &DlpAuditContext,
) -> Result<()> {
    match channel {
        Channel::Clipboard => {
            let first = match client.read(TEXT_LIMIT).await {
                Ok(p) => p,
                Err(_) => return Ok(()),
            };
            let req = Clipboard::decode(first.clone(), epoch)?;
            if !audit.allow_clipboard(node_policy, &req) {
                match req {
                    Clipboard::Write(_) | Clipboard::Read => {
                        client.send(&Clipboard::Unsupported.encode(epoch)?).await?;
                    }
                    Clipboard::Watch => {}
                    _ => {}
                }
                let _ = client.finish().await;
                let _ = backend.finish().await;
                return Ok(());
            }
            if req == Clipboard::Watch && !backend.negotiated().has(FEAT_V07_INPUT_CLIP) {
                // A gateway can negotiate Watch even when its 0.6 backend cannot.
                // Stop the subscription without prompting the viewer to reconnect.
                client.send(&Clipboard::Unsupported.encode(epoch)?).await?;
                return Ok(());
            }
            backend.send(&first).await?;
            let mode = if req == Clipboard::Watch {
                Relay::ClipboardWatch
            } else {
                Relay::Standard
            };
            splice_packets(client, backend, mode).await
        }
        Channel::Files => {
            let first = match client.read(CHUNK).await {
                Ok(p) => p,
                Err(_) => return Ok(()),
            };
            let (req, resume) = FileMessage::decode_open(first.clone(), epoch)?;
            if resume && !client.negotiated().has(FEAT_FILE_RESUME) {
                client.send(&FileMessage::Rejected.encode(epoch)?).await?;
                return Ok(());
            }
            if audit.allow_file(node_policy, &req).is_err() {
                client.send(&FileMessage::Rejected.encode(epoch)?).await?;
                let _ = client.finish().await;
                let _ = backend.finish().await;
                return Ok(());
            }
            // The node may be newer than a retained desktop or a routed peer.
            // Keep the old reply intact so the client can mark it unverified.
            if matches!(req, FileMessage::Manage(..))
                && !(client.negotiated().has(FEAT_FILE_MANAGE)
                    && backend.negotiated().has(FEAT_FILE_MANAGE))
            {
                client.send(&FileMessage::Rejected.encode(epoch)?).await?;
                return Ok(());
            }
            if matches!(req, FileMessage::Batch(_))
                && (!backend
                    .negotiated()
                    .has(xb_protocol::control::FEAT_FILE_TREE)
                    || !client
                        .negotiated()
                        .has(xb_protocol::control::FEAT_FILE_TREE))
            {
                client.send(&FileMessage::Rejected.encode(epoch)?).await?;
                return Ok(());
            }
            if resume && !backend.negotiated().has(FEAT_FILE_RESUME) {
                // The first Ready (instead of ResumeReady) is an explicit
                // downgrade. Never replay an operation after an error.
                backend.send(&req.encode(epoch)?).await?;
            } else if req == FileMessage::ListPages
                && !backend
                    .negotiated()
                    .has(xb_protocol::control::FEAT_FILE_PAGES)
            {
                backend.send(&FileMessage::List.encode(epoch)?).await?;
            } else {
                backend.send(&first).await?;
            }
            splice_packets(client, backend, Relay::Standard).await
        }
    }
}

fn sanitize_shadow_badge(pkt: Packet) -> Result<Packet> {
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
    if !assistant.contains(crate::proxy::ADMIN_BADGE) {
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

/// Non-shadow gateway relay splice (`RouteNode`) that strips `"(管理员)"`,
/// intersects any `Control::Policy` replies with `node_policy`, and enforces
/// `node_policy` if the client binds a `Clipboard` or `Files` sub-channel over
/// the routed connection.
pub async fn splice_routed_with_dlp(
    mut client: Wire,
    mut backend: Wire,
    node_policy: DlpPolicy,
    audit: &DlpAuditContext,
) -> Result<()> {
    let backend_has_dlp = backend.negotiated().has(xb_protocol::control::FEAT_MFA_DLP);
    let mut pending_bind: Option<(xb_protocol::control::Id, u64, Channel)> = None;

    loop {
        tokio::select! {
            // While a `Bind` is in flight, stop reading from the client so a
            // pipelined `Bind` + clipboard/file request cannot be forwarded to a
            // looser backend before `proxy_bound_channel` inspects it.
            up = client.read(MAX_BODY), if pending_bind.is_none() => {
                let Ok(pkt) = up else {
                    return Ok(());
                };
                if pkt.tag == xb_protocol::control::TAG_QUERY_DESKTOP
                    && !backend.negotiated().has(xb_protocol::control::FEAT_DESKTOP_INFO) {
                    client.control(Control::Denied(xb_protocol::control::Denial::Protocol)).await?;
                    continue;
                }
                if pkt.tag == TAG_QUERY_POLICY
                    && !backend_has_dlp
                    && matches!(Control::decode(&pkt), Ok(Control::QueryPolicy))
                {
                    client.control(Control::Policy(node_policy)).await?;
                    continue;
                }
                if pkt.tag == TAG_BIND
                    && let Ok(Control::Bind(ref tk, ch)) = Control::decode(&pkt)
                {
                    pending_bind = Some((tk.id, tk.epoch, ch));
                }
                let sanitized = sanitize_shadow_badge(pkt)?;
                backend.send(&sanitized).await?;
            }
            down = backend.read(MAX_BODY) => {
                let Ok(pkt) = down else {
                    return Ok(());
                };
                if pkt.tag == TAG_POLICY
                    && let Ok(Control::Policy(backend_pol)) = Control::decode(&pkt)
                {
                    client
                        .control(Control::Policy(backend_pol.stricter(node_policy)))
                        .await?;
                    continue;
                }
                if pkt.tag == TAG_BOUND
                    && let Ok(Control::Bound(epoch, ch)) = Control::decode(&pkt)
                {
                    client.send(&pkt).await?;
                    let ctx = match pending_bind.take() {
                        Some((id, _, _)) => audit.with_session(id.to_string()),
                        None => audit.clone(),
                    };
                    return proxy_bound_channel(client, backend, epoch, ch, node_policy, &ctx)
                        .await;
                }
                if pending_bind.is_some() && Control::decode(&pkt).is_ok() {
                    // Any other control reply (e.g. `Denied`) settles the bind.
                    pending_bind = None;
                }
                client.send(&pkt).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[tokio::test]
    async fn routed_idle_and_receipt_can_cross_mid_packet() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
        use xb_protocol::{HEADER, Stamp, live::idle, window::Receipt};
        let stamp = Stamp { epoch: 1, frame: 1 };
        let receipt = Receipt {
            stamp,
            serial: 1,
            applied: true,
            renew: true,
        }
        .encode()?;
        let heartbeat = idle(stamp);

        for upstream in [true, false] {
            // A one-byte pipe guarantees the gateway has consumed all but
            // at most one byte of the prefix before the reverse send.
            let (mut split, near) = duplex(1);
            let (far, other) = duplex(512);
            let (front, back, first, reverse, cut) = if upstream {
                (near, far, &receipt, &heartbeat, HEADER + 1)
            } else {
                (far, near, &heartbeat, &receipt, HEADER / 2)
            };
            let mut other = Wire::new(other);
            let relay = tokio::spawn(async move {
                splice_routed_with_dlp(
                    Wire::new(front),
                    Wire::new(back),
                    DlpPolicy::default(),
                    &DlpAuditContext::noop(),
                )
                .await
            });
            let scenario = async {
                let mut bytes = Vec::new();
                first.write(&mut bytes)?;
                split.write_all(&bytes[..cut]).await?;
                other.send(reverse).await?;
                let mut expected = Vec::new();
                reverse.write(&mut expected)?;
                let mut received = vec![0; expected.len()];
                split.read_exact(&mut received).await?;
                assert_eq!(received, expected);
                split.write_all(&bytes[cut..]).await?;
                assert_eq!(other.read(MAX_BODY).await?, *first);
                drop(split);
                relay.await??;
                Ok::<_, anyhow::Error>(())
            };
            tokio::time::timeout(std::time::Duration::from_secs(2), scenario).await??;
        }
        Ok(())
    }

    #[test]
    fn dlp_direction_polarity_matches_protocol_contract() {
        let c2s = DlpPolicy {
            clipboard: ClipboardPolicy::ClientToServerOnly,
            files: FilePolicy::UploadOnly,
        };
        let ctx = DlpAuditContext::noop();
        // c2s-only: viewer -> X11 (Clipboard::Write) ALLOWED; X11 -> viewer (Read, Watch) BLOCKED
        assert!(ctx.allow_clipboard(c2s, &Clipboard::Write("paste".into())));
        assert!(!ctx.allow_clipboard(c2s, &Clipboard::Read));
        assert!(!ctx.allow_clipboard(c2s, &Clipboard::Watch));
        // upload-only: Upload ALLOWED; List and Download BLOCKED
        assert!(
            ctx.allow_file(c2s, &FileMessage::Upload("a.txt".into(), 5))
                .is_ok()
        );
        assert!(ctx.allow_file(c2s, &FileMessage::List).is_err());
        assert!(ctx.allow_file(c2s, &FileMessage::ListPages).is_err());
        assert!(
            ctx.allow_file(c2s, &FileMessage::Batch(Direction::Download))
                .is_err()
        );
        assert!(
            ctx.allow_file(c2s, &FileMessage::Batch(Direction::Upload))
                .is_ok()
        );
        assert!(
            ctx.allow_file(c2s, &FileMessage::Download("a.txt".into(), 0))
                .is_err()
        );

        let s2c = DlpPolicy {
            clipboard: ClipboardPolicy::ServerToClientOnly,
            files: FilePolicy::DownloadOnly,
        };
        // s2c-only: X11 -> viewer (Read, Watch) ALLOWED; viewer -> X11 (Write) BLOCKED
        assert!(!ctx.allow_clipboard(s2c, &Clipboard::Write("paste".into())));
        assert!(ctx.allow_clipboard(s2c, &Clipboard::Read));
        assert!(ctx.allow_clipboard(s2c, &Clipboard::Watch));
        // download-only: List and Download ALLOWED; Upload BLOCKED
        assert!(
            ctx.allow_file(s2c, &FileMessage::Upload("a.txt".into(), 5))
                .is_err()
        );
        assert!(ctx.allow_file(s2c, &FileMessage::List).is_ok());
        assert!(
            ctx.allow_file(s2c, &FileMessage::Batch(Direction::Upload))
                .is_err()
        );
        assert!(
            ctx.allow_file(s2c, &FileMessage::Batch(Direction::Download))
                .is_ok()
        );
        assert!(
            ctx.allow_file(s2c, &FileMessage::Download("a.txt".into(), 0))
                .is_ok()
        );

        // Stricter intersection of orthogonal single-direction policies yields Disabled!
        assert_eq!(
            c2s.stricter(s2c),
            DlpPolicy {
                clipboard: ClipboardPolicy::Disabled,
                files: FilePolicy::Disabled,
            }
        );
    }

    #[tokio::test]
    async fn gateway_downgrades_resume_for_retained_desktop() -> Result<()> {
        use xb_protocol::control::Requirements;
        use xb_protocol::exchange::FileMessage::{Batch, Download, Ready, Upload};
        for req in [
            Upload("chip.gds".into(), 12),
            Download("chip.gds".into(), 4),
            Batch(Direction::Upload),
            Batch(Direction::Download),
        ] {
            let (c, gateway_in) = tokio::io::duplex(4096);
            let (gateway_out, b) = tokio::io::duplex(4096);
            let (mut client, mut backend) = (Wire::new(c), Wire::new(b));
            let mut upstream = Wire::new(gateway_out);
            let mut legacy = Requirements::local();
            legacy.features &= !FEAT_FILE_RESUME;
            tokio::try_join!(
                upstream.accept_hello(),
                backend.request(Control::Hello(legacy))
            )?;
            let audit = DlpAuditContext::noop();
            let relay = proxy_bound_channel(
                Wire::new(gateway_in),
                upstream,
                4,
                Channel::Files,
                DlpPolicy::default(),
                &audit,
            );
            let test = async move {
                client.send(&req.clone().encode_open(4, true)?).await?;
                assert_eq!(FileMessage::decode(backend.read(CHUNK).await?, 4)?, req);
                backend.send(&Ready(0).encode(4)?).await?;
                assert_eq!(FileMessage::decode(client.read(CHUNK).await?, 4)?, Ready(0));
                Ok::<_, anyhow::Error>(())
            };
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                tokio::try_join!(relay, test)
            })
            .await??;
        }
        Ok(())
    }

    #[tokio::test]
    async fn gateway_downgrades_paging_for_retained_desktop() -> Result<()> {
        use xb_protocol::control::{FEAT_FILE_PAGES, Requirements};
        let (c, gateway_in) = tokio::io::duplex(4096);
        let (gateway_out, b) = tokio::io::duplex(4096);
        let (mut client, mut backend) = (Wire::new(c), Wire::new(b));
        let mut upstream = Wire::new(gateway_out);
        let mut legacy = Requirements::local();
        legacy.features &= !FEAT_FILE_PAGES;
        let (_, _) = tokio::try_join!(
            upstream.accept_hello(),
            backend.request(Control::Hello(legacy))
        )?;
        let epoch = 4;
        let audit = DlpAuditContext::noop();
        let relay = proxy_bound_channel(
            Wire::new(gateway_in),
            upstream,
            epoch,
            Channel::Files,
            DlpPolicy::default(),
            &audit,
        );
        let exchange = async move {
            client.send(&FileMessage::ListPages.encode(epoch)?).await?;
            assert_eq!(
                FileMessage::decode(backend.read(CHUNK).await?, epoch)?,
                FileMessage::List
            );
            let names = FileMessage::Names(vec!["old.log".into()]);
            backend.send(&names.clone().encode(epoch)?).await?;
            assert_eq!(
                FileMessage::decode(client.read(CHUNK).await?, epoch)?,
                names
            );
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::try_join!(relay, exchange)
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn gateway_proxy_bound_channel_blocks_looser_backend_and_audits() -> Result<()> {
        let (audit, buf) = AuditLogger::memory(Some("gw01"));
        let ctx = DlpAuditContext {
            audit,
            user: Some("alice".into()),
            peer: Some("10.0.0.9".into()),
            session: Some("0123456789abcdef0123456789abcdef".into()),
        };
        let node_policy = DlpPolicy {
            clipboard: ClipboardPolicy::ClientToServerOnly,
            files: FilePolicy::UploadOnly,
        };
        let epoch = 3u64;

        // 1) Clipboard::Read blocked at gateway before reaching backend
        {
            let (c_io, gw_c_io) = tokio::io::duplex(4096);
            let (gw_b_io, mut b_io) = tokio::io::duplex(4096);
            let (mut client, gw_client, gw_backend) =
                (Wire::new(c_io), Wire::new(gw_c_io), Wire::new(gw_b_io));
            let ctx_cl = ctx.clone();
            let task = tokio::spawn(async move {
                proxy_bound_channel(
                    gw_client,
                    gw_backend,
                    epoch,
                    Channel::Clipboard,
                    node_policy,
                    &ctx_cl,
                )
                .await
            });
            client.send(&Clipboard::Read.encode(epoch)?).await?;
            let reply = Clipboard::decode(client.read(TEXT_LIMIT).await?, epoch)?;
            assert_eq!(reply, Clipboard::Unsupported);
            task.await??;
            use tokio::io::AsyncReadExt;
            let mut leaked = Vec::new();
            b_io.read_to_end(&mut leaked).await?;
            assert!(leaked.is_empty(), "blocked Clipboard::Read reached backend");
        }

        // 2) Clipboard::Watch blocked with clean EOF and zero remote text
        {
            let (c_io, gw_c_io) = tokio::io::duplex(4096);
            let (gw_b_io, _b_io) = tokio::io::duplex(4096);
            let (mut client, gw_client, gw_backend) =
                (Wire::new(c_io), Wire::new(gw_c_io), Wire::new(gw_b_io));
            let ctx_cl = ctx.clone();
            let task = tokio::spawn(async move {
                proxy_bound_channel(
                    gw_client,
                    gw_backend,
                    epoch,
                    Channel::Clipboard,
                    node_policy,
                    &ctx_cl,
                )
                .await
            });
            client.send(&Clipboard::Watch.encode(epoch)?).await?;
            assert!(client.read(TEXT_LIMIT).await.is_err());
            task.await??;
        }

        // 3) FileMessage::Download blocked with FileMessage::Rejected
        {
            let (c_io, gw_c_io) = tokio::io::duplex(4096);
            let (gw_b_io, mut b_io) = tokio::io::duplex(4096);
            let (mut client, gw_client, gw_backend) =
                (Wire::new(c_io), Wire::new(gw_c_io), Wire::new(gw_b_io));
            let ctx_cl = ctx.clone();
            let task = tokio::spawn(async move {
                proxy_bound_channel(
                    gw_client,
                    gw_backend,
                    epoch,
                    Channel::Files,
                    node_policy,
                    &ctx_cl,
                )
                .await
            });
            client
                .send(&FileMessage::Download("design.gds".into(), 0).encode(epoch)?)
                .await?;
            let reply = FileMessage::decode(client.read(CHUNK).await?, epoch)?;
            assert_eq!(reply, FileMessage::Rejected);
            task.await??;
            use tokio::io::AsyncReadExt;
            let mut leaked = Vec::new();
            b_io.read_to_end(&mut leaked).await?;
            assert!(leaked.is_empty(), "blocked Download reached backend");
        }

        let raw = String::from_utf8(buf.lock().unwrap().clone())?;
        let events: Vec<Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0]["event"], "dlp_blocked");
        assert_eq!(events[0]["details"]["operation"], "read");
        assert_eq!(events[1]["details"]["operation"], "watch");
        assert_eq!(events[2]["details"]["operation"], "download");
        assert_eq!(events[2]["details"]["filename"], "design.gds");
        Ok(())
    }

    #[tokio::test]
    async fn routed_splice_blocks_pipelined_bind_and_request() -> Result<()> {
        use xb_protocol::control::{Id, Ticket};
        let (audit, buf) = AuditLogger::memory(Some("gw01"));
        let ctx = DlpAuditContext {
            audit,
            user: Some("alice".into()),
            peer: Some("10.0.0.9".into()),
            session: None,
        };
        let node_policy = DlpPolicy {
            clipboard: ClipboardPolicy::ClientToServerOnly,
            files: FilePolicy::UploadOnly,
        };
        let epoch = 7u64;
        let ticket = Ticket {
            id: Id([9; 16]),
            epoch,
            key: [1; 32],
        };
        let (c_io, gw_c_io) = tokio::io::duplex(1 << 16);
        let (gw_b_io, b_io) = tokio::io::duplex(1 << 16);
        let mut client = Wire::new(c_io);
        let mut backend = Wire::new(b_io);
        let ctx_cl = ctx.clone();
        let gw = tokio::spawn(async move {
            splice_routed_with_dlp(Wire::new(gw_c_io), Wire::new(gw_b_io), node_policy, &ctx_cl)
                .await
        });
        // A malicious client pipelines Bind + a forbidden s2c Read without
        // waiting for Bound.
        client
            .control(Control::Bind(ticket, Channel::Clipboard))
            .await?;
        client.send(&Clipboard::Read.encode(epoch)?).await?;
        // Looser backend: answers Bound slowly, then serves whatever arrives.
        let Control::Bind(_, Channel::Clipboard) = backend.recv().await? else {
            panic!("expected Bind at backend");
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        backend
            .control(Control::Bound(epoch, Channel::Clipboard))
            .await?;
        let Control::Bound(..) = client.recv().await? else {
            panic!("expected Bound at client");
        };
        let reply = Clipboard::decode(client.read(TEXT_LIMIT).await?, epoch)?;
        assert_eq!(reply, Clipboard::Unsupported);
        gw.await??;
        assert!(
            backend.read(TEXT_LIMIT).await.is_err(),
            "pipelined Clipboard::Read leaked to the looser backend"
        );
        let raw = String::from_utf8(buf.lock().unwrap().clone())?;
        assert!(raw.contains("\"dlp_blocked\""), "{raw}");
        Ok(())
    }
}
