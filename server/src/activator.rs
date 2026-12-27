//! Local Unix socket discovery and systemd cold-start activation helpers.
//! Distinguishes protocol/version incompatibility from missing (`ENOENT` /
//! `ECONNREFUSED`) sockets so an incompatible live daemon is never poked or
//! duplicated by a second cold-start activation.
use crate::authn::current_os_account;
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::{Instant, timeout},
};
use xb_transport::{Wire, is_incompatible};

pub const DEFAULT_ACTIVATE_SOCKET: &str = "/run/xbridge-activate/activate.sock";

pub fn uid() -> u32 {
    rustix::process::getuid().as_raw()
}

pub fn private_dir(path: &Path) -> Result<()> {
    ensure!(path.is_absolute(), "use an absolute socket path");
    let m = fs::symlink_metadata(path.parent().context("expected socket directory")?)?;
    ensure!(
        m.is_dir() && m.uid() == uid() && m.mode() & 0o077 == 0,
        "socket directory must be private and owned by this user"
    );
    Ok(())
}

pub fn is_cold_start_connect_error(err: &anyhow::Error) -> bool {
    if is_incompatible(err) {
        return false;
    }
    err.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|ioe| {
            matches!(
                ioe.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            )
        })
    })
}

pub fn resolve_local_socket_with(
    explicit: Option<PathBuf>,
    env_sock: Option<PathBuf>,
    my_uid: u32,
    xdg_runtime_dir: Option<PathBuf>,
    home_dir: Option<PathBuf>,
) -> PathBuf {
    if let Some(p) = explicit {
        return p;
    }
    if let Some(sock) = env_sock.filter(|p| !p.as_os_str().is_empty()) {
        return sock;
    }
    let systemd_sock = PathBuf::from(format!("/run/xbridge-{my_uid}/service.sock"));
    if systemd_sock.exists() {
        return systemd_sock;
    }
    let personal = PathBuf::from(format!("/run/user/{my_uid}/xbridge/service.sock"));
    if personal.exists() {
        return personal;
    }
    if let Some(xdg) = xdg_runtime_dir.filter(|p| !p.as_os_str().is_empty()) {
        let candidate = xdg.join("xbridge/service.sock");
        if candidate.exists() {
            return candidate;
        }
    }
    let tmp_sock = PathBuf::from(format!("/tmp/xbridge-run-{my_uid}/xbridge/service.sock"));
    if tmp_sock.exists() {
        return tmp_sock;
    }
    if let Some(home) = home_dir.filter(|p| !p.as_os_str().is_empty()) {
        let candidate = home.join(".local/share/xbridge/run/xbridge/service.sock");
        if candidate.exists() {
            return candidate;
        }
    }
    systemd_sock
}

pub fn resolve_local_socket(explicit: Option<PathBuf>) -> PathBuf {
    let env_sock = std::env::var_os("XBRIDGE_SOCKET")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let xdg = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| current_os_account().ok().map(|a| a.home));
    resolve_local_socket_with(explicit, env_sock, uid(), xdg, home)
}

pub async fn send_activate_request(activate_sock: &Path, target_uid: u32) -> Result<String> {
    ensure!(
        target_uid != 0 && target_uid != 65534 && target_uid != u32::MAX,
        "refusing on-demand activation for system UID {target_uid}"
    );
    let mut stream = timeout(Duration::from_secs(5), UnixStream::connect(activate_sock))
        .await
        .context("activator socket connect timeout")?
        .with_context(|| format!("connecting to activator {}", activate_sock.display()))?;
    let payload = format!("{target_uid}\n");
    timeout(Duration::from_secs(5), async {
        stream.write_all(payload.as_bytes()).await?;
        stream.flush().await
    })
    .await
    .context("activator write timeout")??;
    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .context("activator response timeout")??;
    Ok(line.trim().to_owned())
}

pub async fn try_activate_local_service(activate_sock: &Path, my_uid: u32) -> Result<()> {
    let reply = send_activate_request(activate_sock, my_uid).await?;
    ensure!(
        reply == "OK",
        "local service activation via {} was rejected: {reply}",
        activate_sock.display()
    );
    Ok(())
}

pub async fn connect_local_socket(path: &Path) -> Result<Wire> {
    Wire::connect_compatible(|| async {
        private_dir(path)?;
        let socket = UnixStream::connect(path)
            .await
            .with_context(|| format!("connecting to local service socket {}", path.display()))?;
        ensure!(socket.peer_cred()?.uid() == uid(), "wrong service owner");
        Ok(Wire::new(socket))
    })
    .await
}

/// Installed services share a node-local lock even when PAM does not
/// supply XDG_RUNTIME_DIR. The open directory stays private and close-on-exec.
pub fn managed_lock(path: &Path) -> Result<fs::File> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if let Err(e) = fs::DirBuilder::new().mode(0o700).create(path)
        && e.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(e.into());
    }
    let flags = rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::NOFOLLOW;
    let dir = fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(path)?;
    let meta = dir.metadata()?;
    ensure!(
        meta.uid() == uid() && meta.mode() & 0o077 == 0,
        "{} must be private and owned by this user",
        path.display()
    );
    rustix::fs::flock(&dir, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .context("another X-Bridge service already owns this account. Use xb-server list and save work before switching between personal and system services")?;
    Ok(dir)
}

