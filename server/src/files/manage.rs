//! One management channel binds one exchange directory and permits at most
//! one edit of an item in its listing. Transfers can never enter this state.
use super::*;
use tree::subdir;
use xb_protocol::{
    control::FEAT_FILE_MANAGE,
    exchange::{Area, Change, Entry, MAX_DEPTH, Revision},
};

fn resolve(root: &Arc<File>, path: &[String]) -> Result<Arc<File>> {
    ensure!(path.len() <= MAX_DEPTH, "folder too deep");
    let mut dir = root.clone();
    for part in path {
        check_name(part)?;
        dir = subdir(&dir, part)?;
    }
    Ok(dir)
}

fn inspect(dir: &File, name: &str) -> Result<(Entry, Revision)> {
    check_name(name)?;
    let file = File::from(openat(
        dir,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let m = file.metadata()?;
    ensure!(
        m.uid() == rustix::process::getuid().as_raw(),
        "foreign entry"
    );
    let size = if m.is_dir() {
        None
    } else {
        ensure!(
            m.is_file() && m.nlink() == 1 && m.len() <= FILE_LIMIT,
            "ineligible entry"
        );
        Some(m.len())
    };
    // Detect a replacement even when its length and display name are unchanged.
    let mut hash = Sha256::new();
    for n in [
        m.dev(),
        m.ino(),
        m.len(),
        m.ctime() as u64,
        m.ctime_nsec() as u64,
        m.mtime() as u64,
        m.mtime_nsec() as u64,
    ] {
        hash.update(n.to_le_bytes());
    }
    Ok((
        Entry {
            name: name.into(),
            size,
        },
        hash.finalize()[..16].try_into().unwrap(),
    ))
}

type Inventory = Vec<(Entry, Revision)>;

fn list(dir: &File) -> Result<(Inventory, bool)> {
    let mut view = Vec::new();
    let mut complete = true;
    let mut scanned = 0;
    for ent in Dir::read_from(dir)? {
        let ent = ent?;
        if matches!(ent.file_name().to_bytes(), b"." | b"..") {
            continue;
        }
        if scanned == MAX_LISTING {
            complete = false;
            break;
        }
        scanned += 1;
        if let Some(item) = ent
            .file_name()
            .to_str()
            .ok()
            .and_then(|name| inspect(dir, name).ok())
        {
            view.push(item);
        } else {
            complete = false;
        }
    }
    view.sort_unstable_by(|a, b| a.0.name.cmp(&b.0.name));
    ensure!(
        view.windows(2).all(|w| w[0].0.name != w[1].0.name),
        "directory changed"
    );
    Ok((view, complete))
}

// A recursive delete must validate the entire tree before unlinking the
// first item. Never silently delete entries the picker could not display.
struct Checked {
    name: String,
    revision: Revision,
    children: Option<Vec<Checked>>,
}

fn scan(dir: &File, name: &str, depth: usize, budget: &mut usize) -> Result<Checked> {
    ensure!(*budget > 0, "tree too large");
    *budget -= 1;
    let (entry, revision) = inspect(dir, name)?;
    let children = if entry.size.is_none() {
        ensure!(depth < MAX_DEPTH, "tree too deep");
        let inner = subdir(dir, name)?;
        let mut entries = vec![];
        for e in Dir::read_from(&*inner)? {
            let e = e?;
            if matches!(e.file_name().to_bytes(), b"." | b"..") {
                continue;
            }
            entries.push(scan(&inner, e.file_name().to_str()?, depth + 1, budget)?);
        }
        Some(entries)
    } else {
        None
    };
    Ok(Checked {
        name: name.into(),
        revision,
        children,
    })
}

fn remove(parent: &File, node: Checked, active: &watch::Receiver<bool>) -> Result<()> {
    ensure!(
        inspect(parent, &node.name)?.1 == node.revision,
        "entry changed"
    );
    let flags = if let Some(children) = node.children {
        let child = subdir(parent, &node.name)?;
        for item in children {
            remove(&child, item, active)?;
        }
        let current = rustix::fs::statat(parent, node.name.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
        let m = child.metadata()?;
        ensure!(
            current.st_ino == m.ino() && current.st_dev == m.dev(),
            "directory changed"
        );
        AtFlags::REMOVEDIR
    } else {
        AtFlags::empty()
    };
    let lease = active.borrow();
    ensure!(*lease, "controller detached");
    unlinkat(parent, node.name.as_str(), flags)?;
    Ok(())
}

fn apply(
    root: &Arc<File>,
    path: &[String],
    name: &str,
    rev: Revision,
    action: &Change,
    active: &watch::Receiver<bool>,
) -> Result<()> {
    let dir = resolve(root, path)?;
    let (item, current) = inspect(&dir, name)?;
    ensure!(current == rev, "entry changed");
    let mut remaining = MAX_LISTING;
    let (target, to) = match action {
        Change::Rename(to) => {
            check_name(to)?;
            (dir.clone(), to.as_str())
        }
        Change::Move(folder) => {
            let mut source = path.to_vec();
            source.push(name.to_owned());
            ensure!(
                folder != path && !folder.starts_with(&source),
                "invalid destination"
            );
            let target = resolve(root, folder)?;
            if item.size.is_none() && folder.len() > path.len() {
                scan(&dir, name, folder.len(), &mut remaining)?;
            }
            (target, name)
        }
        Change::Delete { recursive } => {
            let node = if *recursive && item.size.is_none() {
                scan(&dir, name, path.len(), &mut remaining)?
            } else {
                // Non-recursive directory deletion uses rmdir, which only
                // succeeds for an empty directory, even under concurrent writes.
                Checked {
                    name: name.into(),
                    revision: rev,
                    children: item.size.is_none().then(Vec::new),
                }
            };
            ensure!(node.revision == rev, "changed during preflight");
            return remove(&dir, node, active);
        }
    };
    ensure!(inspect(&dir, name)?.1 == rev, "entry changed");
    let lease = active.borrow();
    ensure!(*lease, "controller detached");
    renameat_with(&*dir, name, &*target, to, RenameFlags::NOREPLACE)?;
    Ok(())
}

pub(super) async fn serve(
    stream: &mut Stream<'_>,
    folders: Folders,
    active: &watch::Receiver<bool>,
    audit: &DlpAuditContext,
    area: Area,
    path: Vec<String>,
) -> Result<()> {
    use FileMessage::*;
    ensure!(
        stream.wire.negotiated().has(FEAT_FILE_MANAGE),
        "management not negotiated"
    );
    let root = match area {
        Area::Inbox => folders.inbox,
        Area::Outbox => folders.outbox,
    };
    let (entries, complete) = {
        let root = root.clone();
        let path = path.clone();
        tokio::task::spawn_blocking(move || list(&*resolve(&root, &path)?)).await??
    };
    let mut tail = entries.as_slice();
    loop {
        ensure!(*active.borrow(), "controller detached");
        let (page, rest) = tail.split_at(tail.len().min(ENTRIES));
        let end = if !rest.is_empty() {
            PageEnd::More
        } else if complete {
            PageEnd::Complete
        } else {
            PageEnd::Truncated
        };
        stream.send(Inventory(page.to_vec(), end)).await?;
        if rest.is_empty() {
            break;
        }
        tail = rest;
    }
    match stream.receive().await? {
        End(0) => (),
        Edit(name, rev, action) => {
            ensure!(
                entries.iter().any(|(e, r)| e.name == name && r == &rev),
                "item is not in listing"
            );
            let active = active.clone();
            let audit = audit.clone();
            tokio::task::spawn_blocking(move || {
                let relative = |parent: &[String], file: &String| {
                    parent
                        .iter()
                        .chain([file])
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("/")
                };
                let (event, dest) = match &action {
                    Change::Rename(to) => ("file_rename", Some(relative(&path, to))),
                    Change::Move(folder) => ("file_move", Some(relative(folder, &name))),
                    Change::Delete { .. } => ("file_delete", None),
                };
                let result = apply(&root, &path, &name, rev, &action, &active);
                let details = serde_json::json!({
                    "area": area.label(),
                    "filename": relative(&path,&name),
                    "destination": dest,
                    "recursive": matches!(action,Change::Delete{recursive:true}),
                });
                audit.audit.emit(
                    event,
                    audit.user.as_deref(),
                    audit.peer.as_deref(),
                    audit.session.as_deref(),
                    if result.is_ok() { "ok" } else { "failed" },
                    details,
                );
                result
            })
            .await??;
        }
        _ => bail!("expected a single file edit or end"),
    }
    stream.send(Stored(0)).await
}
