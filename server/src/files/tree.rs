//! Bounded folder traversal on a single, direction-locked auxiliary stream.
use super::*;
use rustix::fs::mkdirat;
use xb_protocol::{
    control::FEAT_FILE_TREE,
    exchange::{Direction, Entry, MAX_DEPTH},
};

pub(super) fn subdir(parent: &File, name: &str) -> Result<Arc<File>> {
    let d = File::from(openat(
        parent,
        name,
        OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )?);
    ensure!(
        d.metadata()?.uid() == rustix::process::getuid().as_raw(),
        "foreign directory"
    );
    Ok(Arc::new(d))
}

fn children(folders: Folders, budget: usize) -> Result<(Vec<Entry>, bool, usize)> {
    let mut entries = Vec::new();
    let mut scanned = 0;
    let mut complete = true;
    for ent in Dir::read_from(&*folders.outbox)? {
        let ent = ent?;
        if matches!(ent.file_name().to_bytes(), b"." | b"..") {
            continue;
        }
        if scanned == budget {
            complete = false;
            break;
        }
        scanned += 1;
        let Some(name) = ent
            .file_name()
            .to_str()
            .ok()
            .filter(|n| check_name(n).is_ok())
        else {
            complete = false;
            continue;
        };
        let size = if subdir(&folders.outbox, name).is_ok() {
            None
        } else if let Ok((_, n)) = folders.open(name) {
            Some(n)
        } else {
            complete = false;
            continue;
        };
        entries.push(Entry {
            name: name.to_owned(),
            size,
        });
    }
    entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    ensure!(
        !entries.windows(2).any(|w| w[0].name == w[1].name),
        "directory changed during listing"
    );
    Ok((entries, complete, scanned))
}

// Only a fresh, private staging tree is writable. Publish one selected
// root at a time. A transfer never merges, removes or overwrites its target.
struct Tree {
    parent: Arc<File>,
    temp: String,
    name: String,
    opened: Arc<File>,
    receipts: UploadReceipts,
}

impl Tree {
    fn start(parent: Arc<File>, name: String) -> Result<Self> {
        check_name(&name)?;
        ensure!(
            matches!(
                rustix::fs::statat(&*parent, name.as_str(), AtFlags::SYMLINK_NOFOLLOW),
                Err(rustix::io::Errno::NOENT)
            ),
            "destination already exists or is unavailable"
        );
        let id = getrandom::u64().map_err(|_| anyhow::anyhow!("random source unavailable"))?;
        let temp = format!(".xb-{id:016x}.part");
        mkdirat(&*parent, temp.as_str(), Mode::RWXU)?;
        let opened = match subdir(&parent, &temp) {
            Ok(f) => f,
            Err(e) => {
                let _ = unlinkat(&*parent, temp.as_str(), AtFlags::REMOVEDIR);
                return Err(e);
            }
        };
        Ok(Self {
            parent,
            temp,
            name,
            opened,
            receipts: Vec::new(),
        })
    }
    fn finish(mut self, active: &watch::Receiver<bool>, audit: &DlpAuditContext) -> Result<()> {
        {
            let lease = active.borrow();
            ensure!(*lease, "controller disconnected");
            renameat_with(
                &*self.parent,
                self.temp.as_str(),
                &*self.parent,
                self.name.as_str(),
                RenameFlags::NOREPLACE,
            )?;
            self.temp.clear();
        }
        for (name, size, digest) in &self.receipts {
            audit.log_file_transfer("file_upload", name, *size, digest);
        }
        Ok(())
    }
}
// Discard only the unpublished tree. No /proc mount is needed. Walk the
// descriptors without traversing links even when a session is interrupted.
fn discard(dir: &File, depth: usize) {
    let Ok(entries) = Dir::read_from(dir) else {
        return;
    };
    for ent in entries.flatten() {
        let name = ent.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        if unlinkat(dir, name, AtFlags::empty()).is_ok() {
            continue;
        }
        if depth < MAX_DEPTH
            && let Ok(name) = name.to_str()
            && let Ok(child) = subdir(dir, name)
        {
            discard(&child, depth + 1);
            let _ = unlinkat(dir, name, AtFlags::REMOVEDIR);
        }
    }
}
impl Drop for Tree {
    fn drop(&mut self) {
        if self.temp.is_empty() {
            return;
        }
        let parent = self.parent.clone();
        let opened = self.opened.clone();
        let temp = std::mem::take(&mut self.temp);
        let cleanup = move || {
            discard(&opened, 1);
            let _ = unlinkat(&*parent, temp.as_str(), AtFlags::REMOVEDIR);
        };
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn_blocking(cleanup);
        } else {
            cleanup();
        }
    }
}

