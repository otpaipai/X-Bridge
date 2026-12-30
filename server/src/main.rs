//! Per-user Linux service and fixed OpenSSH subsystem.
#![forbid(unsafe_code)]
mod activator;
mod audit;
mod authn;
mod cli;
mod clipboard;
mod cluster;
mod display;
mod dlp;
mod files;
mod ingress;
mod live;
mod node;
mod provision;
mod proxy;
mod sessions;
mod trace;

use activator::{local_wire, private_dir, resolve_local_socket, uid};
use anyhow::{Context, Result, bail, ensure};
use audit::AuditLogger;
use authn::{
    AuthFailure, AuthLimiter, AuthorizedCertCache, CertIndex, MFA_CONVERSATION_TTL, PamStep,
    PasswordAuthMode, PendingMfa, SecretAuthStart, authorized_dir_for_home, current_os_account,
    default_user_config_dir, ensure_auto_tls, generate_challenge_token, list_paired_device_entries,
    list_paired_devices, log_auth_attempt, revoke_paired_device, save_device, set_passwd_entry,
    start_secret_auth,
};
use clap::Parser;
use cli::{
    Action, DeviceAction, DevicesOptions, LocalCreate, LocalKill, LocalList, Options,
    PasswdOptions, Profile, Serve,
};
use cluster::{
    NodePublisher, cluster_nodes_dir, default_node_name, read_user_cluster_sessions_async,
};
use display::{DesktopSession, Launch, NumaPolicy, RealUser};
use dlp::DlpAuditContext;
use serde_json::json;
use sessions::Registry;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Write},
    net::IpAddr,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use tokio::{
    net::{TcpListener, UnixListener, UnixStream},
    sync::Semaphore,
};
use trace::Trace;
use xb_protocol::control::{
    AuthState, Channel, ClipboardPolicy, ClusterInfo, Control, Denial, DesktopProfile, DlpPolicy,
    FEAT_MFA_DLP, FilePolicy, LaunchCatalog, MAX_CLUSTER_SESSIONS, ShadowAccess, TlsBootstrap,
    sanitize_challenge_text,
};
use xb_protocol::{
    MAX_PIXELS, Size,
    control::{CanvasLimits, FEAT_DESKTOP_INFO, session_capacity},
};
use xb_transport::{
    DynamicTlsGate, TlsGate, Wire,
    cert::{fingerprint_sha256, parse_pem_cert},
};

#[derive(Clone)]
struct ConnContext {
    authenticated: bool,
    paired_fp: Option<String>,
    peer_ip: Option<IpAddr>,
    from_ingress: bool,
}

fn configure_size(launch: &mut Launch, size: Size) -> std::result::Result<(), Denial> {
    launch.capacity = CanvasLimits {
        initial: launch.size,
        capacity: launch.capacity,
        fixed: launch.fixed_capacity,
    }
    .for_size(size)?;
    launch.size = size;
    Ok(())
}

#[derive(Clone)]
struct TlsBootstrapInfo {
    fingerprint: String,
    cert_der: Vec<u8>,
    port: u16,
}

#[derive(Clone)]
enum NativeGate {
    Strict(TlsGate<()>),
    Dynamic(DynamicTlsGate<()>),
}

#[derive(Clone)]
struct Service {
    registry: Registry,
    trace: Option<Arc<Trace>>,
    live: Option<Launch>,
    size: Size,
    launch_limit: Arc<Semaphore>,
    render: live::RenderOptions,
    owner_user: String,
    authorized_dir: PathBuf,
    extra_authorized_dir: Option<PathBuf>,
    public_tls_cert: Option<PathBuf>,
    public_tls_port: Option<u16>,
    cert_cache: AuthorizedCertCache,
    cert_index: Arc<RwLock<CertIndex<()>>>,
    password_auth: PasswordAuthMode,
    pam_check_devices: bool,
    pam_service: String,
    pam_socket: Option<PathBuf>,
    mfa_ttl: Duration,
    passwd_file: PathBuf,
    limiter: AuthLimiter,
    tls_info: Arc<Mutex<Option<TlsBootstrapInfo>>>,
    node_name: String,
    cluster_dir: Option<PathBuf>,
    publisher: Option<Arc<NodePublisher>>,
    dlp_policy: DlpPolicy,
    audit: AuditLogger,
}

fn build_service_cert_index(
    static_allowed: &BTreeSet<Vec<u8>>,
    cert_cache: &AuthorizedCertCache,
    authorized_dir: &Path,
    extra_authorized_dir: Option<&Path>,
    my_uid: u32,
) -> BTreeMap<Vec<u8>, (String, ())> {
    let mut map = BTreeMap::new();
    for der in static_allowed {
        map.insert(der.clone(), (fingerprint_sha256(der), ()));
    }
    for dir in [Some(authorized_dir), extra_authorized_dir]
        .into_iter()
        .flatten()
    {
        for der in cert_cache.list_dir_certs(dir, Some(my_uid)) {
            map.entry(der.clone())
                .or_insert_with(|| (fingerprint_sha256(&der), ()));
        }
    }
    map
}

impl Service {
    async fn sync_cluster_snapshot(&self) {
        if let Some(pub_node) = &self.publisher {
            let items = self.registry.list_with_viewers();
            let _ = pub_node.publish_async(items).await;
        }
    }

    async fn refresh_cert_index(&self, static_allowed: Arc<BTreeSet<Vec<u8>>>) {
        let auth_dir = self.authorized_dir.clone();
        let extra = self.extra_authorized_dir.clone();
        let cache = self.cert_cache.clone();
        let my_uid = uid();
        let index = self.cert_index.clone();
        if let Ok(fresh) = tokio::task::spawn_blocking(move || {
            build_service_cert_index(&static_allowed, &cache, &auth_dir, extra.as_deref(), my_uid)
        })
        .await
        {
            index.write().unwrap().replace_all(fresh);
        }
    }

    async fn pair_with_bootstrap(
        &self,
        pair: &xb_protocol::control::DevicePair,
    ) -> Result<(String, TlsBootstrap)> {
        // SSH pairing needs a usable TLS endpoint before authorizing a device.
        let tls_snapshot = self.tls_info.lock().unwrap().clone();
        let boot = match tls_snapshot {
            Some(info) => TlsBootstrap {
                fingerprint: info.fingerprint,
                server_cert_der: info.cert_der,
                tls_port: info.port,
            },
            None => match (&self.public_tls_cert, self.public_tls_port) {
                (Some(cert_path), Some(port)) if port != 0 => {
                    let cert_path = cert_path.clone();
                    let der = tokio::task::spawn_blocking(move || {
                        let raw = fs::read(&cert_path).with_context(|| {
                            format!(
                                "reading gateway public TLS certificate {}",
                                cert_path.display()
                            )
                        })?;
                        parse_pem_cert(&raw)
                    })
                    .await??;
                    TlsBootstrap {
                        fingerprint: fingerprint_sha256(&der),
                        server_cert_der: der,
                        tls_port: port,
                    }
                }
                _ => bail!("TLS listener is not active on this server"),
            },
        };
        let fp = self.persist_pair(pair).await?;
        Ok((fp, boot))
    }

    async fn persist_pair(&self, pair: &xb_protocol::control::DevicePair) -> Result<String> {
        let auth_dir = self.authorized_dir.clone();
        let extra_dir = self.extra_authorized_dir.clone();
        let pair_owned = pair.clone();
        let fp = tokio::task::spawn_blocking(move || -> Result<String> {
            save_device(&auth_dir, extra_dir.as_deref(), &pair_owned)
        })
        .await??;
        self.cert_cache.invalidate(&self.authorized_dir);
        if let Some(extra) = &self.extra_authorized_dir {
            self.cert_cache.invalidate(extra);
        }
        self.cert_index
            .write()
            .unwrap()
            .insert(pair.cert_der.clone(), fp.clone(), ());
        Ok(fp)
    }

    fn service_profiles(&self) -> Vec<DesktopProfile> {
        if let Some(live) = &self.live {
            let mapped: Vec<DesktopProfile> = live
                .available_profiles()
                .into_iter()
                .take(xb_protocol::control::MAX_PROFILES)
                .map(|p| DesktopProfile {
                    id: p.id,
                    label: p.label,
                })
                .collect();
            if !mapped.is_empty() {
                return mapped;
            }
        }
        vec![DesktopProfile {
            id: "auto".into(),
            label: "Default Desktop (Auto)".into(),
        }]
    }

