//! Files are moved only on an explicit user action. Neither peer can
//! unilaterally select a path on the other computer.
use crate::live::View;
use anyhow::{Context, Result, bail, ensure};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use xb_protocol::{
    control::{Channel, Id, Ticket},
    exchange::{FILE_LIMIT, FileMessage, check_name},
};
use xb_transport::{
    ClientEndpoint, Wire,
    transfer::{self, Stream},
};

pub enum Request {
    List,
    Send(PathBuf),
    Receive { name: String, destination: PathBuf },
}

pub enum Outcome {
    Names(Vec<String>),
    Complete(u64),
}

/// Keep partial data on the destination filesystem and publish with an
/// atomic, non-replacing link. Never truncate a file selected in a dialog.
pub(crate) struct Pending(PathBuf);
impl Pending {
    pub fn new(destination: &Path) -> Result<(Self, tokio::fs::File)> {
        ensure!(!destination.try_exists()?, "destination already exists");
        let dir = destination.parent().context("invalid destination")?;
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(".xbridge-{}-{serial}.part", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let f = options.open(&path)?;
        Ok((Self(path), tokio::fs::File::from_std(f)))
    }
    pub fn publish(self, destination: &Path) -> Result<()> {
        std::fs::hard_link(&self.0, destination)
            .context("destination exists or does not support hard links")?;
        Ok(())
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn rate(endpoint: &ClientEndpoint) -> Result<u16> {
    if let Some(value) = endpoint.file_mbps {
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
    endpoint: &ClientEndpoint,
    ticket: &Ticket,
    request: Request,
    progress: impl Fn(u64, u64),
) -> Result<Outcome> {
    use FileMessage::*;
    let mbps = rate(endpoint)?;
    let mut wire = transfer::bind(endpoint, ticket, Channel::Files).await?;
    let mut stream = Stream {
        wire: &mut wire,
        epoch: ticket.epoch,
    };
    let outcome = match request {
        Request::List => {
            stream.send(List).await?;
            let Names(names) = stream.receive().await? else {
                bail!("expected a file list");
            };
            Outcome::Names(names)
        }
        Request::Send(path) => {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .context("invalid file name")?;
            check_name(name)?;
            ensure!(
                tokio::fs::symlink_metadata(&path).await?.is_file(),
                "expected a regular file"
            );
            let mut file = tokio::fs::File::open(&path).await?;
            let meta = file.metadata().await?;
            let size = meta.len();
            ensure!(meta.is_file() && size <= FILE_LIMIT, "invalid file or size");
            stream.send(Upload(name.into(), size)).await?;
            ensure!(
                stream.receive().await? == Ready(size),
                "invalid upload receipt"
            );
            stream.transmit(&mut file, size, mbps, progress).await?;
            Outcome::Complete(size)
        }
        Request::Receive { name, destination } => {
            check_name(&name)?;
            let (stage, mut out) = Pending::new(&destination)?;
            stream.send(Download(name, mbps)).await?;
            let Ready(size) = stream.receive().await? else {
                bail!("expected download header");
            };
            stream.collect(&mut out, size, progress).await?;
            out.sync_all().await?;
            drop(out);
            stage.publish(&destination)?;
            stream.send(Stored(size)).await?;
            ensure!(
                stream.receive().await? == Stored(size),
                "saved locally but remote completion receipt is missing"
            );
            Outcome::Complete(size)
        }
    };
    wire.finish().await?;
    Ok(outcome)
}

pub async fn command(
    endpoint: &ClientEndpoint,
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
        Outcome::Complete(bytes) => {
            serde_json::json!({"epoch":epoch,"bytes":bytes,"elapsed_us":started.elapsed().as_micros() as u64})
        }
        Outcome::Names(names) => serde_json::json!({"epoch":epoch,"names":names}),
    };
    crate::output(message)
}
