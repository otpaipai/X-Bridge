//! Authentication, OS NSS (NIS/LDAP/SSSD) account & admin-role resolution,
//! PBKDF2 password files, out-of-process PAM verification, brute-force rate limiting,
//! automatic TLS bootstrap, and hot-reloaded `authorized_clients/` device pairing.
use anyhow::{Context, Result, ensure};
use ring::pbkdf2::{self, PBKDF2_HMAC_SHA256};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, DirBuilder, OpenOptions},
    io::Write,
    net::IpAddr,
    num::NonZeroU32,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};
use xb_protocol::control::{Denial, DevicePair, MAX_CERT_DER, MAX_PASSWORD};
use xb_transport::cert::{
    encode_pem_cert, fingerprint_sha256, generate_server_identity, parse_pem_cert,
};

const PBKDF2_ITERATIONS: u32 = 120_000;
const MAX_TRACKED_FAILURES: usize = 4096;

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

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NssAccount {
    pub uid: u32,
    pub gid: u32,
    pub user: String,
    pub home: PathBuf,
    #[serde(default = "default_shell")]
    pub shell: PathBuf,
    #[serde(default)]
    pub groups: BTreeSet<String>,
    #[serde(default = "default_channel")]
    pub channel: String,
}

fn default_channel() -> String {
    "default".to_owned()
}

fn default_shell() -> PathBuf {
    PathBuf::from("/bin/bash")
}

impl NssAccount {
    pub fn is_admin(&self, admin_groups: &BTreeSet<String>) -> bool {
        self.groups.iter().any(|g| admin_groups.contains(g))
    }

    pub fn authorized_clients_dir(&self) -> PathBuf {
        authorized_dir_for_home(&self.home)
    }
}

pub fn validate_username(user: &str) -> Result<()> {
    ensure!(
        !user.is_empty()
            && user.len() <= 64
            && !user.starts_with('-')
            && !user.chars().any(|c| c.is_control() || c.is_whitespace())
            && !user.contains([':', '/', '\\', '\0']),
        "invalid account name"
    );
    Ok(())
}

/// Optional rootless test override or static account directory; falls back to OS NSS
/// (`getent passwd` + `id -Gn`, which natively queries local files, NIS, LDAP, and SSSD).
#[derive(Clone, Default)]
pub struct AccountDirectory {
    override_file: Option<PathBuf>,
    shared_auth_root: Option<PathBuf>,
}

impl AccountDirectory {
    pub fn with_shared_auth(
        override_file: Option<PathBuf>,
        shared_auth_root: Option<PathBuf>,
    ) -> Result<Self> {
        if let Some(path) = &override_file {
            ensure!(
                path.is_absolute(),
                "--accounts-file must be an absolute path"
            );
            let m = fs::symlink_metadata(path)?;
            ensure!(
                m.is_file() && m.mode() & 0o022 == 0,
                "--accounts-file must be a private regular file"
            );
        }
        Ok(Self {
            override_file,
            shared_auth_root,
        })
    }

    pub fn list_known_accounts(&self) -> Result<Vec<NssAccount>> {
        if let Some(path) = &self.override_file {
            let list: Vec<NssAccount> = serde_json::from_slice(&fs::read(path)?)?;
            return Ok(list);
        }
        // In OS NSS mode without enumerating an entire 50,000-user LDAP directory,
        // discover accounts that currently have an active /run/xbridge-<uid> runtime dir,
        // a paired device directory under shared_auth_root/<uid>, or are the current owner.
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        if let Ok(me) = current_os_account() {
            seen.insert(me.uid);
            out.push(me);
        }
        if let Ok(entries) = fs::read_dir("/run") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if let Some(uid_str) = name.to_str().and_then(|s| s.strip_prefix("xbridge-"))
                    && let Ok(uid) = uid_str.parse::<u32>()
                    && uid != 0
                    && seen.insert(uid)
                    && let Ok(acct) = resolve_os_uid(uid)
                {
                    out.push(acct);
                }
            }
        }
        if let Some(auth_root) = &self.shared_auth_root
            && let Ok(entries) = fs::read_dir(auth_root)
        {
            for entry in entries.flatten() {
                if let Some(uid_str) = entry.file_name().to_str()
                    && let Ok(uid) = uid_str.parse::<u32>()
                    && uid != 0
                    && seen.insert(uid)
                    && let Ok(acct) = resolve_os_uid(uid)
                {
                    out.push(acct);
                }
            }
        }
        Ok(out)
    }

    pub fn resolve_user(&self, user: &str) -> Result<NssAccount> {
        validate_username(user)?;
        if let Some(path) = &self.override_file {
            let list: Vec<NssAccount> = serde_json::from_slice(&fs::read(path)?)?;
            return list
                .into_iter()
                .find(|a| a.user == user)
                .context("account not found");
        }
        resolve_os_user(user)
    }
}