    fn local(&self, stream: UnixStream, owner: u32, from_ingress: bool, limit: &Arc<Semaphore>) {
        if stream.peer_cred().map(|cred| cred.uid()).ok() != Some(owner) {
            return;
        }
        let Ok(permit) = limit.clone().try_acquire_owned() else {
            return;
        };
        let worker = self.clone();
        let ctx = ConnContext {
            authenticated: true,
            paired_fp: None,
            peer_ip: None,
            from_ingress,
        };
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(e) = worker.handle(Wire::new(stream), ctx).await {
                eprintln!("local stream ended: {e}");
            }
        });
    }

    async fn handle(&self, mut wire: Wire, mut ctx: ConnContext) -> Result<()> {
        use Control::*;
        wire.accept_relay_hello(ctx.from_ingress).await?;
        let peer_label = ctx
            .peer_ip
            .map_or_else(|| "local".to_owned(), |ip| ip.to_string());
        let mut shadow_conn = false;
        let mut pending_mfa: Option<PendingMfa<()>> = None;
        let mut session_dlp_hint: Option<DlpPolicy> = None;
        for request_index in 0..96 {
            let message = match wire.recv().await {
                Ok(m) => m,
                Err(e)
                    if e.downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::UnexpectedEof) =>
                {
                    return Ok(());
                }
                Err(e) => return Err(e),
            };
            if request_index == 0
                && self.pam_check_devices
                && ctx.paired_fp.is_some()
                && !authn::pam::authorize_device(
                    &self.pam_service,
                    &self.owner_user,
                    ctx.peer_ip.context("missing certificate peer IP")?,
                    self.pam_socket.as_deref(),
                    &self.audit,
                )
                .await
            {
                return wire.control(Denied(Denial::Unauthorized)).await;
            }
            if !ctx.authenticated {
                match message {
                    WhoAmI => {
                        wire.control(Identity(AuthState {
                            authenticated: false,
                            user: String::new(),
                            is_admin: false,
                            paired_fingerprint: None,
                        }))
                        .await?;
                    }
                    Authenticate(req) => {
                        if let Some(mut prev) = pending_mfa.take() {
                            prev.session.cancel().await;
                        }
                        if let Err(denied) = self.limiter.check_allowed(ctx.peer_ip, &req.user) {
                            log_auth_attempt(&req.user, ctx.peer_ip, "rate_limited");
                            self.audit.emit(
                                "auth_login",
                                Some(&req.user),
                                Some(&peer_label),
                                None,
                                "rate_limited",
                                json!({"reason": "rate_limited"}),
                            );
                            wire.control(Denied(denied)).await?;
                            continue;
                        }
                        if req.user != self.owner_user {
                            self.limiter.record(ctx.peer_ip, &req.user, false);
                            log_auth_attempt(&req.user, ctx.peer_ip, "fail");
                            self.audit.emit(
                                "auth_login",
                                Some(&req.user),
                                Some(&peer_label),
                                None,
                                "denied",
                                json!({"reason": "unknown_user"}),
                            );
                            wire.control(Denied(Denial::Unauthorized)).await?;
                            continue;
                        }
                        let start = start_secret_auth(
                            self.password_auth,
                            Some(&self.passwd_file),
                            None,
                            &self.pam_service,
                            &req.user,
                            &req.password,
                            ctx.peer_ip,
                            self.pam_socket.as_deref(),
                        )
                        .await;
                        match start.unwrap_or(SecretAuthStart::Denied(AuthFailure::Backend)) {
                            SecretAuthStart::Approved { method } => {
                                self.limiter.record(ctx.peer_ip, &req.user, true);
                                log_auth_attempt(&self.owner_user, ctx.peer_ip, "ok");
                                let fp = match &req.pair {
                                    Some(pair) => {
                                        let f = match self.persist_pair(pair).await {
                                            Ok(value) => value,
                                            Err(e) => {
                                                eprintln!("device pairing unavailable: {e:#}");
                                                wire.control(Denied(Denial::Unavailable)).await?;
                                                continue;
                                            }
                                        };
                                        self.audit.emit(
                                            "device_pair",
                                            Some(&self.owner_user),
                                            Some(&peer_label),
                                            None,
                                            "ok",
                                            json!({"fingerprint": f, "label": pair.label}),
                                        );
                                        Some(f)
                                    }
                                    None => None,
                                };
                                self.audit.emit(
                                    "auth_login",
                                    Some(&self.owner_user),
                                    Some(&peer_label),
                                    None,
                                    "ok",
                                    json!({"method": method, "paired": fp.is_some()}),
                                );
                                ctx.authenticated = true;
                                ctx.paired_fp = fp.clone();
                                wire.control(Identity(AuthState {
                                    authenticated: true,
                                    user: self.owner_user.clone(),
                                    is_admin: false,
                                    paired_fingerprint: fp,
                                }))
                                .await?;
                            }
                            SecretAuthStart::Challenge {
                                prompt,
                                echo,
                                info,
                                mut session,
                            } => {
                                if !wire.negotiated().has(FEAT_MFA_DLP) {
                                    session.cancel().await;
                                    self.limiter.record(ctx.peer_ip, &req.user, false);
                                    log_auth_attempt(&req.user, ctx.peer_ip, "fail");
                                    self.audit.emit(
                                        "auth_login",
                                        Some(&req.user),
                                        Some(&peer_label),
                                        None,
                                        "denied",
                                        json!({"reason": "client_lacks_mfa"}),
                                    );
                                    wire.control(Denied(Denial::Unauthorized)).await?;
                                    continue;
                                }
                                let token = generate_challenge_token()?;
                                let (prompt, info) = sanitize_challenge_text(&prompt, &info);
                                self.audit.emit(
                                    "auth_mfa_challenge",
                                    Some(&req.user),
                                    Some(&peer_label),
                                    None,
                                    "challenge",
                                    json!({"round": 1, "echo": echo}),
                                );
                                pending_mfa = Some(PendingMfa {
                                    token: token.clone(),
                                    user: req.user,
                                    account: (),
                                    pair: req.pair,
                                    started_at: std::time::Instant::now(),
                                    round: 1,
                                    session,
                                });
                                wire.control(AuthChallenge {
                                    token,
                                    prompt,
                                    echo,
                                    info,
                                })
                                .await?;
                            }
                            SecretAuthStart::Denied(failure) => {
                                self.limiter.record(ctx.peer_ip, &req.user, false);
                                log_auth_attempt(&req.user, ctx.peer_ip, "fail");
                                self.audit.emit(
                                    "auth_login",
                                    Some(&req.user),
                                    Some(&peer_label),
                                    None,
                                    "denied",
                                    json!({"reason": failure.reason()}),
                                );
                                wire.control(Denied(Denial::Unauthorized)).await?;
                            }
                        }
                    }
                    AuthRespond { token, response } => {
                        let Some(mut mfa) = pending_mfa.take() else {
                            self.audit.emit(
                                "auth_login",
                                None,
                                Some(&peer_label),
                                None,
                                "denied",
                                json!({"reason": "no_pending_mfa"}),
                            );
                            wire.control(Denied(Denial::Unauthorized)).await?;
                            continue;
                        };
                        if !mfa.matches_token(&token) {
                            mfa.session.cancel().await;
                            self.limiter.record(ctx.peer_ip, &mfa.user, false);
                            log_auth_attempt(&mfa.user, ctx.peer_ip, "fail");
                            self.audit.emit(
                                "auth_login",
                                Some(&mfa.user),
                                Some(&peer_label),
                                None,
                                "denied",
                                json!({"reason": "token_mismatch"}),
                            );
                            wire.control(Denied(Denial::Unauthorized)).await?;
                            continue;
                        }
                        if mfa.is_expired_after(self.mfa_ttl) {
                            mfa.session.cancel().await;
                            self.limiter.record(ctx.peer_ip, &mfa.user, false);
                            log_auth_attempt(&mfa.user, ctx.peer_ip, "fail");
                            self.audit.emit(
                                "auth_login",
                                Some(&mfa.user),
                                Some(&peer_label),
                                None,
                                "denied",
                                json!({"reason": "mfa_expired"}),
                            );
                            wire.control(Denied(Denial::Unauthorized)).await?;
                            continue;
                        }
                        if let Err(denied) = self.limiter.check_allowed(ctx.peer_ip, &mfa.user) {
                            mfa.session.cancel().await;
                            log_auth_attempt(&mfa.user, ctx.peer_ip, "rate_limited");
                            self.audit.emit(
                                "auth_login",
                                Some(&mfa.user),
                                Some(&peer_label),
                                None,
                                "rate_limited",
                                json!({"reason": "rate_limited"}),
                            );
                            wire.control(Denied(denied)).await?;
                            continue;
                        }
                        match mfa
                            .session
                            .respond(&response)
                            .await
                            .unwrap_or(PamStep::Denied(AuthFailure::Backend))
                        {
                            PamStep::Challenge { prompt, echo, info }
                                if !mfa.is_expired_after(self.mfa_ttl) =>
                            {
                                let next_token = generate_challenge_token()?;
                                let (prompt, info) = sanitize_challenge_text(&prompt, &info);
                                mfa.round += 1;
                                mfa.token = next_token.clone();
                                self.audit.emit(
                                    "auth_mfa_challenge",
                                    Some(&mfa.user),
                                    Some(&peer_label),
                                    None,
                                    "challenge",
                                    json!({"round": mfa.round, "echo": echo}),
                                );
                                pending_mfa = Some(mfa);
                                wire.control(AuthChallenge {
                                    token: next_token,
                                    prompt,
                                    echo,
                                    info,
                                })
                                .await?;
                            }
                            PamStep::Challenge { .. } => {
                                mfa.session.cancel().await;
                                self.limiter.record(ctx.peer_ip, &mfa.user, false);
                                log_auth_attempt(&mfa.user, ctx.peer_ip, "fail");
                                self.audit.emit(
                                    "auth_login",
                                    Some(&mfa.user),
                                    Some(&peer_label),
                                    None,
                                    "denied",
                                    json!({"reason": "mfa_expired"}),
                                );
                                wire.control(Denied(Denial::Unauthorized)).await?;
                            }
                            PamStep::Approved => {
                                self.limiter.record(ctx.peer_ip, &mfa.user, true);
                                log_auth_attempt(&self.owner_user, ctx.peer_ip, "ok");
                                let fp = match &mfa.pair {
                                    Some(pair) => {
                                        let f = match self.persist_pair(pair).await {
                                            Ok(value) => value,
                                            Err(e) => {
                                                eprintln!("device pairing unavailable: {e:#}");
                                                wire.control(Denied(Denial::Unavailable)).await?;
                                                continue;
                                            }
                                        };
                                        self.audit.emit(
                                            "device_pair",
                                            Some(&self.owner_user),
                                            Some(&peer_label),
                                            None,
                                            "ok",
                                            json!({"fingerprint": f, "label": pair.label}),
                                        );
                                        Some(f)
                                    }
                                    None => None,
                                };
                                self.audit.emit(
                                    "auth_login",
                                    Some(&self.owner_user),
                                    Some(&peer_label),
                                    None,
                                    "ok",
                                    json!({
                                        "method": "pam_mfa",
                                        "rounds": mfa.round,
                                        "paired": fp.is_some(),
                                    }),
                                );
                                ctx.authenticated = true;
                                ctx.paired_fp = fp.clone();
                                wire.control(Identity(AuthState {
                                    authenticated: true,
                                    user: self.owner_user.clone(),
                                    is_admin: false,
                                    paired_fingerprint: fp,
                                }))
                                .await?;
                            }
                            PamStep::Denied(failure) => {
                                self.limiter.record(ctx.peer_ip, &mfa.user, false);
                                log_auth_attempt(&mfa.user, ctx.peer_ip, "fail");
                                self.audit.emit(
                                    "auth_login",
                                    Some(&mfa.user),
                                    Some(&peer_label),
                                    None,
                                    "denied",
                                    json!({"method": "pam_mfa", "rounds": mfa.round, "reason": failure.reason()}),
                                );
                                wire.control(Denied(Denial::Unauthorized)).await?;
                            }
                        }
                    }
                    _ => {
                        wire.control(Denied(Denial::Unauthorized)).await?;
                    }
                }
                continue;
            }

            let result = match message {
                WhoAmI => Ok(Identity(AuthState {
                    authenticated: true,
                    user: self.owner_user.clone(),
                    is_admin: false,
                    paired_fingerprint: ctx.paired_fp.clone(),
                })),
                QueryPolicy => {
                    let pol = if ctx.from_ingress && shadow_conn {
                        DlpPolicy {
                            clipboard: ClipboardPolicy::Disabled,
                            files: FilePolicy::Disabled,
                        }
                    } else {
                        self.dlp_policy
                            .stricter(session_dlp_hint.unwrap_or_default())
                    };
                    Ok(Policy(pol))
                }
                PairDevice(_) if ctx.from_ingress && shadow_conn => Err(Denial::Forbidden),
                PairDevice(pair) => {
                    let (fp, boot) = match self.pair_with_bootstrap(&pair).await {
                        Ok(value) => value,
                        Err(e) => {
                            eprintln!("device pairing unavailable: {e:#}");
                            wire.control(Denied(Denial::Unavailable)).await?;
                            continue;
                        }
                    };
                    self.audit.emit(
                        "device_pair",
                        Some(&self.owner_user),
                        Some(&peer_label),
                        None,
                        "ok",
                        json!({"fingerprint": fp, "label": pair.label}),
                    );
                    ctx.paired_fp = Some(fp);
                    Ok(Paired(boot))
                }
                ListDevices => {
                    let primary = self.authorized_dir.clone();
                    let extra = self.extra_authorized_dir.clone();
                    let items = tokio::task::spawn_blocking(move || {
                        list_paired_device_entries(&primary, extra.as_deref())
                    })
                    .await??;
                    Ok(Devices(items))
                }
                RevokeDevice(_) if ctx.from_ingress && shadow_conn => Err(Denial::Forbidden),
                RevokeDevice(target) => {
                    let primary = self.authorized_dir.clone();
                    let extra = self.extra_authorized_dir.clone();
                    let target_fs = target.clone();
                    let removed =
                        tokio::task::spawn_blocking(move || -> Result<BTreeSet<String>> {
                            let mut out = revoke_paired_device(&primary, &target_fs)?;
                            if let Some(ex) = &extra {
                                out.extend(revoke_paired_device(ex, &target_fs)?);
                            }
                            Ok(out)
                        })
                        .await??;
                    self.cert_cache.invalidate(&self.authorized_dir);
                    if let Some(extra) = &self.extra_authorized_dir {
                        self.cert_cache.invalidate(extra);
                    }
                    {
                        let mut idx = self.cert_index.write().unwrap();
                        idx.remove_by_fingerprint(&target);
                        idx.remove_fingerprints(&removed);
                    }
                    match removed.into_iter().next() {
                        Some(fp) => {
                            self.audit.emit(
                                "device_revoke",
                                Some(&self.owner_user),
                                Some(&peer_label),
                                None,
                                "ok",
                                json!({"fingerprint": fp, "target": target}),
                            );
                            Ok(DeviceRevoked(fp))
                        }
                        None => {
                            self.audit.emit(
                                "device_revoke",
                                Some(&self.owner_user),
                                Some(&peer_label),
                                None,
                                "not_found",
                                json!({"target": target}),
                            );
                            Err(Denial::Unavailable)
                        }
                    }
                }
                List => Ok(Sessions(self.registry.list())),
                ListCatalog => {
                    let node = if !self.node_name.is_empty()
                        && self.node_name.len() <= 64
                        && !self.node_name.chars().any(char::is_control)
                    {
                        self.node_name.clone()
                    } else {
                        "local".to_owned()
                    };
                    Ok(Catalog(LaunchCatalog {
                        profiles: self.service_profiles(),
                        nodes: vec![node],
                    }))
                }
                ListCluster { all_users } => {
                    if all_users {
                        Err(Denial::Forbidden)
                    } else {
                        let mut out = Vec::new();
                        for (info, viewers) in self.registry.list_with_viewers() {
                            out.push(ClusterInfo {
                                info,
                                owner: self.owner_user.clone(),
                                node: self.node_name.clone(),
                                endpoint: String::new(),
                                viewers,
                            });
                        }
                        if let Some(cdir) = &self.cluster_dir {
                            let ex = self.publisher.as_ref().map(|p| p.instance_id.clone());
                            for remote in
                                read_user_cluster_sessions_async(cdir.clone(), Some(uid()), ex)
                                    .await
                            {
                                if remote.owner == self.owner_user
                                    && out.len() < MAX_CLUSTER_SESSIONS
                                {
                                    out.push(remote);
                                }
                            }
                        }
                        Ok(ClusterSessions(out))
                    }
                }
                RouteNode { node, target_user } => {
                    let same_user = target_user.as_deref().is_none_or(|u| u == self.owner_user);
                    let same_node = node.is_empty() || node == self.node_name;
                    if same_user && same_node {
                        Ok(Routed)
                    } else if !same_user {
                        Err(Denial::Forbidden)
                    } else {
                        Err(Denial::Unavailable)
                    }
                }
                CreateDesktop {
                    name,
                    size,
                    profile,
                } => {
                    if let Some(sz) = size
                        && self.live.is_none()
                        && sz != self.size
                    {
                        Err(Denial::Geometry)
                    } else {
                        let target_size = size.unwrap_or(self.size);
                        let mut config = self.live.clone();
                        let cap_res = match &mut config {
                            Some(c) => configure_size(c, target_size),
                            None => xb_protocol::control::desktop_size(target_size)
                                .map(|_| ())
                                .map_err(|_| Denial::Geometry),
                        };
                        match cap_res {
                            Err(denied) => Err(denied),
                            Ok(()) => {
                                let profile_audit = profile.clone();
                                let pool = self.registry.clone();
                                let res = match self.launch_limit.clone().try_acquire_owned() {
                                    Ok(ticket) => {
                                        tokio::task::spawn_blocking(move || {
                                            let _ticket = ticket;
                                            pool.create_with_profile(
                                                name,
                                                target_size,
                                                config.as_ref(),
                                                profile.as_deref(),
                                            )
                                            .map(Details)
                                        })
                                        .await?
                                    }
                                    Err(_) => Err(Denial::Capacity),
                                };
                                if let Ok(Details(ref info)) = res {
                                    session_dlp_hint = self.registry.session_dlp(info.id);
                                    self.audit.emit(
                                        "session_create",
                                        Some(&self.owner_user),
                                        Some(&peer_label),
                                        Some(&info.id.to_string()),
                                        "ok",
                                        json!({
                                            "name": info.name,
                                            "width": info.size.w,
                                            "height": info.size.h,
                                            "profile": profile_audit,
                                        }),
                                    );
                                    self.sync_cluster_snapshot().await;
                                }
                                res
                            }
                        }
                    }
                }
                CreateSized(_, _) if self.live.is_none() => Err(Denial::Geometry),
                Create(_) | CreateSized(_, _) => {
                    let (name, size) = match message {
                        Create(name) => (name, self.size),
                        CreateSized(name, size) => (name, size),
                        _ => unreachable!(),
                    };
                    let mut config = self.live.clone();
                    let cap_res = match &mut config {
                        Some(c) => configure_size(c, size),
                        None => Ok(()),
                    };
                    match cap_res {
                        Err(denied) => Err(denied),
                        Ok(()) => {
                            let pool = self.registry.clone();
                            let res = match self.launch_limit.clone().try_acquire_owned() {
                                Ok(ticket) => {
                                    tokio::task::spawn_blocking(move || {
                                        let _ticket = ticket;
                                        pool.create(name, size, config.as_ref()).map(Details)
                                    })
                                    .await?
                                }
                                Err(_) => Err(Denial::Capacity),
                            };
                            if let Ok(Details(ref info)) = res {
                                session_dlp_hint = self.registry.session_dlp(info.id);
                                self.audit.emit(
                                    "session_create",
                                    Some(&self.owner_user),
                                    Some(&peer_label),
                                    Some(&info.id.to_string()),
                                    "ok",
                                    json!({
                                        "name": info.name,
                                        "width": info.size.w,
                                        "height": info.size.h,
                                    }),
                                );
                                self.sync_cluster_snapshot().await;
                            }
                            res
                        }
                    }
                }
                QueryDesktop(_) if !wire.negotiated().has(FEAT_DESKTOP_INFO) => {
                    Err(Denial::Protocol)
                }
                QueryDesktop(_) if shadow_conn => Err(Denial::Forbidden),
                QueryDesktop(None) => self
                    .live
                    .as_ref()
                    .map(|cfg| {
                        Canvas(CanvasLimits {
                            initial: self.size,
                            capacity: cfg.capacity,
                            fixed: cfg.fixed_capacity,
                        })
                    })
                    .ok_or(Denial::Unavailable),
                QueryDesktop(Some(id)) => self
                    .registry
                    .desktop_info(id, &self.node_name)
                    .map(DesktopDetails),
                Get(id) => {
                    let res = self.registry.get(id).map(Details);
                    if res.is_ok() {
                        session_dlp_hint = self.registry.session_dlp(id);
                    }
                    res
                }
                Bind(ticket, channel) if self.live.is_some() => {
                    match self.registry.bind(&ticket, channel) {
                        Err(reason) => Err(reason),
                        Ok(binding) => {
                            let Some(display) = binding.display.upgrade() else {
                                wire.control(Denied(Denial::Unavailable)).await?;
                                return Ok(());
                            };
                            let effective_dlp = self.dlp_policy.stricter(binding.dlp_policy);
                            let dlp_ctx = DlpAuditContext {
                                audit: self.audit.clone(),
                                user: Some(self.owner_user.clone()),
                                peer: Some(peer_label.clone()),
                                session: Some(binding.session_id.to_string()),
                            };
                            let epoch = ticket.epoch;
                            let mut cancelled = binding.active.clone();
                            wire.control(Bound(epoch, channel)).await?;
                            match channel {
                                Channel::Files => {
                                    let folders = display.lock().unwrap().folders.clone();
                                    drop(display);
                                    let mut stream = xb_transport::transfer::Stream {
                                        wire: &mut wire,
                                        epoch,
                                    };
                                    let result = tokio::select! {
                                        biased;
                                        _=cancelled.changed()=>return Ok(()),
                                        result=files::serve_with_policy(&mut stream,folders,&binding.active,effective_dlp,&dlp_ctx)=>result,
                                    };
                                    if result.is_err() {
                                        let _ = stream
                                            .send(xb_protocol::exchange::FileMessage::Rejected)
                                            .await;
                                    }
                                    return result;
                                }
                                Channel::Clipboard => {
                                    let clipboard = display.lock().unwrap().clipboard.clone();
                                    drop(display);
                                    let res = tokio::select! {
                                        biased;
                                        _ = cancelled.changed() => Ok(()),
                                        result = clipboard.serve_with_policy(
                                            &mut wire,
                                            epoch,
                                            binding.active.clone(),
                                            effective_dlp,
                                            &dlp_ctx,
                                        ) => result,
                                    };
                                    if res.is_ok() {
                                        let _ = wire.finish().await;
                                    }
                                    return res;
                                }
                            }
                        }
                    }
                }
                Terminate(id, expected) => {
                    let pool = self.registry.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        pool.terminate(id, expected).map(|()| Terminated(id))
                    })
                    .await?;
                    if res.is_ok() {
                        self.audit.emit(
                            "session_terminate",
                            Some(&self.owner_user),
                            Some(&peer_label),
                            Some(&id.to_string()),
                            "ok",
                            json!({"expected_epoch": expected}),
                        );
                        self.sync_cluster_snapshot().await;
                    }
                    res
                }
                Attach(id) => match self.registry.attach(id) {
                    Err(denied) => Err(denied),
                    Ok(lease) => {
                        session_dlp_hint = self.registry.session_dlp(id);
                        self.audit.emit(
                            "session_attach",
                            Some(&self.owner_user),
                            Some(&peer_label),
                            Some(&id.to_string()),
                            "ok",
                            json!({"epoch": lease.info.epoch}),
                        );
                        self.sync_cluster_snapshot().await;
                        wire.control(Attached(lease.info.clone())).await?;
                        let outcome = match &self.trace {
                            Some(trace) => live::LiveOutcome::Detached(
                                trace.serve(&mut wire, lease.info.epoch).await?,
                            ),
                            None => live::serve(&mut wire, &lease, &self.render).await?,
                        };
                        drop(lease);
                        match outcome {
                            live::LiveOutcome::Detached(stamp) => {
                                self.sync_cluster_snapshot().await;
                                Ok(Detached(stamp))
                            }
                            live::LiveOutcome::Evicted => {
                                self.sync_cluster_snapshot().await;
                                let _ = wire.finish().await;
                                return Ok(());
                            }
                            live::LiveOutcome::Completed(stamp) => {
                                self.registry.reap();
                                self.sync_cluster_snapshot().await;
                                if drain_after_complete(&mut wire, stamp).await {
                                    continue;
                                }
                                let _ = wire.finish().await;
                                return Ok(());
                            }
                        }
                    }
                },
                AttachShadow {
                    id,
                    access,
                    assistant,
                } => {
                    shadow_conn = true;
                    let is_admin = ctx.from_ingress && assistant.contains(proxy::ADMIN_BADGE);
                    let label = if ctx.from_ingress && !assistant.trim().is_empty() {
                        assistant
                    } else {
                        format!("{} (协同)", self.owner_user)
                    };
                    match self
                        .registry
                        .attach_shadow(id, access, label.clone(), is_admin)
                    {
                        Err(denied) => Err(denied),
                        Ok(lease) => {
                            let mode_str = match access {
                                ShadowAccess::ViewOnly => "view-only",
                                ShadowAccess::SharedInput => "shared-input",
                            };
                            self.audit.emit(
                                "shadow_attach",
                                Some(&self.owner_user),
                                Some(&peer_label),
                                Some(&id.to_string()),
                                "ok",
                                json!({
                                    "access": mode_str,
                                    "assistant": label,
                                    "is_admin": is_admin,
                                }),
                            );
                            self.sync_cluster_snapshot().await;
                            wire.control(Attached(lease.info.clone())).await?;
                            let outcome = live::serve(&mut wire, &lease, &self.render).await?;
                            drop(lease);
                            match outcome {
                                live::LiveOutcome::Detached(stamp) => {
                                    self.sync_cluster_snapshot().await;
                                    if ctx.from_ingress {
                                        let _ = wire.control(Detached(stamp)).await;
                                        let _ = wire.finish().await;
                                        return Ok(());
                                    }
                                    Ok(Detached(stamp))
                                }
                                live::LiveOutcome::Evicted => {
                                    self.sync_cluster_snapshot().await;
                                    let _ = wire.finish().await;
                                    return Ok(());
                                }
                                live::LiveOutcome::Completed(stamp) => {
                                    self.registry.reap();
                                    self.sync_cluster_snapshot().await;
                                    if ctx.from_ingress {
                                        let _ = wire.finish().await;
                                        return Ok(());
                                    }
                                    if drain_after_complete(&mut wire, stamp).await {
                                        continue;
                                    }
                                    let _ = wire.finish().await;
                                    return Ok(());
                                }
                            }
                        }
                    }
                }
                _ => Err(Denial::Protocol),
            };
            wire.control(result.unwrap_or_else(Denied)).await?;
        }
        bail!("too many requests on one connection")
    }
}

