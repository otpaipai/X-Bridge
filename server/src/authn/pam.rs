//! PBKDF2 password verification and privilege-separated PAM authentication client.
//!
//! When `XB_PAM_SOCKET` (default `/run/xbridge-pam/pam.sock`) exists, `verify_pam`
//! connects asynchronously over Unix domain socket sending:
//! `<service>\n<user>\n<rhost>\n<password>\n` and reads `"OK\n"` / `"DENY\n"`.
//! Otherwise it falls back to spawning the one-shot `xb-pam-auth` subprocess.
use super::{nss::validate_username, write_atomic_0600};
use anyhow::{Context, Result, ensure};
use ring::pbkdf2::{self, PBKDF2_HMAC_SHA256};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    net::IpAddr,
    num::NonZeroU32,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    process::Command,
    time::timeout,
};
use xb_protocol::control::MAX_PASSWORD;

const PBKDF2_ITERATIONS: u32 = 120_000;
pub const DEFAULT_PAM_SOCKET: &str = "/run/xbridge-pam/pam.sock";

#[derive(Default, Serialize, Deserialize)]
struct PasswdFile {
    #[serde(default)]
    users: BTreeMap<String, PasswdRecord>,
}

#[derive(Serialize, Deserialize)]
struct PasswdRecord {
    iterations: u32,
    salt_hex: String,
    hash_hex: String,
}

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn from_hex(hex: &str) -> Result<Vec<u8>> {
    ensure!(hex.len().is_multiple_of(2), "odd hex length");
    let mut out = Vec::with_capacity(hex.len() / 2);
    for i in (0..hex.len()).step_by(2) {
        out.push(u8::from_str_radix(&hex[i..i + 2], 16)?);
    }
    Ok(out)
}

pub fn set_passwd_entry(path: &Path, user: &str, password: &str) -> Result<()> {
    validate_username(user)?;
    ensure!(
        !password.is_empty() && password.len() <= MAX_PASSWORD && !password.contains('\0'),
        "password must be 1..={MAX_PASSWORD} UTF-8 bytes without NUL"
    );
    let mut store = if path.exists() {
        let m = fs::symlink_metadata(path)?;
        ensure!(
            m.is_file() && m.permissions().mode() & 0o077 == 0,
            "passwd file must be private (0600)"
        );
        serde_json::from_slice::<PasswdFile>(&fs::read(path)?)?
    } else {
        PasswdFile::default()
    };
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|_| anyhow::anyhow!("RNG unavailable"))?;
    let mut hash = [0u8; 32];
    pbkdf2::derive(
        PBKDF2_HMAC_SHA256,
        NonZeroU32::new(PBKDF2_ITERATIONS).unwrap(),
        &salt,
        password.as_bytes(),
        &mut hash,
    );
    store.users.insert(
        user.to_owned(),
        PasswdRecord {
            iterations: PBKDF2_ITERATIONS,
            salt_hex: to_hex(&salt),
            hash_hex: to_hex(&hash),
        },
    );
    let encoded = serde_json::to_vec_pretty(&store)?;
    write_atomic_0600(path, &encoded)
}

pub fn verify_passwd_entry(path: &Path, user: &str, password: &str) -> Result<Option<bool>> {
    if !path.exists() {
        return Ok(None);
    }
    let m = fs::symlink_metadata(path)?;
    ensure!(
        m.is_file() && m.permissions().mode() & 0o022 == 0,
        "passwd file must not be writable by others"
    );
    let store: PasswdFile = serde_json::from_slice(&fs::read(path)?)?;
    let Some(rec) = store.users.get(user) else {
        return Ok(None);
    };
    ensure!(
        (10_000..=2_000_000).contains(&rec.iterations),
        "invalid PBKDF2 iteration count"
    );
    let salt = from_hex(&rec.salt_hex)?;
    let hash = from_hex(&rec.hash_hex)?;
    ensure!(
        salt.len() == 16 && hash.len() == 32,
        "invalid PBKDF2 record"
    );
    let ok = pbkdf2::verify(
        PBKDF2_HMAC_SHA256,
        NonZeroU32::new(rec.iterations).unwrap(),
        &salt,
        password.as_bytes(),
        &hash,
    )
    .is_ok();
    Ok(Some(ok))
}

pub async fn verify_passwd_entry_async(
    path: PathBuf,
    user: String,
    password: String,
) -> Result<Option<bool>> {
    tokio::task::spawn_blocking(move || verify_passwd_entry(&path, &user, &password))
        .await
        .context("PBKDF2 verification worker panicked")?
}

fn validate_pam_inputs(
    pam_service: &str,
    user: &str,
    password: &str,
    rhost: Option<&str>,
) -> Result<()> {
    validate_username(user)?;
    ensure!(
        !pam_service.is_empty()
            && pam_service.len() <= 64
            && pam_service
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "invalid PAM service name"
    );
    ensure!(
        !password.is_empty() && password.len() <= MAX_PASSWORD && !password.contains(['\0', '\n']),
        "invalid password characters"
    );
    if let Some(ip) = rhost {
        ensure!(
            ip.len() <= 255
                && !ip.chars().any(|c| c.is_control() || c.is_whitespace())
                && !ip.contains('\0'),
            "invalid PAM remote host"
        );
    }
    Ok(())
}