pub fn current_os_account() -> Result<NssAccount> {
    resolve_os_uid(super::uid())
}

pub fn resolve_os_uid(uid: u32) -> Result<NssAccount> {
    let out = std::process::Command::new("/usr/bin/getent")
        .env_clear()
        .args(["passwd", "--", &uid.to_string()])
        .stdin(Stdio::null())
        .output()
        .context("invoking getent passwd")?;
    ensure!(out.status.success(), "UID {uid} not found in NSS");
    parse_passwd_line(std::str::from_utf8(&out.stdout)?)
}

pub fn resolve_os_user(user: &str) -> Result<NssAccount> {
    validate_username(user)?;
    let out = std::process::Command::new("/usr/bin/getent")
        .env_clear()
        .args(["passwd", "--", user])
        .stdin(Stdio::null())
        .output()
        .context("invoking getent passwd")?;
    ensure!(out.status.success(), "user '{user}' not found in NSS");
    parse_passwd_line(std::str::from_utf8(&out.stdout)?)
}

fn parse_passwd_line(text: &str) -> Result<NssAccount> {
    let line = text.lines().next().context("empty passwd entry")?.trim();
    let parts: Vec<&str> = line.split(':').collect();
    ensure!(parts.len() >= 7, "malformed NSS passwd entry");
    let user = parts[0].to_owned();
    validate_username(&user)?;
    let uid: u32 = parts[2].parse().context("invalid NSS UID")?;
    let gid: u32 = parts[3].parse().context("invalid NSS GID")?;
    let home = PathBuf::from(parts[5]);
    let raw_shell = PathBuf::from(parts[6].trim());
    let shell = if !parts[6].trim().is_empty() && raw_shell.is_file() {
        raw_shell
    } else {
        default_shell()
    };
    let groups_out = std::process::Command::new("/usr/bin/id")
        .env_clear()
        .args(["-Gn", "--", &user])
        .stdin(Stdio::null())
        .output()
        .context("invoking id -Gn")?;
    let mut groups = BTreeSet::new();
    if groups_out.status.success()
        && let Ok(names) = std::str::from_utf8(&groups_out.stdout)
    {
        for g in names.split_whitespace() {
            groups.insert(g.to_owned());
        }
    }
    Ok(NssAccount {
        uid,
        gid,
        user,
        home,
        shell,
        groups,
        channel: default_channel(),
    })
}

/// Core HPC RBAC policy:
/// - Any user can access their own sessions (`caller.user == target.user`).
/// - A member of `admin_groups` can shadow any regular user's sessions.
/// - An administrator can NEVER access `root` or ANOTHER administrator's sessions!
pub fn check_admin_shadow_policy(
    caller: &NssAccount,
    target: &NssAccount,
    admin_groups: &BTreeSet<String>,
) -> std::result::Result<(), Denial> {
    if caller.user == target.user {
        return Ok(());
    }
    if !caller.is_admin(admin_groups) {
        eprintln!(
            "AUDIT DENY user={} target={} reason=caller_not_admin",
            caller.user, target.user
        );
        return Err(Denial::Forbidden);
    }
    if target.uid == 0 || target.user == "root" || target.is_admin(admin_groups) {
        eprintln!(
            "AUDIT DENY admin={} target={} reason=target_is_admin_or_root",
            caller.user, target.user
        );
        return Err(Denial::Forbidden);
    }
    Ok(())
}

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

