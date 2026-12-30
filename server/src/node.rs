//! Multi-user & multi-node HPC cluster gateway (`xb-server node`).
//! Provides single-port TLS 1.3 ingress with:
//! - Automatic TLS bootstrap (`--auto-tls`) or enterprise PKI (`--ca/--cert/--key`);
//! - Zero-password mTLS via hot-reloaded per-user `authorized_clients/` & node pairing index;
//! - Option 2 encrypted password login (`Control::Authenticate` via PAM / PBKDF2) with
//!   brute-force rate limiting, ephemeral login (`pair: None`), or 1-click device pairing;
//! - OS NSS (`getent`/`id -Gn`) NIS/LDAP `admin_groups` RBAC enforcing:
//!   `admin -> regular user ALLOWED (Mode 1 Shadow only)`, `admin A -> admin B / root DENIED`;
//! - Multi-node cluster session aggregation (`ListCluster`) and P2P fallback relay (`RouteNode`).
use crate::{
    activator::send_activate_request,
    audit::{AuditLogTarget, AuditLogger},
    authn::{
        AccountDirectory, AuthFailure, AuthLimiter, AuthorizedCertCache, CertIndex, NssAccount,
        PamStep, PasswordAuthMode, PendingMfa, SecretAuthStart, check_admin_shadow_policy,
        default_user_config_dir, ensure_auto_tls, fingerprint_matches, generate_challenge_token,
        list_paired_device_entries, log_auth_attempt, revoke_paired_device, save_device,
        start_secret_auth,
    },
    cluster::{cluster_nodes_dir, default_node_name, read_user_cluster_sessions_async},
    dlp::{self, DlpAuditContext},
    ingress,
    proxy::{Relay, splice_packets},
};
use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::Write,
    net::{IpAddr, SocketAddr},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
    time::{Duration, SystemTime},
};
use tokio::{
    net::{TcpListener, UnixStream},
    process::Command as AsyncCommand,
    sync::{Mutex as AsyncMutex, Semaphore},
    time::timeout,
};
use xb_protocol::{
    MAX_BODY,
    control::{
        AuthState, ClipboardPolicy, ClusterInfo, Control, Denial, DesktopProfile, DevicePair,
        DlpPolicy, FEAT_MFA_DLP, FilePolicy, LaunchCatalog, MAX_CLUSTER_SESSIONS, MAX_NODES,
        MAX_PROFILES, ShadowAccess, TlsBootstrap, sanitize_challenge_text,
    },
};
use xb_transport::{
    ClientEndpoint, ClientServerTrust, DynamicTlsGate, HANDSHAKE, ProtocolFailure, Wire, as_denial,
    cert::{encode_pem_cert, fingerprint_sha256, parse_pem_cert},
    is_incompatible,
};

#[derive(Args)]
pub struct Options {
    #[arg(long)]
    pub listen: SocketAddr,
    /// Also accept QUIC on the same UDP address and port as --listen.
    #[arg(long, requires = "listen")]
    pub quic: bool,
    /// Automatically generate/load server TLS credentials under --tls-dir.
    #[arg(long)]
    pub auto_tls: bool,
    /// Directory for auto-generated TLS credentials and node pairing index.
    #[arg(long)]
    pub tls_dir: Option<PathBuf>,
    /// Additional DNS names or IPs to include in --auto-tls server certificate SANs.
    #[arg(long)]
    pub tls_host: Vec<String>,
    #[arg(long)]
    pub ca: Option<PathBuf>,
    #[arg(long)]
    pub cert: Option<PathBuf>,
    #[arg(long)]
    pub key: Option<PathBuf>,
    /// Password authentication backend: 'auto' (passwd then PAM), 'pam', 'passwd', or 'off'.
    #[arg(long, default_value = "passwd")]
    pub password_auth: PasswordAuthMode,
    /// Require PAM account approval on device connections even in passwd/off mode.
    #[arg(long)]
    pub pam_check_devices: bool,
    /// Linux PAM service name when using PAM authentication.
    #[arg(long, default_value = "xbridge")]
    pub pam_service: String,
    /// Optional PBKDF2 password file for accounts.
    #[arg(long)]
    pub passwd_file: Option<PathBuf>,
    /// Optional JSON account/group table (for rootless multi-user testing or static clusters).
    #[arg(long)]
    pub accounts_file: Option<PathBuf>,
    /// NIS/LDAP group names granted Administrator Mode-1 Shadow assistance privileges.
    #[arg(long = "admin-group")]
    pub admin_groups: Vec<String>,
    /// Logical node name in cluster listings (defaults to system hostname).
    #[arg(long)]
    pub node_name: Option<String>,
    /// Direct P2P host:port advertised to clients for sessions on this node.
    #[arg(long)]
    pub advertise_endpoint: Option<String>,
    /// Shared cluster nodes directory override (otherwise uses each user's ~/.config/xbridge/cluster/nodes).
    #[arg(long)]
    pub cluster_dir: Option<PathBuf>,
    /// Allowed peer compute node endpoints (`name=host:port` or `host:port`) for RouteNode relay.
    #[arg(long = "peer-node")]
    pub peer_nodes: Vec<String>,
    /// Optional CA certificate used when dialing peer nodes for RouteNode relay.
    #[arg(long)]
    pub peer_ca: Option<PathBuf>,
    /// Optional client certificate presented by this gateway when relaying to peer nodes.
    #[arg(long, requires = "peer_key")]
    pub peer_cert: Option<PathBuf>,
    /// Private key for --peer-cert.
    #[arg(long, requires = "peer_cert")]
    pub peer_key: Option<PathBuf>,
    /// Trusted peer gateway client certificates allowed to forward already-authenticated RouteNode hops.
    #[arg(long = "trusted-gateway-cert")]
    pub trusted_gateway_certs: Vec<PathBuf>,
    /// Optional world-readable output path for the public server TLS PEM certificate (for local SSH PairDevice).
    #[arg(long)]
    pub public_cert_out: Option<PathBuf>,
    /// Optional root directory containing `<uid>/*.pem` paired client certificates (when `/home/<user>` is 0700).
    #[arg(long)]
    pub shared_authorized_root: Option<PathBuf>,
    /// Optional Unix socket of the local systemd session activator for on-demand per-user daemon startup.
    #[arg(long)]
    pub activate_socket: Option<PathBuf>,
    /// Optional executable (`<cmd> <uid> <user>`) for on-demand per-user daemon startup.
    #[arg(long)]
    pub activate_cmd: Option<PathBuf>,
    /// Clipboard data-loss-prevention policy: 'bidirectional', 'c2s-only', 's2c-only', or 'off'.
    #[arg(
        long,
        default_value = "bidirectional",
        value_parser = crate::dlp::parse_clipboard_policy
    )]
    pub clipboard_policy: ClipboardPolicy,
    /// File-transfer data-loss-prevention policy: 'bidirectional', 'upload-only', 'download-only', or 'off'.
    #[arg(
        long,
        default_value = "bidirectional",
        value_parser = crate::dlp::parse_file_policy
    )]
    pub file_policy: FilePolicy,
    /// Structured JSON SIEM audit log destination: 'stderr', 'off', or file path.
    #[arg(long, default_value = "stderr")]
    pub audit_log: AuditLogTarget,
}

#[derive(Default, Serialize, Deserialize)]
struct PairedIndex {
    /// Maps lowercase `sha256:<64-hex>` of paired client leaf cert -> username + PEM.
    #[serde(default)]
    devices: BTreeMap<String, IndexedDevice>,
}

#[derive(Clone, Serialize, Deserialize)]
struct IndexedDevice {
    user: String,
    cert_pem: String,
}

struct NodePairingStore {
    index_path: PathBuf,
    state: Mutex<PairingStoreState>,
}

struct PairingStoreState {
    stamp: Option<(SystemTime, u64)>,
    index: PairedIndex,
    by_der: BTreeMap<Vec<u8>, String>,
}

fn file_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let m = fs::symlink_metadata(path).ok()?;
    Some((m.modified().ok()?, m.ino()))
}

fn lock_index(index_path: &Path) -> Result<File> {
    let parent = index_path.parent().context("missing node TLS directory")?;
    if !parent.exists() {
        fs::create_dir_all(parent)?;
    }
    let lock_path = parent.join(".paired_clients.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .with_context(|| format!("opening lock file {}", lock_path.display()))?;
    flock(&file, FlockOperation::LockExclusive).context("acquiring node pairing index lock")?;
    Ok(file)
}

fn write_paired_index_locked(index_path: &Path, idx: &PairedIndex) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(idx)?;
    let parent = index_path.parent().context("missing node TLS directory")?;
    let nonce = getrandom::u64().unwrap_or(0);
    let tmp = parent.join(format!(".tmp-paired-{nonce:016x}.json"));
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
    }
    if let Err(e) = fs::rename(&tmp, index_path) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

fn load_paired_index(path: &Path) -> Result<PairingStoreState> {
    if !path.exists() {
        return Ok(PairingStoreState {
            stamp: None,
            index: PairedIndex::default(),
            by_der: BTreeMap::new(),
        });
    }
    let stamp = file_stamp(path);
    let idx: PairedIndex = serde_json::from_slice(&fs::read(path)?)
        .with_context(|| format!("corrupted node pairing index {}", path.display()))?;
    let mut map = BTreeMap::new();
    for (expected_fp, dev) in &idx.devices {
        let der = parse_pem_cert(dev.cert_pem.as_bytes())
            .with_context(|| format!("invalid certificate PEM in {}", path.display()))?;
        ensure!(
            &fingerprint_sha256(&der) == expected_fp,
            "mismatched certificate fingerprint in {}",
            path.display()
        );
        map.insert(der, dev.user.clone());
    }
    Ok(PairingStoreState {
        stamp,
        index: idx,
        by_der: map,
    })
}

impl NodePairingStore {
    fn open(dir: &Path) -> Result<Self> {
        let index_path = dir.join("paired_clients.json");
        let _flock = lock_index(&index_path)?;
        let state = load_paired_index(&index_path)?;
        Ok(Self {
            index_path,
            state: Mutex::new(state),
        })
    }

    #[cfg(test)]
    fn lookup(&self, der: &[u8]) -> Option<String> {
        let mut st = self.state.lock().unwrap();
        let disk_stamp = file_stamp(&self.index_path);
        if disk_stamp != st.stamp {
            let _flock = lock_index(&self.index_path).ok();
            match load_paired_index(&self.index_path) {
                Ok(fresh) => *st = fresh,
                Err(e) => {
                    // Fail closed if the on-disk pairing index is corrupted!
                    eprintln!("node pairing index reload failed (failing closed): {e:#}");
                    st.stamp = None;
                    st.index = PairedIndex::default();
                    st.by_der.clear();
                    return None;
                }
            }
        }
        st.by_der.get(der).cloned()
    }

    fn snapshot_by_der(&self) -> BTreeMap<Vec<u8>, String> {
        let mut st = self.state.lock().unwrap();
        let disk_stamp = file_stamp(&self.index_path);
        if disk_stamp != st.stamp {
            let _flock = lock_index(&self.index_path).ok();
            match load_paired_index(&self.index_path) {
                Ok(fresh) => *st = fresh,
                Err(e) => {
                    eprintln!("node pairing index reload failed (failing closed): {e:#}");
                    st.stamp = None;
                    st.index = PairedIndex::default();
                    st.by_der.clear();
                    return BTreeMap::new();
                }
            }
        }
        st.by_der.clone()
    }

    fn revoke(
        &self,
        target: &str,
        also_fingerprints: &BTreeSet<String>,
    ) -> Result<BTreeSet<String>> {
        let removed = revoke_from_node_index(&self.index_path, target, also_fingerprints)?;
        if !removed.is_empty() {
            let mut st = self.state.lock().unwrap();
            let _flock = lock_index(&self.index_path)?;
            *st = load_paired_index(&self.index_path)?;
        }
        Ok(removed)
    }

    fn record(&self, user: &str, pair: &DevicePair) -> Result<String> {
        let fp = fingerprint_sha256(&pair.cert_der);
        let pem = encode_pem_cert(&pair.cert_der)?;
        let parsed = parse_pem_cert(pem.as_bytes())?;
        ensure!(parsed == pair.cert_der, "non-canonical certificate DER");

        let mut st = self.state.lock().unwrap();
        let _flock = lock_index(&self.index_path)?;
        let disk_stamp = file_stamp(&self.index_path);
        if disk_stamp != st.stamp {
            *st = load_paired_index(&self.index_path)?;
        }

        let mut next_index = PairedIndex {
            devices: st.index.devices.clone(),
        };
        next_index.devices.insert(
            fp.clone(),
            IndexedDevice {
                user: user.to_owned(),
                cert_pem: pem,
            },
        );
        write_paired_index_locked(&self.index_path, &next_index)?;
        st.stamp = file_stamp(&self.index_path);
        st.index = next_index;
        st.by_der.insert(pair.cert_der.clone(), user.to_owned());
        Ok(fp)
    }
}