async fn list(stream: &mut Stream<'_>, folders: Folders, budget: &mut usize) -> Result<()> {
    let limit = (*budget).min(MAX_LISTING);
    let (entries, complete, scanned) =
        tokio::task::spawn_blocking(move || children(folders, limit)).await??;
    *budget -= scanned;
    let mut entries = entries.into_iter();
    loop {
        let page = entries.by_ref().take(ENTRIES).collect();
        let end = if entries.len() > 0 {
            PageEnd::More
        } else if complete {
            PageEnd::Complete
        } else {
            PageEnd::Truncated
        };
        stream.send(FileMessage::Children(page, end)).await?;
        if end != PageEnd::More {
            return Ok(());
        }
    }
}

pub(super) async fn serve(
    stream: &mut Stream<'_>,
    mut folders: Folders,
    active: &watch::Receiver<bool>,
    audit: &DlpAuditContext,
    direction: Direction,
    resume: bool,
) -> Result<()> {
    use FileMessage::*;
    ensure!(
        stream.wire.negotiated().has(FEAT_FILE_TREE),
        "batch capability required"
    );
    let sending = direction == Direction::Upload;
    let mut parents = Vec::new();
    let mut path = Vec::new();
    let mut staged: Option<Tree> = None;
    // One containing directory and one complete selection, including empty directories.
    let mut scans = 2 * MAX_LISTING;
    let mut entries = 0;
    stream
        .send(if resume { ResumeReady(0) } else { Ready(0) })
        .await?;
    for _ in 0..(4 * MAX_LISTING + 2 * MAX_DEPTH + 2) {
        let msg = stream.receive().await?;
        ensure!(*active.borrow(), "controller disconnected");
        if matches!(msg, Upload(..) | Download(..) | Enter(_)) {
            entries += 1;
            ensure!(
                entries <= MAX_LISTING + if sending { 0 } else { MAX_DEPTH },
                "batch entry limit"
            );
        }
        match msg {
            Enter(name) => {
                ensure!(parents.len() < MAX_DEPTH, "directory depth limit");
                check_name(&name)?;
                path.push(name.clone());
                if sending {
                    let dir = if parents.is_empty() {
                        let tree = Tree::start(folders.inbox.clone(), name)?;
                        let opened = tree.opened.clone();
                        staged = Some(tree);
                        opened
                    } else {
                        mkdirat(&*folders.inbox, name.as_str(), Mode::RWXU)?;
                        subdir(&folders.inbox, &name)?
                    };
                    parents.push(std::mem::replace(&mut folders.inbox, dir));
                } else {
                    let dir = subdir(&folders.outbox, &name)?;
                    parents.push(std::mem::replace(&mut folders.outbox, dir));
                }
                stream.send(Ready(0)).await?;
            }
            Leave => {
                path.pop();
                let Some(parent) = parents.pop() else {
                    bail!("cannot leave root")
                };
                if sending {
                    folders.inbox = parent;
                    if parents.is_empty() {
                        let Some(tree) = staged.take() else {
                            bail!("missing stage")
                        };
                        tree.finish(active, audit)?;
                    }
                } else {
                    folders.outbox = parent;
                }
                stream.send(Ready(0)).await?;
            }
            ListPages if !sending => list(stream, folders.clone(), &mut scans).await?,
            Upload(..) if sending => {
                transfer(
                    stream,
                    folders.clone(),
                    active,
                    audit,
                    msg,
                    FileContext {
                        path: &path,
                        resume,
                        staged: staged.as_mut().map(|s| (&s.parent, &mut s.receipts)),
                    },
                )
                .await?
            }
            Download(..) if !sending => {
                transfer(
                    stream,
                    folders.clone(),
                    active,
                    audit,
                    msg,
                    FileContext {
                        path: &path,
                        resume,
                        staged: None,
                    },
                )
                .await?
            }
            End(0) if parents.is_empty() => return stream.send(Stored(0)).await,
            _ => bail!("invalid batch direction or folder state"),
        }
    }
    bail!("too many batch operations")
}
