//! Files are moved only on an explicit user action. Neither peer can
//! unilaterally select a path on the other computer.
mod batch;
mod checkpoint;
mod manage;
use crate::connection::Connection;
use crate::live::View;
use anyhow::{Context, Result, bail, ensure};
pub use batch::{Directory, Selection, folder_components};
pub use manage::{Management, Selected};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
pub use xb_protocol::exchange::{Area, Change};
use xb_protocol::{
    control::{Channel, FEAT_FILE_PAGES, Id, Ticket},
    exchange::{FILE_LIMIT, FileMessage, MAX_LISTING, PageEnd, check_name},
};
use xb_transport::{Wire, transfer::Stream};

pub enum Request {
    List,
    Browse(Vec<String>),
    Manage(Area, Vec<String>, Option<Selected>),
    Edit(Selected, Change),
    SendMany(Vec<PathBuf>),
    Fetch(Selection),
    Send(PathBuf),
    Receive { name: String, destination: PathBuf },
}

pub enum Outcome {
    Names(Listing),
    Directory(Directory),
    Edited(Area, Vec<String>),
    Batch {
        files: usize,
        directories: usize,
        bytes: u64,
        resumed: u64,
    },
    Complete {
        bytes: u64,
        resumed: u64,
    },
}

#[derive(Default)]
pub struct Listing {
    pub names: Vec<String>,
    /// Old backends sent a prefix without an end marker.
    pub complete: Option<bool>,
}

impl Listing {
    fn append(&mut self, reply: FileMessage, paged: bool) -> Result<bool> {
        let (page, end) = match reply {
            FileMessage::Names(names) if self.names.is_empty() => {
                // A new gateway may still be forwarding to an old desktop.
                self.names = names;
                return Ok(true);
            }
            FileMessage::Page(page, end) if paged => (page, end),
            _ => bail!("expected an Outbox page"),
        };
        ensure!(
            self.names.len() + page.len() <= MAX_LISTING
                && (end != PageEnd::More || self.names.len() + page.len() < MAX_LISTING)
                && (self.names.is_empty() || !page.is_empty()),
            "invalid Outbox listing size"
        );
        for name in page {
            ensure!(
                self.names.last().is_none_or(|prev| prev < &name),
                "unordered Outbox listing"
            );
            self.names.push(name);
        }
        if end == PageEnd::More {
            return Ok(false);
        }
        self.complete = Some(end == PageEnd::Complete);
        Ok(true)
    }
}

/// Return `true` when the server rejected the file operation (`FileMessage::Rejected`
/// or `Control::Denied(Denial::Forbidden)`), e.g. under a server DLP policy.
pub fn is_rejected(err: &anyhow::Error) -> bool {
    xb_transport::as_denial(err) == Some(xb_protocol::control::Denial::Forbidden)
        || format!("{err:#}").contains("transfer refused")
}

pub(crate) use checkpoint::Pending;

/// Safe fallback for FAT32, exFAT, and SMB shares that do not support hard links.
/// Kernel `create_new(true)` (`O_CREAT | O_EXCL` / `CREATE_NEW`) guarantees an
/// existing destination file is never truncated or overwritten.
fn publish_exclusive_copy(staged: &Path, destination: &Path) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut dst = options
        .open(destination)
        .context("destination already exists or cannot be created")?;
    let copied = (|| -> std::io::Result<()> {
        let mut src = std::fs::File::open(staged)?;
        std::io::copy(&mut src, &mut dst)?;
        dst.sync_all()
    })();
    drop(dst);
    if let Err(err) = copied {
        let _ = std::fs::remove_file(destination);
        return Err(err).context("failed to finalize destination file");
    }
    Ok(())
}
fn rate(endpoint: &Connection) -> Result<u16> {
    if let Some(value) = endpoint.endpoint.file_mbps {
        return Ok(value);
    }
    Ok(inherited_rate()?.unwrap_or(0))
}

/// Read only the process preference. The launcher must remain usable for
/// other tasks if this value is invalid. Report it at transfer time.
pub fn inherited_rate() -> Result<Option<u16>> {
    let Some(value) = std::env::var_os("XBRIDGE_FILE_MBPS") else {
        return Ok(None);
    };
    value
        .to_str()
        .and_then(|s| s.parse().ok())
        .map(Some)
        .context("XBRIDGE_FILE_MBPS must be an integer from 0 to 65535")
}