/// Connect to the privilege-separated `xb-pam-auth --daemon-socket` broker using
/// the `<service>\n<user>\n<rhost>\n<password>\n` -> `"OK\n"` / `"DENY\n"` protocol.
pub async fn verify_pam_socket(
    sock_path: &Path,
    pam_service: &str,
    user: &str,
    password: &str,
    peer_ip: Option<&str>,
) -> Result<bool> {
    validate_pam_inputs(pam_service, user, password, peer_ip)?;
    let rhost = peer_ip.unwrap_or("");
    let payload = format!("{pam_service}\n{user}\n{rhost}\n{password}\n");
    let mut stream = timeout(Duration::from_secs(5), UnixStream::connect(sock_path))
        .await
        .context("PAM broker connect timeout")?
        .with_context(|| format!("connecting to PAM broker {}", sock_path.display()))?;
    timeout(Duration::from_secs(5), async {
        stream.write_all(payload.as_bytes()).await?;
        stream.flush().await
    })
    .await
    .context("PAM broker write timeout")??;
    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .context("PAM broker response timeout")??;
    match line.trim() {
        "OK" => Ok(true),
        "DENY" | "" => Ok(false),
        other => anyhow::bail!("unexpected PAM broker reply: {other}"),
    }
}

pub fn configured_pam_socket() -> PathBuf {
    std::env::var_os("XB_PAM_SOCKET")
        .filter(|v| !v.is_empty())
        .map_or_else(|| PathBuf::from(DEFAULT_PAM_SOCKET), PathBuf::from)
}

pub async fn verify_pam(
    pam_service: &str,
    user: &str,
    password: &str,
    peer_ip: Option<&str>,
) -> Result<bool> {
    validate_pam_inputs(pam_service, user, password, peer_ip)?;
    let sock = configured_pam_socket();
    if fs::symlink_metadata(&sock).is_ok() {
        return verify_pam_socket(&sock, pam_service, user, password, peer_ip).await;
    }
    let exe = std::env::current_exe().context("locate xb-server executable")?;
    let helper = exe
        .parent()
        .context("executable directory")?
        .join("xb-pam-auth");
    ensure!(
        helper.is_file(),
        "PAM helper binary missing at {}",
        helper.display()
    );
    let mut cmd = Command::new(&helper);
    cmd.env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(ip) = peer_ip.filter(|s| !s.is_empty() && !s.contains('\0')) {
        cmd.env("XB_PAM_RHOST", ip);
    }
    let mut child = cmd.spawn().context("spawning xb-pam-auth")?;
    let payload = format!("{pam_service}\n{user}\n{password}\n");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(payload.as_bytes()).await?;
        stdin.shutdown().await?;
    }
    let status = timeout(Duration::from_secs(5), child.wait())
        .await
        .context("PAM verification timed out")??;
    Ok(status.success())
}

pub fn log_auth_attempt(user: &str, peer_ip: Option<IpAddr>, outcome: &str) {
    let clean_user: String = if user.is_empty() {
        "<empty>".to_owned()
    } else {
        user.chars()
            .take(64)
            .map(|c| {
                if c.is_control() || c.is_whitespace() {
                    '_'
                } else {
                    c
                }
            })
            .collect()
    };
    let peer = peer_ip.map_or_else(|| "local".to_owned(), |ip| ip.to_string());
    eprintln!("xbridge-auth: user={clean_user} peer={peer} outcome={outcome}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn verify_pam_socket_speaks_broker_protocol() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("xb-pam-sock-{}", getrandom::u64().unwrap_or(31)));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let sock = root.join("pam.sock");
        let listener = UnixListener::bind(&sock)?;

        let server = tokio::spawn(async move {
            for idx in 0..2 {
                let (stream, _) = listener.accept().await?;
                let mut reader = BufReader::new(stream);
                let mut service = String::new();
                let mut user = String::new();
                let mut rhost = String::new();
                let mut pass = String::new();
                reader.read_line(&mut service).await?;
                reader.read_line(&mut user).await?;
                reader.read_line(&mut rhost).await?;
                reader.read_line(&mut pass).await?;
                assert_eq!(service, "xbridge\n");
                assert_eq!(user, "alice\n");
                assert_eq!(rhost, if idx == 0 { "10.0.0.5\n" } else { "\n" });
                let ok = pass == "good-pass\n";
                let mut s = reader.into_inner();
                s.write_all(if ok { b"OK\n" } else { b"DENY\n" }).await?;
                s.shutdown().await?;
            }
            Ok::<_, anyhow::Error>(())
        });

        assert!(verify_pam_socket(&sock, "xbridge", "alice", "good-pass", Some("10.0.0.5")).await?);
        assert!(!verify_pam_socket(&sock, "xbridge", "alice", "wrong-pass", None).await?);
        server.await??;

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[tokio::test]
    async fn pbkdf2_sync_and_async_verify() -> Result<()> {
        let root = std::env::temp_dir().join(format!("xb-pw-{}", getrandom::u64().unwrap_or(33)));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let pw_file = root.join("passwd");
        set_passwd_entry(&pw_file, "alice", "S3cret-HPC!")?;
        assert_eq!(
            verify_passwd_entry(&pw_file, "alice", "S3cret-HPC!")?,
            Some(true)
        );
        assert_eq!(
            verify_passwd_entry(&pw_file, "alice", "wrong")?,
            Some(false)
        );
        assert_eq!(verify_passwd_entry(&pw_file, "bob", "S3cret-HPC!")?, None);
        assert_eq!(
            verify_passwd_entry_async(pw_file.clone(), "alice".into(), "S3cret-HPC!".into())
                .await?,
            Some(true)
        );
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
