//! File operations are relative to directory descriptors opened on creation
//! of this private session. A transfer never evaluates a peer-supplied path.
use anyhow::{Result, bail, ensure};
use rustix::fs::{AtFlags, Dir, Mode, OFlags, RenameFlags, openat, renameat_with, unlinkat};
use std::{fs::File, os::unix::fs::MetadataExt, sync::Arc};
use tokio::sync::watch;
use xb_protocol::exchange::{ENTRIES, FILE_LIMIT, FileMessage, check_name};
use xb_transport::transfer::Stream;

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
    fn list(&self) -> Result<Vec<String>> {
        let mut names = vec![];
        for entry in Dir::read_from(&*self.outbox)?.take(4096) {
            let entry = entry?;
            if let Ok(name) = entry.file_name().to_str()
                && self.open(name).is_ok()
            {
                names.push(name.to_string());
                if names.len() == ENTRIES {
                    break;
                }
            }
        }
        names.sort();
        Ok(names)
    }
    fn create(&self, name: &str) -> Result<(Pending, File)> {
        check_name(name)?;
        // Early refusal is a convenience. NOREPLACE at commit handles races.
        match rustix::fs::statat(&*self.inbox, name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => {}
            _ => bail!("destination already exists or is unavailable"),
        }
        let key = getrandom::u64().map_err(|_| anyhow::anyhow!("random source unavailable"))?;
        let stage = format!(".xb-{key:016x}.part");
        let file = File::from(openat(
            &*self.inbox,
            stage.as_str(),
            OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )?);
        Ok((
            Pending {
                dir: self.inbox.clone(),
                stage: Some(stage),
            },
            file,
        ))
    }
}

struct Pending {
    dir: Arc<File>,
    stage: Option<String>,
}
impl Pending {
    fn commit(mut self, name: &str, active: &watch::Receiver<bool>) -> Result<()> {
        let active = active.borrow();
        ensure!(*active, "controller disconnected");
        renameat_with(
            &*self.dir,
            self.stage.as_deref().unwrap(),
            &*self.dir,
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
            let _ = unlinkat(&*self.dir, name.as_str(), AtFlags::empty());
        }
    }
}

pub async fn serve(
    stream: &mut Stream<'_>,
    folders: Folders,
    active: &watch::Receiver<bool>,
) -> Result<()> {
    use FileMessage::*;
    match stream.receive().await? {
        List => {
            let names = tokio::task::spawn_blocking(move || folders.list()).await??;
            stream.send(Names(names)).await
        }
        Upload(name, size) => {
            let create_name = name.clone();
            let create_folders = folders.clone();
            let (pending, file) =
                tokio::task::spawn_blocking(move || create_folders.create(&create_name)).await??;
            let mut output = tokio::fs::File::from_std(file);
            stream.send(Ready(size)).await?;
            stream.collect(&mut output, size, |_, _| {}).await?;
            output.sync_all().await?;
            drop(output);
            let active_rx = active.clone();
            tokio::task::spawn_blocking(move || pending.commit(&name, &active_rx)).await??;
            stream.send(Stored(size)).await
        }
        Download(name, mbps) => {
            let open_folders = folders.clone();
            let (file, size) =
                tokio::task::spawn_blocking(move || open_folders.open(&name)).await??;
            let mut input = tokio::fs::File::from_std(file);
            stream.send(Ready(size)).await?;
            stream.transmit(&mut input, size, mbps, |_, _| {}).await?;
            // A portable SSH client can tear down the channel immediately
            // on exit. Echo the receipt so the last upload of control bytes
            // is known to have reached this endpoint before it disconnects.
            stream.send(Stored(size)).await
        }
        _ => bail!("expected a file request"),
    }
}