pub async fn run(
    endpoint: &Connection,
    ticket: &Ticket,
    request: Request,
    progress: impl Fn(u64, u64),
) -> Result<Outcome> {
    run_with_index(endpoint, ticket, request, |_, _, done, total| {
        progress(done, total)
    })
    .await
}

pub async fn run_with_index(
    endpoint: &Connection,
    ticket: &Ticket,
    request: Request,
    progress: impl Fn(usize, usize, u64, u64),
) -> Result<Outcome> {
    use FileMessage::*;
    let mbps = rate(endpoint)?;
    let mut wire = endpoint.bind(ticket, Channel::Files).await?;
    let mut stream = Stream {
        wire: &mut wire,
        epoch: ticket.epoch,
    };
    let one = |n, size| progress(1, 1, n, size);
    let outcome = match request {
        Request::Manage(area, folder, moving) => {
            manage::run(&mut stream, area, folder, moving, None).await?
        }
        Request::Edit(item, change) => {
            manage::run(
                &mut stream,
                item.area,
                item.folder.clone(),
                None,
                Some((item, change)),
            )
            .await?
        }
        Request::Browse(_) | Request::SendMany(_) | Request::Fetch(_) => {
            batch::run(&mut stream, ticket.id, request, mbps, &progress).await?
        }
        Request::List => {
            let paged = stream.wire.negotiated().has(FEAT_FILE_PAGES);
            stream.send(if paged { ListPages } else { List }).await?;
            let mut listing = Listing::default();
            while !listing.append(stream.receive().await?, paged)? {}
            Outcome::Names(listing)
        }
        Request::Send(path) => {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .context("invalid file name")?;
            check_name(name)?;
            let size = tokio::fs::symlink_metadata(&path).await?.len();
            let resumed =
                send_file(&mut stream, &path, name.to_owned(), size, mbps, true, one).await?;
            Outcome::Complete {
                bytes: size,
                resumed,
            }
        }
        Request::Receive { name, destination } => {
            let cache = checkpoint::location(ticket.id, &destination, Path::new(""), &name)?;
            let (bytes, resumed) =
                receive_file(&mut stream, &destination, cache, name, None, mbps, one).await?;
            Outcome::Complete { bytes, resumed }
        }
    };
    wire.finish().await?;
    Ok(outcome)
}

async fn send_file(
    stream: &mut Stream<'_>,
    path: &Path,
    name: String,
    size: u64,
    mbps: u16,
    opening: bool,
    progress: impl Fn(u64, u64),
) -> Result<u64> {
    let mut input = batch::open_source(path, size)?;
    let (ready, resume) = stream
        .start_file(FileMessage::Upload(name, size), opening)
        .await?;
    ensure!(ready == size, "invalid upload receipt");
    let offset = if resume {
        stream.sender_prefix(&mut input, size).await?.offset
    } else {
        0
    };
    stream
        .transmit_from(&mut input, size, offset, mbps, progress)
        .await?;
    Ok(offset)
}

async fn receive_file(
    stream: &mut Stream<'_>,
    destination: &Path,
    cache: PathBuf,
    name: String,
    expected: Option<u64>,
    mbps: u16,
    progress: impl Fn(u64, u64),
) -> Result<(u64, u64)> {
    use FileMessage::*;
    check_name(&name)?;
    batch::vacant(destination)?;
    let (size, resume) = stream
        .start_file(Download(name, mbps), expected.is_none())
        .await?;
    ensure!(expected.is_none_or(|n| n == size), "remote file changed");
    let (stage, mut out, offset) = if resume {
        Pending::resume(stream, cache, size).await?
    } else {
        let (stage, out) = Pending::new(destination)?;
        (stage, out, 0)
    };
    stream
        .collect_from(&mut out, size, offset, progress)
        .await?;
    out.sync_all().await?;
    drop(out);
    stage.publish(destination)?;
    stream.send(Stored(size)).await?;
    ensure!(
        stream.receive().await? == Stored(size),
        "saved locally but remote completion receipt is missing"
    );
    Ok((size, offset))
}