pub fn revoke_from_node_index(
    index_path: &Path,
    target: &str,
    also_fingerprints: &BTreeSet<String>,
) -> Result<BTreeSet<String>> {
    let mut removed = BTreeSet::new();
    if !index_path.exists() {
        return Ok(removed);
    }
    let needle = target.trim();
    ensure!(
        !needle.is_empty() || !also_fingerprints.is_empty(),
        "device fingerprint prefix required"
    );
    let _flock = lock_index(index_path)?;
    let mut idx = load_paired_index(index_path)?.index;
    idx.devices.retain(|fp, _| {
        let matched = also_fingerprints.contains(fp)
            || (!needle.is_empty() && fingerprint_matches(fp, needle));
        if matched {
            removed.insert(fp.clone());
        }
        !matched
    });
    if !removed.is_empty() {
        write_paired_index_locked(index_path, &idx)?;
    }
    Ok(removed)
}

#[derive(Clone)]
enum TlsPeerIdentity {
    User(NssAccount),
    TrustedGateway,
}

type ActivationMap = Mutex<BTreeMap<u32, Arc<AsyncMutex<()>>>>;

#[derive(Clone)]
struct NodeGateway {
    accounts: AccountDirectory,
    admin_groups: Arc<BTreeSet<String>>,
    password_auth: PasswordAuthMode,
    pam_check_devices: bool,
    pam_service: String,
    pam_socket: Option<PathBuf>,
    passwd_file: Option<PathBuf>,
    limiter: AuthLimiter,
    cert_cache: AuthorizedCertCache,
    cert_index: Arc<RwLock<CertIndex<TlsPeerIdentity>>>,
    pairing_store: Arc<NodePairingStore>,
    shared_authorized_root: Option<PathBuf>,
    activate_socket: Option<PathBuf>,
    activate_cmd: Option<PathBuf>,
    activating: Arc<ActivationMap>,
    node_name: String,
    advertise_endpoint: String,
    cluster_dir: Option<PathBuf>,
    peers: Arc<BTreeMap<String, String>>,
    peer_ca: Option<PathBuf>,
    peer_identity: Option<(PathBuf, PathBuf)>,
    server_cert_der: Vec<u8>,
    server_fingerprint: String,
    tls_port: u16,
    dlp_policy: DlpPolicy,
    audit: AuditLogger,
}

fn parse_peers(specs: &[String]) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for spec in specs {
        let (name, endpoint) = match spec.split_once('=') {
            Some((n, ep)) => (n.trim(), ep.trim()),
            None => {
                let address = spec.strip_prefix("quic://").unwrap_or(spec);
                let host = address.rsplit_once(':').map_or(address, |(h, _)| h);
                (host.trim(), spec.trim())
            }
        };
        ensure!(
            !name.is_empty() && endpoint.contains(':'),
            "expected --peer-node NAME=HOST:PORT or HOST:PORT, got '{spec}'"
        );
        map.insert(name.to_owned(), endpoint.to_owned());
        map.insert(endpoint.to_owned(), endpoint.to_owned());
    }
    Ok(map)
}

/// Rebuild the in-memory TLS client certificate index on a blocking worker.
/// The user's authorized-cert directories (`authorized_clients` and
/// `/var/lib/xbridge-auth/<uid>`) are the sole authorization truth;
/// `paired_clients.json` acts purely as a `cert_der -> username` lookup hint
/// whose candidate user MUST still possess that cert in an authorized dir.
fn build_cert_index(
    accounts: &AccountDirectory,
    cert_cache: &AuthorizedCertCache,
    pairing_store: &NodePairingStore,
    shared_authorized_root: Option<&Path>,
) -> BTreeMap<Vec<u8>, (String, TlsPeerIdentity)> {
    let mut entries = BTreeMap::new();
    let hints = pairing_store.snapshot_by_der();
    for (der, hint_user) in hints {
        let Ok(acct) = accounts.resolve_user(&hint_user) else {
            continue;
        };
        let in_home =
            cert_cache.contains_in_dir(&acct.authorized_clients_dir(), Some(acct.uid), &der);
        let in_shared = shared_authorized_root.is_some_and(|root| {
            cert_cache.contains_in_dir(&root.join(acct.uid.to_string()), Some(acct.uid), &der)
        });
        if in_home || in_shared {
            let fp = fingerprint_sha256(&der);
            entries.insert(der, (fp, TlsPeerIdentity::User(acct)));
        }
    }
    if let Ok(known) = accounts.list_known_accounts() {
        for acct in known {
            for dir in [
                Some(acct.authorized_clients_dir()),
                shared_authorized_root.map(|r| r.join(acct.uid.to_string())),
            ]
            .into_iter()
            .flatten()
            {
                for der in cert_cache.list_dir_certs(&dir, Some(acct.uid)) {
                    let fp = fingerprint_sha256(&der);
                    entries
                        .entry(der)
                        .or_insert_with(|| (fp, TlsPeerIdentity::User(acct.clone())));
                }
            }
        }
    }
    entries
}

pub async fn run(args: Options) -> Result<()> {
    let tls_dir = match &args.tls_dir {
        Some(p) => p.clone(),
        None => default_user_config_dir()?.join("node-tls"),
    };
    let (cert_path, key_path) = match (&args.cert, &args.key) {
        (Some(c), Some(k)) => {
            fs::create_dir_all(&tls_dir)?;
            (c.clone(), k.clone())
        }
        (None, None) if args.auto_tls => {
            let bundle = ensure_auto_tls(&tls_dir, &args.tls_host)?;
            (bundle.cert_path, bundle.key_path)
        }
        _ => bail!("supply --auto-tls or both --cert and --key for xb-server node"),
    };

    let accounts = AccountDirectory::with_shared_auth(
        args.accounts_file,
        args.shared_authorized_root.clone(),
    )?;
    let cert_cache = AuthorizedCertCache::default();
    let pairing_store = Arc::new(NodePairingStore::open(&tls_dir)?);

    let mut trusted_gw_ders = BTreeSet::new();
    for gw_cert in &args.trusted_gateway_certs {
        let der = parse_pem_cert(&fs::read(gw_cert)?)?;
        trusted_gw_ders.insert(der);
    }
    let trusted_gw_ders = Arc::new(trusted_gw_ders);

    let cert_index: Arc<RwLock<CertIndex<TlsPeerIdentity>>> =
        Arc::new(RwLock::new(CertIndex::new()));
    {
        let acct_init = accounts.clone();
        let cache_init = cert_cache.clone();
        let store_init = pairing_store.clone();
        let shared_init = args.shared_authorized_root.clone();
        let initial_entries = tokio::task::spawn_blocking(move || {
            build_cert_index(&acct_init, &cache_init, &store_init, shared_init.as_deref())
        })
        .await?;
        cert_index.write().unwrap().replace_all(initial_entries);
    }

    // Pure in-memory TLS verifier callback: zero flock, getent, id, or NFS std::fs!
    let index_for_tls = cert_index.clone();
    let gw_for_tls = trusted_gw_ders.clone();
    let allow_unauth = args.password_auth != PasswordAuthMode::Off;
    let gate = DynamicTlsGate::new(
        args.ca.as_deref(),
        &cert_path,
        &key_path,
        allow_unauth,
        move |der| {
            if gw_for_tls.contains(der) {
                return Some(TlsPeerIdentity::TrustedGateway);
            }
            index_for_tls.read().unwrap().lookup(der)
        },
    )?;

    let listener = gate.listen(TcpListener::bind(args.listen).await?, args.quic)?;
    let local_addr = listener.local_addr()?;
    if let Some(pub_out) = &args.public_cert_out {
        if let Some(parent) = pub_out.parent() {
            fs::create_dir_all(parent)?;
        }
        let pem = encode_pem_cert(gate.server_cert_der())?;
        crate::authn::write_atomic(pub_out, pem.as_bytes(), 0o644)?;
    }

    let node_name = args.node_name.unwrap_or_else(default_node_name);
    let dlp_policy = DlpPolicy {
        clipboard: args.clipboard_policy,
        files: args.file_policy,
    };
    let audit = AuditLogger::open(&args.audit_log, Some(node_name.clone()))?;
    let advertise_endpoint = args.advertise_endpoint.unwrap_or_default();
    let peer_identity = match (args.peer_cert, args.peer_key) {
        (Some(c), Some(k)) => Some((c, k)),
        _ => None,
    };
    let gateway = NodeGateway {
        accounts,
        admin_groups: Arc::new(args.admin_groups.into_iter().collect()),
        password_auth: args.password_auth,
        pam_check_devices: args.pam_check_devices || args.password_auth.checks_device_accounts(),
        pam_service: args.pam_service,
        pam_socket: None,
        passwd_file: args.passwd_file,
        limiter: AuthLimiter::default(),
        cert_cache,
        cert_index,
        pairing_store,
        shared_authorized_root: args.shared_authorized_root,
        activate_socket: args.activate_socket,
        activate_cmd: args.activate_cmd,
        activating: Arc::new(Mutex::new(BTreeMap::new())),
        node_name,
        advertise_endpoint,
        cluster_dir: args.cluster_dir,
        peers: Arc::new(parse_peers(&args.peer_nodes)?),
        peer_ca: args.peer_ca,
        peer_identity,
        server_cert_der: gate.server_cert_der().to_vec(),
        server_fingerprint: gate.server_fingerprint().to_owned(),
        tls_port: local_addr.port(),
        dlp_policy,
        audit,
    };

    // The listener and the public certificate are both visible at READY=1.
    crate::activator::notify_ready()?;
    println!("ready tls={local_addr}");
    std::io::stdout().flush()?;
    eprintln!(
        "node={} fingerprint={}",
        gateway.node_name, gateway.server_fingerprint
    );

    // Periodically refresh the in-memory CertIndex on a blocking worker so external
    // CLI additions/revocations propagate without touching disk inside TLS handshakes.
    {
        let bg = gateway.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                bg.refresh_cert_index().await;
            }
        });
    }

    let handshakes = Arc::new(Semaphore::new(32));
    let connections = Arc::new(Semaphore::new(256));
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = term.recv() => break,
            accept = listener.accept() => {
                let (stream, peer_addr) = accept?;
                let Ok(ticket) = handshakes.clone().try_acquire_owned() else { continue; };
                let gate = gate.clone();
                let gw = gateway.clone();
                let connections = connections.clone();
                tokio::spawn(async move {
                    // Sync external CLI revocations/additions off the Tokio worker thread
                    // before entering rustls's zero-I/O verifier callback.
                    gw.refresh_cert_index().await;
                    let Ok((tls, initial_auth)) = gate.accept(stream).await else {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        return;
                    };
                    drop(ticket);
                    let Ok(_permit) = connections.try_acquire_owned() else { return; };
                    if let Err(e) = gw.serve_client(Wire::new(tls), peer_addr.ip(), initial_auth).await {
                        eprintln!("node client ended: {e}");
                    }
                });
            }
        }
    }
    Ok(())
}

impl NodeGateway {
    async fn connect_user_backend(&self, acct: &NssAccount, features: u32) -> Result<Wire> {
        let addr = ingress::address(acct.uid, &acct.channel)?;
        let socket = timeout(HANDSHAKE, UnixStream::connect(&addr))
            .await
            .context("user service connect timeout")?
            .with_context(|| {
                format!(
                    "user '{}' has no active X-Bridge service on this node",
                    acct.user
                )
            })?;
        ensure!(
            socket.peer_cred()?.uid() == acct.uid,
            "unexpected backend UID on user socket"
        );
        let mut wire = Wire::new(socket);
        wire.hello_for(features).await?;
        Ok(wire)
    }

    fn activation_lock(&self, uid: u32) -> Arc<AsyncMutex<()>> {
        let mut map = self.activating.lock().unwrap();
        map.entry(uid)
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    async fn refresh_cert_index(&self) {
        let accounts = self.accounts.clone();
        let cache = self.cert_cache.clone();
        let store = self.pairing_store.clone();
        let shared = self.shared_authorized_root.clone();
        let index = self.cert_index.clone();
        if let Ok(fresh) = tokio::task::spawn_blocking(move || {
            build_cert_index(&accounts, &cache, &store, shared.as_deref())
        })
        .await
        {
            index.write().unwrap().replace_all(fresh);
        }
    }

    async fn trigger_user_activation(&self, acct: &NssAccount) -> Result<()> {
        ensure!(
            acct.uid != 0 && acct.uid != 65534 && acct.uid != u32::MAX,
            "refusing on-demand activation for system UID {}",
            acct.uid
        );
        if let Some(sock_path) = &self.activate_socket {
            let reply = send_activate_request(sock_path, acct.uid).await?;
            ensure!(
                reply == "OK",
                "activator rejected UID {}: {reply}",
                acct.uid
            );
            return Ok(());
        }
        if let Some(cmd) = &self.activate_cmd {
            let status = timeout(
                Duration::from_secs(5),
                AsyncCommand::new(cmd)
                    .arg(acct.uid.to_string())
                    .arg(&acct.user)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::inherit())
                    .status(),
            )
            .await
            .context("activate-cmd timeout")?
            .with_context(|| format!("spawning activate-cmd {}", cmd.display()))?;
            ensure!(status.success(), "activate-cmd exited with {status}");
            return Ok(());
        }
        bail!("no user backend activator configured")
    }

