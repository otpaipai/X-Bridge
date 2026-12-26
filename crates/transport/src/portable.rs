//! Embedded SSH for portable clients: supports both static JSON profiles
//! (pinned host keys + Ed25519 keyfiles) and interactive NIS/LDAP password
//! or keyfile login with host-key fingerprint verification / TOFU for 1-click TLS pairing.
use crate::{ByteStream, HANDSHAKE, Wire};
use anyhow::{Context, Result, bail, ensure};
use russh::{
    ChannelMsg,
    client::{self, KeyboardInteractiveAuthResponse},
    keys::{self, HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate},
};
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    fmt, fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpStream, time::timeout};

pub(super) type Connection = client::Handle<Verifier>;

#[derive(Debug, Clone)]
pub struct UntrustedSshHostKey {
    pub host: String,
    pub port: u16,
    pub fingerprint: String,
    pub openssh_key: String,
    pub mismatch_expected: Option<String>,
}

impl fmt::Display for UntrustedSshHostKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.mismatch_expected {
            Some(exp) => write!(
                f,
                "SSH host key mismatch for {}:{}: expected {}, presented {}",
                self.host, self.port, exp, self.fingerprint
            ),
            None => write!(
                f,
                "untrusted SSH host {}:{} ({})",
                self.host, self.port, self.fingerprint
            ),
        }
    }
}
impl std::error::Error for UntrustedSshHostKey {}

#[derive(Clone)]
pub enum SshHostPolicy {
    PinnedKey(PublicKey),
    Fingerprint(String),
    Tofu,
    Prompt,
}

#[derive(Clone)]
pub enum SshCredential {
    Password(String),
    KeyFile(PathBuf),
}

type ObservedHostKey = Arc<Mutex<Option<(String, String)>>>;

pub(super) struct Verifier {
    host: String,
    port: u16,
    policy: SshHostPolicy,
    observed: ObservedHostKey,
    rejected: Arc<Mutex<Option<UntrustedSshHostKey>>>,
}