pub async fn command(
    endpoint: &Connection,
    wire: &mut Wire,
    id: Id,
    request: Request,
) -> Result<()> {
    let mut view = View::attach(wire, id).await?;
    let ticket = view.authorize(wire).await?;
    let started = std::time::Instant::now();
    let connection = endpoint.clone();
    let task = tokio::spawn(async move { run(&connection, &ticket, request, |_, _| {}).await });
    // Continue to service the main connection during a long file stream.
    while !task.is_finished() {
        view.step(wire, &[]).await?;
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    }
    let outcome = task.await?;
    let epoch = view.session.epoch;
    view.detach(wire).await?;
    let message = match outcome? {
        Outcome::Complete { bytes, resumed } => {
            serde_json::json!({"epoch":epoch,"bytes":bytes,"resumed_bytes":resumed,"transferred_bytes":bytes-resumed,"elapsed_us":started.elapsed().as_micros() as u64})
        }
        Outcome::Batch {
            files,
            directories,
            bytes,
            resumed,
        } => {
            serde_json::json!({"epoch":epoch,"files":files,"directories":directories,"bytes":bytes,"resumed_bytes":resumed,"transferred_bytes":bytes-resumed,"elapsed_us":started.elapsed().as_micros() as u64})
        }
        Outcome::Edited(area, folder) => {
            serde_json::json!({"epoch":epoch, "area":area.label(),"folder":folder,"edited":true})
        }
        Outcome::Directory(d) => {
            let mut listing = serde_json::json!({"epoch":epoch,"folder":d.folder,"complete":d.complete,"entries":d.entries.iter().map(|e|serde_json::json!({"name":e.name,"directory":e.size.is_none(),"bytes":e.size})).collect::<Vec<_>>()});
            if let Some(m) = d.management {
                listing["area"] = m.area.label().into();
            }
            listing
        }
        Outcome::Names(listing) => {
            let warning = match listing.complete {
                Some(true) => None,
                Some(false) => {
                    Some("Outbox scan limit reached. Use receive with an exact file name.")
                }
                None => Some(
                    "Legacy Outbox listing may be incomplete. Use receive with an exact file name.",
                ),
            };
            if let Some(text) = warning {
                eprintln!("{text}");
            }
            serde_json::json!({"epoch":epoch,"names":listing.names,"complete":listing.complete})
        }
    };
    crate::output(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn outbox_never_marks_legacy_or_incomplete_results_as_complete() {
        use FileMessage::{Names, Page};
        let mut old = Listing::default();
        assert!(old.append(Names(vec!["old".into()]), true).unwrap());
        assert_eq!(old.complete, None);
        let mut page = Listing::default();
        assert!(
            !page
                .append(Page(vec!["a".into()], PageEnd::More), true)
                .unwrap()
        );
        assert!(page.append(Names(Vec::new()), true).is_err());
        assert!(
            page.append(Page(vec!["a".into()], PageEnd::Complete), true)
                .is_err()
        );
        assert!(
            page.append(Page(vec!["b".into()], PageEnd::Truncated), true)
                .unwrap()
        );
        assert_eq!(page.complete, Some(false));
        let mut close = Listing::default();
        assert!(close.append(Page(vec![], PageEnd::Complete), true).unwrap());
        assert!(close.names.is_empty());
        assert_eq!(close.complete, Some(true));
    }

    #[tokio::test]
    async fn pending_publish_and_fat32_fallback_never_overwrite_existing_file() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("xb-files-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;

        // Normal publish via Pending
        let dst1 = dir.join("out1.bin");
        let (stage1, mut f1) = Pending::new(&dst1)?;
        let stage1_path = stage1.path.clone();
        tokio::io::AsyncWriteExt::write_all(&mut f1, b"hello-world").await?;
        f1.sync_all().await?;
        drop(f1);
        stage1.publish(&dst1)?;
        assert_eq!(std::fs::read(&dst1)?, b"hello-world");
        assert!(!stage1_path.exists());

        // Exclusive-copy fallback (FAT32 / exFAT / SMB path) succeeds on new destination
        let staged = dir.join("manual.part");
        {
            let mut s = std::fs::File::create(&staged)?;
            s.write_all(b"fat32-payload")?;
            s.sync_all()?;
        }
        let dst2 = dir.join("out2.bin");
        publish_exclusive_copy(&staged, &dst2)?;
        assert_eq!(std::fs::read(&dst2)?, b"fat32-payload");

        // Refuses to overwrite existing destination in both hard_link and fallback paths
        assert!(publish_exclusive_copy(&staged, &dst2).is_err());
        assert_eq!(std::fs::read(&dst2)?, b"fat32-payload");

        let dst3 = dir.join("race.bin");
        let (stage3, mut f3) = Pending::new(&dst3)?;
        tokio::io::AsyncWriteExt::write_all(&mut f3, b"new-data").await?;
        drop(f3);
        std::fs::write(&dst3, b"existing-protected")?;
        assert!(stage3.publish(&dst3).is_err());
        assert_eq!(std::fs::read(&dst3)?, b"existing-protected");

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