async fn drain_after_complete(wire: &mut Wire, stamp: xb_protocol::Stamp) -> bool {
    let drain_until = tokio::time::Instant::now() + Duration::from_millis(500);
    while let Ok(Ok(pkt)) =
        tokio::time::timeout_at(drain_until, wire.read(xb_protocol::MAX_BODY)).await
    {
        if let Ok(Control::Detach(_)) = Control::decode(&pkt) {
            let _ = wire.control(Control::Detached(stamp)).await;
            return true;
        }
    }
    false
}

fn resolve_dynamic_server_tls(
    cert: Option<&Path>,
    key: Option<&Path>,
    auto_tls: bool,
    tls_dir: &Path,
    tls_host: &[String],
) -> Result<(PathBuf, PathBuf, String, Vec<u8>)> {
    match (cert, key) {
        (Some(c), Some(k)) => {
            let der = parse_pem_cert(&fs::read(c)?)?;
            let fp = fingerprint_sha256(&der);
            Ok((c.to_path_buf(), k.to_path_buf(), fp, der))
        }
        (None, None) if auto_tls => {
            let bundle = ensure_auto_tls(tls_dir, tls_host)?;
            Ok((
                bundle.cert_path,
                bundle.key_path,
                bundle.fingerprint,
                bundle.cert_der,
            ))
        }
        _ => bail!("supply --auto-tls or both --cert and --key with --listen"),
    }
}

