//! Embedded SSH for portable clients: supports both static JSON profiles
//! (pinned host keys + Ed25519 keyfiles) and interactive NIS/LDAP password
//! or keyfile login with host-key fingerprint verification / TOFU for 1-click TLS pairing.
//!
//! Multi-factor logins (password + OTP / Duo via `keyboard-interactive`, and
//! passphrase-protected keys) are driven through an application supplied
//! [`SshPrompter`] callback.
use crate::{ByteStream, HANDSHAKE, Wire};
use anyhow::{Context, Result, bail, ensure};
use russh::{
    ChannelMsg, MethodKind,
    client::Prompt,
    client::{self, KeyboardInteractiveAuthResponse},
    keys::{self, HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate},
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

/// One `keyboard-interactive` `InfoRequest` (or a local key-passphrase
/// request) to be shown to the user. `prompts` holds `(text, echo)` pairs;
/// `echo == false` means the answer must be masked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshInteractiveChallenge {
    pub name: String,
    pub instructions: String,
    pub prompts: Vec<(String, bool)>,
}

impl SshInteractiveChallenge {
    fn from_prompts(name: &str, instructions: &str, prompts: &[Prompt]) -> Self {
        Self {
            name: name.to_owned(),
            instructions: instructions.to_owned(),
            prompts: prompts.iter().map(|p| (p.prompt.clone(), p.echo)).collect(),
        }
    }

    fn passphrase(path: &Path) -> Self {
        Self {
            name: "SSH key passphrase".to_owned(),
            instructions: format!("Enter the passphrase for {}", path.display()),
            prompts: vec![(KEY_PASSPHRASE_PROMPT.to_owned(), false)],
        }
    }
}

/// Blocking UI callback answering an [`SshInteractiveChallenge`]; it must
/// return exactly one answer per prompt (or an error to cancel the login).
/// It is invoked on a blocking thread, so it may wait for a dialog / Duo push.
pub type SshPrompter = Arc<dyn Fn(SshInteractiveChallenge) -> Result<Vec<String>> + Send + Sync>;

pub const KEY_PASSPHRASE_PROMPT: &str = "SSH key passphrase";
const MAX_KI_ROUNDS: usize = 8;
const INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Clone)]
pub enum SshCredential {
    Password(String),
    KeyFile(PathBuf),
    /// Password first (via `password` or the first masked `keyboard-interactive`
    /// prompt), then any further factors through `prompter`.
    PasswordMfa {
        password: String,
        prompter: SshPrompter,
    },
    /// Key file, optionally passphrase protected, optionally followed by
    /// `keyboard-interactive` factors (`AuthenticationMethods publickey,keyboard-interactive`).
    KeyFileMfa {
        path: PathBuf,
        passphrase: Option<String>,
        prompter: Option<SshPrompter>,
    },
}

impl SshCredential {
    pub fn prompter(&self) -> Option<&SshPrompter> {
        match self {
            Self::PasswordMfa { prompter, .. } => Some(prompter),
            Self::KeyFileMfa { prompter, .. } => prompter.as_ref(),
            Self::Password(_) | Self::KeyFile(_) => None,
        }
    }

    /// Overall connect + authentication budget: human typing / Duo push needs
    /// far longer than the unattended handshake.
    pub fn handshake_timeout(&self) -> Duration {
        if self.prompter().is_some() {
            INTERACTIVE_TIMEOUT
        } else {
            HANDSHAKE * 2
        }
    }
}

impl fmt::Debug for SshCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Password(_) => f.write_str("Password(..)"),
            Self::KeyFile(p) => f.debug_tuple("KeyFile").field(p).finish(),
            Self::PasswordMfa { .. } => f.write_str("PasswordMfa { .. }"),
            Self::KeyFileMfa {
                path,
                passphrase,
                prompter,
            } => f
                .debug_struct("KeyFileMfa")
                .field("path", path)
                .field("has_passphrase", &passphrase.is_some())
                .field("has_prompter", &prompter.is_some())
                .finish(),
        }
    }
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

/// Answers that can be given without asking the user: an empty `InfoRequest`
/// (sent by some servers between factors, e.g. after a Duo push) gets an empty
/// reply, and the first lone masked prompt gets the account password once.
/// `None` means the user must be prompted.
fn keyboard_interactive_auto_answer(
    password: Option<&str>,
    password_used: &mut bool,
    prompts: &[(String, bool)],
) -> Option<Vec<String>> {
    if prompts.is_empty() {
        return Some(Vec::new());
    }
    match password {
        Some(pw) if prompts.len() == 1 && !prompts[0].1 && !*password_used => {
            *password_used = true;
            Some(vec![pw.to_owned()])
        }
        _ => None,
    }
}

