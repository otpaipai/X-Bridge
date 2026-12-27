//! Authentication subsystem: OS NSS account & RBAC resolution (`nss`),
//! PBKDF2 / privilege-separated PAM verification (`pam`), authorized client
//! certificate storage & in-memory `CertIndex` (`store`), rate limiting, and
//! automatic TLS certificate bootstrap.
pub mod nss;
pub mod pam;
pub mod store;

pub use nss::{AccountDirectory, NssAccount, check_admin_shadow_policy, current_os_account};
pub use pam::{
    MFA_CONVERSATION_TTL, PamConversationSession, PamStartOutcome, PamStep,
    generate_challenge_token, log_auth_attempt, set_passwd_entry, tokens_match_ct, verify_pam,
    verify_passwd_entry_async,
};
pub use store::{
    AuthorizedCertCache, CertIndex, fingerprint_matches, list_paired_device_entries,
    list_paired_devices, revoke_paired_device, save_device,
};

use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, OpenOptions},
    io::Write,
    net::IpAddr,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use xb_protocol::control::Denial;
use xb_transport::cert::{fingerprint_sha256, generate_server_identity, parse_pem_cert};

const MAX_TRACKED_FAILURES: usize = 4096;
const AUTO_TLS_MAX_AGE_SECS: u64 = 330 * 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PasswordAuthMode {
    #[default]
    Off,
    Passwd,
    Pam,
    Auto,
}

impl std::str::FromStr for PasswordAuthMode {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim() {
            "off" => Ok(Self::Off),
            "passwd" => Ok(Self::Passwd),
            "pam" => Ok(Self::Pam),
            "auto" => Ok(Self::Auto),
            other => Err(format!(
                "expected 'off', 'passwd', 'pam', or 'auto', got '{other}'"
            )),
        }
    }
}

pub fn default_user_config_dir() -> Result<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(xdg).join("xbridge"));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home).join(".config/xbridge"));
    }
    let acct = current_os_account()?;
    Ok(acct.home.join(".config/xbridge"))
}

pub fn authorized_dir_for_home(home: &Path) -> PathBuf {
    home.join(".config/xbridge/authorized_clients")
}