async fn gateway(path: &Path) -> Result<()> {
    private_dir(path)?;
    let socket = UnixStream::connect(path).await?;
    ensure!(socket.peer_cred()?.uid() == uid(), "wrong service owner");
    // Stdin can remain open while the remote service exits. A plain OS
    // reader thread may be abandoned on shutdown, unlike a Tokio blocking task.
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    std::thread::spawn(move || {
        use std::io::Read;
        let mut input = std::io::stdin().lock();
        loop {
            let mut buf = vec![0u8; 64 * 1024];
            match input.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => buf.truncate(n),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    let _ = tx.blocking_send(Err(e));
                    break;
                }
            }
            if tx.blocking_send(Ok(buf)).is_err() {
                break;
            }
        }
    });
    proxy::stdio(socket, rx, tokio::io::stdout()).await?;
    Ok(())
}

struct OwnedSocket(PathBuf, u64);
impl Drop for OwnedSocket {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.0).is_ok_and(|m| m.ino() == self.1) {
            let _ = fs::remove_file(&self.0);
        }
    }
}

// Only permanent setup errors suppress systemd retries. A runtime failure
// after a successful start should retain Restart=on-failure semantics.
#[derive(Debug)]
struct InvalidSetup;
impl std::fmt::Display for InvalidSetup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("service configuration")
    }
}