async fn ask(prompter: &SshPrompter, challenge: SshInteractiveChallenge) -> Result<Vec<String>> {
    let expected = challenge.prompts.len();
    let prompter = prompter.clone();
    let answers = tokio::task::spawn_blocking(move || prompter(challenge))
        .await
        .context("SSH prompt task failed")??;
    ensure!(
        answers.len() == expected,
        "SSH prompt returned {} answers for {expected} prompts",
        answers.len()
    );
    Ok(answers)
}

/// Whether the server wants (more) `keyboard-interactive` after a failed or
/// partially successful method.
fn wants_keyboard_interactive(remaining: &[MethodKind], partial_success: bool) -> bool {
    partial_success || remaining.contains(&MethodKind::KeyboardInteractive)
}

async fn keyboard_interactive(
    handle: &mut Connection,
    user: &str,
    password: Option<&str>,
    mut password_used: bool,
    prompter: Option<&SshPrompter>,
) -> Result<()> {
    let mut resp = handle
        .authenticate_keyboard_interactive_start(user.to_owned(), None::<String>)
        .await?;
    for _ in 0..MAX_KI_ROUNDS {
        match resp {
            KeyboardInteractiveAuthResponse::Success => return Ok(()),
            KeyboardInteractiveAuthResponse::Failure { .. } => {
                bail!("SSH keyboard-interactive authentication rejected")
            }
            KeyboardInteractiveAuthResponse::InfoRequest {
                name,
                instructions,
                prompts,
            } => {
                let challenge =
                    SshInteractiveChallenge::from_prompts(&name, &instructions, &prompts);
                let answers = match keyboard_interactive_auto_answer(
                    password,
                    &mut password_used,
                    &challenge.prompts,
                ) {
                    Some(a) => a,
                    None => {
                        let Some(prompter) = prompter else {
                            bail!(
                                "SSH server requested additional authentication ({}) but no interactive prompt is available",
                                challenge
                                    .prompts
                                    .first()
                                    .map(|p| p.0.trim())
                                    .unwrap_or("keyboard-interactive")
                            );
                        };
                        ask(prompter, challenge).await?
                    }
                };
                resp = handle
                    .authenticate_keyboard_interactive_respond(answers)
                    .await?;
            }
        }
    }
    bail!("SSH keyboard-interactive authentication exceeded {MAX_KI_ROUNDS} rounds")
}

fn is_encrypted_key_error(e: &keys::Error) -> bool {
    matches!(e, keys::Error::KeyIsEncrypted)
}

/// Loads a private key, decrypting it with `passphrase` or (once) with a
/// passphrase obtained from `prompter` when the key is encrypted.
async fn load_identity(
    path: &Path,
    passphrase: Option<&str>,
    prompter: Option<&SshPrompter>,
) -> Result<PrivateKey> {
    match keys::load_secret_key(path, None) {
        Ok(k) => Ok(k),
        Err(e) if is_encrypted_key_error(&e) => {
            let pass = match (passphrase, prompter) {
                (Some(p), _) => p.to_owned(),
                (None, Some(prompter)) => ask(prompter, SshInteractiveChallenge::passphrase(path))
                    .await?
                    .remove(0),
                (None, None) => bail!("SSH private key is passphrase protected"),
            };
            keys::load_secret_key(path, Some(&pass))
                .context("decrypt SSH private key (wrong passphrase?)")
        }
        Err(e) => Err(e).context("read SSH private key"),
    }
}

async fn authenticate_handle(
    handle: &mut Connection,
    user: &str,
    cred: &SshCredential,
) -> Result<()> {
    match cred {
        SshCredential::KeyFile(path) => publickey(handle, user, path, None, None).await,
        SshCredential::KeyFileMfa {
            path,
            passphrase,
            prompter,
        } => publickey(handle, user, path, passphrase.as_deref(), prompter.as_ref()).await,
        SshCredential::Password(password) => password_login(handle, user, password, None).await,
        SshCredential::PasswordMfa { password, prompter } => {
            password_login(handle, user, password, Some(prompter)).await
        }
    }
}