pub fn notify_ready() -> Result<()> {
    use std::os::{
        linux::net::SocketAddrExt,
        unix::{
            ffi::OsStrExt,
            net::{SocketAddr, UnixDatagram},
        },
    };
    if let Some(path) = std::env::var_os("NOTIFY_SOCKET") {
        let addr = if let Some(abstract_name) = path.as_bytes().strip_prefix(b"@") {
            SocketAddr::from_abstract_name(abstract_name)?
        } else {
            SocketAddr::from_pathname(path)?
        };
        UnixDatagram::unbound()?.send_to_addr(b"READY=1", &addr)?;
    }
    Ok(())
}

pub fn explicit_socket(explicit: &Option<PathBuf>) -> bool {
    explicit.is_some() || std::env::var_os("XBRIDGE_SOCKET").is_some_and(|v| !v.is_empty())
}

pub async fn local_wire(explicit: Option<PathBuf>, activate: bool, json: bool) -> Result<Wire> {
    let selected = explicit_socket(&explicit);
    let path = resolve_local_socket(explicit);
    let system = PathBuf::from(format!("/run/xbridge-{}/service.sock", uid()));
    let personal = PathBuf::from(format!("/run/user/{}/xbridge/service.sock", uid()));
    if !selected && system.exists() && personal.exists() {
        anyhow::bail!(
            "two X-Bridge services found. Select --socket {} (system) or --socket {} (personal)",
            system.display(),
            personal.display()
        );
    }
    let wire = match connect_local_socket(&path).await {
        Ok(wire) => wire,
        Err(first)
            if activate
                && !selected
                && path == system
                && is_cold_start_connect_error(&first)
                && Path::new(DEFAULT_ACTIVATE_SOCKET).exists() =>
        {
            let hint = || {
                format!(
                    "system desktop service failed. Run /opt/xbridge/check-runtime.sh --desktop auto and journalctl -u xbridge-session@{} -n 30",
                    uid()
                )
            };
            try_activate_local_service(Path::new(DEFAULT_ACTIVATE_SOCKET), uid())
                .await
                .with_context(hint)?;
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                match connect_local_socket(&path).await {
                    Ok(wire) => break wire,
                    Err(e) if is_cold_start_connect_error(&e) && Instant::now() < deadline => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    Err(e) => return Err(e.context(hint())),
                }
            }
        }
        Err(e) => {
            return Err(e.context(format!(
                "local service {} (select another with --socket)",
                path.display()
            )));
        }
    };
    if !json {
        let mode = if path == system {
            "system"
        } else if path == personal {
            "personal"
        } else {
            "local"
        };
        eprintln!("X-Bridge {mode} · uid={} · {}", uid(), path.display());
    }
    Ok(wire)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;
    use tokio::net::UnixListener;
    use xb_protocol::control::Requirements;
    use xb_transport::ProtocolFailure;

    #[test]
    fn managed_backend_lock_is_exclusive_and_released_on_close() -> Result<()> {
        let path = std::env::temp_dir().join(format!("xb-managed-{}", getrandom::u64().unwrap()));
        let first = managed_lock(&path)?;
        assert!(managed_lock(&path).is_err());
        drop(first);
        drop(managed_lock(&path)?);
        fs::remove_dir(path)?;
        Ok(())
    }

    #[test]
    fn incompatible_error_is_never_treated_as_cold_start() {
        let incompat = anyhow::Error::new(ProtocolFailure::Incompatible {
            local: Requirements::local(),
            peer: Requirements {
                features: 0,
                max_body: 1024,
                version: "0.1.0".into(),
            },
        })
        .context("outer");
        assert!(!is_cold_start_connect_error(&incompat));

        let enoent = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "missing socket",
        ));
        assert!(is_cold_start_connect_error(&enoent));

        let econnrefused = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "stale socket",
        ));
        assert!(is_cold_start_connect_error(&econnrefused));
    }

    #[tokio::test]
    async fn cold_start_activator_sends_numeric_uid_only() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("xb-act-test-{}", getrandom::u64().unwrap_or(88)));
        fs::DirBuilder::new().mode(0o700).create(&root)?;

        let sock = root.join("activate.sock");
        let listener = UnixListener::bind(&sock)?;
        let expected_uid = uid();
        let t1 = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await?;
            assert_eq!(line, format!("{expected_uid}\n"));
            let mut s = reader.into_inner();
            s.write_all(b"OK\n").await?;
            Ok::<_, anyhow::Error>(())
        });
        try_activate_local_service(&sock, expected_uid).await?;
        t1.await??;

        // Rejection must fail immediately without sending a second "ACTIVATE\n" request.
        let sock2 = root.join("activate2.sock");
        let listener2 = UnixListener::bind(&sock2)?;
        let t2 = tokio::spawn(async move {
            let (stream, _) = listener2.accept().await?;
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await?;
            assert_eq!(line, format!("{expected_uid}\n"));
            let mut s = reader.into_inner();
            s.write_all(b"ERR denied\n").await?;
            Ok::<_, anyhow::Error>(())
        });
        let err = try_activate_local_service(&sock2, expected_uid)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("ERR denied"));
        t2.await??;

        // System UIDs must be refused before connecting.
        assert!(send_activate_request(&sock, 0).await.is_err());
        assert!(send_activate_request(&sock, 65534).await.is_err());
        assert!(send_activate_request(&sock, u32::MAX).await.is_err());

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
