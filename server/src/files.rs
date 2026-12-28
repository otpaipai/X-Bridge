//! File operations are relative to directory descriptors opened on creation
//! of this private session. A transfer never evaluates a peer-supplied path.
use crate::dlp::DlpAuditContext;
mod manage;
mod tree;
use anyhow::{Result, bail, ensure};
use rustix::fs::{AtFlags, Dir, Mode, OFlags, RenameFlags, openat, renameat_with, unlinkat};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io,
    os::unix::fs::MetadataExt,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::watch,
};
use xb_protocol::{
    control::{DlpPolicy, FEAT_FILE_PAGES, FEAT_FILE_RESUME},
    exchange::{ENTRIES, FILE_LIMIT, FileMessage, MAX_LISTING, PageEnd, check_name},
};
use xb_transport::transfer::{Stream, partial_name};

#[derive(Clone)]
pub struct Folders {
    pub inbox: Arc<File>,
    pub outbox: Arc<File>,
}

impl Folders {
    fn open(&self, name: &str) -> Result<(File, u64)> {
        check_name(name)?;
        let file = File::from(openat(
            &*self.outbox,
            name,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let meta = file.metadata()?;
        ensure!(
            meta.is_file()
                && meta.nlink() == 1
                && meta.len() <= FILE_LIMIT
                && meta.uid() == rustix::process::getuid().as_raw(),
            "ineligible outbox file"
        );
        Ok((file, meta.len()))
    }
    /// A single directory pass avoids rescanning or using unstable readdir
    /// offsets between pages. Recheck eligibility when a name is downloaded.
    fn list(&self, budget: usize) -> Result<(Vec<String>, bool)> {
        let mut names = vec![];
        let mut scanned = 0;
        let mut truncated = false;
        for entry in Dir::read_from(&*self.outbox)? {
            let entry = entry?;
            if matches!(entry.file_name().to_bytes(), b"." | b"..") {
                continue;
            }
            if scanned == budget {
                truncated = true;
                break;
            }
            scanned += 1;
            if let Ok(name) = entry.file_name().to_str()
                && self.open(name).is_ok()
            {
                names.push(name.to_string());
            }
        }
        names.sort_unstable();
        names.dedup();
        Ok((names, truncated))
    }
    fn create(&self, name: &str, cache: Option<(Arc<File>, String)>) -> Result<(Pending, File)> {
        check_name(name)?;
        // Early refusal is a convenience. NOREPLACE at commit handles races.
        match rustix::fs::statat(&*self.inbox, name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => {}
            _ => bail!("destination already exists or is unavailable"),
        }
        let (dir, stage, persistent) = if let Some((root, key)) = cache {
            (root, partial_name(key.as_bytes()), true)
        } else {
            let key = getrandom::u64().map_err(|_| anyhow::anyhow!("random source unavailable"))?;
            (self.inbox.clone(), format!(".xb-{key:016x}.part"), false)
        };
        let flags = OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let file = File::from(
            match openat(
                &*dir,
                stage.as_str(),
                flags | OFlags::CREATE | OFlags::EXCL,
                Mode::RUSR | Mode::WUSR,
            ) {
                Err(rustix::io::Errno::EXIST) if persistent => {
                    openat(&*dir, stage.as_str(), flags, Mode::empty())?
                }
                result => result?,
            },
        );
        let lock = if persistent {
            file.try_lock()?;
            let meta = file.metadata()?;
            ensure!(
                meta.is_file()
                    && meta.nlink() == 1
                    && meta.uid() == rustix::process::getuid().as_raw()
                    && meta.mode() & 0o7777 == 0o600
                    && meta.len() <= FILE_LIMIT,
                "invalid upload checkpoint"
            );
            Some(file.try_clone()?)
        } else {
            None
        };
        Ok((
            Pending {
                dir,
                destination: self.inbox.clone(),
                stage: Some(stage),
                lock,
            },
            file,
        ))
    }
}

struct Pending {
    dir: Arc<File>,
    destination: Arc<File>,
    stage: Option<String>,
    // Keep the lock through publication. A nested file is cached outside
    // the transient folder so cancelling the folder can still remove it.
    lock: Option<File>,
}
impl Pending {
    fn commit(mut self, name: &str, active: &watch::Receiver<bool>) -> Result<()> {
        let active = active.borrow();
        ensure!(*active, "controller disconnected");
        let stage = self.stage.as_deref().unwrap();
        if let Some(file) = &self.lock {
            let current = rustix::fs::statat(&*self.dir, stage, AtFlags::SYMLINK_NOFOLLOW)?;
            let meta = file.metadata()?;
            ensure!(
                meta.nlink() == 1 && current.st_ino == meta.ino() && current.st_dev == meta.dev(),
                "upload checkpoint changed"
            );
        }
        renameat_with(
            &*self.dir,
            stage,
            &*self.destination,
            name,
            RenameFlags::NOREPLACE,
        )?;
        self.stage = None;
        Ok(())
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(name) = self.stage.take() {
            if let Some(lock) = &self.lock
                && !lock.metadata().is_ok_and(|m| m.len() == 0)
            {
                return;
            }
            let _ = unlinkat(&*self.dir, name.as_str(), AtFlags::empty());
        }
    }
}

struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
}

impl<W> HashingWriter<W> {
    fn new(inner: W, hasher: Sha256) -> Self {
        Self { inner, hasher }
    }

