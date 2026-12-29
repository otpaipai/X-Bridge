//! PBKDF2 password verification and privilege-separated PAM authentication client.
//!
//! When `XB_PAM_SOCKET` (default `/run/xbridge-pam/pam.sock`) exists, `verify_pam`
//! connects asynchronously over Unix domain socket sending:
//! `<service>\n<user>\n<rhost>\n<password>\n` and reads `"OK\n"` / `"DENY\n"`.
//! Otherwise it falls back to spawning the one-shot `xb-pam-auth` subprocess.
use super::{AuthFailure, nss::validate_username, write_atomic_0600};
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
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    process::Command,
    time::timeout,
};
use xb_protocol::control::{MAX_CHALLENGE_RESPONSE, MAX_PASSWORD};

const PBKDF2_ITERATIONS: u32 = 120_000;
pub const DEFAULT_PAM_SOCKET: &str = "/run/xbridge-pam/pam.sock";
pub const PAM_ROUND_TIMEOUT: Duration = Duration::from_secs(60);
pub const MAX_PAM_ROUNDS: usize = 6;
pub const MFA_CONVERSATION_TTL: Duration = Duration::from_secs(90);
const PAM_IO_TIMEOUT: Duration = Duration::from_secs(5);
const DEVICE_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_PAM_LINE_BYTES: usize = 8192;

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

fn configured_pam_socket() -> Option<PathBuf> {
    std::env::var_os("XB_PAM_SOCKET")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// An explicitly configured broker is mandatory. Only the unprivileged,
/// standalone service may use a sibling helper when the default socket is absent
/// or private to the system gateway.
async fn connect_broker(socket: Option<&Path>) -> Result<Option<UnixStream>> {
    let configured = configured_pam_socket();
    let explicit = socket.or(configured.as_deref());
    let path = explicit.unwrap_or_else(|| Path::new(DEFAULT_PAM_SOCKET));
    match timeout(PAM_IO_TIMEOUT, UnixStream::connect(path))
        .await
        .context("PAM broker connect timeout")?
    {
        Ok(stream) => Ok(Some(stream)),
        Err(e)
            if explicit.is_none()
                && matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::PermissionDenied
                        | std::io::ErrorKind::ConnectionRefused
                ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e).with_context(|| format!("connecting to PAM broker {}", path.display())),
    }
}

fn helper_path() -> Result<PathBuf> {
    Ok(std::env::current_exe()
        .context("locate xb-server executable")?
        .parent()
        .context("executable directory")?
        .join("xb-pam-auth"))
}

// One verdict per connection. Require EOF, so a partial or extended response
// cannot be mistaken for an approval. The caller bounds the entire exchange.
async fn device_reply(reader: impl AsyncRead + Unpin) -> Result<bool> {
    let mut reply = Vec::new();
    reader.take(32).read_to_end(&mut reply).await?;
    match reply.as_slice() {
        b"ACCOUNT\tOK\n" => Ok(true),
        b"ACCOUNT\tDENY\n" => Ok(false),
        _ => anyhow::bail!("invalid or unavailable PAM account verdict"),
    }
}

/// Only for an identity already authenticated by the transport. No password
/// or OTP is sent, and a legacy "OK" can never authorize a device.
async fn device_account(
    service: &str,
    user: &str,
    ip: IpAddr,
    socket: Option<&Path>,
) -> Result<bool> {
    validate_pam_interactive_inputs(service, user, "", None)?;
    let request = format!("@ACCOUNT/1\n{service}\n{user}\n{ip}\n");
    if let Some(mut stream) = connect_broker(socket).await? {
        stream.write_all(request.as_bytes()).await?;
        device_reply(stream).await
    } else {
        let mut child = Command::new(helper_path()?)
            .arg("--account-stdio")
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdin = child.stdin.take().context("missing PAM helper stdin")?;
        stdin.write_all(request.as_bytes()).await?;
        drop(stdin);
        let reply = device_reply(child.stdout.take().context("missing PAM helper stdout")?).await?;
        ensure!(child.wait().await?.success(), "account helper failed");
        Ok(reply)
    }
}

