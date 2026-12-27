//! Explicit selections only. One authenticated connection, one direction,
//! bounded traversal. An unfinished folder is never published.
use super::*;
use std::{collections::BTreeSet, fs};
use xb_protocol::{
    control::FEAT_FILE_TREE,
    exchange::{Direction, Entry, MAX_DEPTH},
};

pub struct Selection {
    pub folder: Vec<String>,
    pub names: Vec<String>,
    pub destination: PathBuf,
}

pub struct Directory {
    pub folder: Vec<String>,
    pub entries: Vec<Entry>,
    pub complete: bool,
}

pub fn folder_components(path: &str) -> Result<Vec<String>> {
    if path == "." {
        return Ok(Vec::new());
    }
    let components = path
        .split('/')
        .map(|name| {
            check_name(name)?;
            Ok(name.to_owned())
        })
        .collect::<Result<Vec<_>>>()?;
    ensure!(components.len() <= MAX_DEPTH, "directory depth limit");
    Ok(components)
}

async fn ready(stream: &mut Stream<'_>, message: FileMessage) -> Result<()> {
    stream.send(message).await?;
    ensure!(
        stream.receive().await? == FileMessage::Ready(0),
        "missing folder receipt"
    );
    Ok(())
}

async fn list(stream: &mut Stream<'_>, folder: Vec<String>) -> Result<Directory> {
    stream.send(FileMessage::ListPages).await?;
    let mut entries: Vec<Entry> = Vec::new();
    loop {
        let FileMessage::Children(page, end) = stream.receive().await? else {
            bail!("expected folder contents")
        };
        ensure!(
            (entries.is_empty() || !page.is_empty()) && entries.len() + page.len() <= MAX_LISTING,
            "invalid folder listing size"
        );
        for item in page {
            ensure!(
                entries.last().is_none_or(|prev| prev.name < item.name),
                "unordered folder listing"
            );
            entries.push(item);
        }
        if end != PageEnd::More {
            return Ok(Directory {
                folder,
                entries,
                complete: end == PageEnd::Complete,
            });
        }
        ensure!(entries.len() < MAX_LISTING, "folder listing too large");
    }
}

fn check_local(meta: &fs::Metadata) -> Result<()> {
    ensure!(
        meta.is_file() || meta.is_dir(),
        "expected a regular file or directory"
    );
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "reparse points are not transferable"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            !meta.is_file() || meta.nlink() == 1,
            "linked file is not transferable"
        );
    }
    ensure!(meta.is_dir() || meta.len() <= FILE_LIMIT, "file too large");
    Ok(())
}

fn inspect(path: &Path) -> Result<Entry> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid source name")?;
    check_name(name)?;
    let meta = fs::symlink_metadata(path)?;
    check_local(&meta)?;
    Ok(Entry {
        name: name.into(),
        size: meta.is_file().then_some(meta.len()),
    })
}

fn local_children(parent: &Path, left: usize) -> Result<Vec<Entry>> {
    let mut children = vec![];
    for item in fs::read_dir(parent)? {
        ensure!(children.len() < left, "selection too large");
        children.push(inspect(&item?.path())?);
    }
    children.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Ok(children)
}

fn create_private(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    fs::create_dir(path)
}

struct FolderStage {
    path: PathBuf,
    destination: PathBuf,
}
impl FolderStage {
    fn start(destination: PathBuf) -> Result<Self> {
        vacant(&destination)?;
        let parent = destination.parent().context("invalid destination")?;
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let id = SERIAL.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".xbridge-tree-{}-{id}.part", std::process::id()));
        create_private(&path)?;
        Ok(Self { path, destination })
    }
    fn publish(mut self) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{CWD, RenameFlags, renameat_with};
            renameat_with(
                CWD,
                &self.path,
                CWD,
                &self.destination,
                RenameFlags::NOREPLACE,
            )?;
        }
        #[cfg(not(target_os = "linux"))]
        {
            // On Windows a directory move cannot replace an existing target.
            ensure!(
                !self.destination.try_exists()?,
                "destination already exists"
            );
            fs::rename(&self.path, &self.destination)?;
        }
        self.path.clear();
        Ok(())
    }
}