fn ensure_private_dir_chain(dir: &Path) -> Result<()> {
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
    if m.uid() == super::uid() && m.mode() & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    ensure!(
        m.mode() & 0o022 == 0,
        "{} must not be group/world-writable",
        dir.display()
    );
    Ok(())
}

fn write_atomic_0600(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("missing parent directory")?;
    ensure_private_dir_chain(parent)?;
    let nonce = getrandom::u64().unwrap_or(0);
    let tmp = parent.join(format!(
        ".tmp-{}-{nonce:016x}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("xb")
    ));
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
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
            m.is_file() && m.mode() & 0o077 == 0,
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
        m.is_file() && m.mode() & 0o022 == 0,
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

pub async fn verify_pam(pam_service: &str, user: &str, password: &str) -> Result<bool> {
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
    let mut child = Command::new(&helper)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawning xb-pam-auth")?;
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

pub async fn verify_secret(
    mode: PasswordAuthMode,
    passwd_file: Option<&Path>,
    user_home_passwd: Option<&Path>,
    pam_service: &str,
    user: &str,
    password: &str,
) -> Result<bool> {
    match mode {
        PasswordAuthMode::Off => Ok(false),
        PasswordAuthMode::Passwd => {
            for candidate in [passwd_file, user_home_passwd].into_iter().flatten() {
                if let Some(matched) = verify_passwd_entry(candidate, user, password)? {
                    return Ok(matched);
                }
            }
            Ok(false)
        }
        PasswordAuthMode::Pam => verify_pam(pam_service, user, password).await,
        PasswordAuthMode::Auto => {
            for candidate in [passwd_file, user_home_passwd].into_iter().flatten() {
                if let Some(matched) = verify_passwd_entry(candidate, user, password)? {
                    return Ok(matched);
                }
            }
            verify_pam(pam_service, user, password).await.or(Ok(false))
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
            map.retain(|_, v| now.duration_since(v.last_failure) < Duration::from_secs(300));
        }
        if success {
            map.remove(&format!("u:{user}"));
            return;
        }
        if map.len() >= MAX_TRACKED_FAILURES {
            return;
        }
        for key in Self::keys(peer_ip, user) {
            let entry = map.entry(key).or_insert(FailureState {
                failures: 0,
                last_failure: now,
                blocked_until: None,
            });
            if now.duration_since(entry.last_failure) > Duration::from_secs(120) {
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

/// Load existing server certificate in `tls_dir` or automatically generate a
/// self-signed P-256 server certificate with localhost + machine hostname SANs.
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
        let der = parse_pem_cert(&fs::read(&cert_path)?)?;
        let fingerprint = fingerprint_sha256(&der);
        return Ok(AutoTlsBundle {
            cert_path,
            key_path,
            fingerprint,
            cert_der: der,
        });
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

#[derive(Clone, Default)]
pub struct AuthorizedCertCache {
    dirs: Arc<Mutex<BTreeMap<PathBuf, CachedDir>>>,
}

struct CachedDir {
    mtime: Option<SystemTime>,
    certs: BTreeSet<Vec<u8>>,
}

impl AuthorizedCertCache {
    pub fn contains_in_dir(
        &self,
        dir: &Path,
        expected_owner: Option<u32>,
        cert_der: &[u8],
    ) -> bool {
        let Ok(meta) = fs::symlink_metadata(dir) else {
            return false;
        };
        if !meta.is_dir() || meta.mode() & 0o022 != 0 {
            return false;
        }
        if let Some(owner) = expected_owner
            && meta.uid() != owner
            && meta.uid() != 0
        {
            return false;
        }
        let mtime = meta.modified().ok();
        let mut cache = self.dirs.lock().unwrap();
        if let Some(entry) = cache.get(dir)
            && mtime.is_some()
            && entry.mtime == mtime
        {
            return entry.certs.contains(cert_der);
        }
        let certs = scan_dir_certs(dir, expected_owner);
        let found = certs.contains(cert_der);
        cache.insert(dir.to_path_buf(), CachedDir { mtime, certs });
        found
    }

    pub fn invalidate(&self, dir: &Path) {
        self.dirs.lock().unwrap().remove(dir);
    }
}

fn scan_dir_certs(dir: &Path, expected_owner: Option<u32>) -> BTreeSet<Vec<u8>> {
    let mut set = BTreeSet::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return set;
    };
    for entry in entries.flatten().take(128) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("pem") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > 8192 || meta.mode() & 0o022 != 0 {
            continue;
        }
        if let Some(owner) = expected_owner
            && meta.uid() != owner
            && meta.uid() != 0
        {
            continue;
        }
        if let Ok(bytes) = fs::read(&path)
            && let Ok(der) = parse_pem_cert(&bytes)
        {
            set.insert(der);
        }
    }
    set
}

#[derive(Debug, Clone, Serialize)]
pub struct PairedDeviceRecord {
    pub file: String,
    pub fingerprint: String,
}

pub fn save_paired_cert(dir: &Path, pair: &DevicePair) -> Result<String> {
    ensure!(
        (64..=MAX_CERT_DER).contains(&pair.cert_der.len()) && pair.cert_der[0] == 0x30,
        "invalid DER client certificate"
    );
    let pem = encode_pem_cert(&pair.cert_der)?;
    // Round-trip verify PEM/DER integrity
    let parsed = parse_pem_cert(pem.as_bytes())?;
    ensure!(parsed == pair.cert_der, "non-canonical certificate DER");

    ensure_private_dir_chain(dir)?;
    let fp = fingerprint_sha256(&pair.cert_der);
    let short_fp = &fp["sha256:".len().."sha256:".len() + 12];
    let clean_label: String = pair
        .label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(24)
        .collect();
    let stem = if clean_label.is_empty() {
        "device"
    } else {
        &clean_label
    };
    let filename = format!("{stem}-{short_fp}.pem");
    write_atomic_0600(&dir.join(filename), pem.as_bytes())?;
    Ok(fp)
}

pub fn list_paired_devices(dir: &Path) -> Result<Vec<PairedDeviceRecord>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("pem") {
            continue;
        }
        if let Ok(bytes) = fs::read(&path)
            && let Ok(der) = parse_pem_cert(&bytes)
        {
            out.push(PairedDeviceRecord {
                file: entry.file_name().to_string_lossy().into_owned(),
                fingerprint: fingerprint_sha256(&der),
            });
        }
    }
    out.sort_by(|a, b| a.file.cmp(&b.file));
    Ok(out)
}

pub fn revoke_paired_device(dir: &Path, target: &str) -> Result<BTreeSet<String>> {
    let needle = target.trim();
    ensure!(
        !needle.is_empty(),
        "device name or fingerprint prefix required"
    );
    let mut removed = BTreeSet::new();
    if !dir.exists() {
        return Ok(removed);
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("pem") {
            continue;
        }
        let fname = entry.file_name().to_string_lossy().into_owned();
        let cert_fp = fs::read(&path)
            .ok()
            .and_then(|b| parse_pem_cert(&b).ok())
            .map(|der| fingerprint_sha256(&der));
        let fp_match = cert_fp
            .as_ref()
            .is_some_and(|fp| fingerprint_matches(fp, needle));
        if fname == needle || fname.trim_end_matches(".pem") == needle || fp_match {
            fs::remove_file(&path)?;
            removed.insert(cert_fp.unwrap_or(fname));
        }
    }
    Ok(removed)
}

pub fn fingerprint_matches(fp: &str, needle: &str) -> bool {
    if fp.eq_ignore_ascii_case(needle) {
        return true;
    }
    let hex_needle = needle
        .strip_prefix("sha256:")
        .or_else(|| needle.strip_prefix("SHA256:"))
        .unwrap_or(needle);
    hex_needle.len() >= 8
        && hex_needle.bytes().all(|b| b.is_ascii_hexdigit())
        && fp
            .strip_prefix("sha256:")
            .is_some_and(|hex| hex.starts_with(&hex_needle.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use xb_transport::cert::generate_client_identity;

    #[test]
    fn rbac_allows_admin_to_regular_user_but_blocks_admin_to_admin_and_root() {
        let admin_groups = BTreeSet::from(["xbridge-admins".to_owned()]);
        let mk = |uid: u32, user: &str, groups: &[&str]| NssAccount {
            uid,
            gid: uid,
            user: user.to_owned(),
            home: PathBuf::from(format!("/home/{user}")),
            shell: default_shell(),
            groups: groups.iter().map(|s| (*s).to_owned()).collect(),
            channel: "default".into(),
        };
        let alice = mk(1001, "alice", &["eda"]);
        let bob = mk(1002, "bob", &["eda"]);
        let admin1 = mk(2001, "admin_wang", &["eda", "xbridge-admins"]);
        let admin2 = mk(2002, "admin_li", &["xbridge-admins"]);
        let root = mk(0, "root", &["root"]);

        // Self is always allowed (even for admins!)
        assert_eq!(
            check_admin_shadow_policy(&alice, &alice, &admin_groups),
            Ok(())
        );
        assert_eq!(
            check_admin_shadow_policy(&admin1, &admin1, &admin_groups),
            Ok(())
        );

        // Regular user -> regular user or admin: DENIED
        assert_eq!(
            check_admin_shadow_policy(&alice, &bob, &admin_groups),
            Err(Denial::Forbidden)
        );
        assert_eq!(
            check_admin_shadow_policy(&alice, &admin1, &admin_groups),
            Err(Denial::Forbidden)
        );

        // Admin -> regular users: ALLOWED
        assert_eq!(
            check_admin_shadow_policy(&admin1, &alice, &admin_groups),
            Ok(())
        );
        assert_eq!(
            check_admin_shadow_policy(&admin1, &bob, &admin_groups),
            Ok(())
        );

        // Admin 1 -> Admin 2 or root: HARD DENIED
        assert_eq!(
            check_admin_shadow_policy(&admin1, &admin2, &admin_groups),
            Err(Denial::Forbidden)
        );
        assert_eq!(
            check_admin_shadow_policy(&admin2, &admin1, &admin_groups),
            Err(Denial::Forbidden)
        );
        assert_eq!(
            check_admin_shadow_policy(&admin1, &root, &admin_groups),
            Err(Denial::Forbidden)
        );
    }

    #[test]
    fn pbkdf2_passwd_hot_paired_certs_and_rate_limiter_work() -> Result<()> {
        let root = std::env::temp_dir().join(format!("xb-auth-{}", getrandom::u64().unwrap_or(9)));
        DirBuilder::new().mode(0o700).create(&root)?;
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

        let auth_dir = root.join("authorized_clients");
        let cache = AuthorizedCertCache::default();
        let dev = generate_client_identity("win11-workstation", 90)?;
        assert!(!cache.contains_in_dir(&auth_dir, Some(super::super::uid()), &dev.cert_der));
        let fp = save_paired_cert(
            &auth_dir,
            &DevicePair {
                label: "win11-workstation".into(),
                cert_der: dev.cert_der.clone(),
            },
        )?;
        assert_eq!(fp, dev.fingerprint);
        cache.invalidate(&auth_dir);
        assert!(cache.contains_in_dir(&auth_dir, Some(super::super::uid()), &dev.cert_der));
        assert_eq!(list_paired_devices(&auth_dir)?.len(), 1);
        assert_eq!(revoke_paired_device(&auth_dir, &fp[..16])?.len(), 1);
        cache.invalidate(&auth_dir);
        assert!(!cache.contains_in_dir(&auth_dir, Some(super::super::uid()), &dev.cert_der));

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

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