    async fn connect_or_activate_own_backend(
        &self,
        caller: &NssAccount,
        features: u32,
    ) -> Result<Wire> {
        match self.connect_user_backend(caller, features).await {
            Ok(wire) => return Ok(wire),
            Err(first_err) if is_incompatible(&first_err) => {
                eprintln!(
                    "AUDIT INCOMPATIBLE user={} uid={} node={} err={first_err:#}",
                    caller.user, caller.uid, self.node_name
                );
                return Err(
                    anyhow::Error::new(ProtocolFailure::Denied(Denial::Protocol))
                        .context(first_err),
                );
            }
            Err(first_err) => {
                if self.activate_socket.is_none() && self.activate_cmd.is_none() {
                    return Err(first_err);
                }
            }
        }
        let guard = self.activation_lock(caller.uid);
        let _locked = guard.lock().await;
        match self.connect_user_backend(caller, features).await {
            Ok(wire) => return Ok(wire),
            Err(err) if is_incompatible(&err) => {
                return Err(
                    anyhow::Error::new(ProtocolFailure::Denied(Denial::Protocol)).context(err),
                );
            }
            Err(_) => {}
        }
        eprintln!(
            "AUDIT ACTIVATE user={} uid={} node={}",
            caller.user, caller.uid, self.node_name
        );
        self.trigger_user_activation(caller).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        loop {
            match self.connect_user_backend(caller, features).await {
                Ok(wire) => return Ok(wire),
                Err(last_err) if is_incompatible(&last_err) => {
                    return Err(
                        anyhow::Error::new(ProtocolFailure::Denied(Denial::Protocol))
                            .context(last_err),
                    );
                }
                Err(last_err) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(last_err.context("activated user service did not become ready"));
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    }

    async fn persist_device_pair(&self, acct: &NssAccount, pair: &DevicePair) -> Result<String> {
        let auth_dir = acct.authorized_clients_dir();
        let shared_dir = self
            .shared_authorized_root
            .as_ref()
            .map(|r| r.join(acct.uid.to_string()));
        let pair_for_fs = pair.clone();
        let auth_dir_fs = auth_dir.clone();
        let shared_dir_fs = shared_dir.clone();
        let direct = tokio::task::spawn_blocking(move || {
            save_device(&auth_dir_fs, shared_dir_fs.as_deref(), &pair_for_fs)
        })
        .await?;
        if let Err(direct_err) = direct {
            let mut backend = self
                .connect_or_activate_own_backend(acct, xb_protocol::control::NEGOTIATE)
                .await
                .with_context(|| format!("device store unavailable ({direct_err:#})"))?;
            let resp = backend.request(Control::PairDevice(pair.clone())).await;
            let _ = backend.finish().await;
            ensure!(
                matches!(
                    resp.context("backend PairDevice failed")?,
                    Control::Paired(_)
                ),
                "backend did not confirm pairing"
            );
        }
        // The authorized directories are authoritative. A failure to update the
        // optional lookup hint must not turn a committed pairing into a failure.
        self.cert_cache.invalidate(&auth_dir);
        if let Some(sd) = &shared_dir {
            self.cert_cache.invalidate(sd);
        }
        let fp = fingerprint_sha256(&pair.cert_der);
        let store = self.pairing_store.clone();
        let user = acct.user.clone();
        let device = pair.clone();
        if let Err(e) = tokio::task::spawn_blocking(move || store.record(&user, &device)).await? {
            eprintln!("paired device index update failed: {e:#}");
        }
        self.cert_index.write().unwrap().insert(
            pair.cert_der.clone(),
            fp.clone(),
            TlsPeerIdentity::User(acct.clone()),
        );
        Ok(fp)
    }

    async fn collect_account_sessions(&self, acct: &NssAccount) -> Vec<ClusterInfo> {
        let mut items = Vec::new();
        // 1. Query through the user's own UID backend daemon when active on this node!
        //    Unlike xbridge-node (running as unprivileged User=xbridge-node), the user's
        //    own backend daemon runs as `acct.uid` and CAN read 0700 NFS
        //    `$HOME/.config/xbridge/cluster/nodes` directly without EACCES.
        if let Ok(mut backend) = self
            .connect_user_backend(acct, xb_protocol::control::NEGOTIATE)
            .await
        {
            let resp = backend
                .request(Control::ListCluster { all_users: false })
                .await;
            let _ = backend.finish().await;
            if let Ok(Control::ClusterSessions(cluster_list)) = resp {
                for mut item in cluster_list {
                    if item.node == self.node_name && item.endpoint.is_empty() {
                        item.endpoint = self.advertise_endpoint.clone();
                    }
                    items.push(item);
                    if items.len() >= MAX_CLUSTER_SESSIONS {
                        break;
                    }
                }
                return items;
            }
        }
        // 2. Fallback to reading the cluster directory on disk only when the user has
        //    no active local backend on this gateway node (e.g. login-only gateway with
        //    a shared readable --cluster-dir).
        let cdir = self
            .cluster_dir
            .clone()
            .unwrap_or_else(|| cluster_nodes_dir(&acct.home));
        for mut remote in read_user_cluster_sessions_async(cdir, Some(acct.uid), None).await {
            if remote.owner != acct.user {
                continue;
            }
            if remote.node == self.node_name && remote.endpoint.is_empty() {
                remote.endpoint = self.advertise_endpoint.clone();
            }
            items.push(remote);
            if items.len() >= MAX_CLUSTER_SESSIONS {
                break;
            }
        }
        items
    }

    async fn catalog_nodes(&self, caller: &NssAccount) -> Vec<String> {
        let sessions = self.collect_account_sessions(caller).await;
        build_catalog_nodes(
            &self.node_name,
            &self.peers,
            sessions.iter().map(|s| s.node.as_str()),
        )
    }

    async fn serve_client(
        &self,
        mut wire: Wire,
        peer_ip: IpAddr,
        initial: Option<(TlsPeerIdentity, String)>,
    ) -> Result<()> {
        wire.accept_hello().await?;
        let peer_str = peer_ip.to_string();

        if let Some((TlsPeerIdentity::TrustedGateway, _)) = initial {
            return self.serve_trusted_peer_hop(wire, &peer_str).await;
        }
        let initial_user = match initial {
            Some((TlsPeerIdentity::User(acct), fp)) => Some((acct, fp)),
            _ => None,
        };

        let check_device = self.pam_check_devices && initial_user.is_some();
        let (caller, mut paired_fp) = match initial_user {
            Some((acct, fp)) => (acct, Some(fp)),
            None => {
                // Pre-authentication phase: ONLY WhoAmI, Authenticate, and AuthRespond are permitted.
                let mut authed = None;
                let mut pending_mfa: Option<PendingMfa<NssAccount>> = None;
                let mut preauth_reqs = 0usize;
                let mut wire_frames = 0usize;
                while preauth_reqs < 16 && wire_frames < 32 {
                    wire_frames += 1;
                    let msg = match wire.recv().await {
                        Ok(m) => m,
                        Err(e)
                            if e.downcast_ref::<std::io::Error>().is_some_and(|ioe| {
                                ioe.kind() == std::io::ErrorKind::UnexpectedEof
                            }) =>
                        {
                            return Ok(());
                        }
                        Err(e) => return Err(e),
                    };
                    match msg {
                        Control::WhoAmI => {
                            preauth_reqs += 1;
                            wire.control(Control::Identity(AuthState {
                                authenticated: false,
                                user: String::new(),
                                is_admin: false,
                                paired_fingerprint: None,
                            }))
                            .await?;
                        }
                        Control::Authenticate(req) => {
                            preauth_reqs += 1;
                            if let Some(mut prev) = pending_mfa.take() {
                                prev.session.cancel().await;
                            }
                            if let Err(denied) =
                                self.limiter.check_allowed(Some(peer_ip), &req.user)
                            {
                                log_auth_attempt(&req.user, Some(peer_ip), "rate_limited");
                                eprintln!("AUDIT RATE_LIMIT user={} peer={peer_ip}", req.user);
                                self.audit.emit(
                                    "auth_login",
                                    Some(&req.user),
                                    Some(&peer_str),
                                    None,
                                    "rate_limited",
                                    json!({"reason": "rate_limited"}),
                                );
                                wire.control(Control::Denied(denied)).await?;
                                continue;
                            }
                            let Some(acct) = self.accounts.resolve_user(&req.user).ok() else {
                                self.limiter.record(Some(peer_ip), &req.user, false);
                                log_auth_attempt(&req.user, Some(peer_ip), "fail");
                                eprintln!("AUDIT AUTH_FAIL user={} peer={peer_ip}", req.user);
                                self.audit.emit(
                                    "auth_login",
                                    Some(&req.user),
                                    Some(&peer_str),
                                    None,
                                    "denied",
                                    json!({"reason": "unknown_user"}),
                                );
                                wire.control(Control::Denied(Denial::Unauthorized)).await?;
                                continue;
                            };
                            let home_pw = acct.home.join(".config/xbridge/passwd");
                            let start = start_secret_auth(
                                self.password_auth,
                                self.passwd_file.as_deref(),
                                Some(home_pw.as_path()),
                                &self.pam_service,
                                &req.user,
                                &req.password,
                                Some(peer_ip),
                                self.pam_socket.as_deref(),
                            )
                            .await;
                            match start.unwrap_or(SecretAuthStart::Denied(AuthFailure::Backend)) {
                                SecretAuthStart::Approved { method } => {
                                    self.limiter.record(Some(peer_ip), &req.user, true);
                                    log_auth_attempt(&acct.user, Some(peer_ip), "ok");
                                    let fp = match &req.pair {
                                        Some(pair) => {
                                            let f = match self
                                                .persist_device_pair(&acct, pair)
                                                .await
                                            {
                                                Ok(fp) => fp,
                                                Err(e) => {
                                                    eprintln!("device pairing unavailable: {e:#}");
                                                    wire.control(Control::Denied(
                                                        Denial::Unavailable,
                                                    ))
                                                    .await?;
                                                    continue;
                                                }
                                            };
                                            self.audit.emit(
                                                "device_pair",
                                                Some(&acct.user),
                                                Some(&peer_str),
                                                None,
                                                "ok",
                                                json!({"fingerprint": f, "label": pair.label}),
                                            );
                                            Some(f)
                                        }
                                        None => None,
                                    };
                                    let is_admin = acct.is_admin(&self.admin_groups);
                                    eprintln!(
                                        "AUDIT AUTH_OK user={} uid={} admin={} paired={} peer={peer_ip}",
                                        acct.user,
                                        acct.uid,
                                        is_admin,
                                        fp.is_some()
                                    );
                                    self.audit.emit(
                                        "auth_login",
                                        Some(&acct.user),
                                        Some(&peer_str),
                                        None,
                                        "ok",
                                        json!({
                                            "method": method,
                                            "is_admin": is_admin,
                                            "paired": fp.is_some(),
                                        }),
                                    );
                                    wire.control(Control::Identity(AuthState {
                                        authenticated: true,
                                        user: acct.user.clone(),
                                        is_admin,
                                        paired_fingerprint: fp.clone(),
                                    }))
                                    .await?;
                                    authed = Some((acct, fp));
                                    break;
                                }
                                SecretAuthStart::Challenge {
                                    prompt,
                                    echo,
                                    info,
                                    mut session,
                                } => {
                                    if !wire.negotiated().has(FEAT_MFA_DLP) {
                                        session.cancel().await;
                                        self.limiter.record(Some(peer_ip), &req.user, false);
                                        log_auth_attempt(&req.user, Some(peer_ip), "fail");
                                        eprintln!(
                                            "AUDIT AUTH_FAIL user={} peer={peer_ip}",
                                            req.user
                                        );
                                        self.audit.emit(
                                            "auth_login",
                                            Some(&req.user),
                                            Some(&peer_str),
                                            None,
                                            "denied",
                                            json!({"reason": "client_lacks_mfa"}),
                                        );
                                        wire.control(Control::Denied(Denial::Unauthorized)).await?;
                                        continue;
                                    }
                                    let token = generate_challenge_token()?;
                                    let (prompt, info) = sanitize_challenge_text(&prompt, &info);
                                    self.audit.emit(
                                        "auth_mfa_challenge",
                                        Some(&acct.user),
                                        Some(&peer_str),
                                        None,
                                        "challenge",
                                        json!({"round": 1, "echo": echo}),
                                    );
                                    pending_mfa = Some(PendingMfa {
                                        token: token.clone(),
                                        user: req.user,
                                        account: acct,
                                        pair: req.pair,
                                        started_at: std::time::Instant::now(),
                                        round: 1,
                                        session,
                                    });
                                    wire.control(Control::AuthChallenge {
                                        token,
                                        prompt,
                                        echo,
                                        info,
                                    })
                                    .await?;
                                }
                                SecretAuthStart::Denied(failure) => {
                                    self.limiter.record(Some(peer_ip), &req.user, false);
                                    log_auth_attempt(&req.user, Some(peer_ip), "fail");
                                    eprintln!("AUDIT AUTH_FAIL user={} peer={peer_ip}", req.user);
                                    self.audit.emit(
                                        "auth_login",
                                        Some(&req.user),
                                        Some(&peer_str),
                                        None,
                                        "denied",
                                        json!({"reason": failure.reason()}),
                                    );
                                    wire.control(Control::Denied(Denial::Unauthorized)).await?;
                                }
                            }
                        }
                        Control::AuthRespond { token, response } => {
                            let Some(mut mfa) = pending_mfa.take() else {
                                preauth_reqs += 1;
                                self.audit.emit(
                                    "auth_login",
                                    None,
                                    Some(&peer_str),
                                    None,
                                    "denied",
                                    json!({"reason": "no_pending_mfa"}),
                                );
                                wire.control(Control::Denied(Denial::Unauthorized)).await?;
                                continue;
                            };
                            if !mfa.matches_token(&token) {
                                preauth_reqs += 1;
                                mfa.session.cancel().await;
                                self.limiter.record(Some(peer_ip), &mfa.user, false);
                                log_auth_attempt(&mfa.user, Some(peer_ip), "fail");
                                eprintln!("AUDIT AUTH_FAIL user={} peer={peer_ip}", mfa.user);
                                self.audit.emit(
                                    "auth_login",
                                    Some(&mfa.user),
                                    Some(&peer_str),
                                    None,
                                    "denied",
                                    json!({"reason": "token_mismatch"}),
                                );
                                wire.control(Control::Denied(Denial::Unauthorized)).await?;
                                continue;
                            }
                            if mfa.is_expired() {
                                preauth_reqs += 1;
                                mfa.session.cancel().await;
                                self.limiter.record(Some(peer_ip), &mfa.user, false);
                                log_auth_attempt(&mfa.user, Some(peer_ip), "fail");
                                eprintln!("AUDIT AUTH_FAIL user={} peer={peer_ip}", mfa.user);
                                self.audit.emit(
                                    "auth_login",
                                    Some(&mfa.user),
                                    Some(&peer_str),
                                    None,
                                    "denied",
                                    json!({"reason": "mfa_expired"}),
                                );
                                wire.control(Control::Denied(Denial::Unauthorized)).await?;
                                continue;
                            }
                            if let Err(denied) =
                                self.limiter.check_allowed(Some(peer_ip), &mfa.user)
                            {
                                preauth_reqs += 1;
                                mfa.session.cancel().await;
                                log_auth_attempt(&mfa.user, Some(peer_ip), "rate_limited");
                                eprintln!("AUDIT RATE_LIMIT user={} peer={peer_ip}", mfa.user);
                                self.audit.emit(
                                    "auth_login",
                                    Some(&mfa.user),
                                    Some(&peer_str),
                                    None,
                                    "rate_limited",
                                    json!({"reason": "rate_limited"}),
                                );
                                wire.control(Control::Denied(denied)).await?;
                                continue;
                            }
                            match mfa
                                .session
                                .respond(&response)
                                .await
                                .unwrap_or(PamStep::Denied(AuthFailure::Backend))
                            {
                                PamStep::Challenge { prompt, echo, info } if !mfa.is_expired() => {
                                    let next_token = generate_challenge_token()?;
                                    let (prompt, info) = sanitize_challenge_text(&prompt, &info);
                                    mfa.round += 1;
                                    mfa.token = next_token.clone();
                                    self.audit.emit(
                                        "auth_mfa_challenge",
                                        Some(&mfa.account.user),
                                        Some(&peer_str),
                                        None,
                                        "challenge",
                                        json!({"round": mfa.round, "echo": echo}),
                                    );
                                    pending_mfa = Some(mfa);
                                    wire.control(Control::AuthChallenge {
                                        token: next_token,
                                        prompt,
                                        echo,
                                        info,
                                    })
                                    .await?;
                                }
                                PamStep::Challenge { .. } => {
                                    preauth_reqs += 1;
                                    mfa.session.cancel().await;
                                    self.limiter.record(Some(peer_ip), &mfa.user, false);
                                    log_auth_attempt(&mfa.user, Some(peer_ip), "fail");
                                    eprintln!("AUDIT AUTH_FAIL user={} peer={peer_ip}", mfa.user);
                                    self.audit.emit(
                                        "auth_login",
                                        Some(&mfa.user),
                                        Some(&peer_str),
                                        None,
                                        "denied",
                                        json!({"reason": "mfa_expired"}),
                                    );
                                    wire.control(Control::Denied(Denial::Unauthorized)).await?;
                                }
                                PamStep::Approved => {
                                    let acct = mfa.account;
                                    self.limiter.record(Some(peer_ip), &mfa.user, true);
                                    log_auth_attempt(&acct.user, Some(peer_ip), "ok");
                                    let fp = match &mfa.pair {
                                        Some(pair) => {
                                            let f = match self
                                                .persist_device_pair(&acct, pair)
                                                .await
                                            {
                                                Ok(fp) => fp,
                                                Err(e) => {
                                                    eprintln!("device pairing unavailable: {e:#}");
                                                    wire.control(Control::Denied(
                                                        Denial::Unavailable,
                                                    ))
                                                    .await?;
                                                    continue;
                                                }
                                            };
                                            self.audit.emit(
                                                "device_pair",
                                                Some(&acct.user),
                                                Some(&peer_str),
                                                None,
                                                "ok",
                                                json!({"fingerprint": f, "label": pair.label}),
                                            );
                                            Some(f)
                                        }
                                        None => None,
                                    };
                                    let is_admin = acct.is_admin(&self.admin_groups);
                                    eprintln!(
                                        "AUDIT AUTH_OK user={} uid={} admin={} paired={} peer={peer_ip}",
                                        acct.user,
                                        acct.uid,
                                        is_admin,
                                        fp.is_some()
                                    );
                                    self.audit.emit(
                                        "auth_login",
                                        Some(&acct.user),
                                        Some(&peer_str),
                                        None,
                                        "ok",
                                        json!({
                                            "method": "pam_mfa",
                                            "rounds": mfa.round,
                                            "is_admin": is_admin,
                                            "paired": fp.is_some(),
                                        }),
                                    );
                                    wire.control(Control::Identity(AuthState {
                                        authenticated: true,
                                        user: acct.user.clone(),
                                        is_admin,
                                        paired_fingerprint: fp.clone(),
                                    }))
                                    .await?;
                                    authed = Some((acct, fp));
                                    break;
                                }
                                PamStep::Denied(failure) => {
                                    preauth_reqs += 1;
                                    self.limiter.record(Some(peer_ip), &mfa.user, false);
                                    log_auth_attempt(&mfa.user, Some(peer_ip), "fail");
                                    eprintln!("AUDIT AUTH_FAIL user={} peer={peer_ip}", mfa.user);
                                    self.audit.emit(
                                        "auth_login",
                                        Some(&mfa.user),
                                        Some(&peer_str),
                                        None,
                                        "denied",
                                        json!({"method": "pam_mfa", "rounds": mfa.round, "reason": failure.reason()}),
                                    );
                                    wire.control(Control::Denied(Denial::Unauthorized)).await?;
                                }
                            }
                        }
                        _ => {
                            preauth_reqs += 1;
                            wire.control(Control::Denied(Denial::Unauthorized)).await?;
                        }
                    }
                }
                let Some(res) = authed else {
                    bail!("unauthenticated connection closed after pre-auth limit");
                };
                res
            }
        };

        let is_admin = caller.is_admin(&self.admin_groups);
        let dlp_ctx = DlpAuditContext {
            audit: self.audit.clone(),
            user: Some(caller.user.clone()),
            peer: Some(peer_str.clone()),
            session: None,
        };
        let mut own_backend: Option<Wire> = None;

        for request_index in 0..96 {
            let msg = match wire.recv().await {
                Ok(m) => m,
                Err(e)
                    if e.downcast_ref::<std::io::Error>()
                        .is_some_and(|ioe| ioe.kind() == std::io::ErrorKind::UnexpectedEof) =>
                {
                    if let Some(b) = own_backend {
                        let _ = b.finish().await;
                    }
                    return Ok(());
                }
                Err(e) => return Err(e),
            };

            // Check the certificate owner once, before any command (including
            // Bind, RouteNode or WhoAmI), never on a certificate just enrolled
            // by this connection's password/MFA transaction.
            if request_index == 0
                && check_device
                && !crate::authn::pam::authorize_device(
                    &self.pam_service,
                    &caller.user,
                    peer_ip,
                    self.pam_socket.as_deref(),
                    &self.audit,
                )
                .await
            {
                return wire.control(Control::Denied(Denial::Unauthorized)).await;
            }
            match msg {
                Control::WhoAmI => {
                    wire.control(Control::Identity(AuthState {
                        authenticated: true,
                        user: caller.user.clone(),
                        is_admin,
                        paired_fingerprint: paired_fp.clone(),
                    }))
                    .await?;
                }
                Control::QueryPolicy => {
                    if own_backend.is_none()
                        && let Ok(b) = self
                            .connect_or_activate_own_backend(&caller, wire.negotiated().features)
                            .await
                    {
                        own_backend = Some(b);
                    }
                    let mut effective = self.dlp_policy;
                    if let Some(backend) = own_backend.as_mut()
                        && backend.negotiated().has(FEAT_MFA_DLP)
                    {
                        if backend.control(Control::QueryPolicy).await.is_ok()
                            && let Ok(reply) = backend.read(MAX_BODY).await
                        {
                            if let Ok(Control::Policy(backend_pol)) = Control::decode(&reply) {
                                effective = backend_pol.stricter(self.dlp_policy);
                            }
                        } else {
                            own_backend = None;
                        }
                    }
                    wire.control(Control::Policy(effective)).await?;
                }
                Control::PairDevice(pair) => {
                    let fp = match self.persist_device_pair(&caller, &pair).await {
                        Ok(fp) => fp,
                        Err(e) => {
                            eprintln!("device pairing unavailable: {e:#}");
                            wire.control(Control::Denied(Denial::Unavailable)).await?;
                            continue;
                        }
                    };
                    self.audit.emit(
                        "device_pair",
                        Some(&caller.user),
                        Some(&peer_str),
                        None,
                        "ok",
                        json!({"fingerprint": fp, "label": pair.label}),
                    );
                    paired_fp = Some(fingerprint_sha256(&pair.cert_der));
                    wire.control(Control::Paired(TlsBootstrap {
                        fingerprint: self.server_fingerprint.clone(),
                        server_cert_der: self.server_cert_der.clone(),
                        tls_port: self.tls_port,
                    }))
                    .await?;
                }
                Control::ListDevices => {
                    if own_backend.is_none()
                        && let Ok(b) = self
                            .connect_or_activate_own_backend(&caller, wire.negotiated().features)
                            .await
                    {
                        own_backend = Some(b);
                    }
                    if let Some(backend) = own_backend.as_mut() {
                        if backend.control(Control::ListDevices).await.is_ok()
                            && let Ok(reply) = backend.read(MAX_BODY).await
                        {
                            wire.send(&reply).await?;
                            continue;
                        }
                        own_backend = None;
                    }
                    let auth_dir = caller.authorized_clients_dir();
                    let shared_dir = self
                        .shared_authorized_root
                        .as_ref()
                        .map(|r| r.join(caller.uid.to_string()));
                    let devices = tokio::task::spawn_blocking(move || {
                        list_paired_device_entries(&auth_dir, shared_dir.as_deref())
                    })
                    .await??;
                    wire.control(Control::Devices(devices)).await?;
                }
                Control::RevokeDevice(target) => {
                    let mut revoked = BTreeSet::new();
                    if own_backend.is_none()
                        && let Ok(b) = self
                            .connect_or_activate_own_backend(&caller, wire.negotiated().features)
                            .await
                    {
                        own_backend = Some(b);
                    }
                    if let Some(backend) = own_backend.as_mut() {
                        if backend
                            .control(Control::RevokeDevice(target.clone()))
                            .await
                            .is_ok()
                            && let Ok(reply) = backend.read(MAX_BODY).await
                        {
                            if let Ok(Control::DeviceRevoked(fp)) = Control::decode(&reply) {
                                revoked.insert(fp);
                            }
                        } else {
                            own_backend = None;
                        }
                    }
                    let auth_dir = caller.authorized_clients_dir();
                    let shared_dir = self
                        .shared_authorized_root
                        .as_ref()
                        .map(|r| r.join(caller.uid.to_string()));
                    let target_fs = target.clone();
                    let fs_removed = tokio::task::spawn_blocking(move || {
                        let mut out =
                            revoke_paired_device(&auth_dir, &target_fs).unwrap_or_default();
                        if let Some(sd) = &shared_dir {
                            out.extend(revoke_paired_device(sd, &target_fs).unwrap_or_default());
                        }
                        out
                    })
                    .await?;
                    revoked.extend(fs_removed);
                    self.cert_cache.invalidate(&caller.authorized_clients_dir());
                    if let Some(root) = &self.shared_authorized_root {
                        self.cert_cache
                            .invalidate(&root.join(caller.uid.to_string()));
                    }
                    let store = self.pairing_store.clone();
                    let target_idx = target.clone();
                    let also = revoked.clone();
                    let idx_removed =
                        tokio::task::spawn_blocking(move || store.revoke(&target_idx, &also))
                            .await??;
                    revoked.extend(idx_removed);
                    {
                        let mut idx = self.cert_index.write().unwrap();
                        idx.remove_by_fingerprint(&target);
                        idx.remove_fingerprints(&revoked);
                    }
                    if let Some(fp) = revoked.into_iter().next() {
                        self.audit.emit(
                            "device_revoke",
                            Some(&caller.user),
                            Some(&peer_str),
                            None,
                            "ok",
                            json!({"fingerprint": fp, "target": target}),
                        );
                        wire.control(Control::DeviceRevoked(fp)).await?;
                    } else {
                        self.audit.emit(
                            "device_revoke",
                            Some(&caller.user),
                            Some(&peer_str),
                            None,
                            "not_found",
                            json!({"target": target}),
                        );
                        wire.control(Control::Denied(Denial::Unavailable)).await?;
                    }
                }
                Control::ListCluster { all_users } => {
                    if all_users && !is_admin {
                        wire.control(Control::Denied(Denial::Forbidden)).await?;
                        continue;
                    }
                    let mut all = Vec::new();
                    if all_users {
                        for acct in self.accounts.list_known_accounts()? {
                            // Strictly enforce Admin A -/-> Admin B and Admin -/-> root!
                            if check_admin_shadow_policy(&caller, &acct, &self.admin_groups)
                                .is_err()
                            {
                                continue;
                            }
                            for item in self.collect_account_sessions(&acct).await {
                                all.push(item);
                                if all.len() >= MAX_CLUSTER_SESSIONS {
                                    break;
                                }
                            }
                        }
                    } else {
                        all = self.collect_account_sessions(&caller).await;
                    }
                    wire.control(Control::ClusterSessions(all)).await?;
                }
                Control::ListCatalog => {
                    if own_backend.is_none()
                        && let Ok(b) = self
                            .connect_or_activate_own_backend(&caller, wire.negotiated().features)
                            .await
                    {
                        own_backend = Some(b);
                    }
                    let mut profiles = Vec::new();
                    if let Some(backend) = own_backend.as_mut() {
                        if backend.control(Control::ListCatalog).await.is_ok()
                            && let Ok(reply) = backend.read(MAX_BODY).await
                        {
                            if let Ok(Control::Catalog(cat)) = Control::decode(&reply) {
                                profiles = cat.profiles;
                            }
                        } else {
                            own_backend = None;
                        }
                    }
                    if profiles.is_empty() {
                        profiles.push(DesktopProfile {
                            id: "auto".into(),
                            label: "Default Desktop".into(),
                        });
                    }
                    profiles.truncate(MAX_PROFILES);
                    let nodes = self.catalog_nodes(&caller).await;
                    wire.control(Control::Catalog(LaunchCatalog { profiles, nodes }))
                        .await?;
                }
                Control::RouteNode { node, target_user } => {
                    let target_name = target_user.as_deref().unwrap_or(&caller.user);
                    let cross_user = target_name != caller.user;
                    let target_acct = if cross_user {
                        let Ok(t) = self.accounts.resolve_user(target_name) else {
                            wire.control(Control::Denied(Denial::Unavailable)).await?;
                            continue;
                        };
                        if let Err(denied) =
                            check_admin_shadow_policy(&caller, &t, &self.admin_groups)
                        {
                            wire.control(Control::Denied(denied)).await?;
                            continue;
                        }
                        t
                    } else {
                        caller.clone()
                    };

                    let is_local_node = node.is_empty()
                        || node == self.node_name
                        || (!self.advertise_endpoint.is_empty() && node == self.advertise_endpoint);

                    if is_local_node {
                        let backend_res = if cross_user {
                            self.connect_user_backend(&target_acct, wire.negotiated().features)
                                .await
                        } else {
                            self.connect_or_activate_own_backend(
                                &target_acct,
                                wire.negotiated().features,
                            )
                            .await
                        };
                        let backend = match backend_res {
                            Ok(b) => b,
                            Err(e) => {
                                let reason = as_denial(&e).unwrap_or(Denial::Unavailable);
                                wire.control(Control::Denied(reason)).await?;
                                continue;
                            }
                        };
                        wire.control(Control::Routed).await?;
                        if cross_user {
                            eprintln!(
                                "AUDIT ALLOW admin={} target={} node={} action=route_local_shadow",
                                caller.user, target_acct.user, self.node_name
                            );
                            return serve_admin_shadow_proxy(
                                wire,
                                backend,
                                &caller.user,
                                &target_acct.user,
                                &self.audit,
                                &peer_str,
                            )
                            .await;
                        } else {
                            return dlp::splice_routed_with_dlp(
                                wire,
                                backend,
                                self.dlp_policy,
                                &dlp_ctx,
                            )
                            .await;
                        }
                    } else {
                        let Some(peer_ep) = self.resolve_allowed_peer(&node) else {
                            wire.control(Control::Denied(Denial::Unavailable)).await?;
                            continue;
                        };
                        let trust = match &self.peer_ca {
                            Some(ca) => ClientServerTrust::CaFile(ca.clone()),
                            None => ClientServerTrust::Tofu,
                        };
                        let client_id = self
                            .peer_identity
                            .as_ref()
                            .map(|(c, k)| (c.as_path(), k.as_path()));
                        let has_gw_cert = client_id.is_some();
                        let Ok((mut peer_wire, _, _)) = ClientEndpoint::connect_tls_for(
                            &peer_ep,
                            trust,
                            client_id,
                            wire.negotiated().features,
                        )
                        .await
                        else {
                            wire.control(Control::Denied(Denial::Unavailable)).await?;
                            continue;
                        };
                        if has_gw_cert {
                            // Complete the peer hop selection using the authenticated caller->target pair.
                            let hop_user = if cross_user {
                                format!("{}:{}", caller.user, target_acct.user)
                            } else {
                                caller.user.clone()
                            };
                            let Ok(Control::Routed) = peer_wire
                                .request(Control::RouteNode {
                                    node: String::new(),
                                    target_user: Some(hop_user),
                                })
                                .await
                            else {
                                wire.control(Control::Denied(Denial::Forbidden)).await?;
                                continue;
                            };
                        }
                        wire.control(Control::Routed).await?;
                        eprintln!(
                            "AUDIT RELAY caller={} target={} peer={}",
                            caller.user, target_acct.user, peer_ep
                        );
                        if cross_user {
                            return splice_packets(wire, peer_wire, Relay::Shadow).await;
                        }
                        return dlp::splice_routed_with_dlp(
                            wire,
                            peer_wire,
                            self.dlp_policy,
                            &dlp_ctx,
                        )
                        .await;
                    }
                }
                other => {
                    if own_backend.is_none() {
                        match self
                            .connect_or_activate_own_backend(&caller, wire.negotiated().features)
                            .await
                        {
                            Ok(b) => own_backend = Some(b),
                            Err(e) => {
                                let reason = as_denial(&e).unwrap_or(Denial::Unavailable);
                                wire.control(Control::Denied(reason)).await?;
                                continue;
                            }
                        }
                    }
                    let backend = own_backend.as_mut().unwrap();
                    match other {
                        Control::QueryDesktop(_)
                            if !backend
                                .negotiated()
                                .has(xb_protocol::control::FEAT_DESKTOP_INFO) =>
                        {
                            wire.control(Control::Denied(Denial::Protocol)).await?;
                        }
                        Control::List
                        | Control::ListCatalog
                        | Control::Get(_)
                        | Control::QueryDesktop(_) => {
                            backend.control(other).await?;
                            let reply = backend.read(MAX_BODY).await?;
                            wire.send(&reply).await?;
                        }
                        Control::Create(_)
                        | Control::CreateSized(_, _)
                        | Control::CreateDesktop { .. } => {
                            backend.control(other).await?;
                            let reply = backend.read(MAX_BODY).await?;
                            if let Ok(Control::Details(ref info)) = Control::decode(&reply) {
                                self.audit.emit(
                                    "session_create",
                                    Some(&caller.user),
                                    Some(&peer_str),
                                    Some(&info.id.to_string()),
                                    "ok",
                                    json!({
                                        "name": info.name,
                                        "width": info.size.w,
                                        "height": info.size.h,
                                    }),
                                );
                            }
                            wire.send(&reply).await?;
                        }
                        Control::Terminate(id, expected) => {
                            backend.control(Control::Terminate(id, expected)).await?;
                            let reply = backend.read(MAX_BODY).await?;
                            if matches!(Control::decode(&reply), Ok(Control::Terminated(_))) {
                                self.audit.emit(
                                    "session_terminate",
                                    Some(&caller.user),
                                    Some(&peer_str),
                                    Some(&id.to_string()),
                                    "ok",
                                    json!({"expected_epoch": expected}),
                                );
                            }
                            wire.send(&reply).await?;
                        }
                        Control::Attach(id) => {
                            backend.control(Control::Attach(id)).await?;
                            let reply = backend.read(MAX_BODY).await?;
                            let attached_epoch = match Control::decode(&reply) {
                                Ok(Control::Attached(ref info)) => Some(info.epoch),
                                _ => None,
                            };
                            wire.send(&reply).await?;
                            if let Some(ep) = attached_epoch {
                                self.audit.emit(
                                    "session_attach",
                                    Some(&caller.user),
                                    Some(&peer_str),
                                    Some(&id.to_string()),
                                    "ok",
                                    json!({"epoch": ep}),
                                );
                                let ctx = dlp_ctx.with_session(id.to_string());
                                return dlp::splice_routed_with_dlp(
                                    wire,
                                    own_backend.take().unwrap(),
                                    self.dlp_policy,
                                    &ctx,
                                )
                                .await;
                            }
                        }
                        Control::AttachShadow { id, access, .. } => {
                            let assistant = format!("{} (协同)", caller.user);
                            backend
                                .control(Control::AttachShadow {
                                    id,
                                    access,
                                    assistant: assistant.clone(),
                                })
                                .await?;
                            let reply = backend.read(MAX_BODY).await?;
                            let attached =
                                matches!(Control::decode(&reply), Ok(Control::Attached(_)));
                            wire.send(&reply).await?;
                            if attached {
                                let mode_str = match access {
                                    ShadowAccess::ViewOnly => "view-only",
                                    ShadowAccess::SharedInput => "shared-input",
                                };
                                self.audit.emit(
                                    "shadow_attach",
                                    Some(&caller.user),
                                    Some(&peer_str),
                                    Some(&id.to_string()),
                                    "ok",
                                    json!({
                                        "access": mode_str,
                                        "assistant": assistant,
                                        "is_admin": false,
                                    }),
                                );
                                return splice_packets(
                                    wire,
                                    own_backend.take().unwrap(),
                                    Relay::Shadow,
                                )
                                .await;
                            }
                        }
                        Control::Bind(ticket, channel) => {
                            let sid = ticket.id.to_string();
                            let epoch = ticket.epoch;
                            backend.control(Control::Bind(ticket, channel)).await?;
                            let reply = backend.read(MAX_BODY).await?;
                            let bound = matches!(Control::decode(&reply), Ok(Control::Bound(..)));
                            wire.send(&reply).await?;
                            if bound {
                                let ctx = dlp_ctx.with_session(sid);
                                return dlp::proxy_bound_channel(
                                    wire,
                                    own_backend.take().unwrap(),
                                    epoch,
                                    channel,
                                    self.dlp_policy,
                                    &ctx,
                                )
                                .await;
                            }
                        }
                        _ => {
                            wire.control(Control::Denied(Denial::Protocol)).await?;
                        }
                    }
                }
            }
        }
        bail!("too many gateway requests")
    }

    /// Restrict RouteNode relay strictly to administrator-configured `--peer-node`
    /// endpoints. Never dial untrusted `item.endpoint` values from user `$HOME` cluster JSONs.
    fn resolve_allowed_peer(&self, requested: &str) -> Option<String> {
        self.peers.get(requested).cloned()
    }

    async fn serve_trusted_peer_hop(&self, mut wire: Wire, peer_str: &str) -> Result<()> {
        let Control::RouteNode {
            target_user: Some(spec),
            ..
        } = wire.recv().await?
        else {
            wire.control(Control::Denied(Denial::Protocol)).await?;
            return Ok(());
        };
        let (caller_name, target_name) = spec.split_once(':').unwrap_or((&spec, &spec));
        let Ok(caller_acct) = self.accounts.resolve_user(caller_name) else {
            wire.control(Control::Denied(Denial::Unavailable)).await?;
            return Ok(());
        };
        let Ok(target_acct) = self.accounts.resolve_user(target_name) else {
            wire.control(Control::Denied(Denial::Unavailable)).await?;
            return Ok(());
        };
        if let Err(denied) =
            check_admin_shadow_policy(&caller_acct, &target_acct, &self.admin_groups)
        {
            wire.control(Control::Denied(denied)).await?;
            return Ok(());
        }
        let Ok(backend) = self
            .connect_user_backend(&target_acct, wire.negotiated().features)
            .await
        else {
            wire.control(Control::Denied(Denial::Unavailable)).await?;
            return Ok(());
        };
        wire.control(Control::Routed).await?;
        if caller_acct.user != target_acct.user {
            eprintln!(
                "AUDIT ALLOW admin={} target={} node={} action=peer_hop_shadow",
                caller_acct.user, target_acct.user, self.node_name
            );
            serve_admin_shadow_proxy(
                wire,
                backend,
                &caller_acct.user,
                &target_acct.user,
                &self.audit,
                peer_str,
            )
            .await
        } else {
            let dlp_ctx = DlpAuditContext {
                audit: self.audit.clone(),
                user: Some(caller_acct.user),
                peer: Some(peer_str.to_owned()),
                session: None,
            };
            dlp::splice_routed_with_dlp(wire, backend, self.dlp_policy, &dlp_ctx).await
        }
    }
}

/// Mediated Admin-to-Regular-User Shadow Proxy:
/// - Rewrites `AttachShadow.assistant` to the gateway-authenticated `"<admin> (管理员)"`
/// - Blocks `Create`, `Terminate`, exclusive `Attach`, `Authorize`, `Bind` (`Files`/`Clipboard`), and `Resize`!
async fn serve_admin_shadow_proxy(
    mut admin_wire: Wire,
    mut user_backend: Wire,
    admin_user: &str,
    target_user: &str,
    audit: &AuditLogger,
    peer_str: &str,
) -> Result<()> {
    for _ in 0..32 {
        let pkt = match admin_wire.read(MAX_BODY).await {
            Ok(p) => p,
            Err(_) => return Ok(()),
        };
        let Ok(cmd) = Control::decode(&pkt) else {
            admin_wire
                .control(Control::Denied(Denial::Protocol))
                .await?;
            continue;
        };
        match cmd {
            Control::WhoAmI => {
                admin_wire
                    .control(Control::Identity(AuthState {
                        authenticated: true,
                        user: admin_user.to_owned(),
                        is_admin: true,
                        paired_fingerprint: None,
                    }))
                    .await?;
            }
            Control::QueryPolicy => {
                admin_wire
                    .control(Control::Policy(DlpPolicy {
                        clipboard: ClipboardPolicy::Disabled,
                        files: FilePolicy::Disabled,
                    }))
                    .await?;
            }
            Control::List | Control::Get(_) => {
                user_backend.control(cmd).await?;
                let reply = user_backend.read(MAX_BODY).await?;
                admin_wire.send(&reply).await?;
            }
            Control::AttachShadow { id, access, .. } => {
                let badge = format!("{admin_user} (管理员)");
                user_backend
                    .control(Control::AttachShadow {
                        id,
                        access,
                        assistant: badge.clone(),
                    })
                    .await?;
                let reply = user_backend.read(MAX_BODY).await?;
                let attached = matches!(Control::decode(&reply), Ok(Control::Attached(_)));
                admin_wire.send(&reply).await?;
                if attached {
                    let mode_str = match access {
                        ShadowAccess::ViewOnly => "view-only",
                        ShadowAccess::SharedInput => "shared-input",
                    };
                    audit.emit(
                        "shadow_attach",
                        Some(admin_user),
                        Some(peer_str),
                        Some(&id.to_string()),
                        "ok",
                        json!({
                            "target_user": target_user,
                            "access": mode_str,
                            "assistant": badge,
                            "is_admin": true,
                        }),
                    );
                    eprintln!(
                        "AUDIT ATTACH_SHADOW admin={admin_user} target={target_user} session={id} access={access:?}"
                    );
                    let res = splice_packets(admin_wire, user_backend, Relay::Shadow).await;
                    eprintln!(
                        "AUDIT DETACH_SHADOW admin={admin_user} target={target_user} session={id}"
                    );
                    return res;
                }
            }
            Control::Create(_) | Control::CreateSized(..) | Control::CreateDesktop { .. } => {
                eprintln!(
                    "AUDIT DENY_OP admin={admin_user} target={target_user} reason=create_forbidden_in_shadow"
                );
                admin_wire
                    .control(Control::Denied(Denial::Forbidden))
                    .await?;
            }
            _ => {
                eprintln!(
                    "AUDIT DENY_OP admin={admin_user} target={target_user} reason=restricted_to_shadow"
                );
                admin_wire
                    .control(Control::Denied(Denial::Forbidden))
                    .await?;
            }
        }
    }
    Ok(())
}

fn valid_catalog_node_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && !s.chars().any(char::is_control)
}

fn build_catalog_nodes<'a>(
    local_node: &str,
    peers: &BTreeMap<String, String>,
    discovered_nodes: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let mut nodes = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push = |n: &str| {
        if nodes.len() < MAX_NODES && valid_catalog_node_name(n) && seen.insert(n.to_owned()) {
            nodes.push(n.to_owned());
        }
    };
    push(local_node);