impl Drop for FolderStage {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

#[derive(Default)]
struct Totals {
    files: usize,
    directories: usize,
    bytes: u64,
}

pub(super) fn open_source(path: &Path, size: u64) -> Result<tokio::fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let input = opts.open(path)?;
    let meta = input.metadata()?;
    check_local(&meta)?;
    ensure!(
        meta.is_file() && meta.len() == size,
        "file changed during upload"
    );
    Ok(tokio::fs::File::from_std(input))
}

pub(super) fn vacant(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
        Ok(_) => bail!("destination already exists"),
    }
}

async fn file(
    stream: &mut Stream<'_>,
    path: &Path,
    item: Entry,
    size: u64,
    sending: bool,
    mbps: u16,
    progress: impl Fn(u64, u64),
) -> Result<()> {
    use FileMessage::*;
    if sending {
        ensure!(inspect(path)? == item, "local file changed");
        let mut input = open_source(path, size)?;
        stream.send(Upload(item.name, size)).await?;
        ensure!(
            stream.receive().await? == Ready(size),
            "missing upload receipt"
        );
        stream.transmit(&mut input, size, mbps, progress).await?;
    } else {
        let (stage, mut output) = Pending::new(path)?;
        stream.send(Download(item.name, mbps)).await?;
        ensure!(
            stream.receive().await? == Ready(size),
            "remote file changed"
        );
        stream.collect(&mut output, size, progress).await?;
        output.sync_all().await?;
        drop(output);
        stage.publish(path)?;
        stream.send(Stored(size)).await?;
        ensure!(
            stream.receive().await? == Stored(size),
            "missing download receipt"
        );
    }
    Ok(())
}

// Iterative DFS keeps the file stream state and local folder depth in sync.
// Only children from a validated typed list can extend the current path.
struct Batch<'a, F> {
    sending: bool,
    depth: usize,
    mbps: u16,
    progress: &'a F,
    totals: Totals,
    remaining: usize,
}

impl<F: Fn(usize, usize, u64, u64)> Batch<'_, F> {
    async fn root(
        &mut self,
        stream: &mut Stream<'_>,
        path: PathBuf,
        entry: Entry,
        index: usize,
        count: usize,
    ) -> Result<()> {
        let mut stack = vec![(path, Some(entry))];
        let mut level = 0;
        let mut stage = None;
        let update = |done, total| (self.progress)(index, count, done, total);
        update(0, 0);
        while let Some((mut path, item)) = stack.pop() {
            let Some(entry) = item else {
                ready(stream, FileMessage::Leave).await?;
                level -= 1;
                continue;
            };
            if let Some(size) = entry.size {
                update(0, size);
                file(stream, &path, entry, size, self.sending, self.mbps, update).await?;
                self.totals.files += 1;
                self.totals.bytes += size;
                continue;
            }
            level += 1;
            ensure!(self.depth + level <= MAX_DEPTH, "directory depth limit");
            if self.sending {
                ensure!(inspect(&path)? == entry, "local directory changed");
            } else if level == 1 {
                let folder = FolderStage::start(path)?;
                path = folder.path.clone();
                stage = Some(folder);
            } else {
                create_private(&path)?;
            }
            ready(stream, FileMessage::Enter(entry.name)).await?;
            let children = if self.sending {
                let dir = path.clone();
                let left = self.remaining;
                tokio::task::spawn_blocking(move || local_children(&dir, left)).await??
            } else {
                let listing = list(stream, Vec::new()).await?;
                ensure!(
                    listing.complete,
                    "directory contains unavailable entries or exceeds the scan limit"
                );
                listing.entries
            };
            if !children.is_empty() {
                validate_names(children.iter().map(|e| e.name.as_str()))?;
            }
            self.remaining = self
                .remaining
                .checked_sub(children.len())
                .context("selection too large")?;
            self.totals.directories += 1;
            stack.push((PathBuf::new(), None));
            for child in children.into_iter().rev() {
                stack.push((path.join(&child.name), Some(child)));
            }
        }
        if let Some(stage) = stage {
            stage.publish()?;
        }
        Ok(())
    }
}