async fn publickey(
    handle: &mut Connection,
    user: &str,
    path: &Path,
    passphrase: Option<&str>,
    prompter: Option<&SshPrompter>,
) -> Result<()> {
    let identity = load_identity(path, passphrase, prompter).await?;
    let auth = handle
        .authenticate_publickey(
            user.to_owned(),
            PrivateKeyWithHashAlg::new(Arc::new(identity), None),
        )
        .await?;
    match auth {
        russh::client::AuthResult::Success => Ok(()),
        russh::client::AuthResult::Failure {
            remaining_methods,
            partial_success: true,
        } if prompter.is_some() && remaining_methods.contains(&MethodKind::KeyboardInteractive) => {
            keyboard_interactive(handle, user, None, true, prompter).await
        }
        russh::client::AuthResult::Failure { .. } => {
            bail!("SSH public key authentication rejected")
        }
    }
}

async fn password_login(
    handle: &mut Connection,
    user: &str,
    password: &str,
    prompter: Option<&SshPrompter>,
) -> Result<()> {
    let pw_res = handle
        .authenticate_password(user.to_owned(), password.to_owned())
        .await?;
    match pw_res {
        russh::client::AuthResult::Success => Ok(()),
        russh::client::AuthResult::Failure {
            remaining_methods,
            partial_success,
        } => {
            // Enterprise Linux sshd with PAM often routes NIS/LDAP passwords (and any
            // OTP / Duo second factor) via keyboard-interactive. After a partial
            // success the password was already accepted and must not be replayed.
            ensure!(
                wants_keyboard_interactive(&remaining_methods, partial_success),
                "SSH password authentication rejected"
            );
            keyboard_interactive(handle, user, Some(password), partial_success, prompter)
                .await
                .context("SSH password authentication rejected")
        }
    }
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
    // A strict legacy responder closes its subsystem after Incompatible.
    // Keep the authenticated SSH connection, including any jump, for the retry.
    let mut wire = Wire::connect_compatible(|| async {
        let mut session = last.channel_open_session().await?;
        session.request_subsystem(true, "xbridge").await?;
        loop {
            match session.wait().await {
                Some(ChannelMsg::Success) => break,
                Some(ChannelMsg::WindowAdjusted { .. }) => continue,
                _ => bail!("SSH target rejected xbridge subsystem. Ask the administrator to run sudo /opt/xbridge/check-runtime.sh --ssh"),
            }
        }
        Ok(Wire::new(session.into_stream()))
    })
    .await?;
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
    let limit = credential.handshake_timeout();
    let work = async {
        let socket = tcp(host, port).await.context("SSH TCP connect failed")?;
        let mut cfg = client::Config::default();
        cfg.max_channels = 4;
        cfg.inactivity_timeout = Some(Duration::from_secs(60).max(limit));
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
        let wire = open_xbridge_channel(vec![handle]).await?;
        let (fp, key) = observed.lock().unwrap().take().unwrap_or_default();
        Ok((wire, fp, key))
    };
    timeout(limit, work)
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

    fn p(text: &str, echo: bool) -> (String, bool) {
        (text.to_owned(), echo)
    }

    #[test]
    fn keyboard_interactive_supplies_password_once_then_defers_to_prompter() {
        let mut used = false;
        assert_eq!(
            keyboard_interactive_auto_answer(Some("s3cret"), &mut used, &[p("Password: ", false)]),
            Some(vec!["s3cret".to_owned()])
        );
        assert!(used);
        // A second masked prompt (OTP, or PAM retry) must not replay the password.
        assert_eq!(
            keyboard_interactive_auto_answer(Some("s3cret"), &mut used, &[p("OTP: ", false)]),
            None
        );
        // Empty InfoRequests (between factors / after Duo push) get empty replies.
        assert_eq!(
            keyboard_interactive_auto_answer(Some("s3cret"), &mut used, &[]),
            Some(vec![])
        );
        let mut fresh = false;
        for prompts in [
            vec![p("Verification code: ", true)],
            vec![p("Password: ", false), p("OTP: ", false)],
            vec![p("Passcode or option (1-3): ", true)],
        ] {
            assert_eq!(
                keyboard_interactive_auto_answer(Some("s3cret"), &mut fresh, &prompts),
                None
            );
            assert!(!fresh);
        }
        // Key + keyboard-interactive: no password to supply.
        assert_eq!(
            keyboard_interactive_auto_answer(None, &mut fresh, &[p("Password: ", false)]),
            None
        );
    }

    #[test]
    fn keyboard_interactive_continuation_rules() {
        assert!(wants_keyboard_interactive(
            &[MethodKind::PublicKey, MethodKind::KeyboardInteractive],
            false
        ));
        assert!(wants_keyboard_interactive(&[MethodKind::PublicKey], true));
        assert!(!wants_keyboard_interactive(&[MethodKind::PublicKey], false));
        assert!(!wants_keyboard_interactive(&[], false));
    }

    #[test]
    fn challenge_conversion_and_credential_helpers() {
        let prompts = vec![
            Prompt {
                prompt: "Password: ".into(),
                echo: false,
            },
            Prompt {
                prompt: "Duo passcode: ".into(),
                echo: true,
            },
        ];
        let c = SshInteractiveChallenge::from_prompts("Duo", "Approve the push", &prompts);
        assert_eq!(c.name, "Duo");
        assert_eq!(c.instructions, "Approve the push");
        assert_eq!(
            c.prompts,
            vec![p("Password: ", false), p("Duo passcode: ", true)]
        );
        let pass = SshInteractiveChallenge::passphrase(Path::new("/home/a/.ssh/id_ed25519"));
        assert_eq!(pass.prompts, vec![p(KEY_PASSPHRASE_PROMPT, false)]);
        assert!(pass.instructions.contains("id_ed25519"));

        let prompter: SshPrompter = Arc::new(|c| Ok(vec![String::new(); c.prompts.len()]));
        let creds = [
            (SshCredential::Password("pw".into()), false),
            (SshCredential::KeyFile("/k".into()), false),
            (
                SshCredential::PasswordMfa {
                    password: "pw".into(),
                    prompter: prompter.clone(),
                },
                true,
            ),
            (
                SshCredential::KeyFileMfa {
                    path: "/k".into(),
                    passphrase: Some("pp".into()),
                    prompter: None,
                },
                false,
            ),
            (
                SshCredential::KeyFileMfa {
                    path: "/k".into(),
                    passphrase: None,
                    prompter: Some(prompter),
                },
                true,
            ),
        ];
        for (cred, interactive) in creds {
            assert_eq!(cred.prompter().is_some(), interactive);
            let expected = if interactive {
                Duration::from_secs(90)
            } else {
                HANDSHAKE * 2
            };
            assert_eq!(cred.handshake_timeout(), expected);
            let dbg = format!("{cred:?}");
            assert!(!dbg.contains("pw") && !dbg.contains("pp"), "{dbg}");
        }
    }

    #[tokio::test]
    async fn prompter_answer_count_is_enforced() {
        let challenge = SshInteractiveChallenge {
            name: String::new(),
            instructions: String::new(),
            prompts: vec![p("A: ", true), p("B: ", false)],
        };
        let good: SshPrompter = Arc::new(|c| Ok(c.prompts.iter().map(|x| x.0.clone()).collect()));
        assert_eq!(
            ask(&good, challenge.clone()).await.unwrap(),
            vec!["A: ".to_owned(), "B: ".to_owned()]
        );
        let short: SshPrompter = Arc::new(|_| Ok(vec!["only".into()]));
        assert!(ask(&short, challenge.clone()).await.is_err());
        let cancel: SshPrompter = Arc::new(|_| bail!("user cancelled"));
        assert!(ask(&cancel, challenge).await.is_err());
    }

    // Ed25519 key encrypted with passphrase "correct horse" (ssh-keygen -N, test only).
    const ENCRYPTED_KEY: &str = include_str!("../tests/data/encrypted_ed25519");

    #[tokio::test]
    async fn encrypted_key_uses_passphrase_or_prompts_once() {
        let dir = std::env::temp_dir().join(format!("xb-ssh-key-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("id_ed25519");
        fs::write(&path, ENCRYPTED_KEY).unwrap();

        let err = load_identity(&path, None, None).await.unwrap_err();
        assert!(err.to_string().contains("passphrase"), "{err:#}");
        assert!(is_encrypted_key_error(
            &keys::load_secret_key(&path, None).unwrap_err()
        ));

        let key = load_identity(&path, Some("correct horse"), None)
            .await
            .unwrap();
        assert_eq!(key.algorithm(), keys::Algorithm::Ed25519);
        assert!(load_identity(&path, Some("wrong"), None).await.is_err());

        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let prompter: SshPrompter = Arc::new(move |c| {
            seen.lock().unwrap().push(c);
            Ok(vec!["correct horse".into()])
        });
        let prompted = load_identity(&path, None, Some(&prompter)).await.unwrap();
        assert_eq!(prompted.algorithm(), keys::Algorithm::Ed25519);
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].prompts, vec![p(KEY_PASSPHRASE_PROMPT, false)]);
        let _ = fs::remove_dir_all(&dir);
    }
}
