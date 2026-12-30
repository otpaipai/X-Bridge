//! A dedicated, unprivileged native listener. It never starts user programs,
//! handles X11, reads a session catalogue or trusts a path from the wire.
use anyhow::{Result, ensure};
use clap::Args;
use serde::Deserialize;
use std::{
    fs,
    io::Write,
    net::SocketAddr,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::{TcpListener, UnixStream},
    sync::Semaphore,
    time::timeout,
};
use xb_transport::{HANDSHAKE, NativeStream, TlsGate, Wire};

#[derive(Args)]
pub struct Options {
    #[arg(long)]
    listen: SocketAddr,
    #[command(flatten)]
    pub transport: crate::cli::NativeOptions,
    #[arg(long)]
    ca: PathBuf,
    #[arg(long)]
    cert: PathBuf,
    #[arg(long)]
    key: PathBuf,
    /// Absolute path of the administrator's client certificate to UID map.
    #[arg(long)]
    routes: PathBuf,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Mapping {
    uid: u32,
    certificate: PathBuf,
    #[serde(default = "default_channel")]
    channel: String,
}
fn default_channel() -> String {
    "default".to_owned()
}
#[derive(Clone)]
struct Backend {
    uid: u32,
    addr: String,
}

// Abstract Linux sockets need no cross-user filesystem permissions. The
// name is public. Both ends check SO_PEERCRED before processing any data.
pub fn address(owner: u32, channel: &str) -> Result<String> {
    ensure!(owner != 0 && owner != u32::MAX, "invalid desktop UID");
    ensure!(
        (1..=48).contains(&channel.len())
            && channel
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c)),
        "invalid service channel"
    );
    Ok(format!("\0xbridge.{owner}.{channel}"))
}

fn trusted(path: &Path) -> Result<()> {
    ensure!(path.is_absolute(), "absolute configuration paths required");
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file()
            && (meta.uid() == 0 || meta.uid() == super::uid())
            && meta.mode() & 0o022 == 0,
        "configuration must be owned by root or ingress and not writable by others"
    );
    Ok(())
}

fn gate(args: &Options) -> Result<TlsGate<Backend>> {
    for path in [&args.routes, &args.ca, &args.cert, &args.key] {
        trusted(path)?;
    }
    ensure!(
        fs::metadata(&args.key)?.mode() & 0o007 == 0,
        "private key readable by others"
    );
    ensure!(
        fs::metadata(&args.routes)?.len() <= 1024 * 1024,
        "route table too large"
    );
    let mappings: Vec<Mapping> = serde_json::from_slice(&fs::read(&args.routes)?)?;
    ensure!(mappings.len() <= 4096, "too many routes");
    let mut routes = Vec::with_capacity(mappings.len());
    for m in mappings {
        trusted(&m.certificate)?;
        routes.push((
            m.certificate,
            Backend {
                uid: m.uid,
                addr: address(m.uid, &m.channel)?,
            },
        ));
    }
    TlsGate::new(&args.ca, &args.cert, &args.key, routes)
}

async fn relay(stream: NativeStream, target: Backend) -> Result<()> {
    let socket = timeout(HANDSHAKE, UnixStream::connect(&target.addr)).await??;
    ensure!(
        socket.peer_cred()?.uid() == target.uid,
        "unexpected backend UID"
    );
    let mut client = Wire::new(stream);
    let mut backend = Wire::new(socket);
    client.relay_hello(&mut backend).await?;
    crate::proxy::splice_strip_admin(client, backend).await
}

pub async fn run(args: Options) -> Result<()> {
    let gate = gate(&args)?;
    let listener = gate.listen(TcpListener::bind(args.listen).await?, args.transport.mode())?;
    crate::cli::NativeOptions::report(&listener)?;
    println!("ready tls={}", listener.local_addr()?);
    std::io::stdout().flush()?;
    let handshakes = Arc::new(Semaphore::new(16));
    let connections = Arc::new(Semaphore::new(256));
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            _=tokio::signal::ctrl_c()=>break,
            _=term.recv()=>break,
            accept=listener.accept()=>{
                let (stream,_) = accept?;
                let Ok(ticket)=handshakes.clone().try_acquire_owned() else {continue;};
                let gate = gate.clone();
                let connections = connections.clone();
                tokio::spawn(async move {
                    let Ok((tls,route)) = gate.accept(stream).await else {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        return;
                    };
                    drop(ticket);
                    let Ok(_permit) = connections.try_acquire_owned() else {return;};
                    if let Err(e) = relay(tls,route).await {
                        eprintln!("ingress connection ended: {e}");
                    }
                });
            }
        }
    }
    Ok(())
}

#[test]
fn only_fixed_local_addresses() {
    for c in ["", "a.b", "a/b", "x\0y", "a b", "α"] {
        assert!(address(1000, c).is_err());
    }
    assert!(address(0, "default").is_err());
    assert!(address(u32::MAX, "default").is_err());
    assert_ne!(
        address(1000, "a_b-1").unwrap(),
        address(1001, "a_b-1").unwrap()
    );
}