async fn serve(mut args: Serve) -> Result<()> {
    let _backend_lock = if args.managed {
        Some(
            activator::managed_lock(Path::new(&format!("/var/tmp/xbridge-{}", uid())))
                .context(InvalidSetup)?,
        )
    } else {
        None
    };
    if args.profile == Profile::Eda {
        args.split = true;
        args.merge_moves = true;
        args.layers = true;
        args.pixmaps = true;
        args.raster = true;
        args.masks = true;
        args.delta = true;
        args.scroll = true;
        args.xeda = true;
        args.image_cache = true;
        args.idle_wake = true;
        args.adaptive_window = true;
    }
    let compression = args.compression.unwrap_or(match args.profile {
        Profile::Default => live::CompressionMode::Lz4,
        Profile::Eda => live::CompressionMode::Auto,
    });
    private_dir(&args.socket)?;
    let trace = args
        .trace
        .as_deref()
        .map(Trace::open)
        .transpose()?
        .map(Arc::new);
    let size = trace.as_ref().map_or(
        Size {
            w: args.width,
            h: args.height,
        },
        |t| t.size(),
    );
    ensure!(
        size.pixels()? <= MAX_PIXELS && size.w >= 320 && size.h >= 240,
        "unsupported geometry"
    );
    let os_acct = current_os_account().ok();
    let owner_user = args
        .owner_user
        .clone()
        .or_else(|| os_acct.as_ref().map(|a| a.user.clone()))
        .unwrap_or_else(|| format!("uid-{}", uid()));
    let owner_home = resolve_owner_home(
        args.owner_home
            .clone()
            .or_else(|| os_acct.as_ref().map(|a| a.home.clone())),
        std::env::var_os("HOME").map(PathBuf::from),
        args.xvfb.is_some(),
        &args.socket,
    )?;
    let real_home_user = if args.real_home {
        let shell = os_acct
            .as_ref()
            .map(|a| a.shell.clone())
            .unwrap_or_else(|| PathBuf::from("/bin/bash"));
        let lang = std::env::var("LANG")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| display::fallback_utf8_locale().to_owned());
        Some(RealUser {
            user: owner_user.clone(),
            home: owner_home.clone(),
            shell,
            lang,
        })
    } else {
        None
    };
    let dlp_policy = DlpPolicy {
        clipboard: args.clipboard_policy,
        files: args.file_policy,
    };
    let node_name = args.node_name.clone().unwrap_or_else(default_node_name);
    let audit = AuditLogger::open(&args.audit_log, Some(node_name.clone()))?;
    let live = if let Some(server) = args.xvfb {
        if args.pinyin {
            ensure!(
                Path::new("/usr/bin/fcitx5").is_file()
                    && Path::new("/usr/share/fcitx5/inputmethod/pinyin.conf").is_file(),
                "--pinyin requires fcitx5 and fcitx5-pinyin"
            );
        }
        let profiles = args.profiles.context("profile root")?;
        private_dir(&profiles.join("session"))?;
        let capacity = match args.max_size {
            Some(cap) => cap,
            None => session_capacity(Size { w: 4096, h: 2160 }, size)
                .map_err(|_| anyhow::anyhow!("unsupported geometry"))?,
        };
        ensure!(
            capacity.w >= size.w && capacity.h >= size.h && capacity.pixels()? <= MAX_PIXELS,
            "desktop exceeds --max-size"
        );
        let desktop = DesktopSession::resolve(
            args.desktop,
            args.xstartup.as_deref(),
            &profiles,
            real_home_user.as_ref().map(|u| u.home.as_path()),
        )
        .context(InvalidSetup)?;
        Some(Launch {
            server: server.canonicalize()?,
            profiles,
            real_home: real_home_user,
            size,
            capacity,
            fixed_capacity: args.max_size.is_some(),
            desktop,
            pinyin: args.pinyin,
            pixels: args.pixels,
            split: args.split || args.layers || args.pixmaps || args.raster || args.masks,
            layers: args.layers,
            pixmaps: args.pixmaps,
            raster: args.raster,
            masks: args.masks,
            audit: args.audit,
            idle_wake: args.idle_wake,
            wheel_gap_ms: args.wheel_gap_ms,
            capture_stats: args.capture_stats.is_some(),
            numa: NumaPolicy::resolve(args.numa)?,
            dlp_policy,
            composite: true,
        })
    } else {
        None
    };
    let cfg_root = if args.owner_home.is_some() {
        owner_home.join(".config/xbridge")
    } else {
        default_user_config_dir().unwrap_or_else(|_| owner_home.join(".config/xbridge"))
    };
    let authorized_dir = args
        .authorized_dir
        .clone()
        .unwrap_or_else(|| authorized_dir_for_home(&owner_home));
    let extra_authorized_dir = args.extra_authorized_dir.clone();
    let passwd_file = args
        .passwd_file
        .clone()
        .unwrap_or_else(|| cfg_root.join("passwd"));
    let effective_pw_auth = args.password_auth.unwrap_or(if args.auto_tls {
        PasswordAuthMode::Passwd
    } else {
        PasswordAuthMode::Off
    });
    let cluster_dir = args.cluster_dir.clone().or_else(|| {
        if live.is_some() {
            Some(cluster_nodes_dir(&owner_home))
        } else {
            None
        }
    });
    let cert_cache = AuthorizedCertCache::default();
    let cert_index: Arc<RwLock<CertIndex<()>>> = Arc::new(RwLock::new(CertIndex::new()));
    let tls_info: Arc<Mutex<Option<TlsBootstrapInfo>>> = Arc::new(Mutex::new(None));

    let mut static_allowed_set = BTreeSet::new();
    for p in &args.allow_client {
        static_allowed_set.insert(parse_pem_cert(&fs::read(p)?)?);
    }
    let static_allowed = Arc::new(static_allowed_set);
    {
        let s_init = static_allowed.clone();
        let c_init = cert_cache.clone();
        let a_init = authorized_dir.clone();
        let e_init = extra_authorized_dir.clone();
        let my_uid = uid();
        let initial = tokio::task::spawn_blocking(move || {
            build_service_cert_index(&s_init, &c_init, &a_init, e_init.as_deref(), my_uid)
        })
        .await?;
        cert_index.write().unwrap().replace_all(initial);
    }

    let use_dynamic_tls = args.auto_tls
        || args.authorized_dir.is_some()
        || effective_pw_auth != PasswordAuthMode::Off;
    let native = if let Some(addr) = args.listen {
        // Preflight cannot reserve the port through exec. Handle a second
        // user winning that race exactly like the wrapper's setup error.
        let tcp = TcpListener::bind(addr).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::AddrInUse {
                anyhow::Error::new(e).context(format!(
                    "TLS address {addr} already in use. For personal services choose another XBRIDGE_LISTEN in ~/.config/xbridge/user.env or use XBRIDGE_NO_LISTEN=1 for SSH only"
                )).context(InvalidSetup)
            } else {
                e.into()
            }
        })?;
        let local_port = tcp.local_addr()?.port();
        if use_dynamic_tls {
            let tls_dir = args.tls_dir.clone().unwrap_or_else(|| cfg_root.join("tls"));
            let (cert_path, key_path, srv_fp, srv_der) = resolve_dynamic_server_tls(
                args.cert.as_deref(),
                args.key.as_deref(),
                args.auto_tls,
                &tls_dir,
                &args.tls_host,
            )?;
            let index_for_gate = cert_index.clone();
            let gate = DynamicTlsGate::new(
                args.ca.as_deref(),
                &cert_path,
                &key_path,
                effective_pw_auth != PasswordAuthMode::Off,
                move |der| index_for_gate.read().unwrap().lookup(der),
            )?;
            *tls_info.lock().unwrap() = Some(TlsBootstrapInfo {
                fingerprint: srv_fp,
                cert_der: srv_der,
                port: local_port,
            });
            Some((
                gate.listen(tcp, args.transport.mode())?,
                NativeGate::Dynamic(gate),
            ))
        } else {
            let cert_p = args.cert.as_deref().context("server cert")?;
            let der = parse_pem_cert(&fs::read(cert_p)?)?;
            *tls_info.lock().unwrap() = Some(TlsBootstrapInfo {
                fingerprint: fingerprint_sha256(&der),
                cert_der: der,
                port: local_port,
            });
            let gate = TlsGate::new(
                args.ca.as_deref().context("CA")?,
                cert_p,
                args.key.as_deref().context("key")?,
                args.allow_client.into_iter().map(|path| (path, ())),
            )?;
            Some((
                gate.listen(tcp, args.transport.mode())?,
                NativeGate::Strict(gate),
            ))
        }
    } else {
        None
    };

    let adv_ep = args.advertise_endpoint.clone().unwrap_or_else(|| {
        native
            .as_ref()
            .and_then(|(l, _)| l.local_addr().ok())
            .filter(|a| !a.ip().is_unspecified())
            .map(|a| a.to_string())
            .unwrap_or_default()
    });
    let publisher = match &cluster_dir {
        Some(cdir) => {
            NodePublisher::new(cdir, node_name.clone(), adv_ep, owner_user.clone(), uid())
                .ok()
                .map(Arc::new)
        }
        None => None,
    };

    let service = Service {
        registry: Registry::default(),
        trace,
        live,
        size,
        launch_limit: Arc::new(Semaphore::new(2)),
        render: live::RenderOptions::new(
            args.delta,
            args.scroll,
            args.xeda,
            args.image_cache,
            compression,
            args.adaptive_window,
            args.merge_moves,
            args.capture_stats.as_deref(),
        )?
        .with_strict_lossless(args.strict_lossless),
        owner_user,
        authorized_dir,
        extra_authorized_dir,
        public_tls_cert: args.public_tls_cert,
        public_tls_port: args.public_tls_port,
        cert_cache,
        cert_index,
        password_auth: effective_pw_auth,
        pam_check_devices: args.pam_check_devices || effective_pw_auth.checks_device_accounts(),
        pam_service: args.pam_service,
        pam_socket: None,
        mfa_ttl: MFA_CONVERSATION_TTL,
        passwd_file,
        limiter: AuthLimiter::default(),
        tls_info: tls_info.clone(),
        node_name,
        cluster_dir,
        publisher,
        dlp_policy,
        audit,
    };
    service.sync_cluster_snapshot().await;

    let routed = match args.ingress_uid {
        Some(owner) => {
            ensure!(owner != 0 && owner != u32::MAX, "invalid ingress UID");
            Some((
                UnixListener::bind(ingress::address(uid(), &args.channel)?)?,
                owner,
            ))
        }
        None => None,
    };
    let listener = UnixListener::bind(&args.socket)?;
    let _socket = OwnedSocket(
        args.socket.clone(),
        fs::symlink_metadata(&args.socket)?.ino(),
    );
    let tls_addr = if let Some((l, _)) = &native {
        cli::NativeOptions::report(l)?;
        l.local_addr()?.to_string()
    } else {
        "off".to_string()
    };
    if args.managed {
        activator::notify_ready()?;
    }
    println!("ready tls={tls_addr}");
    std::io::stdout().flush()?;
    if args.auto_tls
        && let Some(info) = tls_info.lock().unwrap().as_ref()
    {
        eprintln!("tls fingerprint={}", info.fingerprint);
    }
    let auth = Arc::new(Semaphore::new(8));
    let connections = Arc::new(Semaphore::new(32));
    if service.live.is_some() {
        let registry = service.registry.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let pool = registry.clone();
                if let Err(e) = tokio::task::spawn_blocking(move || pool.reap()).await {
                    eprintln!("session cleanup failed: {e}");
                    break;
                }
            }
        });
    }
    if service.publisher.is_some() {
        let bg = service.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(3)).await;
                bg.sync_cluster_snapshot().await;
            }
        });
    }
    if use_dynamic_tls {
        let bg = service.clone();
        let sa = static_allowed.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                bg.refresh_cert_index(sa.clone()).await;
            }
        });
    }
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            _=tokio::signal::ctrl_c()=>break,
            _=term.recv()=>break,
            local=listener.accept()=>service.local(local?.0, uid(), false, &connections),
            relay=async{routed.as_ref().unwrap().0.accept().await},if routed.is_some()=>{
                service.local(relay?.0, routed.as_ref().unwrap().1, true, &connections)
            }
            socket=async{native.as_ref().unwrap().0.accept().await},if native.is_some()=>{
                let (stream, peer_addr)=socket?;
                let Ok(ticket)=auth.clone().try_acquire_owned() else {continue;};
                let gate=native.as_ref().unwrap().1.clone();
                let worker=service.clone();
                let sa_conn=static_allowed.clone();
                let connections=connections.clone();
                tokio::spawn(async move{
                    let (wire, ctx) = match gate {
                        NativeGate::Strict(g) => match g.accept(stream).await {
                            Ok((s, ())) => (
                                Wire::new(s),
                                ConnContext {
                                    authenticated: true,
                                    paired_fp: None,
                                    peer_ip: Some(peer_addr.ip()),
                                    from_ingress: false,
                                },
                            ),
                            Err(_) => {
                                tokio::time::sleep(Duration::from_millis(250)).await;
                                return;
                            }
                        },
                        NativeGate::Dynamic(g) => {
                            // Sync external CLI additions/revocations off the Tokio worker
                            // thread before entering rustls's zero-I/O verifier callback.
                            worker.refresh_cert_index(sa_conn).await;
                            match g.accept(stream).await {
                            Ok((s, Some(((), fp)))) => (
                                Wire::new(s),
                                ConnContext {
                                    authenticated: true,
                                    paired_fp: Some(fp),
                                    peer_ip: Some(peer_addr.ip()),
                                    from_ingress: false,
                                },
                            ),
                            Ok((s, None)) => (
                                Wire::new(s),
                                ConnContext {
                                    authenticated: false,
                                    paired_fp: None,
                                    peer_ip: Some(peer_addr.ip()),
                                    from_ingress: false,
                                },
                            ),
                                Err(_) => {
                                    tokio::time::sleep(Duration::from_millis(250)).await;
                                    return;
                                }
                            }
                        },
                    };
                    drop(ticket);
                    let Ok(permit)=connections.try_acquire_owned() else{return;};
                    let _permit=permit;
                    if let Err(e)=worker.handle(wire, ctx).await{
                        eprintln!("TLS stream ended: {e}");
                    }
                });
            }
        }
    }
    Ok(())
}

fn resolve_owner_home(
    os_home: Option<PathBuf>,
    env_home: Option<PathBuf>,
    is_xvfb: bool,
    socket: &Path,
) -> Result<PathBuf> {
    if let Some(h) = os_home
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| env_home.filter(|p| !p.as_os_str().is_empty()))
    {
        return Ok(h);
    }
    if is_xvfb {
        bail!("cannot determine user HOME directory");
    }
    Ok(socket
        .parent()
        .context("expected socket directory")?
        .to_path_buf())
}