pub(crate) fn ensure_private_dir_chain(dir: &Path) -> Result<()> {
    if !dir.exists() {
        if let Some(parent) = dir.parent()
            && !parent.exists()
        {
            fs::create_dir_all(parent)?;
        }
        DirBuilder::new().mode(0o700).create(dir)?;
    }
    let m = fs::symlink_metadata(dir)?;
    ensure!(m.is_dir(), "{} must be a directory", dir.display());
    if m.uid() == crate::uid() && m.mode() & 0o077 != 0 {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    ensure!(
        m.mode() & 0o022 == 0,
        "{} must not be group/world-writable",
        dir.display()
    );
    Ok(())
}

pub(crate) fn write_atomic_0600(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("missing parent directory")?;
    ensure_private_dir_chain(parent)?;
    write_atomic(path, bytes, 0o600)
}

// The caller owns directory policy. Always start private, then set the final
// mode on the new inode so restrictive service umasks cannot break readers.
pub(super) fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let parent = path.parent().context("missing parent directory")?;
    let nonce = getrandom::u64().unwrap_or(0);
    let tmp = parent.join(format!(
        ".tmp-{}-{nonce:016x}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("xb")
    ));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let mut publish = || {
        f.write_all(bytes)?;
        f.set_permissions(fs::Permissions::from_mode(mode))?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    };
    if let Err(e) = publish() {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

pub enum SecretAuthStart {
    Approved {
        method: &'static str,
    },
    Denied,
    Challenge {
        prompt: String,
        echo: bool,
        info: String,
        session: Box<PamConversationSession>,
    },
}

/// Connection-local pending 2FA / MFA state. Strictly bound to a single TCP/TLS
/// connection so dropping the connection immediately cancels the PAM conversation.
pub struct PendingMfa<A> {
    pub token: String,
    pub user: String,
    pub account: A,
    pub pair: Option<xb_protocol::control::DevicePair>,
    pub started_at: Instant,
    pub round: usize,
    pub session: Box<PamConversationSession>,
}

impl<A> PendingMfa<A> {
    pub fn is_expired(&self) -> bool {
        self.is_expired_after(MFA_CONVERSATION_TTL)
    }

    pub fn is_expired_after(&self, ttl: Duration) -> bool {
        self.started_at.elapsed() > ttl
    }

    pub fn matches_token(&self, candidate: &str) -> bool {
        tokens_match_ct(&self.token, candidate)
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn start_secret_auth(
    mode: PasswordAuthMode,
    passwd_file: Option<&Path>,
    user_home_passwd: Option<&Path>,
    pam_service: &str,
    user: &str,
    password: &str,
    peer_ip: Option<IpAddr>,
    pam_socket_override: Option<&Path>,
) -> Result<SecretAuthStart> {
    let peer_str = peer_ip.map(|ip| ip.to_string());
    let run_pam = || async {
        match pam_socket_override {
            Some(sock) => {
                PamConversationSession::start_socket(
                    sock,
                    pam_service,
                    user,
                    password,
                    peer_str.as_deref(),
                )
                .await
            }
            None => {
                PamConversationSession::start(pam_service, user, password, peer_str.as_deref())
                    .await
            }
        }
    };
    match mode {
        PasswordAuthMode::Off => Ok(SecretAuthStart::Denied),
        PasswordAuthMode::Passwd => {
            for candidate in [passwd_file, user_home_passwd].into_iter().flatten() {
                if let Some(matched) = verify_passwd_entry_async(
                    candidate.to_path_buf(),
                    user.to_owned(),
                    password.to_owned(),
                )
                .await?
                {
                    return Ok(if matched {
                        SecretAuthStart::Approved { method: "passwd" }
                    } else {
                        SecretAuthStart::Denied
                    });
                }
            }
            Ok(SecretAuthStart::Denied)
        }
        PasswordAuthMode::Pam => match run_pam().await? {
            PamStartOutcome::Approved => Ok(SecretAuthStart::Approved { method: "pam" }),
            PamStartOutcome::Denied => Ok(SecretAuthStart::Denied),
            PamStartOutcome::Challenge {
                prompt,
                echo,
                info,
                session,
            } => Ok(SecretAuthStart::Challenge {
                prompt,
                echo,
                info,
                session,
            }),
        },
        PasswordAuthMode::Auto => {
            for candidate in [passwd_file, user_home_passwd].into_iter().flatten() {
                if let Some(matched) = verify_passwd_entry_async(
                    candidate.to_path_buf(),
                    user.to_owned(),
                    password.to_owned(),
                )
                .await?
                {
                    return Ok(if matched {
                        SecretAuthStart::Approved { method: "passwd" }
                    } else {
                        SecretAuthStart::Denied
                    });
                }
            }
            match run_pam().await {
                Ok(PamStartOutcome::Approved) => Ok(SecretAuthStart::Approved { method: "pam" }),
                Ok(PamStartOutcome::Challenge {
                    prompt,
                    echo,
                    info,
                    session,
                }) => Ok(SecretAuthStart::Challenge {
                    prompt,
                    echo,
                    info,
                    session,
                }),
                Ok(PamStartOutcome::Denied) | Err(_) => Ok(SecretAuthStart::Denied),
            }
        }
    }
}

#[allow(dead_code)]
pub async fn verify_secret(
    mode: PasswordAuthMode,
    passwd_file: Option<&Path>,
    user_home_passwd: Option<&Path>,
    pam_service: &str,
    user: &str,
    password: &str,
    peer_ip: Option<IpAddr>,
) -> Result<bool> {
    let peer_str = peer_ip.map(|ip| ip.to_string());
    match mode {
        PasswordAuthMode::Off => Ok(false),
        PasswordAuthMode::Passwd => {
            for candidate in [passwd_file, user_home_passwd].into_iter().flatten() {
                if let Some(matched) = verify_passwd_entry_async(
                    candidate.to_path_buf(),
                    user.to_owned(),
                    password.to_owned(),
                )
                .await?
                {
                    return Ok(matched);
                }
            }
            Ok(false)
        }
        PasswordAuthMode::Pam => verify_pam(pam_service, user, password, peer_str.as_deref()).await,
        PasswordAuthMode::Auto => {
            for candidate in [passwd_file, user_home_passwd].into_iter().flatten() {
                if let Some(matched) = verify_passwd_entry_async(
                    candidate.to_path_buf(),
                    user.to_owned(),
                    password.to_owned(),
                )
                .await?
                {
                    return Ok(matched);
                }
            }
            verify_pam(pam_service, user, password, peer_str.as_deref())
                .await
                .or(Ok(false))
        }
    }
}

#[derive(Clone, Default)]
pub struct AuthLimiter {
    entries: Arc<Mutex<BTreeMap<String, FailureState>>>,
}

struct FailureState {
    failures: u32,
    last_failure: Instant,
    blocked_until: Option<Instant>,
}

impl AuthLimiter {
    pub fn check_allowed(
        &self,
        peer_ip: Option<IpAddr>,
        user: &str,
    ) -> std::result::Result<(), Denial> {
        let now = Instant::now();
        let map = self.entries.lock().unwrap();
        for key in Self::keys(peer_ip, user) {
            if let Some(st) = map.get(&key)
                && let Some(until) = st.blocked_until
                && now < until
            {
                return Err(Denial::RateLimited);
            }
        }
        Ok(())
    }

    pub fn record(&self, peer_ip: Option<IpAddr>, user: &str, success: bool) {
        let now = Instant::now();
        let mut map = self.entries.lock().unwrap();
        if map.len() >= MAX_TRACKED_FAILURES {
            map.retain(|_, v| {
                now.saturating_duration_since(v.last_failure) < Duration::from_secs(300)
                    || v.blocked_until.is_some_and(|until| now < until)
            });
        }
        if success {
            map.remove(&format!("u:{user}"));
            return;
        }
        for key in Self::keys(peer_ip, user) {
            if !map.contains_key(&key) && map.len() >= MAX_TRACKED_FAILURES {
                let victim = map
                    .iter()
                    .filter(|(_, v)| v.blocked_until.is_none_or(|until| now >= until))
                    .min_by_key(|(_, v)| v.last_failure)
                    .or_else(|| map.iter().min_by_key(|(_, v)| v.last_failure))
                    .map(|(k, _)| k.clone());
                if let Some(victim) = victim {
                    map.remove(&victim);
                }
            }
            let entry = map.entry(key).or_insert(FailureState {
                failures: 0,
                last_failure: now,
                blocked_until: None,
            });
            if now.saturating_duration_since(entry.last_failure) > Duration::from_secs(120) {
                entry.failures = 0;
            }
            entry.failures = entry.failures.saturating_add(1);
            entry.last_failure = now;
            if entry.failures >= 5 {
                let shift = (entry.failures - 5).min(4);
                let penalty = Duration::from_secs(2u64 << shift).min(Duration::from_secs(30));
                entry.blocked_until = Some(now + penalty);
            }
        }
    }

    fn keys(peer_ip: Option<IpAddr>, user: &str) -> Vec<String> {
        let mut out = vec![format!("u:{user}")];
        if let Some(ip) = peer_ip {
            out.push(format!("ip:{ip}"));
        }
        out
    }
}

pub struct AutoTlsBundle {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
    pub fingerprint: String,
    pub cert_der: Vec<u8>,
}

pub fn x509_not_after_unix(cert_der: &[u8]) -> Option<u64> {
    xb_transport::cert::x509_not_after_unix(cert_der)
}

/// Load existing server certificate in `tls_dir` or automatically generate a
/// self-signed P-256 server certificate with localhost + machine hostname SANs.
/// Automatically regenerates if `server.pem` is invalid DER, older than 330 days,
/// or past its X.509 `notAfter` timestamp.
pub fn ensure_auto_tls(tls_dir: &Path, extra_hosts: &[String]) -> Result<AutoTlsBundle> {
    ensure!(
        tls_dir.is_absolute(),
        "TLS directory must be an absolute path"
    );
    ensure_private_dir_chain(tls_dir)?;
    let cert_path = tls_dir.join("server.pem");
    let key_path = tls_dir.join("server.key");
    if cert_path.exists() && key_path.exists() {
        let km = fs::symlink_metadata(&key_path)?;
        ensure!(
            km.is_file() && km.mode() & 0o007 == 0,
            "server.key must be a private file"
        );
        let cm = fs::symlink_metadata(&cert_path)?;
        ensure!(cm.is_file(), "server.pem must be a regular file");
        let now_sys = SystemTime::now();
        let now_unix = now_sys
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_secs();
        let too_old = cm
            .modified()
            .ok()
            .and_then(|m| now_sys.duration_since(m).ok())
            .is_some_and(|age| age > Duration::from_secs(AUTO_TLS_MAX_AGE_SECS));
        let key_ok =
            fs::read_to_string(&key_path).is_ok_and(|k| k.contains("-----BEGIN PRIVATE KEY-----"));
        if !too_old
            && key_ok
            && let Ok(raw_pem) = fs::read(&cert_path)
            && let Ok(der) = parse_pem_cert(&raw_pem)
            && let Some(not_after) = x509_not_after_unix(&der)
            && now_unix < not_after
        {
            let fingerprint = fingerprint_sha256(&der);
            return Ok(AutoTlsBundle {
                cert_path,
                key_path,
                fingerprint,
                cert_der: der,
            });
        }
        eprintln!(
            "xbridge-tls: regenerating expired or invalid auto-TLS certificate in {}",
            tls_dir.display()
        );
    }
    let mut hosts = vec![
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
        "::1".to_owned(),
    ];
    if let Ok(raw_host) = fs::read_to_string("/etc/hostname") {
        let h = raw_host.trim();
        if !h.is_empty()
            && h.len() <= 253
            && h.bytes().any(|b| b.is_ascii_alphabetic())
            && h.split('.').all(|p| {
                !p.is_empty()
                    && !p.starts_with('-')
                    && !p.ends_with('-')
                    && p.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            })
            && !hosts.iter().any(|x| x.eq_ignore_ascii_case(h))
        {
            hosts.push(h.to_owned());
        }
    }
    for h in extra_hosts {
        if !hosts.iter().any(|x| x.eq_ignore_ascii_case(h)) {
            hosts.push(h.clone());
        }
    }
    let generated = generate_server_identity(&hosts, 365)?;
    write_atomic_0600(&key_path, generated.key_pem.as_bytes())?;
    write_atomic_0600(&cert_path, generated.cert_pem.as_bytes())?;
    Ok(AutoTlsBundle {
        cert_path,
        key_path,
        fingerprint: generated.fingerprint,
        cert_der: generated.cert_der,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limiter_survives_spray_without_dropping_active_blocks() -> Result<()> {
        let limiter = AuthLimiter::default();
        let ip: IpAddr = "10.0.0.15".parse()?;
        for _ in 0..5 {
            assert_eq!(limiter.check_allowed(Some(ip), "alice"), Ok(()));
            limiter.record(Some(ip), "alice", false);
        }
        assert_eq!(
            limiter.check_allowed(Some(ip), "alice"),
            Err(Denial::RateLimited)
        );
        for i in 0..(MAX_TRACKED_FAILURES + 512) {
            limiter.record(None, &format!("spray_user_{i}"), false);
        }
        assert!(limiter.entries.lock().unwrap().len() <= MAX_TRACKED_FAILURES);
        assert_eq!(
            limiter.check_allowed(Some(ip), "alice"),
            Err(Denial::RateLimited)
        );
        let ip2: IpAddr = "10.0.0.99".parse()?;
        for _ in 0..5 {
            limiter.record(Some(ip2), "target_after_spray", false);
        }
        assert_eq!(
            limiter.check_allowed(Some(ip2), "target_after_spray"),
            Err(Denial::RateLimited)
        );
        Ok(())
    }

    #[tokio::test]
    async fn auto_tls_expiry_and_corruption_regenerate_cleanly() -> Result<()> {
        use xb_transport::cert::encode_pem_cert;
        let root =
            std::env::temp_dir().join(format!("xb-autotls-{}", getrandom::u64().unwrap_or(17)));
        DirBuilder::new().mode(0o700).create(&root)?;

        let tls_dir = root.join("tls");
        let b1 = ensure_auto_tls(&tls_dir, &[])?;
        let not_after = x509_not_after_unix(&b1.cert_der).expect("valid DER notAfter");
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(not_after > now_unix + 360 * 86_400);

        let b2 = ensure_auto_tls(&tls_dir, &[])?;
        assert_eq!(b1.fingerprint, b2.fingerprint);

        write_atomic_0600(&b1.cert_path, b"not a valid pem")?;
        let b3 = ensure_auto_tls(&tls_dir, &[])?;
        assert_ne!(b1.fingerprint, b3.fingerprint);
        assert!(x509_not_after_unix(&b3.cert_der).is_some());

        let mut expired_der = b3.cert_der.clone();
        let needle_len = 13usize;
        let mut patched = false;
        for idx in 0..expired_der.len().saturating_sub(2 + needle_len) {
            if expired_der[idx] == 0x17 && usize::from(expired_der[idx + 1]) == needle_len {
                let next_idx = idx + 2 + needle_len;
                if next_idx + 2 + needle_len <= expired_der.len()
                    && expired_der[next_idx] == 0x17
                    && usize::from(expired_der[next_idx + 1]) == needle_len
                {
                    expired_der[idx + 2..idx + 2 + needle_len].copy_from_slice(b"190101000000Z");
                    expired_der[next_idx + 2..next_idx + 2 + needle_len]
                        .copy_from_slice(b"200101000000Z");
                    patched = true;
                    break;
                }
            }
        }
        assert!(patched, "expected two UTCTime fields in generated cert");
        assert!(x509_not_after_unix(&expired_der).unwrap() < now_unix);
        write_atomic_0600(&b3.cert_path, encode_pem_cert(&expired_der)?.as_bytes())?;
        let b4 = ensure_auto_tls(&tls_dir, &[])?;
        assert_ne!(
            encode_pem_cert(&expired_der)?,
            fs::read_to_string(&b4.cert_path)?
        );
        assert!(x509_not_after_unix(&b4.cert_der).unwrap() > now_unix + 360 * 86_400);

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