impl client::Handler for Verifier {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        presented: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = presented else {
            return Ok(false);
        };
        let fp = key.fingerprint(HashAlg::Sha256).to_string();
        let openssh = key.to_openssh().unwrap_or_default();
        match &self.policy {
            SshHostPolicy::PinnedKey(expected) => {
                if key.key_data() == expected.key_data() {
                    *self.observed.lock().unwrap() = Some((fp, openssh));
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            SshHostPolicy::Fingerprint(expected) => {
                if fp == expected.trim() {
                    *self.observed.lock().unwrap() = Some((fp, openssh));
                    Ok(true)
                } else {
                    *self.rejected.lock().unwrap() = Some(UntrustedSshHostKey {
                        host: self.host.clone(),
                        port: self.port,
                        fingerprint: fp,
                        openssh_key: openssh,
                        mismatch_expected: Some(expected.clone()),
                    });
                    Ok(false)
                }
            }
            SshHostPolicy::Tofu => {
                *self.observed.lock().unwrap() = Some((fp, openssh));
                Ok(true)
            }
            SshHostPolicy::Prompt => {
                *self.rejected.lock().unwrap() = Some(UntrustedSshHostKey {
                    host: self.host.clone(),
                    port: self.port,
                    fingerprint: fp,
                    openssh_key: openssh,
                    mismatch_expected: None,
                });
                Ok(false)
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Site {
    alias: String,
    host: String,
    port: u16,
    user: String,
    identity: PathBuf,
    host_key: PathBuf,
}

fn sites(path: &Path) -> Result<Vec<Site>> {
    let dir = path.parent().context("missing SSH profile directory")?;
    let meta = fs::metadata(path)?;
    ensure!(
        meta.is_file() && meta.len() <= 256 * 1024,
        "expected a small SSH profile"
    );
    let mut sites: Vec<Site> = serde_json::from_slice(&fs::read(path)?)?;
    ensure!((1..=256).contains(&sites.len()), "invalid SSH profile size");
    let mut aliases = BTreeSet::new();
    for site in &mut sites {
        ensure!(aliases.insert(&site.alias), "duplicate SSH alias");
        for name in [&site.alias, &site.host, &site.user] {
            ensure!(
                (1..=255).contains(&name.len())
                    && !name.chars().any(|c| c.is_control() || c.is_whitespace()),
                "invalid SSH host, alias or account"
            );
        }
        ensure!(site.port > 0, "invalid SSH port");
        site.identity = dir.join(&site.identity);
        site.host_key = dir.join(&site.host_key);
    }
    Ok(sites)
}

fn keyboard_interactive_answers(password: &str, prompts_echo: &[bool]) -> Vec<String> {
    if prompts_echo.len() == 1 && !prompts_echo[0] {
        vec![password.to_owned()]
    } else {
        Vec::new()
    }
}

async fn authenticate_handle(
    handle: &mut Connection,
    user: &str,
    cred: &SshCredential,
) -> Result<()> {
    match cred {
        SshCredential::KeyFile(path) => {
            let identity = keys::load_secret_key(path, None).context("read SSH private key")?;
            let auth = handle
                .authenticate_publickey(
                    user.to_owned(),
                    PrivateKeyWithHashAlg::new(Arc::new(identity), None),
                )
                .await?;
            ensure!(auth.success(), "SSH public key authentication rejected");
        }
        SshCredential::Password(password) => {
            let pw_res = handle
                .authenticate_password(user.to_owned(), password.clone())
                .await?;
            if pw_res.success() {
                return Ok(());
            }
            // Enterprise Linux sshd with PAM often routes NIS/LDAP passwords via keyboard-interactive.
            let mut resp = handle
                .authenticate_keyboard_interactive_start(user.to_owned(), None::<String>)
                .await?;
            for _ in 0..4 {
                match resp {
                    KeyboardInteractiveAuthResponse::Success => return Ok(()),
                    KeyboardInteractiveAuthResponse::Failure { .. } => break,
                    KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                        let echo_flags: Vec<bool> = prompts.iter().map(|p| p.echo).collect();
                        let answers = keyboard_interactive_answers(password, &echo_flags);
                        resp = handle
                            .authenticate_keyboard_interactive_respond(answers)
                            .await?;
                    }
                }
            }
            bail!("SSH password authentication rejected");
        }
    }
    Ok(())
}

async fn connect_site(site: &Site, stream: impl ByteStream + 'static) -> Result<Connection> {
    let key = keys::load_public_key(&site.host_key).context("read pinned SSH host public key")?;
    ensure!(
        matches!(
            keys::load_secret_key(&site.identity, None)
                .context("read OpenSSH Ed25519 identity")?
                .algorithm(),
            keys::Algorithm::Ed25519
        ),
        "portable SSH requires an Ed25519 identity"
    );
    let mut cfg = client::Config::default();
    cfg.max_channels = 4;
    cfg.inactivity_timeout = Some(Duration::from_secs(60));
    let verifier = Verifier {
        host: site.host.clone(),
        port: site.port,
        policy: SshHostPolicy::PinnedKey(key),
        observed: Arc::new(Mutex::new(None)),
        rejected: Arc::new(Mutex::new(None)),
    };
    let mut handle = client::connect_stream(Arc::new(cfg), stream, verifier)
        .await
        .context("SSH handshake or host key verification failed")?;
    authenticate_handle(
        &mut handle,
        &site.user,
        &SshCredential::KeyFile(site.identity.clone()),
    )
    .await?;
    Ok(handle)
}

async fn tcp(host: &str, port: u16) -> Result<TcpStream> {
    let stream = TcpStream::connect((host, port)).await?;
    super::endpoint::configure_tcp(&stream)?;
    Ok(stream)
}

async fn open_xbridge_channel(hops: Vec<Connection>) -> Result<Wire> {
    let last = hops.last().context("missing SSH session")?;
    let mut session = last.channel_open_session().await?;
    session.request_subsystem(true, "xbridge").await?;
    loop {
        match session.wait().await {
            Some(ChannelMsg::Success) => break,
            Some(ChannelMsg::WindowAdjusted { .. }) => continue,
            _ => bail!("SSH target rejected xbridge subsystem"),
        }
    }
    let mut wire = Wire::new(session.into_stream());
    wire.hops = hops;
    Ok(wire)
}

/// Direct embedded-SSH connection supporting NIS/LDAP password or keyfile login and
/// host-key fingerprint verification / TOFU (returns `(Wire, host_fingerprint, openssh_pubkey)`).
pub async fn open_direct(
    host: &str,
    port: u16,
    user: &str,
    credential: SshCredential,
    policy: SshHostPolicy,
) -> Result<(Wire, String, String)> {
    ensure!(
        !host.is_empty()
            && host.len() <= 253
            && !host.chars().any(|c| c.is_control() || c.is_whitespace())
            && port > 0
            && !user.is_empty()
            && user.len() <= 64
            && !user.chars().any(|c| c.is_control() || c.is_whitespace()),
        "invalid SSH host, port, or account name"
    );
    let observed = Arc::new(Mutex::new(None));
    let rejected = Arc::new(Mutex::new(None));
    let work = async {
        let socket = tcp(host, port).await.context("SSH TCP connect failed")?;
        let mut cfg = client::Config::default();
        cfg.max_channels = 4;
        cfg.inactivity_timeout = Some(Duration::from_secs(60));
        let verifier = Verifier {
            host: host.to_owned(),
            port,
            policy,
            observed: observed.clone(),
            rejected: rejected.clone(),
        };
        let mut handle = match client::connect_stream(Arc::new(cfg), socket, verifier).await {
            Ok(h) => h,
            Err(e) => {
                if let Some(untrusted) = rejected.lock().unwrap().take() {
                    return Err(anyhow::Error::new(untrusted));
                }
                return Err(e).context("SSH handshake or host key verification failed");
            }
        };
        authenticate_handle(&mut handle, user, &credential).await?;
        let mut wire = open_xbridge_channel(vec![handle]).await?;
        wire.hello().await?;
        let (fp, key) = observed.lock().unwrap().take().unwrap_or_default();
        Ok((wire, fp, key))
    };
    timeout(HANDSHAKE * 2, work)
        .await
        .context("SSH connection timeout")?
}

pub(super) async fn open(path: &Path, alias: &str, via: Option<&str>) -> Result<Wire> {
    let sites = sites(path).context("load portable SSH profile")?;
    let find = |name: &str| {
        sites
            .iter()
            .find(|s| s.alias == name)
            .context("unknown SSH alias")
    };
    let target = find(alias)?;
    let mut hops = Vec::new();
    let stream: Box<dyn ByteStream> = if let Some(name) = via {
        ensure!(name != alias, "SSH target cannot be its own jump");
        let jump = find(name)?;
        let socket = tcp(&jump.host, jump.port)
            .await
            .context("SSH jump connection failed")?;
        let first = connect_site(jump, socket).await.context("SSH jump")?;
        let channel = first
            .channel_open_direct_tcpip(&target.host, u32::from(target.port), "127.0.0.1", 0)
            .await
            .context("jump could not reach SSH target")?;
        hops.push(first);
        Box::new(channel.into_stream())
    } else {
        Box::new(
            tcp(&target.host, target.port)
                .await
                .context("SSH target connection failed")?,
        )
    };
    let last = connect_site(target, stream).await.context("SSH target")?;
    hops.push(last);
    open_xbridge_channel(hops).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_interactive_only_answers_single_no_echo_prompt() {
        assert_eq!(
            keyboard_interactive_answers("s3cret", &[false]),
            vec!["s3cret".to_owned()]
        );
        assert!(keyboard_interactive_answers("s3cret", &[]).is_empty());
        assert!(keyboard_interactive_answers("s3cret", &[true]).is_empty());
        assert!(keyboard_interactive_answers("s3cret", &[false, false]).is_empty());
        assert!(keyboard_interactive_answers("s3cret", &[false, true]).is_empty());
    }
}