fn parse_display_token(raw: &str) -> Option<String> {
    let tok = raw.split_whitespace().next()?;
    let num = tok.strip_prefix(':').unwrap_or(tok);
    (!num.is_empty() && num.len() <= 6 && num.bytes().all(|b| b.is_ascii_digit()))
        .then(|| format!(":{num}"))
}

fn default_profile_roots(my_uid: u32, xdg_runtime_dir: Option<PathBuf>) -> Vec<PathBuf> {
    let mut candidates = Vec::with_capacity(6);
    if let Some(env_dir) = std::env::var_os("XBRIDGE_PROFILES_DIR").filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(env_dir));
    }
    candidates.push(PathBuf::from(format!("/var/lib/xbridge-{my_uid}")));
    candidates.push(PathBuf::from(format!("/var/tmp/xbridge-{my_uid}")));
    candidates.push(PathBuf::from(format!("/tmp/xbridge-profiles-{my_uid}")));
    if let Some(xdg) = xdg_runtime_dir.filter(|p| !p.as_os_str().is_empty()) {
        candidates.push(xdg.join("xbridge/profiles"));
    }
    candidates.push(PathBuf::from(format!(
        "/run/user/{my_uid}/xbridge/profiles"
    )));
    candidates
        .into_iter()
        .filter(|dir| fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && m.uid() == my_uid))
        .collect()
}

fn read_display_number_in(root: &Path, id: xb_protocol::control::Id) -> Option<String> {
    let run_dir = root.join(id.to_string()).join(".run");
    if let Ok(text) = fs::read_to_string(run_dir.join("display"))
        && let Some(disp) = parse_display_token(&text)
    {
        return Some(disp);
    }
    let text = fs::read_to_string(run_dir.join("status")).ok()?;
    parse_display_token(&text)
}

fn read_display_number(profiles: Option<&Path>, id: xb_protocol::control::Id) -> Option<String> {
    if let Some(explicit) = profiles {
        return read_display_number_in(explicit, id);
    }
    let xdg = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    for root in default_profile_roots(uid(), xdg) {
        if let Some(disp) = read_display_number_in(&root, id) {
            return Some(disp);
        }
    }
    None
}

fn session_json(s: &xb_protocol::control::Info, profiles: Option<&Path>) -> serde_json::Value {
    let mut obj = json!({
        "id": s.id.to_string(),
        "name": s.name,
        "width": s.size.w,
        "height": s.size.h,
        "epoch": s.epoch,
        "busy": s.busy,
        "live": s.live,
    });
    if let Some(disp) = read_display_number(profiles, s.id) {
        obj["display"] = json!(disp);
    }
    obj
}

async fn local_list(args: LocalList) -> Result<()> {
    let selected = activator::explicit_socket(&args.conn.socket);
    let mut wire = match local_wire(args.conn.socket, false, args.conn.json).await {
        Ok(wire) => wire,
        Err(e) if !selected && activator::is_cold_start_connect_error(&e) => {
            if args.conn.json {
                println!("[]");
            } else {
                println!("No active sessions. No running service for uid={}.", uid());
                eprintln!(
                    "Listing does not start a service. Use xb-server create NAME (system) or /opt/xbridge/check-runtime.sh --personal before starting the personal service."
                );
            }
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    let Control::Sessions(sessions) = wire.request(Control::List).await? else {
        bail!("unexpected session list response");
    };
    wire.finish().await?;
    let profiles = args.conn.profiles.as_deref();
    if args.conn.json {
        let items: Vec<_> = sessions.iter().map(|s| session_json(s, profiles)).collect();
        println!("{}", serde_json::to_string_pretty(&items)?);
    } else if sessions.is_empty() {
        println!("No active sessions.");
    } else {
        for s in &sessions {
            let state = if !s.live {
                "trace"
            } else if s.busy {
                "attached"
            } else {
                "idle"
            };
            let disp = read_display_number(profiles, s.id)
                .map(|d| format!("  {d:<5}"))
                .unwrap_or_default();
            println!(
                "{}  {}x{:<4}  {:<8}  epoch={}{}  {}",
                s.id, s.size.w, s.size.h, state, s.epoch, disp, s.name
            );
        }
    }
    Ok(())
}

async fn local_create(args: LocalCreate) -> Result<()> {
    let mut wire = local_wire(args.conn.socket, true, args.conn.json).await?;
    let req = match (args.desktop_profile, args.size) {
        (Some(profile), size) => Control::CreateDesktop {
            name: args.name,
            size,
            profile: Some(profile),
        },
        (None, Some(sz)) => Control::CreateSized(args.name, sz),
        (None, None) => Control::Create(args.name),
    };
    let Control::Details(info) = wire.request(req).await.map_err(|e| {
        if xb_transport::as_denial(&e) == Some(Denial::Unavailable) {
            e.context(format!("desktop did not start. Check the selected desktop and keep xstartup in the foreground (exec xterm). See server stderr, journalctl --user -u xbridge or journalctl -u xbridge-session@{}",uid()))
        } else { e }
    })? else {
        bail!("unexpected session creation response");
    };
    wire.finish().await?;
    let profiles = args.conn.profiles.as_deref();
    if args.conn.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&session_json(&info, profiles))?
        );
    } else {
        let disp = read_display_number(profiles, info.id)
            .map(|d| format!(" display={d}"))
            .unwrap_or_default();
        println!(
            "Created {} \"{}\" ({}x{}, epoch={}{})",
            info.id, info.name, info.size.w, info.size.h, info.epoch, disp
        );
    }
    Ok(())
}

async fn local_kill(args: LocalKill) -> Result<()> {
    let raw = &args.target;
    ensure!(
        !raw.trim().is_empty(),
        "specify a session ID, hex prefix, or name"
    );
    let mut wire = local_wire(args.socket, false, args.json).await?;
    let Control::Sessions(sessions) = wire.request(Control::List).await? else {
        bail!("unexpected session list response");
    };
    let lower = raw.to_ascii_lowercase();
    let is_hex_prefix = raw.len() >= 4 && raw.bytes().all(|b| b.is_ascii_hexdigit());
    let matches: Vec<_> = sessions
        .into_iter()
        .filter(|s| {
            let id_hex = s.id.to_string();
            id_hex == lower || s.name == *raw || (is_hex_prefix && id_hex.starts_with(&lower))
        })
        .collect();
    if matches.is_empty() {
        let _ = wire.finish().await;
        bail!("no session matching '{raw}'");
    }
    if matches.len() > 1 {
        let _ = wire.finish().await;
        bail!(
            "'{raw}' matches {} sessions; specify a longer ID prefix",
            matches.len()
        );
    }
    let target = &matches[0];
    let reply = wire.request(Control::Terminate(target.id, 0)).await?;
    ensure!(
        reply == Control::Terminated(target.id),
        "unexpected terminate reply"
    );
    wire.finish().await?;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "terminated": target.id.to_string(),
                "name": target.name,
            }))?
        );
    } else {
        println!("Terminated {} \"{}\"", target.id, target.name);
    }
    Ok(())
}

fn run_passwd(args: PasswdOptions) -> Result<()> {
    let user = match args.user {
        Some(u) => u,
        None => current_os_account()?.user,
    };
    let file = match args.file {
        Some(p) => p,
        None => default_user_config_dir()?.join("passwd"),
    };
    ensure!(
        args.stdin,
        "pass --stdin and pipe the password on standard input (never pass passwords on CLI argv)"
    );
    let mut buf = String::new();
    std::io::stdin().take(512).read_to_string(&mut buf)?;
    let pw = buf.lines().next().unwrap_or("").trim_end_matches('\r');
    set_passwd_entry(&file, &user, pw)?;
    println!("Updated password for '{}' in {}", user, file.display());
    Ok(())
}

fn run_devices(args: DevicesOptions) -> Result<()> {
    let custom_dir = args.dir.is_some();
    let dir = match args.dir {
        Some(d) => d,
        None => {
            ensure!(
                uid() != 0 || args.extra_dir.is_some(),
                "when running 'xb-server devices' as root, pass --dir and/or --extra-dir"
            );
            authorized_dir_for_home(&current_os_account()?.home)
        }
    };
    let extra_dir = match args.extra_dir {
        Some(d) => Some(d),
        None if !custom_dir && uid() != 0 => {
            let candidate = PathBuf::from(format!("/var/lib/xbridge-auth/{}", uid()));
            candidate.is_dir().then_some(candidate)
        }
        None => None,
    };
    match args.action {
        DeviceAction::List => {
            let mut items = list_paired_devices(&dir)?;
            if let Some(extra) = &extra_dir
                && let Ok(more) = list_paired_devices(extra)
            {
                let mut seen: BTreeSet<String> =
                    items.iter().map(|i| i.fingerprint.clone()).collect();
                for item in more {
                    if seen.insert(item.fingerprint.clone()) {
                        items.push(item);
                    }
                }
            }
            if args.json {
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else if items.is_empty() {
                println!("No paired client devices in {}", dir.display());
            } else {
                for item in items {
                    println!("{}  {}", item.fingerprint, item.file);
                }
            }
        }
        DeviceAction::Revoke { target } => {
            let mut revoked_fps = revoke_paired_device(&dir, &target)?;
            if let Some(extra) = &extra_dir {
                revoked_fps.extend(revoke_paired_device(extra, &target)?);
            }
            let node_idx = match args.node_tls_dir {
                Some(d) => Some(d.join("paired_clients.json")),
                None if uid() != 0 => default_user_config_dir()
                    .ok()
                    .map(|d| d.join("node-tls/paired_clients.json")),
                None => None,
            };
            if let Some(idx_path) = node_idx {
                let from_node = node::revoke_from_node_index(&idx_path, &target, &revoked_fps)?;
                revoked_fps.extend(from_node);
            }
            let removed = revoked_fps.len();
            ensure!(removed > 0, "no paired device matching '{target}'");
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"revoked": removed}))?
                );
            } else {
                println!("Revoked {removed} device certificate(s).");
            }
        }
    }
    Ok(())
}

fn daemon_worker_threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get().clamp(4, 16))
}