    let mut named_endpoints = BTreeSet::new();
    for (name, ep) in peers {
        if name != ep {
            named_endpoints.insert(ep.as_str());
            push(name);
        }
    }
    for (name, ep) in peers {
        if name == ep && !named_endpoints.contains(ep.as_str()) {
            push(name);
        }
    }
    for n in discovered_nodes {
        push(n);
    }
    nodes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;
    use xb_transport::cert::generate_client_identity;

    #[test]
    fn pairing_store_serializes_updates_rejects_corruption_and_hot_revokes() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("xb-node-store-{}", getrandom::u64().unwrap_or(42)));
        fs::DirBuilder::new().mode(0o700).create(&dir)?;

        let store = NodePairingStore::open(&dir)?;
        let d1 = generate_client_identity("pc-one", 30)?;
        let d2 = generate_client_identity("pc-two", 30)?;
        let fp1 = store.record(
            "alice",
            &DevicePair {
                label: "pc-one".into(),
                cert_der: d1.cert_der.clone(),
            },
        )?;
        let fp2 = store.record(
            "bob",
            &DevicePair {
                label: "pc-two".into(),
                cert_der: d2.cert_der.clone(),
            },
        )?;
        assert_eq!(store.lookup(&d1.cert_der).as_deref(), Some("alice"));
        assert_eq!(store.lookup(&d2.cert_der).as_deref(), Some("bob"));

        // External CLI revocation updates paired_clients.json; lookup hot-reloads via (mtime, ino)!
        let idx_path = dir.join("paired_clients.json");
        // Username must NOT implicitly match fingerprint revocation
        assert!(revoke_from_node_index(&idx_path, "bob", &BTreeSet::new())?.is_empty());
        assert_eq!(
            revoke_from_node_index(&idx_path, &fp1[..18], &BTreeSet::new())?.len(),
            1
        );
        assert_eq!(store.lookup(&d1.cert_der), None);
        assert_eq!(store.lookup(&d2.cert_der).as_deref(), Some("bob"));
        assert!(!fp2.is_empty());

        // Corrupted JSON on disk must fail closed during live hot-reload AND on open!
        let bad_tmp = dir.join(".bad.tmp");
        fs::write(&bad_tmp, b"{bad json")?;
        fs::rename(&bad_tmp, &idx_path)?;
        assert_eq!(store.lookup(&d2.cert_der), None);
        assert!(NodePairingStore::open(&dir).is_err());

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn catalog_nodes_prefers_logical_peer_names_and_caps_at_max_nodes() -> Result<()> {
        let peers = parse_peers(&[
            "cad02=10.0.0.2:14500".into(),
            "cad03=10.0.0.3:14500".into(),
            "cad04.hpc.local:14500".into(),
        ])?;
        let nodes = build_catalog_nodes("cad01", &peers, ["cad05", "cad02", "cad01"]);
        assert_eq!(
            nodes,
            vec!["cad01", "cad02", "cad03", "cad04.hpc.local", "cad05"]
        );

        let extra: Vec<String> = (0..100).map(|i| format!("compute-{i:03}")).collect();
        let capped = build_catalog_nodes("cad01", &peers, extra.iter().map(String::as_str));
        assert_eq!(capped.len(), MAX_NODES);
        assert_eq!(capped[0], "cad01");
        Ok(())
    }

    #[tokio::test]
    async fn admin_shadow_proxy_denies_create_desktop() -> Result<()> {
        let (a_client, a_server) = UnixStream::pair()?;
        let (b_client, b_server) = UnixStream::pair()?;
        let proxy_task = tokio::spawn(async move {
            serve_admin_shadow_proxy(
                Wire::new(a_server),
                Wire::new(b_client),
                "admin_wang",
                "alice",
                &AuditLogger::noop(),
                "10.0.0.1",
            )
            .await
        });

        let mut admin = Wire::new(a_client);
        admin
            .control(Control::CreateDesktop {
                name: "ForbiddenDesk".into(),
                size: None,
                profile: Some("xterm".into()),
            })
            .await?;
        let reply = Control::decode(&admin.read(MAX_BODY).await?)?;
        assert_eq!(reply, Control::Denied(Denial::Forbidden));
        drop(admin);
        drop(b_server);
        proxy_task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn gateway_queries_backend_when_home_is_unreadable_and_serves_catalog() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        use tokio::net::UnixListener;
        use xb_protocol::{
            Size,
            control::{Id, Info},
        };

        let root =
            std::env::temp_dir().join(format!("xb-node-0700-{}", getrandom::u64().unwrap_or(55)));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let locked_home = root.join("home-alice");
        fs::DirBuilder::new().mode(0o700).create(&locked_home)?;
        // Simulate 0700 NFS $HOME owned by another UID by removing all permissions on locked_home.
        fs::set_permissions(&locked_home, fs::Permissions::from_mode(0o000))?;

        let my_uid = rustix::process::getuid().as_raw();
        let my_gid = rustix::process::getgid().as_raw();
        let chan = format!("ut_{:08x}", getrandom::u32().unwrap_or(1));
        let acct = NssAccount {
            uid: my_uid,
            gid: my_gid,
            user: "alice".into(),
            home: locked_home.clone(),
            shell: PathBuf::from("/bin/bash"),
            groups: BTreeSet::new(),
            channel: chan.clone(),
        };
        let acct_file = root.join("accounts.json");
        fs::write(&acct_file, serde_json::to_vec(&vec![acct.clone()])?)?;
        fs::set_permissions(&acct_file, fs::Permissions::from_mode(0o600))?;

        let listener = UnixListener::bind(ingress::address(my_uid, &chan)?)?;
        let backend_task = tokio::spawn(async move {
            for _ in 0..3 {
                let (stream, _) = listener.accept().await?;
                tokio::spawn(async move {
                    let mut w = Wire::new(stream);
                    w.accept_hello().await?;
                    while let Ok(msg) = w.recv().await {
                        match msg {
                            Control::ListCluster { all_users: false } => {
                                w.control(Control::ClusterSessions(vec![
                                    ClusterInfo {
                                        info: Info {
                                            id: Id([0x01; 16]),
                                            name: "Local-EDA".into(),
                                            size: Size { w: 1920, h: 1080 },
                                            epoch: 1,
                                            busy: false,
                                            live: true,
                                        },
                                        owner: "alice".into(),
                                        node: "cad01".into(),
                                        endpoint: String::new(),
                                        viewers: 0,
                                    },
                                    ClusterInfo {
                                        info: Info {
                                            id: Id([0x02; 16]),
                                            name: "Remote-DRC".into(),
                                            size: Size { w: 2560, h: 1440 },
                                            epoch: 3,
                                            busy: true,
                                            live: true,
                                        },
                                        owner: "alice".into(),
                                        node: "cad08".into(),
                                        endpoint: "cad08.hpc.local:14500".into(),
                                        viewers: 1,
                                    },
                                ]))
                                .await?;
                            }
                            Control::ListCatalog => {
                                w.control(Control::Catalog(LaunchCatalog {
                                    profiles: vec![
                                        DesktopProfile {
                                            id: "auto".into(),
                                            label: "Default Desktop (Auto)".into(),
                                        },
                                        DesktopProfile {
                                            id: "light-eda".into(),
                                            label: "轻量 EDA 环境".into(),
                                        },
                                    ],
                                    nodes: vec!["cad01".into()],
                                }))
                                .await?;
                            }
                            Control::CreateDesktop {
                                name,
                                size,
                                profile,
                            } => {
                                assert_eq!(profile.as_deref(), Some("light-eda"));
                                w.control(Control::Details(Info {
                                    id: Id([0x09; 16]),
                                    name,
                                    size: size.unwrap_or(Size { w: 1920, h: 1080 }),
                                    epoch: 1,
                                    busy: false,
                                    live: true,
                                }))
                                .await?;
                            }
                            _ => break,
                        }
                    }
                    Ok::<_, anyhow::Error>(())
                });
            }
            Ok::<_, anyhow::Error>(())
        });

        let gw = NodeGateway {
            accounts: AccountDirectory::with_shared_auth(Some(acct_file), None)?,
            admin_groups: Arc::new(BTreeSet::new()),
            password_auth: PasswordAuthMode::Off,
            pam_check_devices: false,
            pam_service: "xbridge".into(),
            pam_socket: None,
            passwd_file: None,
            limiter: AuthLimiter::default(),
            cert_cache: AuthorizedCertCache::default(),
            cert_index: Arc::new(RwLock::new(CertIndex::new())),
            pairing_store: Arc::new(NodePairingStore::open(&root)?),
            shared_authorized_root: None,
            activate_socket: None,
            activate_cmd: None,
            activating: Arc::new(Mutex::new(BTreeMap::new())),
            node_name: "cad01".into(),
            advertise_endpoint: "cad01.hpc.local:14500".into(),
            cluster_dir: None,
            peers: Arc::new(parse_peers(&["cad02=10.0.0.2:14500".into()])?),
            peer_ca: None,
            peer_identity: None,
            server_cert_der: vec![0x30; 64],
            server_fingerprint: "sha256:test".into(),
            tls_port: 14500,
            dlp_policy: DlpPolicy::default(),
            audit: AuditLogger::noop(),
        };

        let (c_stream, s_stream) = UnixStream::pair()?;
        let gw_clone = gw.clone();
        let acct_clone = acct.clone();
        let client_task = tokio::spawn(async move {
            gw_clone
                .serve_client(
                    Wire::new(s_stream),
                    "127.0.0.1".parse().unwrap(),
                    Some((TlsPeerIdentity::User(acct_clone), "sha256:dev".into())),
                )
                .await
        });

        let mut client = Wire::new(c_stream);
        client.hello().await?;

        // 1. ListCluster succeeds even with 0000 $HOME and populates local advertise_endpoint!
        let Control::ClusterSessions(cluster) = client
            .request(Control::ListCluster { all_users: false })
            .await?
        else {
            bail!("expected ClusterSessions");
        };
        assert_eq!(cluster.len(), 2);
        assert_eq!(cluster[0].node, "cad01");
        assert_eq!(cluster[0].endpoint, "cad01.hpc.local:14500");
        assert_eq!(cluster[1].node, "cad08");
        assert_eq!(cluster[1].endpoint, "cad08.hpc.local:14500");

        // 2. ListCatalog returns backend profiles + local node + logical peers + discovered nodes!
        let Control::Catalog(cat) = client.request(Control::ListCatalog).await? else {
            bail!("expected Catalog");
        };
        assert_eq!(cat.profiles.len(), 2);
        assert_eq!(cat.profiles[1].id, "light-eda");
        assert_eq!(cat.nodes, vec!["cad01", "cad02", "cad08"]);

        // 3. CreateDesktop forwards cleanly through NodeGateway to own_backend!
        let Control::Details(created) = client
            .request(Control::CreateDesktop {
                name: "EDA-Desk".into(),
                size: Some(Size { w: 2560, h: 1440 }),
                profile: Some("light-eda".into()),
            })
            .await?
        else {
            bail!("expected Details");
        };
        assert_eq!(created.name, "EDA-Desk");
        assert_eq!(created.size, Size { w: 2560, h: 1440 });

        // 4. resolve_allowed_peer strictly refuses endpoints not in admin-configured --peer-node!
        assert_eq!(
            gw.resolve_allowed_peer("cad02").as_deref(),
            Some("10.0.0.2:14500")
        );
        assert_eq!(gw.resolve_allowed_peer("cad08"), None);
        assert_eq!(gw.resolve_allowed_peer("cad08.hpc.local:14500"), None);

        client.finish().await?;
        client_task.await??;
        backend_task.abort();
        let _ = fs::set_permissions(&locked_home, fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn cert_index_treats_authorized_dirs_as_sole_authority_over_paired_clients_json() -> Result<()>
    {
        use std::os::unix::fs::PermissionsExt;

        let root =
            std::env::temp_dir().join(format!("xb-single-auth-{}", getrandom::u64().unwrap_or(66)));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let alice_home = root.join("home-alice");
        let auth_dir = alice_home.join(".config/xbridge/authorized_clients");
        let shared_root = root.join("shared-auth");
        let my_uid = rustix::process::getuid().as_raw();
        let acct = NssAccount {
            uid: my_uid,
            gid: rustix::process::getgid().as_raw(),
            user: "alice".into(),
            home: alice_home,
            shell: PathBuf::from("/bin/bash"),
            groups: BTreeSet::new(),
            channel: "default".into(),
        };
        let acct_file = root.join("accounts.json");
        fs::write(&acct_file, serde_json::to_vec(&vec![acct])?)?;
        fs::set_permissions(&acct_file, fs::Permissions::from_mode(0o600))?;

        let accounts =
            AccountDirectory::with_shared_auth(Some(acct_file), Some(shared_root.clone()))?;
        let store = NodePairingStore::open(&root)?;
        let cache = AuthorizedCertCache::default();
        let dev = generate_client_identity("laptop-revoked", 30)?;
        let pair = DevicePair {
            label: "laptop-revoked".into(),
            cert_der: dev.cert_der.clone(),
        };

        // Recorded ONLY in paired_clients.json (deleted from authorized_clients/) -> MUST BE DENIED!
        store.record("alice", &pair)?;
        let idx_map = build_cert_index(&accounts, &cache, &store, Some(&shared_root));
        assert!(!idx_map.contains_key(&dev.cert_der));

        // Present in shared authorized dir (02750/0640) -> ALLOWED!
        crate::authn::store::save_paired_cert_shared(&shared_root.join(my_uid.to_string()), &pair)?;
        cache.invalidate(&shared_root.join(my_uid.to_string()));
        let idx_map = build_cert_index(&accounts, &cache, &store, Some(&shared_root));
        assert!(idx_map.contains_key(&dev.cert_der));

        // Present in user's private authorized_clients/ even without paired_clients.json -> ALLOWED!
        let dev2 = generate_client_identity("workstation-direct", 30)?;
        crate::authn::store::save_paired_cert(
            &auth_dir,
            &DevicePair {
                label: "workstation-direct".into(),
                cert_der: dev2.cert_der.clone(),
            },
        )?;
        cache.invalidate(&auth_dir);
        let idx_map = build_cert_index(&accounts, &cache, &store, Some(&shared_root));
        assert!(idx_map.contains_key(&dev2.cert_der));

        // Revoking from shared dir immediately revokes in build_cert_index even if hint stays.
        revoke_paired_device(
            &shared_root.join(my_uid.to_string()),
            &dev.fingerprint[..16],
        )?;
        cache.invalidate(&shared_root.join(my_uid.to_string()));
        let idx_map = build_cert_index(&accounts, &cache, &store, Some(&shared_root));
        assert!(!idx_map.contains_key(&dev.cert_der));

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[tokio::test]
    async fn gateway_mfa_3round_pairing_token_mismatch_and_disconnect_cleanup() -> Result<()> {
        use serde_json::Value;
        use std::os::unix::fs::PermissionsExt;
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::UnixListener,
        };
        use xb_protocol::control::LoginRequest;

        let root =
            std::env::temp_dir().join(format!("xb-node-mfa-{}", getrandom::u64().unwrap_or(88)));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let alice_home = root.join("home-alice");
        fs::DirBuilder::new().mode(0o700).create(&alice_home)?;
        let my_uid = rustix::process::getuid().as_raw();
        let acct = NssAccount {
            uid: my_uid,
            gid: rustix::process::getgid().as_raw(),
            user: "alice".into(),
            home: alice_home.clone(),
            shell: PathBuf::from("/bin/bash"),
            groups: BTreeSet::new(),
            channel: format!("mfa_{:08x}", getrandom::u32().unwrap_or(2)),
        };
        let acct_file = root.join("accounts.json");
        fs::write(&acct_file, serde_json::to_vec(&vec![acct])?)?;
        fs::set_permissions(&acct_file, fs::Permissions::from_mode(0o600))?;

        let pam_sock = root.join("pam.sock");
        let pam_listener = UnixListener::bind(&pam_sock)?;
        let (drop_cancel_tx, drop_cancel_rx) = tokio::sync::oneshot::channel::<String>();

        let hex = |b: &[u8]| -> String { b.iter().map(|x| format!("{x:02x}")).collect() };
        let duo_menu = hex(b"1. Duo Push\n2. Passcode\nChoose (1-2): ");
        let duo_banner = hex(b"Duo MFA");
        let otp_prompt = hex(b"Enter OTP: ");

        let broker = tokio::spawn(async move {
            let mut drop_tx = Some(drop_cancel_tx);
            // Connection 0: abrupt client disconnect mid-MFA -> broker receives CANCEL\n
            {
                let (s, _) = pam_listener.accept().await?;
                let mut r = BufReader::new(s);
                for _ in 0..5 {
                    let mut l = String::new();
                    r.read_line(&mut l).await?;
                }
                let ch = format!("CHALLENGE\t0\t{otp_prompt}\t\n");
                r.get_mut().write_all(ch.as_bytes()).await?;
                let mut line = String::new();
                r.read_line(&mut line).await?;
                if let Some(tx) = drop_tx.take() {
                    let _ = tx.send(line);
                }
            }
            // Account policy denial, provider outage and incomplete broker reply.
            for reply in ["DENY\tACCOUNT\n", "DENY\tSERVICE\n", "OK"] {
                let (s, _) = pam_listener.accept().await?;
                let mut r = BufReader::new(s);
                for _ in 0..5 {
                    r.read_line(&mut String::new()).await?;
                }
                r.get_mut().write_all(reply.as_bytes()).await?;
            }
            // Connection 1: wrong OTP -> DENY, then 3-round Duo + 1-click pairing -> OK
            for attempt in 0..2 {
                let (s, _) = pam_listener.accept().await?;
                let mut r = BufReader::new(s);
                for _ in 0..5 {
                    let mut l = String::new();
                    r.read_line(&mut l).await?;
                }
                if attempt == 0 {
                    let ch = format!("CHALLENGE\t0\t{otp_prompt}\t\n");
                    r.get_mut().write_all(ch.as_bytes()).await?;
                    let mut ans = String::new();
                    r.read_line(&mut ans).await?;
                    r.get_mut().write_all(b"DENY\n").await?;
                } else {
                    let ch1 = format!("CHALLENGE\t1\t{duo_menu}\t{duo_banner}\n");
                    r.get_mut().write_all(ch1.as_bytes()).await?;
                    let mut ans1 = String::new();
                    r.read_line(&mut ans1).await?;
                    assert_eq!(ans1, "RESPOND\t32\n");

                    let ch2 = format!("CHALLENGE\t0\t{otp_prompt}\t\n");
                    r.get_mut().write_all(ch2.as_bytes()).await?;
                    let mut ans2 = String::new();
                    r.read_line(&mut ans2).await?;
                    assert_eq!(ans2, "RESPOND\t373738383939\n");
                    r.get_mut().write_all(b"OK\n").await?;
                }
            }
            Ok::<_, anyhow::Error>(())
        });

        let (audit, audit_buf) = AuditLogger::memory(Some("cad01"));
        let cert_index = Arc::new(RwLock::new(CertIndex::new()));
        let gw = NodeGateway {
            accounts: AccountDirectory::with_shared_auth(Some(acct_file), None)?,
            admin_groups: Arc::new(BTreeSet::new()),
            password_auth: PasswordAuthMode::Pam,
            pam_check_devices: true,
            pam_service: "xbridge".into(),
            pam_socket: Some(pam_sock),
            passwd_file: None,
            limiter: AuthLimiter::default(),
            cert_cache: AuthorizedCertCache::default(),
            cert_index: cert_index.clone(),
            pairing_store: Arc::new(NodePairingStore::open(&root)?),
            shared_authorized_root: None,
            activate_socket: None,
            activate_cmd: None,
            activating: Arc::new(Mutex::new(BTreeMap::new())),
            node_name: "cad01".into(),
            advertise_endpoint: String::new(),
            cluster_dir: None,
            peers: Arc::new(BTreeMap::new()),
            peer_ca: None,
            peer_identity: None,
            server_cert_der: vec![0x30; 64],
            server_fingerprint: "sha256:test".into(),
            tls_port: 14500,
            dlp_policy: DlpPolicy::default(),
            audit,
        };

        // Connection 0: abrupt client disconnect mid-challenge cancels PAM immediately.
        {
            let (c_s, s_s) = UnixStream::pair()?;
            let gw0 = gw.clone();
            let t0 = tokio::spawn(async move {
                gw0.serve_client(Wire::new(s_s), "10.0.0.50".parse().unwrap(), None)
                    .await
            });
            let mut c0 = Wire::new(c_s);
            c0.hello().await?;
            let reply = c0
                .request(Control::Authenticate(LoginRequest {
                    user: "alice".into(),
                    password: "pw".into(),
                    pair: None,
                }))
                .await?;
            assert!(matches!(reply, Control::AuthChallenge { .. }));
            drop(c0);
            t0.await??;
            assert_eq!(
                timeout(Duration::from_secs(2), drop_cancel_rx).await??,
                "CANCEL\n"
            );
        }

        // Connection 1: wrong OTP -> Denied(Unauthorized), then 3-round Duo + pairing -> Identity!
        let (c_s, s_s) = UnixStream::pair()?;
        let gw1 = gw.clone();
        let t1 = tokio::spawn(async move {
            gw1.serve_client(Wire::new(s_s), "10.0.0.51".parse().unwrap(), None)
                .await
        });
        let mut client = Wire::new(c_s);
        client.hello().await?;

        // Same public result for all failure stages. A failed pairing must
        // never persist a device or leave this connection authenticated.
        let denied_device = generate_client_identity("denied", 30)?;
        for _ in 0..3 {
            let denied = client
                .request(Control::Authenticate(LoginRequest {
                    user: "alice".into(),
                    password: "test-password".into(),
                    pair: Some(DevicePair {
                        label: "denied".into(),
                        cert_der: denied_device.cert_der.clone(),
                    }),
                }))
                .await
                .unwrap_err();
            assert_eq!(as_denial(&denied), Some(Denial::Unauthorized));
            assert!(
                cert_index
                    .read()
                    .unwrap()
                    .lookup(&denied_device.cert_der)
                    .is_none()
            );
        }
        assert!(matches!(
            client.request(Control::WhoAmI).await?,
            Control::Identity(AuthState {
                authenticated: false,
                ..
            })
        ));

        let Control::AuthChallenge { token: bad_tok, .. } = client
            .request(Control::Authenticate(LoginRequest {
                user: "alice".into(),
                password: "pw".into(),
                pair: None,
            }))
            .await?
        else {
            bail!("expected challenge");
        };
        let wrong_err = client
            .request(Control::AuthRespond {
                token: bad_tok,
                response: "000000".into(),
            })
            .await
            .unwrap_err();
        assert_eq!(as_denial(&wrong_err), Some(Denial::Unauthorized));

        let dev = generate_client_identity("win11-2fa-pc", 30)?;
        let Control::AuthChallenge {
            token: r1_tok,
            prompt: r1_prompt,
            echo: r1_echo,
            info: r1_info,
        } = client
            .request(Control::Authenticate(LoginRequest {
                user: "alice".into(),
                password: "pw".into(),
                pair: Some(DevicePair {
                    label: "win11-2fa-pc".into(),
                    cert_der: dev.cert_der.clone(),
                }),
            }))
            .await?
        else {
            bail!("expected Duo round 1");
        };
        assert_eq!(r1_prompt, "Choose (1-2): ");
        assert!(r1_echo);
        assert!(r1_info.contains("Duo MFA") && r1_info.contains("1. Duo Push"));

        let Control::AuthChallenge {
            token: r2_tok,
            prompt: r2_prompt,
            echo: r2_echo,
            ..
        } = client
            .request(Control::AuthRespond {
                token: r1_tok.clone(),
                response: "2".into(),
            })
            .await?
        else {
            bail!("expected Duo round 2");
        };
        assert_ne!(r1_tok, r2_tok);
        assert_eq!(r2_prompt, "Enter OTP: ");
        assert!(!r2_echo);

        let Control::Identity(ident) = client
            .request(Control::AuthRespond {
                token: r2_tok,
                response: "778899".into(),
            })
            .await?
        else {
            bail!("expected Identity");
        };
        assert!(ident.authenticated);
        assert_eq!(ident.user, "alice");
        assert_eq!(
            ident.paired_fingerprint.as_deref(),
            Some(dev.fingerprint.as_str())
        );
        assert!(cert_index.read().unwrap().lookup(&dev.cert_der).is_some());

        client.finish().await?;
        t1.await??;
        broker.await??;

        let raw = String::from_utf8(audit_buf.lock().unwrap().clone())?;
        let records: Vec<Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(records.iter().any(|r| r["event"] == "device_pair"));
        for (reason, count) in [
            ("pam_account_denied", 1),
            ("auth_backend_error", 2),
            ("pam_auth_denied", 1),
        ] {
            assert_eq!(
                records
                    .iter()
                    .filter(|r| r["event"] == "auth_login"
                        && r["outcome"] == "denied"
                        && r["details"]["reason"] == reason)
                    .count(),
                count
            );
        }
        assert!(!raw.contains("test-password"));
        assert!(records.iter().any(|r| r["event"] == "auth_login"
            && r["outcome"] == "ok"
            && r["details"]["rounds"] == 2));

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[tokio::test]
    async fn gateway_enforces_stricter_node_dlp_over_looser_backend() -> Result<()> {
        use serde_json::Value;
        use std::os::unix::fs::PermissionsExt;
        use tokio::net::UnixListener;
        use xb_protocol::{
            control::{Channel, Id, Ticket},
            exchange::{CHUNK, Clipboard, FileMessage, TEXT_LIMIT},
        };

        let root =
            std::env::temp_dir().join(format!("xb-node-dlp-{}", getrandom::u64().unwrap_or(92)));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let alice_home = root.join("home-alice");
        fs::DirBuilder::new().mode(0o700).create(&alice_home)?;
        let my_uid = rustix::process::getuid().as_raw();
        let chan = format!("dlp_{:08x}", getrandom::u32().unwrap_or(3));
        let acct = NssAccount {
            uid: my_uid,
            gid: rustix::process::getgid().as_raw(),
            user: "alice".into(),
            home: alice_home,
            shell: PathBuf::from("/bin/bash"),
            groups: BTreeSet::new(),
            channel: chan.clone(),
        };
        let acct_file = root.join("accounts.json");
        fs::write(&acct_file, serde_json::to_vec(&vec![acct.clone()])?)?;
        fs::set_permissions(&acct_file, fs::Permissions::from_mode(0o600))?;

        // Mock looser user backend: reports (Bidirectional, DownloadOnly) on QueryPolicy,
        // and accepts Bind(Clipboard | Files).
        let listener = UnixListener::bind(ingress::address(my_uid, &chan)?)?;
        let backend_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut w = Wire::new(stream);
                    w.accept_hello().await?;
                    while let Ok(msg) = w.recv().await {
                        match msg {
                            Control::QueryPolicy => {
                                w.control(Control::Policy(DlpPolicy {
                                    clipboard: ClipboardPolicy::Bidirectional,
                                    files: FilePolicy::DownloadOnly,
                                }))
                                .await?;
                            }
                            Control::Bind(tk, ch) => {
                                w.control(Control::Bound(tk.epoch, ch)).await?;
                                if ch == Channel::Clipboard
                                    && let Ok(pkt) = w.read(TEXT_LIMIT).await
                                    && let Ok(Clipboard::Write(_)) =
                                        Clipboard::decode(pkt, tk.epoch)
                                {
                                    w.send(&Clipboard::Done.encode(tk.epoch)?).await?;
                                }
                                return Ok::<_, anyhow::Error>(());
                            }
                            _ => break,
                        }
                    }
                    Ok::<_, anyhow::Error>(())
                });
            }
        });

        let (audit, audit_buf) = AuditLogger::memory(Some("cad01"));
        let gw = NodeGateway {
            accounts: AccountDirectory::with_shared_auth(Some(acct_file), None)?,
            admin_groups: Arc::new(BTreeSet::new()),
            password_auth: PasswordAuthMode::Off,
            pam_check_devices: false,
            pam_service: "xbridge".into(),
            pam_socket: None,
            passwd_file: None,
            limiter: AuthLimiter::default(),
            cert_cache: AuthorizedCertCache::default(),
            cert_index: Arc::new(RwLock::new(CertIndex::new())),
            pairing_store: Arc::new(NodePairingStore::open(&root)?),
            shared_authorized_root: None,
            activate_socket: None,
            activate_cmd: None,
            activating: Arc::new(Mutex::new(BTreeMap::new())),
            node_name: "cad01".into(),
            advertise_endpoint: String::new(),
            cluster_dir: None,
            peers: Arc::new(BTreeMap::new()),
            peer_ca: None,
            peer_identity: None,
            server_cert_der: vec![0x30; 64],
            server_fingerprint: "sha256:test".into(),
            tls_port: 14500,
            // Node policy: c2s-only + upload-only!
            // Intersection with backend (bidirectional + download-only) => (c2s-only, off)!
            dlp_policy: DlpPolicy {
                clipboard: ClipboardPolicy::ClientToServerOnly,
                files: FilePolicy::UploadOnly,
            },
            audit,
        };

        let connect_authed = || async {
            let (c_s, s_s) = UnixStream::pair()?;
            let gw_c = gw.clone();
            let acct_c = acct.clone();
            let task = tokio::spawn(async move {
                gw_c.serve_client(
                    Wire::new(s_s),
                    "10.0.0.60".parse().unwrap(),
                    Some((TlsPeerIdentity::User(acct_c), "sha256:dev".into())),
                )
                .await
            });
            let mut cli = Wire::new(c_s);
            cli.hello().await?;
            Ok::<_, anyhow::Error>((cli, task))
        };

        // 1. QueryPolicy intersects backend (Bidirectional, DownloadOnly) with node (ClientToServerOnly, UploadOnly)
        //    -> (ClientToServerOnly, Disabled)!
        {
            let (mut cli, task) = connect_authed().await?;
            let Control::Policy(pol) = cli.request(Control::QueryPolicy).await? else {
                bail!("expected Policy");
            };
            assert_eq!(
                pol,
                DlpPolicy {
                    clipboard: ClipboardPolicy::ClientToServerOnly,
                    files: FilePolicy::Disabled,
                }
            );
            cli.finish().await?;
            task.await??;
        }

        let tk = Ticket {
            id: Id([0x55; 16]),
            epoch: 2,
            key: [0x11; 32],
        };

        // 2. Bind(Clipboard): Write succeeds (c2s allowed), Read -> Unsupported (s2c blocked by node!)
        {
            let (mut cli, task) = connect_authed().await?;
            assert_eq!(
                cli.request(Control::Bind(tk.clone(), Channel::Clipboard))
                    .await?,
                Control::Bound(2, Channel::Clipboard)
            );
            cli.send(&Clipboard::Write("allowed-c2s".into()).encode(2)?)
                .await?;
            assert_eq!(
                Clipboard::decode(cli.read(TEXT_LIMIT).await?, 2)?,
                Clipboard::Done
            );
            cli.finish().await?;
            task.await??;
        }
        {
            let (mut cli, task) = connect_authed().await?;
            assert_eq!(
                cli.request(Control::Bind(tk.clone(), Channel::Clipboard))
                    .await?,
                Control::Bound(2, Channel::Clipboard)
            );
            cli.send(&Clipboard::Read.encode(2)?).await?;
            assert_eq!(
                Clipboard::decode(cli.read(TEXT_LIMIT).await?, 2)?,
                Clipboard::Unsupported
            );
            task.await??;
        }

        // 3. Bind(Files): List blocked at gateway by node upload-only policy -> Rejected!
        {
            let (mut cli, task) = connect_authed().await?;
            assert_eq!(
                cli.request(Control::Bind(tk.clone(), Channel::Files))
                    .await?,
                Control::Bound(2, Channel::Files)
            );
            cli.send(&FileMessage::List.encode(2)?).await?;
            assert_eq!(
                FileMessage::decode(cli.read(CHUNK).await?, 2)?,
                FileMessage::Rejected
            );
            task.await??;
        }

        backend_task.abort();
        let raw = String::from_utf8(audit_buf.lock().unwrap().clone())?;
        let events: Vec<Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["event"], "dlp_blocked");
        assert_eq!(events[0]["details"]["channel"], "clipboard");
        assert_eq!(events[0]["details"]["operation"], "read");
        assert_eq!(events[1]["event"], "dlp_blocked");
        assert_eq!(events[1]["details"]["channel"], "files");
        assert_eq!(events[1]["details"]["operation"], "list");

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