pub async fn authorize_device(
    service: &str,
    user: &str,
    ip: IpAddr,
    socket: Option<&Path>,
    audit: &crate::audit::AuditLogger,
) -> bool {
    let result = timeout(DEVICE_TIMEOUT, device_account(service, user, ip, socket)).await;
    let approved = matches!(result, Ok(Ok(true)));
    let (outcome, details) = match result {
        Ok(Ok(true)) => ("ok", serde_json::json!({"method":"device"})),
        failure => {
            let reason = match failure {
                Ok(Ok(false)) => AuthFailure::PamAccount,
                _ => AuthFailure::Backend,
            };
            eprintln!("device account check denied: {}", reason.reason());
            (
                "denied",
                serde_json::json!({"method":"device", "reason":reason.reason()}),
            )
        }
    };
    audit.emit(
        "auth_login",
        Some(user),
        Some(&ip.to_string()),
        None,
        outcome,
        details,
    );
    approved
}

pub async fn verify_pam(
    pam_service: &str,
    user: &str,
    password: &str,
    peer_ip: Option<&str>,
) -> Result<bool> {
    validate_pam_inputs(pam_service, user, password, peer_ip)?;
    let explicit = configured_pam_socket();
    let sock = explicit
        .as_deref()
        .unwrap_or_else(|| Path::new(DEFAULT_PAM_SOCKET));
    if explicit.is_some() || fs::symlink_metadata(sock).is_ok() {
        return verify_pam_socket(sock, pam_service, user, password, peer_ip).await;
    }
    let helper = helper_path()?;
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

fn validate_pam_interactive_inputs(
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
        password.len() <= MAX_PASSWORD && !password.contains('\0'),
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

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<String> {
    let mut out = Vec::new();
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(String::from_utf8(out)?);
        }
        if let Some(nl_pos) = chunk.iter().position(|&b| b == b'\n') {
            ensure!(
                out.len() + nl_pos < max_bytes,
                "PAM broker reply line exceeded maximum length"
            );
            out.extend_from_slice(&chunk[..=nl_pos]);
            reader.consume(nl_pos + 1);
            return Ok(String::from_utf8(out)?);
        }
        ensure!(
            out.len() + chunk.len() <= max_bytes,
            "PAM broker reply line exceeded maximum length"
        );
        let len = chunk.len();
        out.extend_from_slice(chunk);
        reader.consume(len);
    }
}

pub fn generate_challenge_token() -> Result<String> {
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).map_err(|_| anyhow::anyhow!("RNG unavailable"))?;
    Ok(to_hex(&raw))
}

pub fn tokens_match_ct(expected: &str, provided: &str) -> bool {
    use subtle::ConstantTimeEq;
    expected.as_bytes().ct_eq(provided.as_bytes()).into()
}

#[derive(Debug, PartialEq, Eq)]
pub enum PamStep {
    Challenge {
        prompt: String,
        echo: bool,
        info: String,
    },
    Approved,
    Denied(AuthFailure),
}

pub enum PamStartOutcome {
    Approved,
    Denied(AuthFailure),
    Challenge {
        prompt: String,
        echo: bool,
        info: String,
        session: Box<PamConversationSession>,
    },
}

enum PamTransport {
    Socket {
        reader: BufReader<tokio::net::unix::OwnedReadHalf>,
        writer: tokio::net::unix::OwnedWriteHalf,
        cancel_guard: Option<std::os::unix::net::UnixStream>,
    },
    Subprocess {
        child: Box<tokio::process::Child>,
        reader: BufReader<tokio::process::ChildStdout>,
        writer: tokio::process::ChildStdin,
    },
}

pub struct PamConversationSession {
    transport: PamTransport,
    rounds: usize,
    finished: bool,
}

