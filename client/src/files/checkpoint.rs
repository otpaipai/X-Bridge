//! A checkpoint is bound to the desktop and the selected local path. Folder
//! staging names are random, so store unfinished files beside the top-level
//! destination and key them by their eventual relative path.
use super::*;
use std::{
    fs::{self, File, OpenOptions},
    io::ErrorKind,
};
use xb_transport::transfer::partial_name;

pub(super) fn location(id: Id, root: &Path, relative: &Path, name: &str) -> Result<PathBuf> {
    let parent = root.parent().context("invalid destination")?;
    let mut key = id.0.to_vec();
    key.extend_from_slice(
        root.file_name()
            .context("missing destination name")?
            .as_encoded_bytes(),
    );
    key.push(0);
    key.extend_from_slice(relative.as_os_str().as_encoded_bytes());
    key.push(0);
    key.extend_from_slice(name.as_bytes());
    Ok(parent.join(partial_name(&key)))
}

pub(crate) struct Pending {
    pub(super) path: PathBuf,
    // Only negotiated transfers retain an interrupted nonempty file.
    lock: Option<File>,
}

fn create(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn previous(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options
        .open(path)
        .context("cannot read download checkpoint")?;
    let meta = file.metadata()?;
    batch::check_local(&meta)?;
    ensure!(meta.is_file(), "invalid download checkpoint");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            meta.mode() & 0o7777 == 0o600 && meta.uid() == rustix::process::getuid().as_raw(),
            "invalid download checkpoint"
        );
    }
    file.try_lock().context("download checkpoint in use")?;
    Ok(file)
}

impl Pending {
    pub(crate) fn new(destination: &Path) -> Result<(Self, tokio::fs::File)> {
        batch::vacant(destination)?;
        let dir = destination.parent().context("invalid destination")?;
        let (pending, file) = Self::scratch(dir)?;
        Ok((pending, tokio::fs::File::from_std(file)))
    }
    fn scratch(dir: &Path) -> Result<(Self, File)> {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(".xbridge-{}-{serial}.part", std::process::id()));
        let file = create(&path)?;
        Ok((Self { path, lock: None }, file))
    }
    pub(super) async fn resume(
        stream: &mut Stream<'_>,
        path: PathBuf,
        size: u64,
    ) -> Result<(Self, tokio::fs::File, u64)> {
        match create(&path) {
            Ok(file) => {
                file.try_lock()?;
                let lock = Some(file.try_clone()?);
                let stage = Self { path, lock };
                let mut out = tokio::fs::File::from_std(file);
                let prefix = stream.receiver_prefix(&mut out, size, None).await?;
                Ok((stage, out, prefix.offset))
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                // Never open a pre-existing local file for writing. Check
                // the prefix and copy in one pass. On interruption before
                // replacement the prior checkpoint is still usable.
                let mut old = tokio::fs::File::from_std(previous(&path)?);
                let (mut fresh, file) =
                    Self::scratch(path.parent().context("invalid checkpoint")?)?;
                file.try_lock()?;
                let lock = file.try_clone()?;
                let mut out = tokio::fs::File::from_std(file);
                let prefix = stream
                    .receiver_prefix(&mut old, size, Some(&mut out))
                    .await
                    .context("could not verify cached bytes")?;
                out.sync_all().await?;
                // Windows may refuse to replace a file while the old handle
                // is open, even if the caller granted delete sharing.
                drop(old);
                fs::rename(&fresh.path, &path).context("cannot replace download checkpoint")?;
                fresh.path = path;
                fresh.lock = Some(lock);
                Ok((fresh, out, prefix.offset))
            }
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn publish(mut self, destination: &Path) -> Result<()> {
        match fs::hard_link(&self.path, destination) {
            Ok(()) => (),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                return Err(err).context("destination already exists");
            }
            Err(_) => {
                // On Windows an exclusive byte-range lock also prevents a
                // second handle in this process from reading the file.
                if let Some(lock) = &self.lock {
                    lock.unlock()?;
                }
                publish_exclusive_copy(&self.path, destination)?;
            }
        }
        self.lock = None;
        Ok(())
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(lock) = self.lock.take()
            && !lock.metadata().is_ok_and(|m| m.len() == 0)
        {
            return;
        }
        let _ = fs::remove_file(&self.path);
    }
}