fn validate_names<'a>(names: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut unique = BTreeSet::new();
    for name in names {
        check_name(name)?;
        ensure!(
            unique.insert(name.to_lowercase()),
            "duplicate or case-conflicting selection"
        );
        ensure!(unique.len() <= MAX_LISTING, "too many entries");
    }
    ensure!(!unique.is_empty(), "empty selection");
    Ok(())
}

pub(super) async fn run(
    stream: &mut Stream<'_>,
    request: Request,
    mbps: u16,
    progress: &impl Fn(usize, usize, u64, u64),
) -> Result<Outcome> {
    use FileMessage::*;
    ensure!(
        stream.wire.negotiated().has(FEAT_FILE_TREE),
        "batch transfers require a 0.9.5 or newer gateway and server"
    );
    let sending = matches!(request, Request::SendMany(_));
    let folder = match &request {
        Request::Browse(folder) => folder.clone(),
        Request::Fetch(selection) => selection.folder.clone(),
        _ => vec![],
    };
    ensure!(folder.len() <= MAX_DEPTH, "directory depth limit");
    ready(
        stream,
        Batch(if sending {
            Direction::Upload
        } else {
            Direction::Download
        }),
    )
    .await.context("remote desktop or gateway rejected batch transfers or does not support them (requires 0.9.5+)")?;
    for part in &folder {
        ready(stream, Enter(part.clone())).await?;
    }
    let result = if matches!(request, Request::Browse(_)) {
        Outcome::Directory(list(stream, folder.clone()).await?)
    } else {
        let mut roots = Vec::new();
        match request {
            Request::SendMany(paths) => {
                ensure!(paths.len() <= MAX_LISTING, "too many selections");
                for path in paths {
                    roots.push((inspect(&path)?, path));
                }
            }
            Request::Fetch(selection) => {
                let dest = selection.destination;
                let meta = fs::symlink_metadata(&dest)?;
                check_local(&meta)?;
                ensure!(meta.is_dir(), "select a destination directory");
                let listing = list(stream, Vec::new()).await?;
                for name in selection.names {
                    check_name(&name)?;
                    let i = listing
                        .entries
                        .binary_search_by(|e| e.name.cmp(&name))
                        .map_err(|_| anyhow::anyhow!("selected entry is unavailable"))?;
                    let path = dest.join(name);
                    vacant(&path)?;
                    roots.push((listing.entries[i].clone(), path));
                }
            }
            _ => unreachable!(),
        }
        validate_names(roots.iter().map(|(entry, _)| entry.name.as_str()))?;
        let count = roots.len();
        let mut job = self::Batch {
            sending,
            depth: folder.len(),
            mbps,
            progress,
            totals: Totals::default(),
            remaining: MAX_LISTING - count,
        };
        for (i, (entry, path)) in roots.into_iter().enumerate() {
            let name = entry.name.clone();
            job.root(stream, path, entry, i + 1, count)
                .await
                .with_context(|| {
                    format!("item {} of {count} ({name}) failed, {i} completed", i + 1)
                })?;
        }
        Outcome::Batch {
            files: job.totals.files,
            directories: job.totals.directories,
            bytes: job.totals.bytes,
        }
    };
    for _ in folder {
        ready(stream, Leave).await?;
    }
    stream.send(End(0)).await?;
    ensure!(
        stream.receive().await? == Stored(0),
        "missing batch receipt"
    );
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boundaries() {
        assert!(folder_components(".").unwrap().is_empty());
        assert_eq!(folder_components("项目/布局").unwrap(), ["项目", "布局"]);
        for s in [
            "/absolute",
            "../x",
            "a//b",
            "a/",
            "x/..",
            "a\\b",
            "a/CON",
            "",
        ] {
            assert!(folder_components(s).is_err());
        }
        assert!(folder_components(&vec!["a"; MAX_DEPTH + 1].join("/")).is_err());
        assert!(validate_names(["abc", "ABC"].into_iter()).is_err());
        assert!(validate_names(["a", "b"].into_iter()).is_ok());
    }
}