impl PamConversationSession {
    pub async fn start(
        pam_service: &str,
        user: &str,
        password: &str,
        peer_ip: Option<&str>,
    ) -> Result<PamStartOutcome> {
        validate_pam_interactive_inputs(pam_service, user, password, peer_ip)?;
        if let Some(stream) = connect_broker(None).await? {
            return Self::start_connected_socket(stream, pam_service, user, password, peer_ip)
                .await;
        }
        let helper = helper_path()?;
        Self::start_stdio_helper(&helper, pam_service, user, password, peer_ip).await
    }

    pub async fn start_socket(
        sock_path: &Path,
        pam_service: &str,
        user: &str,
        password: &str,
        peer_ip: Option<&str>,
    ) -> Result<PamStartOutcome> {
        validate_pam_interactive_inputs(pam_service, user, password, peer_ip)?;
        let stream = timeout(PAM_IO_TIMEOUT, UnixStream::connect(sock_path))
            .await
            .context("PAM broker connect timeout")?
            .with_context(|| format!("connecting to PAM broker {}", sock_path.display()))?;
        Self::start_connected_socket(stream, pam_service, user, password, peer_ip).await
    }

    async fn start_connected_socket(
        tokio_stream: UnixStream,
        pam_service: &str,
        user: &str,
        password: &str,
        peer_ip: Option<&str>,
    ) -> Result<PamStartOutcome> {
        let std_stream = tokio_stream.into_std()?;
        let _ = std_stream.set_nonblocking(true);
        let cancel_guard = std_stream.try_clone().ok();
        let stream = UnixStream::from_std(std_stream)?;
        let (read_half, mut write_half) = stream.into_split();
        let rhost = peer_ip.unwrap_or("");
        let header = format!(
            "INTERACTIVE\n{pam_service}\n{user}\n{rhost}\n{}\n",
            to_hex(password.as_bytes())
        );
        timeout(PAM_IO_TIMEOUT, async {
            write_half.write_all(header.as_bytes()).await?;
            write_half.flush().await
        })
        .await
        .context("PAM broker write timeout")??;

        let session = Self {
            transport: PamTransport::Socket {
                reader: BufReader::new(read_half),
                writer: write_half,
                cancel_guard,
            },
            rounds: 0,
            finished: false,
        };
        session.into_start_outcome().await
    }

    async fn start_stdio_helper(
        helper: &Path,
        pam_service: &str,
        user: &str,
        password: &str,
        peer_ip: Option<&str>,
    ) -> Result<PamStartOutcome> {
        ensure!(
            helper.is_file(),
            "PAM helper binary missing at {}",
            helper.display()
        );
        let mut cmd = Command::new(helper);
        cmd.arg("--interactive-stdio")
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .context("spawning xb-pam-auth --interactive-stdio")?;
        let mut stdin = child.stdin.take().context("missing xb-pam-auth stdin")?;
        let stdout = child.stdout.take().context("missing xb-pam-auth stdout")?;
        let rhost = peer_ip.unwrap_or("");
        let header = format!(
            "INTERACTIVE\n{pam_service}\n{user}\n{rhost}\n{}\n",
            to_hex(password.as_bytes())
        );
        timeout(PAM_IO_TIMEOUT, async {
            stdin.write_all(header.as_bytes()).await?;
            stdin.flush().await
        })
        .await
        .context("PAM stdio helper write timeout")??;

        let session = Self {
            transport: PamTransport::Subprocess {
                child: Box::new(child),
                reader: BufReader::new(stdout),
                writer: stdin,
            },
            rounds: 0,
            finished: false,
        };
        session.into_start_outcome().await
    }

    async fn into_start_outcome(mut self) -> Result<PamStartOutcome> {
        match self.read_next_step().await? {
            PamStep::Approved => Ok(PamStartOutcome::Approved),
            PamStep::Denied(reason) => Ok(PamStartOutcome::Denied(reason)),
            PamStep::Challenge { prompt, echo, info } => Ok(PamStartOutcome::Challenge {
                prompt,
                echo,
                info,
                session: Box::new(self),
            }),
        }
    }