    fn into_parts(self) -> (W, String) {
        (self.inner, hex_digest(&self.hasher.finalize()))
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for HashingWriter<W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_write(cx, buf) {
            Poll::Ready(Ok(n)) => {
                if n > 0 {
                    this.hasher.update(&buf[..n]);
                }
                Poll::Ready(Ok(n))
            }
            other => other,
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
    remaining: u64,
}

impl<R> HashingReader<R> {
    fn new(inner: R, expected_size: u64, hasher: Sha256) -> Self {
        Self {
            inner,
            hasher,
            remaining: expected_size,
        }
    }

    fn finalize_hex(self) -> String {
        hex_digest(&self.hasher.finalize())
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for HashingReader<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                let filled = buf.filled();
                if filled.len() > before && this.remaining > 0 {
                    let newly_read = &filled[before..];
                    let take = (newly_read.len() as u64).min(this.remaining) as usize;
                    this.hasher.update(&newly_read[..take]);
                    this.remaining -= take as u64;
                }
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

fn hex_digest(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub async fn serve_with_policy(
    stream: &mut Stream<'_>,
    folders: Folders,
    active: &watch::Receiver<bool>,
    policy: DlpPolicy,
    audit: &DlpAuditContext,
) -> Result<()> {
    use FileMessage::*;
    let (msg, resume) = FileMessage::decode_open(
        stream.wire.read(xb_protocol::exchange::CHUNK).await?,
        stream.epoch,
    )?;
    ensure!(
        !resume || stream.wire.negotiated().has(FEAT_FILE_RESUME),
        "resume not negotiated"
    );
    if let Err(reason) = audit.allow_file(policy, &msg) {
        bail!("{reason}");
    }
    match msg {
        List | ListPages => {
            let pages = msg == ListPages && stream.wire.negotiated().has(FEAT_FILE_PAGES);
            let budget = if pages { MAX_LISTING } else { 4096 };
            let (mut names, truncated) =
                tokio::task::spawn_blocking(move || folders.list(budget)).await??;
            if !pages {
                // A legacy client cannot distinguish a short list from a complete one.
                ensure!(
                    !truncated && names.len() <= ENTRIES,
                    "Outbox needs a client with paging support"
                );
                return stream.send(Names(names)).await;
            }
            let mut iter = names.drain(..);
            loop {
                ensure!(*active.borrow(), "controller detached");
                let page = iter.by_ref().take(ENTRIES).collect();
                let end = if iter.len() != 0 {
                    PageEnd::More
                } else if truncated {
                    PageEnd::Truncated
                } else {
                    PageEnd::Complete
                };
                stream.send(Page(page, end)).await?;
                if end != PageEnd::More {
                    return Ok(());
                }
            }
        }
        Manage(area, path) => manage::serve(stream, folders, active, audit, area, path).await,
        Batch(direction) => tree::serve(stream, folders, active, audit, direction, resume).await,
        _ => {
            transfer(
                stream,
                folders,
                active,
                audit,
                msg,
                FileContext {
                    path: &[],
                    resume,
                    staged: None,
                },
            )
            .await
        }
    }
}

type UploadReceipts = Vec<(String, u64, String)>;

struct FileContext<'a> {
    path: &'a [String],
    resume: bool,
    staged: Option<(&'a Arc<File>, &'a mut UploadReceipts)>,
}

async fn transfer(
    stream: &mut Stream<'_>,
    folders: Folders,
    active: &watch::Receiver<bool>,
    audit: &DlpAuditContext,
    msg: FileMessage,
    FileContext {
        path,
        resume,
        staged,
    }: FileContext<'_>,
) -> Result<()> {
    use FileMessage::*;
    // Only audit the portable path relative to the exchange root.
    // The storage layer continues to receive one validated component.
    let relative = |leaf: &str| {
        if path.is_empty() {
            leaf.to_owned()
        } else {
            format!("{}/{leaf}", path.join("/"))
        }
    };
    match msg {
        Upload(name, size) => {
            let create_name = name.clone();
            let create_folders = folders.clone();
            let cache = resume.then(|| {
                (
                    staged
                        .as_ref()
                        .map_or(&folders.inbox, |(root, _)| *root)
                        .clone(),
                    relative(&name),
                )
            });
            let (pending, file) =
                tokio::task::spawn_blocking(move || create_folders.create(&create_name, cache))
                    .await??;
            let mut file = tokio::fs::File::from_std(file);
            let prefix = if resume {
                stream.send(ResumeReady(size)).await?;
                stream.receiver_prefix(&mut file, size, None).await?
            } else {
                stream.send(Ready(size)).await?;
                Default::default()
            };
            let mut output = HashingWriter::new(file, prefix.hash);
            stream
                .collect_from(&mut output, size, prefix.offset, |_, _| {})
                .await?;
            let (raw_output, sha256_hex) = output.into_parts();
            raw_output.sync_all().await?;
            drop(raw_output);
            let commit_name = name.clone();
            let active_rx = active.clone();
            tokio::task::spawn_blocking(move || pending.commit(&commit_name, &active_rx)).await??;
            if let Some((_, logs)) = staged {
                logs.push((relative(&name), size, sha256_hex));
            } else {
                audit.log_file_transfer("file_upload", &relative(&name), size, &sha256_hex);
            }
            stream.send(Stored(size)).await
        }
        Download(name, mbps) => {
            let open_name = name.clone();
            let open_folders = folders.clone();
            let (file, size) =
                tokio::task::spawn_blocking(move || open_folders.open(&open_name)).await??;
            let mut file = tokio::fs::File::from_std(file);
            let prefix = if resume {
                stream.send(ResumeReady(size)).await?;
                stream.sender_prefix(&mut file, size).await?
            } else {
                stream.send(Ready(size)).await?;
                Default::default()
            };
            let mut input = HashingReader::new(file, size - prefix.offset, prefix.hash);
            stream
                .transmit_from(&mut input, size, prefix.offset, mbps, |_, _| {})
                .await?;
            let sha256_hex = input.finalize_hex();
            audit.log_file_transfer("file_download", &relative(&name), size, &sha256_hex);
            // A portable SSH client can tear down the channel immediately
            // on exit. Echo the receipt so the last upload of control bytes
            // is known to have reached this endpoint before it disconnects.
            stream.send(Stored(size)).await
        }
        _ => bail!("expected a file request"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::AuditLogger;
    use serde_json::Value;
    use std::{fs, os::unix::fs::DirBuilderExt};
    use xb_protocol::control::{ClipboardPolicy, FilePolicy};
    use xb_transport::Wire;

    #[tokio::test]
    async fn file_policy_enforces_directions_and_records_streaming_sha256() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("xb-files-dlp-{}", getrandom::u64().unwrap_or(55)));
        let inbox_dir = root.join("Inbox");
        let outbox_dir = root.join("Outbox");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&inbox_dir)?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&outbox_dir)?;

        // Seed an outbox file spanning >1 chunk (> 64 KiB) to test multi-chunk streaming SHA-256.
        let out_payload: Vec<u8> = (0..150_000u32).map(|i| (i % 251) as u8).collect();
        let expected_out_sha = format!("sha256:{}", hex_digest(&Sha256::digest(&out_payload)));
        fs::write(outbox_dir.join("netlist.sp"), &out_payload)?;

        let folders = Folders {
            inbox: Arc::new(File::open(&inbox_dir)?),
            outbox: Arc::new(File::open(&outbox_dir)?),
        };
        let (names, truncated) = folders.list(1)?;
        assert_eq!(names, ["netlist.sp"]);
        assert!(!truncated);
        fs::write(outbox_dir.join("extra"), b"")?;
        assert!(folders.list(1)?.1);
        fs::remove_file(outbox_dir.join("extra"))?;
        let (_alive_tx, active_rx) = watch::channel(true);
        let (audit, buf) = AuditLogger::memory(Some("cad01"));
        let ctx = DlpAuditContext {
            audit,
            user: Some("alice".into()),
            peer: Some("10.0.0.8".into()),
            session: Some("22222222222222222222222222222222".into()),
        };
        let epoch = 5u64;

        // 1) upload-only: Upload succeeds + logs exact SHA-256; List & Download fail + log dlp_blocked
        let upload_only = DlpPolicy {
            clipboard: ClipboardPolicy::Bidirectional,
            files: FilePolicy::UploadOnly,
        };
        let in_payload: Vec<u8> = (0..140_000u32).map(|i| ((i * 7) % 253) as u8).collect();
        let expected_in_sha = format!("sha256:{}", hex_digest(&Sha256::digest(&in_payload)));
        {
            let (c_io, s_io) = tokio::io::duplex(256 * 1024);
            let (mut c_wire, mut s_wire) = (Wire::new(c_io), Wire::new(s_io));
            let f_cl = folders.clone();
            let a_cl = active_rx.clone();
            let ctx_cl = ctx.clone();
            let srv = tokio::spawn(async move {
                let mut st = Stream {
                    wire: &mut s_wire,
                    epoch,
                };
                serve_with_policy(&mut st, f_cl, &a_cl, upload_only, &ctx_cl).await
            });
            let mut cli = Stream {
                wire: &mut c_wire,
                epoch,
            };
            cli.send(FileMessage::Upload(
                "layout.gds".into(),
                in_payload.len() as u64,
            ))
            .await?;
            assert_eq!(
                cli.receive().await?,
                FileMessage::Ready(in_payload.len() as u64)
            );
            let mut cursor = io::Cursor::new(in_payload.clone());
            cli.transmit(&mut cursor, in_payload.len() as u64, 0, |_, _| {})
                .await?;
            srv.await??;
            assert_eq!(fs::read(inbox_dir.join("layout.gds"))?, in_payload);
        }

        for blocked_msg in [
            FileMessage::List,
            FileMessage::ListPages,
            FileMessage::Download("netlist.sp".into(), 0),
        ] {
            let (c_io, s_io) = tokio::io::duplex(16 * 1024);
            let (mut c_wire, mut s_wire) = (Wire::new(c_io), Wire::new(s_io));
            let f_cl = folders.clone();
            let a_cl = active_rx.clone();
            let ctx_cl = ctx.clone();
            let srv = tokio::spawn(async move {
                let mut st = Stream {
                    wire: &mut s_wire,
                    epoch,
                };
                let res = serve_with_policy(&mut st, f_cl, &a_cl, upload_only, &ctx_cl).await;
                if res.is_err() {
                    let _ = st.send(FileMessage::Rejected).await;
                }
                res
            });
            let mut cli = Stream {
                wire: &mut c_wire,
                epoch,
            };
            cli.send(blocked_msg).await?;
            assert!(cli.receive().await.is_err());
            assert!(srv.await?.is_err());
        }

        // 2) download-only: Upload blocked; List & Download succeed + log exact SHA-256
        let download_only = DlpPolicy {
            clipboard: ClipboardPolicy::Bidirectional,
            files: FilePolicy::DownloadOnly,
        };
        {
            let (c_io, s_io) = tokio::io::duplex(16 * 1024);
            let (mut c_wire, mut s_wire) = (Wire::new(c_io), Wire::new(s_io));
            let f_cl = folders.clone();
            let a_cl = active_rx.clone();
            let ctx_cl = ctx.clone();
            let srv = tokio::spawn(async move {
                let mut st = Stream {
                    wire: &mut s_wire,
                    epoch,
                };
                let res = serve_with_policy(&mut st, f_cl, &a_cl, download_only, &ctx_cl).await;
                if res.is_err() {
                    let _ = st.send(FileMessage::Rejected).await;
                }
                res
            });
            let mut cli = Stream {
                wire: &mut c_wire,
                epoch,
            };
            cli.send(FileMessage::Upload("blocked.txt".into(), 4))
                .await?;
            assert!(cli.receive().await.is_err());
            assert!(srv.await?.is_err());
        }
        {
            let (c_io, s_io) = tokio::io::duplex(256 * 1024);
            let (mut c_wire, mut s_wire) = (Wire::new(c_io), Wire::new(s_io));
            let f_cl = folders.clone();
            let a_cl = active_rx.clone();
            let ctx_cl = ctx.clone();
            let srv = tokio::spawn(async move {
                let mut st = Stream {
                    wire: &mut s_wire,
                    epoch,
                };
                serve_with_policy(&mut st, f_cl, &a_cl, download_only, &ctx_cl).await
            });
            let mut cli = Stream {
                wire: &mut c_wire,
                epoch,
            };
            cli.send(FileMessage::Download("netlist.sp".into(), 0))
                .await?;
            let FileMessage::Ready(sz) = cli.receive().await? else {
                panic!("expected Ready");
            };
            assert_eq!(sz, out_payload.len() as u64);
            let mut collected = Vec::new();
            cli.collect(&mut collected, sz, |_, _| {}).await?;
            cli.send(FileMessage::Stored(sz)).await?;
            assert_eq!(cli.receive().await?, FileMessage::Stored(sz));
            srv.await??;
            assert_eq!(collected, out_payload);
        }

        let raw = String::from_utf8(buf.lock().unwrap().clone())?;
        let records: Vec<Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(records.len(), 6);
        assert_eq!(records[0]["event"], "file_upload");
        assert_eq!(records[0]["details"]["filename"], "layout.gds");
        assert_eq!(records[0]["details"]["bytes"], in_payload.len());
        assert_eq!(records[0]["details"]["sha256"], expected_in_sha);

        assert_eq!(records[1]["event"], "dlp_blocked");
        assert_eq!(records[1]["details"]["operation"], "list");
        assert_eq!(records[2]["event"], "dlp_blocked");
        assert_eq!(records[2]["details"]["operation"], "list");
        assert_eq!(records[3]["event"], "dlp_blocked");
        assert_eq!(records[3]["details"]["operation"], "download");
        assert_eq!(records[4]["event"], "dlp_blocked");
        assert_eq!(records[4]["details"]["operation"], "upload");

        assert_eq!(records[5]["event"], "file_download");
        assert_eq!(records[5]["details"]["filename"], "netlist.sp");
        assert_eq!(records[5]["details"]["bytes"], out_payload.len());
        assert_eq!(records[5]["details"]["sha256"], expected_out_sha);

        // A nested upload is only visible (including its audit receipt)
        // when its root has been closed. A batch cannot change direction.
        use xb_protocol::exchange::{Direction, FileMessage::*};
        for commit in [false, true] {
            let (a, b) = tokio::io::duplex(256 * 1024);
            let (mut sender, mut receiver) = (Wire::new(a), Wire::new(b));
            let f = folders.clone();
            let active = active_rx.clone();
            let log = ctx.clone();
            let srv = tokio::spawn(async move {
                let mut stream = Stream {
                    wire: &mut receiver,
                    epoch,
                };
                serve_with_policy(&mut stream, f, &active, upload_only, &log).await
            });
            let mut client = Stream {
                wire: &mut sender,
                epoch,
            };
            for message in [
                Batch(Direction::Upload),
                Enter("library".into()),
                Enter("cell".into()),
                Upload("layout.gds".into(), 0),
            ] {
                client.send(message).await?;
                assert_eq!(client.receive().await?, Ready(0));
            }
            client
                .transmit(&mut tokio::io::empty(), 0, 0, |_, _| {})
                .await?;
            assert!(!inbox_dir.join("library").exists());
            assert_eq!(
                buf.lock().unwrap().iter().filter(|&&b| b == b'\n').count(),
                6
            );
            if !commit {
                client.send(Download("netlist.sp".into(), 0)).await?;
                assert!(srv.await?.is_err());
                continue;
            }
            for _ in 0..2 {
                client.send(Leave).await?;
                assert_eq!(client.receive().await?, Ready(0));
            }
            client.send(End(0)).await?;
            assert_eq!(client.receive().await?, Stored(0));
            srv.await??;
            assert!(inbox_dir.join("library/cell/layout.gds").is_file());
            let records = String::from_utf8(buf.lock().unwrap().clone())?;
            let record: Value = serde_json::from_str(records.lines().last().unwrap())?;
            assert_eq!(record["details"]["filename"], "library/cell/layout.gds");
        }
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