fn main() -> Result<std::process::ExitCode> {
    let options = Options::parse();
    let is_devices = matches!(options.command, Action::Devices(_));
    if !is_devices {
        ensure!(uid() != 0, "use an unprivileged desktop account");
    }
    let workers = match &options.command {
        Action::Node(_) | Action::Serve(_) | Action::Ingress(_) => daemon_worker_threads(),
        _ => 2,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()?;
    let managed = matches!(&options.command, Action::Serve(args) if args.managed);
    let result = runtime.block_on(async move {
        match options.command {
            Action::InitTls(args) => provision::create(args),
            Action::CheckDesktop {
                desktop,
                xstartup,
                profiles,
                real_home,
            } => {
                let profiles = match profiles {
                    Some(p) => p,
                    None if real_home => PathBuf::from(format!("/var/lib/xbridge-{}", uid())),
                    None => std::env::var_os("HOME")
                        .filter(|p| !p.is_empty())
                        .map(PathBuf::from)
                        .context("use --profiles DIR when HOME is unset")?
                        .join(".local/share/xbridge/desktops"),
                };
                let home = if real_home {
                    Some(current_os_account()?.home)
                } else {
                    None
                };
                let session = DesktopSession::resolve(
                    desktop,
                    xstartup.as_deref(),
                    &profiles,
                    home.as_deref(),
                )?;
                println!("Desktop ready: {}", session.description()?);
                Ok(())
            }
            Action::Serve(args) => serve(*args).await,
            Action::Ingress(args) => ingress::run(args).await,
            Action::Node(args) => node::run(*args).await,
            Action::Passwd(args) => run_passwd(args),
            Action::Devices(args) => run_devices(args),
            Action::Gateway { socket } => {
                let path = resolve_local_socket(socket);
                gateway(&path).await
            }
            Action::List(args) => local_list(args).await,
            Action::Create(args) => local_create(args).await,
            Action::Kill(args) => local_kill(args).await,
        }
    });
    if managed
        && let Err(e) = &result
        && e.is::<InvalidSetup>()
    {
        eprintln!("X-Bridge service failed: {e:#}");
        return Ok(std::process::ExitCode::from(78));
    }
    result.map(|()| std::process::ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use activator::resolve_local_socket_with;
    use std::os::unix::fs::DirBuilderExt;

    #[test]
    fn owner_home_never_falls_back_to_tmp() {
        let sock = Path::new("/run/xbridge-1000/service.sock");
        assert_eq!(
            resolve_owner_home(Some(PathBuf::from("/home/alice")), None, true, sock).unwrap(),
            PathBuf::from("/home/alice")
        );
        assert_eq!(
            resolve_owner_home(None, Some(PathBuf::from("/home/bob")), true, sock).unwrap(),
            PathBuf::from("/home/bob")
        );
        let err = resolve_owner_home(None, None, true, sock).unwrap_err();
        assert!(
            err.to_string()
                .contains("cannot determine user HOME directory")
        );
        let err_empty =
            resolve_owner_home(Some(PathBuf::new()), Some(PathBuf::new()), true, sock).unwrap_err();
        assert!(
            err_empty
                .to_string()
                .contains("cannot determine user HOME directory")
        );
        assert_eq!(
            resolve_owner_home(None, None, false, sock).unwrap(),
            PathBuf::from("/run/xbridge-1000")
        );
    }

    #[test]
    fn resolve_local_socket_checks_xdg_tmp_and_home_fallbacks() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("xb-sock-res-{}", getrandom::u64().unwrap_or(99)));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let fake_uid = 4_294_967_290;

        assert_eq!(
            resolve_local_socket_with(None, None, fake_uid, None, None),
            PathBuf::from(format!("/run/xbridge-{fake_uid}/service.sock"))
        );

        let fake_home = root.join("home");
        let home_sock = fake_home.join(".local/share/xbridge/run/xbridge/service.sock");
        fs::create_dir_all(home_sock.parent().unwrap())?;
        fs::write(&home_sock, b"")?;
        assert_eq!(
            resolve_local_socket_with(None, None, fake_uid, None, Some(fake_home.clone())),
            home_sock
        );

        let tmp_run_dir = PathBuf::from(format!("/tmp/xbridge-run-{fake_uid}/xbridge"));
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&tmp_run_dir)?;
        let tmp_sock = tmp_run_dir.join("service.sock");
        fs::write(&tmp_sock, b"")?;
        assert_eq!(
            resolve_local_socket_with(None, None, fake_uid, None, Some(fake_home.clone())),
            tmp_sock
        );

        let fake_xdg = root.join("xdg");
        let xdg_sock = fake_xdg.join("xbridge/service.sock");
        fs::create_dir_all(xdg_sock.parent().unwrap())?;
        fs::write(&xdg_sock, b"")?;
        assert_eq!(
            resolve_local_socket_with(None, None, fake_uid, Some(fake_xdg), Some(fake_home)),
            xdg_sock
        );

        let _ = fs::remove_dir_all(format!("/tmp/xbridge-run-{fake_uid}"));
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[tokio::test]
    async fn service_handles_catalog_create_and_device_management() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("xb-srv-cat-{}", getrandom::u64().unwrap_or(13)));
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let extra_dir = dir.join("shared-auth");
        let pub_cert = xb_transport::cert::generate_server_identity(&["localhost".into()], 30)?;
        let pub_cert_path = dir.join("srv.pem");
        fs::write(&pub_cert_path, pub_cert.cert_pem.as_bytes())?;
        let cert_index = Arc::new(RwLock::new(CertIndex::new()));

        let svc = Service {
            registry: Registry::default(),
            trace: None,
            live: None,
            size: Size { w: 1600, h: 900 },
            launch_limit: Arc::new(Semaphore::new(2)),
            render: live::RenderOptions::new(
                false,
                false,
                false,
                false,
                live::CompressionMode::Lz4,
                false,
                false,
                None,
            )?,
            owner_user: "alice".into(),
            authorized_dir: dir.join("auth"),
            extra_authorized_dir: Some(extra_dir.clone()),
            public_tls_cert: Some(pub_cert_path.clone()),
            public_tls_port: Some(14500),
            cert_cache: AuthorizedCertCache::default(),
            cert_index: cert_index.clone(),
            password_auth: PasswordAuthMode::Off,
            pam_check_devices: false,
            pam_service: "xbridge".into(),
            pam_socket: None,
            mfa_ttl: MFA_CONVERSATION_TTL,
            passwd_file: dir.join("passwd"),
            limiter: AuthLimiter::default(),
            tls_info: Arc::new(Mutex::new(None)),
            node_name: "cad09".into(),
            cluster_dir: None,
            publisher: None,
            dlp_policy: DlpPolicy::default(),
            audit: AuditLogger::noop(),
        };

        let (c_stream, s_stream) = UnixStream::pair()?;
        let srv_task = tokio::spawn(async move {
            svc.handle(
                Wire::new(s_stream),
                ConnContext {
                    authenticated: true,
                    paired_fp: None,
                    peer_ip: None,
                    from_ingress: false,
                },
            )
            .await
        });

        let mut client = Wire::new(c_stream);
        client.hello().await?;

        let Control::Catalog(cat) = client.request(Control::ListCatalog).await? else {
            bail!("expected Catalog response");
        };
        assert_eq!(cat.nodes, vec!["cad09"]);
        assert_eq!(
            cat.profiles,
            vec![DesktopProfile {
                id: "auto".into(),
                label: "Default Desktop (Auto)".into(),
            }]
        );

        let Control::Details(created) = client
            .request(Control::CreateDesktop {
                name: "EDA-Profiled".into(),
                size: None,
                profile: Some("auto".into()),
            })
            .await?
        else {
            bail!("expected Details response");
        };
        assert_eq!(created.name, "EDA-Profiled");
        assert_eq!(created.size, Size { w: 1600, h: 900 });

        // PairDevice writes to both private and 02750/0640 shared dirs and updates CertIndex immediately.
        let dev = xb_transport::cert::generate_client_identity("win11-box", 30)?;
        for invalid in [None, Some(b"broken PEM")] {
            if let Some(raw) = invalid {
                fs::write(&pub_cert_path, raw)?;
            } else {
                fs::remove_file(&pub_cert_path)?;
            }
            let err = client
                .request(Control::PairDevice(xb_protocol::control::DevicePair {
                    label: "win11-box".into(),
                    cert_der: dev.cert_der.clone(),
                }))
                .await
                .unwrap_err();
            assert_eq!(xb_transport::as_denial(&err), Some(Denial::Unavailable));
            assert_eq!(cert_index.read().unwrap().lookup(&dev.cert_der), None);
            assert!(
                matches!(client.request(Control::ListDevices).await?, Control::Devices(items) if items.is_empty())
            );
        }
        fs::write(&pub_cert_path, pub_cert.cert_pem.as_bytes())?;
        let Control::Paired(boot) = client
            .request(Control::PairDevice(xb_protocol::control::DevicePair {
                label: "win11-box".into(),
                cert_der: dev.cert_der.clone(),
            }))
            .await?
        else {
            bail!("expected Paired response");
        };
        assert_eq!(boot.tls_port, 14500);
        assert_eq!(cert_index.read().unwrap().lookup(&dev.cert_der), Some(()));
        assert_eq!(fs::symlink_metadata(&extra_dir)?.mode() & 0o7777, 0o2750);

        // ListDevices returns the paired device.
        let Control::Devices(devices) = client.request(Control::ListDevices).await? else {
            bail!("expected Devices response");
        };
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].fingerprint, dev.fingerprint);
        assert_eq!(devices[0].label, "win11-box");

        // RevokeDevice removes from BOTH dirs and CertIndex immediately.
        let Control::DeviceRevoked(rev_fp) = client
            .request(Control::RevokeDevice(dev.fingerprint[..16].to_owned()))
            .await?
        else {
            bail!("expected DeviceRevoked response");
        };
        assert_eq!(rev_fp, dev.fingerprint);
        assert_eq!(cert_index.read().unwrap().lookup(&dev.cert_der), None);
        assert!(list_paired_devices(&dir.join("auth"))?.is_empty());
        assert!(list_paired_devices(&extra_dir)?.is_empty());

        let Control::Devices(after) = client.request(Control::ListDevices).await? else {
            bail!("expected Devices response");
        };
        assert!(after.is_empty());

        client.finish().await?;
        srv_task.await??;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn dynamic_session_capacity_handles_ultrawide_portrait_and_dual_4k() {
        let def = Size { w: 4096, h: 2160 };
        assert_eq!(
            session_capacity(def, Size { w: 1920, h: 1080 }),
            Ok(Size { w: 4096, h: 2160 })
        );
        // 32:9 Super-Ultrawide 5120x1440 keeps 1440 height instead of inflating to 2160.
        let uw = session_capacity(def, Size { w: 5120, h: 1440 }).unwrap();
        assert_eq!(uw, Size { w: 5120, h: 1440 });
        assert!(uw.pixels().unwrap() <= MAX_PIXELS);
        // Portrait QHD 1440x2560 -> expands to 4096x2560 (10.48 MP <= 16.58 MP)
        let portrait = session_capacity(def, Size { w: 1440, h: 2560 }).unwrap();
        assert_eq!(portrait, Size { w: 4096, h: 2560 });
        // Dual 4K 7680x2160 -> exact MAX_PIXELS budget
        assert_eq!(
            session_capacity(def, Size { w: 7680, h: 2160 }),
            Ok(Size { w: 7680, h: 2160 })
        );
        // Stacked Dual 4K 3840x4320 -> fits within MAX_PIXELS without exceeding budget
        let stacked = session_capacity(def, Size { w: 3840, h: 4320 }).unwrap();
        assert_eq!(stacked, Size { w: 3840, h: 4320 });
        assert!(stacked.pixels().unwrap() <= MAX_PIXELS);
        // Exceeding MAX_PIXELS -> Denial::Geometry
        assert_eq!(
            session_capacity(def, Size { w: 7680, h: 2161 }),
            Err(Denial::Geometry)
        );
    }

    #[test]
    fn explicit_cert_and_key_take_precedence_over_auto_tls_and_display_lookup_works() -> Result<()>
    {
        let root =
            std::env::temp_dir().join(format!("xb-main-ops-{}", getrandom::u64().unwrap_or(77)));
        fs::DirBuilder::new().mode(0o700).create(&root)?;

        let explicit = xb_transport::cert::generate_server_identity(&["localhost".into()], 30)?;
        let cert_p = root.join("explicit.pem");
        let key_p = root.join("explicit.key");
        fs::write(&cert_p, explicit.cert_pem.as_bytes())?;
        fs::write(&key_p, explicit.key_pem.as_bytes())?;
        let auto_dir = root.join("unused-auto-tls");
        let (c_out, k_out, fp_out, _) =
            resolve_dynamic_server_tls(Some(&cert_p), Some(&key_p), true, &auto_dir, &[])?;
        assert_eq!(c_out, cert_p);
        assert_eq!(k_out, key_p);
        assert_eq!(fp_out, explicit.fingerprint);
        assert!(!auto_dir.exists());

        let id = xb_protocol::control::Id([0xab; 16]);
        let xdg = root.join("xdg-run");
        let run_dir = xdg
            .join("xbridge/profiles")
            .join(id.to_string())
            .join(".run");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&run_dir)?;
        fs::write(run_dir.join("status"), "315 100 101\n")?;
        let candidates = default_profile_roots(uid(), Some(xdg.clone()));
        assert!(candidates.contains(&xdg.join("xbridge/profiles")));
        assert_eq!(
            read_display_number_in(&xdg.join("xbridge/profiles"), id).as_deref(),
            Some(":315")
        );
        fs::write(run_dir.join("display"), ":42\n")?;
        assert_eq!(
            read_display_number_in(&xdg.join("xbridge/profiles"), id).as_deref(),
            Some(":42")
        );
        fs::write(run_dir.join("display"), "7\n")?;
        assert_eq!(
            read_display_number_in(&xdg.join("xbridge/profiles"), id).as_deref(),
            Some(":7")
        );

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[tokio::test]
    async fn service_mfa_2round_token_mismatch_and_query_policy() -> Result<()> {
        use serde_json::Value;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use xb_protocol::control::LoginRequest;

        let dir =
            std::env::temp_dir().join(format!("xb-srv-mfa-{}", getrandom::u64().unwrap_or(81)));
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let pam_sock = dir.join("pam.sock");
        let listener = UnixListener::bind(&pam_sock)?;

        let broker = tokio::spawn(async move {
            for attempt in 0..4 {
                let (stream, _) = listener.accept().await?;
                let mut reader = BufReader::new(stream);
                for _ in 0..5 {
                    let mut line = String::new();
                    reader.read_line(&mut line).await?;
                }
                reader
                    .get_mut()
                    .write_all(b"CHALLENGE\t0\t4f54503a20\t\n")
                    .await?;
                let mut resp = String::new();
                reader.read_line(&mut resp).await?;
                if attempt < 2 {
                    assert_eq!(resp, "CANCEL\n");
                } else {
                    assert_eq!(resp, "RESPOND\t363534333231\n");
                    let reply = if attempt == 2 {
                        "DENY\tACCOUNT\n"
                    } else {
                        "OK\n"
                    };
                    reader.get_mut().write_all(reply.as_bytes()).await?;
                }
            }
            Ok::<_, anyhow::Error>(())
        });

        let (audit, audit_buf) = AuditLogger::memory(Some("cad09"));
        let expected_dlp = DlpPolicy {
            clipboard: ClipboardPolicy::ClientToServerOnly,
            files: FilePolicy::UploadOnly,
        };
        let svc = Service {
            registry: Registry::default(),
            trace: None,
            live: None,
            size: Size { w: 1600, h: 900 },
            launch_limit: Arc::new(Semaphore::new(2)),
            render: live::RenderOptions::new(
                false,
                false,
                false,
                false,
                live::CompressionMode::Lz4,
                false,
                false,
                None,
            )?,
            owner_user: "alice".into(),
            authorized_dir: dir.join("auth"),
            extra_authorized_dir: None,
            public_tls_cert: None,
            public_tls_port: None,
            cert_cache: AuthorizedCertCache::default(),
            cert_index: Arc::new(RwLock::new(CertIndex::new())),
            password_auth: PasswordAuthMode::Pam,
            pam_check_devices: true,
            pam_service: "xbridge".into(),
            pam_socket: Some(pam_sock.clone()),
            mfa_ttl: MFA_CONVERSATION_TTL,
            passwd_file: dir.join("passwd"),
            limiter: AuthLimiter::default(),
            tls_info: Arc::new(Mutex::new(None)),
            node_name: "cad09".into(),
            cluster_dir: None,
            publisher: None,
            dlp_policy: expected_dlp,
            audit,
        };

        let svc_for_expiry = svc.clone();
        let (c_stream, s_stream) = UnixStream::pair()?;
        let srv_task = tokio::spawn(async move {
            svc.handle(
                Wire::new(s_stream),
                ConnContext {
                    authenticated: false,
                    paired_fp: None,
                    peer_ip: Some("10.0.0.12".parse().unwrap()),
                    from_ingress: false,
                },
            )
            .await
        });

        let mut client = Wire::new(c_stream);
        client.hello().await?;

        // Attempt 1: Token mismatch on AuthRespond -> Denied(Unauthorized) + CANCEL
        let Control::AuthChallenge {
            token: tok1,
            prompt: p1,
            echo: e1,
            ..
        } = client
            .request(Control::Authenticate(LoginRequest {
                user: "alice".into(),
                password: "pw1".into(),
                pair: None,
            }))
            .await?
        else {
            bail!("expected AuthChallenge");
        };
        assert_eq!(p1, "OTP: ");
        assert!(!e1);
        let mismatch_err = client
            .request(Control::AuthRespond {
                token: format!("{tok1}_wrong"),
                response: "654321".into(),
            })
            .await
            .unwrap_err();
        assert_eq!(
            xb_transport::as_denial(&mismatch_err),
            Some(Denial::Unauthorized)
        );

        // Attempt 1b (separate short-TTL connection): Expired AuthRespond -> Denied(Unauthorized) + CANCEL
        {
            let mut short_svc = svc_for_expiry.clone();
            short_svc.mfa_ttl = Duration::from_millis(20);
            let (exp_c, exp_s) = UnixStream::pair()?;
            let exp_task = tokio::spawn(async move {
                short_svc
                    .handle(
                        Wire::new(exp_s),
                        ConnContext {
                            authenticated: false,
                            paired_fp: None,
                            peer_ip: Some("10.0.0.13".parse().unwrap()),
                            from_ingress: false,
                        },
                    )
                    .await
            });
            let mut exp_cli = Wire::new(exp_c);
            exp_cli.hello().await?;
            let Control::AuthChallenge { token: exp_tok, .. } = exp_cli
                .request(Control::Authenticate(LoginRequest {
                    user: "alice".into(),
                    password: "pw1".into(),
                    pair: None,
                }))
                .await?
            else {
                bail!("expected AuthChallenge");
            };
            tokio::time::sleep(Duration::from_millis(40)).await;
            let exp_err = exp_cli
                .request(Control::AuthRespond {
                    token: exp_tok,
                    response: "654321".into(),
                })
                .await
                .unwrap_err();
            assert_eq!(
                xb_transport::as_denial(&exp_err),
                Some(Denial::Unauthorized)
            );
            drop(exp_cli);
            exp_task.await??;
        }

        // Even a correct OTP cannot authorize an account rejected by PAM.
        let Control::AuthChallenge { token, .. } = client
            .request(Control::Authenticate(LoginRequest {
                user: "alice".into(),
                password: "pw1".into(),
                pair: None,
            }))
            .await?
        else {
            bail!("expected challenge");
        };
        let denial = client
            .request(Control::AuthRespond {
                token,
                response: "654321".into(),
            })
            .await
            .unwrap_err();
        assert_eq!(xb_transport::as_denial(&denial), Some(Denial::Unauthorized));

        // Valid OTP and account -> Identity, then QueryPolicy -> (ClientToServerOnly, UploadOnly)
        let Control::AuthChallenge { token: tok2, .. } = client
            .request(Control::Authenticate(LoginRequest {
                user: "alice".into(),
                password: "pw1".into(),
                pair: None,
            }))
            .await?
        else {
            bail!("expected AuthChallenge");
        };
        assert_ne!(tok1, tok2);
        let Control::Identity(id_state) = client
            .request(Control::AuthRespond {
                token: tok2,
                response: "654321".into(),
            })
            .await?
        else {
            bail!("expected Identity");
        };
        assert!(id_state.authenticated);
        assert_eq!(id_state.user, "alice");

        let Control::Policy(pol) = client.request(Control::QueryPolicy).await? else {
            bail!("expected Policy");
        };
        assert_eq!(pol, expected_dlp);

        client.finish().await?;
        srv_task.await??;
        broker.await??;

        let raw = String::from_utf8(audit_buf.lock().unwrap().clone())?;
        let events: Vec<Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(events.iter().any(|e| e["event"] == "auth_mfa_challenge"));
        assert!(events.iter().any(|e| e["event"] == "auth_login"
            && e["details"]["method"] == "pam_mfa"
            && e["details"]["reason"] == "pam_account_denied"));
        assert!(
            events
                .iter()
                .any(|e| e["event"] == "auth_login" && e["details"]["reason"] == "token_mismatch")
        );
        assert!(
            events
                .iter()
                .any(|e| e["event"] == "auth_login" && e["details"]["reason"] == "mfa_expired")
        );
        assert!(
            events
                .iter()
                .any(|e| e["event"] == "auth_login" && e["outcome"] == "ok")
        );

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