    pub async fn respond(&mut self, answer: &str) -> Result<PamStep> {
        ensure!(!self.finished, "PAM conversation already finished");
        ensure!(
            answer.len() <= MAX_CHALLENGE_RESPONSE && !answer.contains('\0'),
            "invalid PAM challenge response"
        );
        let payload = format!("RESPOND\t{}\n", to_hex(answer.as_bytes()));
        let write_res = match &mut self.transport {
            PamTransport::Socket { writer, .. } => {
                timeout(PAM_IO_TIMEOUT, async {
                    writer.write_all(payload.as_bytes()).await?;
                    writer.flush().await
                })
                .await
            }
            PamTransport::Subprocess { writer, .. } => {
                timeout(PAM_IO_TIMEOUT, async {
                    writer.write_all(payload.as_bytes()).await?;
                    writer.flush().await
                })
                .await
            }
        };
        if let Err(e) = write_res.context("PAM response write timeout")? {
            self.finished = true;
            return Err(e.into());
        }
        self.read_next_step().await
    }

    async fn read_next_step(&mut self) -> Result<PamStep> {
        let raw_line = match &mut self.transport {
            PamTransport::Socket { reader, .. } => timeout(
                PAM_ROUND_TIMEOUT,
                read_bounded_line(reader, MAX_PAM_LINE_BYTES),
            )
            .await
            .context("PAM conversation round timed out")??,
            PamTransport::Subprocess { reader, .. } => timeout(
                PAM_ROUND_TIMEOUT,
                read_bounded_line(reader, MAX_PAM_LINE_BYTES),
            )
            .await
            .context("PAM conversation round timed out")??,
        };
        let Some(line) = raw_line.strip_suffix('\n') else {
            self.finish_clean().await;
            anyhow::bail!("incomplete PAM verdict");
        };
        let trimmed = line.strip_suffix('\r').unwrap_or(line);
        match trimmed {
            "OK" => {
                self.finish_clean().await;
                Ok(PamStep::Approved)
            }
            "DENY" | "DENY\tACCOUNT" | "DENY\tSERVICE" => {
                self.finish_clean().await;
                Ok(PamStep::Denied(match trimmed {
                    "DENY\tACCOUNT" => {
                        eprintln!(
                            "PAM authentication succeeded but account policy denied login. \
                             For packaged services run sudo /opt/xbridge/check-runtime.sh --auth USER CLIENT_IP"
                        );
                        AuthFailure::PamAccount
                    }
                    "DENY\tSERVICE" => AuthFailure::Backend,
                    _ => AuthFailure::PamAuth,
                }))
            }
            _ => {
                let Some(rest) = trimmed.strip_prefix("CHALLENGE\t") else {
                    self.cancel().await;
                    anyhow::bail!("unexpected PAM interactive reply");
                };
                let mut parts = rest.split('\t');
                let (Some(echo_str), Some(hex_prompt), Some(hex_info), None) =
                    (parts.next(), parts.next(), parts.next(), parts.next())
                else {
                    self.cancel().await;
                    anyhow::bail!("malformed PAM CHALLENGE fields");
                };
                let echo = match echo_str {
                    "0" => false,
                    "1" => true,
                    _ => {
                        self.cancel().await;
                        anyhow::bail!("invalid PAM CHALLENGE echo flag");
                    }
                };
                let prompt_bytes = match from_hex(hex_prompt) {
                    Ok(b) => b,
                    Err(e) => {
                        self.cancel().await;
                        return Err(e);
                    }
                };
                let info_bytes = match from_hex(hex_info) {
                    Ok(b) => b,
                    Err(e) => {
                        self.cancel().await;
                        return Err(e);
                    }
                };
                self.rounds += 1;
                if self.rounds > MAX_PAM_ROUNDS {
                    self.cancel().await;
                    return Ok(PamStep::Denied(AuthFailure::PamAuth));
                }
                Ok(PamStep::Challenge {
                    prompt: String::from_utf8_lossy(&prompt_bytes).into_owned(),
                    echo,
                    info: String::from_utf8_lossy(&info_bytes).into_owned(),
                })
            }
        }
    }

    async fn finish_clean(&mut self) {
        self.finished = true;
        match &mut self.transport {
            PamTransport::Socket { cancel_guard, .. } => {
                cancel_guard.take();
            }
            PamTransport::Subprocess { child, .. } => {
                let _ = timeout(Duration::from_secs(1), child.wait()).await;
            }
        }
    }

    pub async fn cancel(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        match &mut self.transport {
            PamTransport::Socket {
                writer,
                cancel_guard,
                ..
            } => {
                cancel_guard.take();
                let _ = timeout(Duration::from_millis(500), async {
                    writer.write_all(b"CANCEL\n").await?;
                    writer.shutdown().await
                })
                .await;
            }
            PamTransport::Subprocess { child, writer, .. } => {
                let _ = timeout(Duration::from_millis(500), async {
                    writer.write_all(b"CANCEL\n").await?;
                    writer.shutdown().await
                })
                .await;
                let _ = child.start_kill();
            }
        }
    }
}

impl Drop for PamConversationSession {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let PamTransport::Socket { cancel_guard, .. } = &mut self.transport
            && let Some(mut sock) = cancel_guard.take()
        {
            use std::io::Write;
            let _ = sock.write_all(b"CANCEL\n");
            let _ = sock.shutdown(std::net::Shutdown::Both);
        }
    }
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
    async fn device_check_needs_an_explicit_account_verdict() -> Result<()> {
        let root = std::env::temp_dir().join(format!("xb-acct-{}", getrandom::u64().unwrap()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let sock = root.join("pam.sock");
        let ip = "192.0.2.5".parse()?;
        let check = || device_account("xbridge", "alice", ip, Some(&sock));
        assert!(check().await.is_err());
        let listener = UnixListener::bind(&sock)?;
        for (reply, expected) in [
            ("ACCOUNT\tOK\n", Some(true)),
            ("ACCOUNT\tDENY\n", Some(false)),
            ("ACCOUNT\tERROR\n", None),
            ("OK\n", None),
            ("ACCOUNT\tOK", None),
            ("ACCOUNT\tOK\nextra", None),
            ("", None),
        ] {
            let broker = async {
                let (mut stream, _) = listener.accept().await?;
                let request = b"@ACCOUNT/1\nxbridge\nalice\n192.0.2.5\n";
                let mut received = vec![0; request.len()];
                stream.read_exact(&mut received).await?;
                assert_eq!(&received, request);
                stream.write_all(reply.as_bytes()).await?;
                Ok::<_, anyhow::Error>(())
            };
            let (result, sent) = tokio::join!(check(), broker);
            sent?;
            assert_eq!(result.ok(), expected);
        }
        drop(listener);
        fs::remove_dir_all(root)?;
        Ok(())
    }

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

    #[tokio::test]
    async fn interactive_pam_2round_3round_wrong_otp_round_cap_and_cancel_on_drop() -> Result<()> {
        let root = std::env::temp_dir().join(format!(
            "xb-pam-mfa-sock-{}",
            getrandom::u64().unwrap_or(71)
        ));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let sock = root.join("pam-mfa.sock");
        let listener = UnixListener::bind(&sock)?;
        let (cancel_seen_tx, cancel_seen_rx) = tokio::sync::oneshot::channel::<String>();

        let server = tokio::spawn(async move {
            let mut cancel_tx = Some(cancel_seen_tx);
            for case in 0..5 {
                let (stream, _) = listener.accept().await?;
                let mut reader = BufReader::new(stream);
                let mut magic = String::new();
                let mut service = String::new();
                let mut user = String::new();
                let mut rhost = String::new();
                let mut hex_pw = String::new();
                reader.read_line(&mut magic).await?;
                reader.read_line(&mut service).await?;
                reader.read_line(&mut user).await?;
                reader.read_line(&mut rhost).await?;
                reader.read_line(&mut hex_pw).await?;
                assert_eq!(magic, "INTERACTIVE\n");
                assert_eq!(service, "xbridge\n");
                assert_eq!(user, "alice\n");
                assert_eq!(rhost, "10.0.0.77\n");
                let pw = String::from_utf8(from_hex(hex_pw.trim())?)?;
                assert_eq!(pw, "first-factor-pw");

                match case {
                    // Case 0: 2-round Password + TOTP -> OK
                    0 => {
                        let ch = format!(
                            "CHALLENGE\t0\t{}\t{}\n",
                            to_hex(b"Verification code: "),
                            to_hex(b"Enter 6-digit TOTP")
                        );
                        reader.get_mut().write_all(ch.as_bytes()).await?;
                        let mut resp = String::new();
                        reader.read_line(&mut resp).await?;
                        let ans = String::from_utf8(from_hex(
                            resp.trim().strip_prefix("RESPOND\t").unwrap(),
                        )?)?;
                        assert_eq!(ans, "123456");
                        reader.get_mut().write_all(b"OK\n").await?;
                    }
                    // Case 1: 3-round Duo banner + option (echo=1) + OTP (echo=0) -> OK
                    1 => {
                        let duo_menu = "1. Duo Push to +1-XXX-555-0199\n2. SMS passcodes\nPasscode or option (1-2): ";
                        let ch1 = format!(
                            "CHALLENGE\t1\t{}\t{}\n",
                            to_hex(duo_menu.as_bytes()),
                            to_hex(b"Duo Two-Factor Login")
                        );
                        reader.get_mut().write_all(ch1.as_bytes()).await?;
                        let mut r1 = String::new();
                        reader.read_line(&mut r1).await?;
                        let a1 = String::from_utf8(from_hex(
                            r1.trim().strip_prefix("RESPOND\t").unwrap(),
                        )?)?;
                        assert_eq!(a1, "2");

                        let ch2 = format!(
                            "CHALLENGE\t0\t{}\t{}\n",
                            to_hex(b"SMS passcode: "),
                            to_hex(b"Passcodes sent via SMS")
                        );
                        reader.get_mut().write_all(ch2.as_bytes()).await?;
                        let mut r2 = String::new();
                        reader.read_line(&mut r2).await?;
                        let a2 = String::from_utf8(from_hex(
                            r2.trim().strip_prefix("RESPOND\t").unwrap(),
                        )?)?;
                        assert_eq!(a2, "998877");
                        reader.get_mut().write_all(b"OK\n").await?;
                    }
                    // Case 2: Wrong OTP -> DENY
                    2 => {
                        let ch = format!("CHALLENGE\t0\t{}\t\n", to_hex(b"Verification code: "));
                        reader.get_mut().write_all(ch.as_bytes()).await?;
                        let mut resp = String::new();
                        reader.read_line(&mut resp).await?;
                        let ans = String::from_utf8(from_hex(
                            resp.trim().strip_prefix("RESPOND\t").unwrap(),
                        )?)?;
                        assert_eq!(ans, "000000");
                        reader.get_mut().write_all(b"DENY\n").await?;
                    }
                    // Case 3: Abrupt Drop of PamConversationSession sends CANCEL\n immediately
                    3 => {
                        let ch =
                            format!("CHALLENGE\t0\t{}\t\n", to_hex(b"Push approval waiting: "));
                        reader.get_mut().write_all(ch.as_bytes()).await?;
                        let mut abort_line = String::new();
                        reader.read_line(&mut abort_line).await?;
                        if let Some(tx) = cancel_tx.take() {
                            let _ = tx.send(abort_line);
                        }
                    }
                    // Case 4: > 6 rounds capped and cancelled
                    4 => {
                        for r in 1..=7 {
                            let ch = format!(
                                "CHALLENGE\t0\t{}\t\n",
                                to_hex(format!("Round {r}: ").as_bytes())
                            );
                            if reader.get_mut().write_all(ch.as_bytes()).await.is_err() {
                                break;
                            }
                            let mut line = String::new();
                            if reader.read_line(&mut line).await? == 0 || line == "CANCEL\n" {
                                break;
                            }
                        }
                    }
                    _ => unreachable!(),
                }
            }
            Ok::<_, anyhow::Error>(())
        });

        // Case 0: 2-round
        let PamStartOutcome::Challenge {
            prompt,
            echo,
            info,
            mut session,
        } = PamConversationSession::start_socket(
            &sock,
            "xbridge",
            "alice",
            "first-factor-pw",
            Some("10.0.0.77"),
        )
        .await?
        else {
            panic!("expected 2FA challenge");
        };
        assert_eq!(prompt, "Verification code: ");
        assert!(!echo);
        assert_eq!(info, "Enter 6-digit TOTP");
        assert_eq!(session.respond("123456").await?, PamStep::Approved);

        // Case 1: 3-round Duo menu + sanitize_challenge_text check
        let PamStartOutcome::Challenge {
            prompt,
            echo,
            info,
            mut session,
        } = PamConversationSession::start_socket(
            &sock,
            "xbridge",
            "alice",
            "first-factor-pw",
            Some("10.0.0.77"),
        )
        .await?
        else {
            panic!("expected Duo round 1 challenge");
        };
        assert!(echo);
        let (clean_prompt, clean_info) =
            xb_protocol::control::sanitize_challenge_text(&prompt, &info);
        assert_eq!(clean_prompt, "Passcode or option (1-2): ");
        assert!(clean_info.contains("Duo Two-Factor Login"));
        assert!(clean_info.contains("1. Duo Push"));
        let PamStep::Challenge {
            prompt: p2,
            echo: e2,
            info: i2,
        } = session.respond("2").await?
        else {
            panic!("expected Duo round 2 challenge");
        };
        assert_eq!(p2, "SMS passcode: ");
        assert!(!e2);
        assert_eq!(i2, "Passcodes sent via SMS");
        assert_eq!(session.respond("998877").await?, PamStep::Approved);

        // Case 2: Wrong OTP -> Denied
        let PamStartOutcome::Challenge { mut session, .. } = PamConversationSession::start_socket(
            &sock,
            "xbridge",
            "alice",
            "first-factor-pw",
            Some("10.0.0.77"),
        )
        .await?
        else {
            panic!("expected challenge");
        };
        assert_eq!(
            session.respond("000000").await?,
            PamStep::Denied(AuthFailure::PamAuth)
        );

        // Case 3: Abrupt Drop -> broker observes CANCEL\n
        {
            let PamStartOutcome::Challenge { session, .. } = PamConversationSession::start_socket(
                &sock,
                "xbridge",
                "alice",
                "first-factor-pw",
                Some("10.0.0.77"),
            )
            .await?
            else {
                panic!("expected challenge");
            };
            drop(session);
        }
        let cancel_msg = timeout(Duration::from_secs(2), cancel_seen_rx).await??;
        assert_eq!(cancel_msg, "CANCEL\n");

        // Case 4: > 6 rounds -> Denied on 7th challenge
        let PamStartOutcome::Challenge { mut session, .. } = PamConversationSession::start_socket(
            &sock,
            "xbridge",
            "alice",
            "first-factor-pw",
            Some("10.0.0.77"),
        )
        .await?
        else {
            panic!("expected round 1");
        };
        for expected_round in 2..=6 {
            let step = session.respond("next").await?;
            assert!(
                matches!(step, PamStep::Challenge { ref prompt, .. } if prompt.contains(&expected_round.to_string()))
            );
        }
        assert_eq!(
            session.respond("next").await?,
            PamStep::Denied(AuthFailure::PamAuth)
        );

        // Constant-time token checks
        let tok = generate_challenge_token()?;
        assert_eq!(tok.len(), 32);
        assert!(tokens_match_ct(&tok, &tok));
        assert!(!tokens_match_ct(&tok, "00000000000000000000000000000000"));
        assert!(!tokens_match_ct(&tok, &tok[..31]));

        server.await??;
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
