//! Per-user Linux service and fixed OpenSSH subsystem.
#![forbid(unsafe_code)]
mod auth;
mod clipboard;
mod cluster;
mod display;
mod files;
mod ingress;
mod live;
mod node;
mod provision;
mod sessions;
mod trace;

use anyhow::{Context, Result, bail, ensure};
use auth::{
    AuthLimiter, AuthorizedCertCache, PasswordAuthMode, authorized_dir_for_home,
    current_os_account, default_user_config_dir, ensure_auto_tls, list_paired_devices,
    log_auth_attempt, revoke_paired_device, save_paired_cert, set_passwd_entry, verify_secret,
};
use clap::{Args, Parser, Subcommand};
use cluster::{NodePublisher, cluster_nodes_dir, default_node_name, read_user_cluster_sessions};
use display::{DesktopMode, DesktopSession, Launch, NumaMode, NumaPolicy, RealUser};
use serde_json::json;
use sessions::Registry;
use std::{
    collections::BTreeSet,
    fs,
    io::{Read, Write},
    net::{IpAddr, SocketAddr},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, UnixListener, UnixStream},
    sync::Semaphore,
};
use trace::Trace;
use xb_protocol::control::{
    AuthState, Channel, ClusterInfo, Control, Denial, DesktopProfile, LaunchCatalog,
    MAX_CLUSTER_SESSIONS, TlsBootstrap,
};
use xb_protocol::{MAX_PIXELS, MAX_SIDE, Size};
use xb_transport::{
    DynamicTlsGate, TlsGate, Wire,
    cert::{fingerprint_sha256, parse_pem_cert},
};

#[derive(Parser)]
#[command(version)]
struct Options {
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Create a new private server/client certificate set using local OpenSSL 3.
    InitTls(provision::Options),
    /// Run a single-user service. Only a private Unix socket is opened unless --listen is supplied.
    Serve(Box<Serve>),
    /// Route authenticated native connections to existing user services.
    Ingress(ingress::Options),
    /// Run a multi-user / multi-node HPC cluster gateway with NIS/LDAP admin shadow RBAC.
    Node(Box<node::Options>),
    /// Set or update an account password in a private PBKDF2 password file.
    Passwd(PasswdOptions),
    /// List or revoke paired client TLS device certificates.
    Devices(DevicesOptions),
    /// Fixed stdio entry for the OpenSSH xbridge subsystem.
    Gateway {
        /// Defaults to /run/xbridge-<real UID>/service.sock for the systemd template.
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// List active sessions directly on the local server over Unix domain socket.
    List(LocalList),
    /// Create a background desktop session directly on the local server.
    Create(LocalCreate),
    /// Terminate an idle session directly on the local server by ID, prefix, or name.
    #[command(visible_alias = "terminate")]
    Kill(LocalKill),
}

#[derive(Args)]
struct LocalSocket {
    /// Local user service Unix socket. Defaults to $XBRIDGE_SOCKET or /run/xbridge-<UID>/service.sock.
    #[arg(long)]
    socket: Option<PathBuf>,
    /// Optional profile directory to display local :DISPLAY numbers alongside session metadata.
    #[arg(long)]
    profiles: Option<PathBuf>,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct LocalList {
    #[command(flatten)]
    conn: LocalSocket,
}

#[derive(Args)]
struct LocalCreate {
    /// Human-readable session name (1–64 UTF-8 bytes).
    name: String,
    /// Initial desktop resolution, e.g. 2560x1440. Defaults to the server's configured size.
    #[arg(long, value_parser = xb_protocol::control::parse_size)]
    size: Option<Size>,
    /// Optional desktop environment profile ID (e.g. 'auto', 'xfce', 'light-eda', 'xterm').
    #[arg(long)]
    desktop_profile: Option<String>,
    #[command(flatten)]
    conn: LocalSocket,
}

#[derive(Args)]
struct LocalKill {
    /// Session 32-hex ID, unique hex ID prefix (>=4 chars), or exact session name.
    target: String,
    /// Local user service Unix socket. Defaults to $XBRIDGE_SOCKET or /run/xbridge-<UID>/service.sock.
    #[arg(long)]
    socket: Option<PathBuf>,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct PasswdOptions {
    /// Account name (defaults to current OS username).
    #[arg(long)]
    user: Option<String>,
    /// Target PBKDF2 password file (defaults to ~/.config/xbridge/passwd).
    #[arg(long)]
    file: Option<PathBuf>,
    /// Read the password from a single line on stdin.
    #[arg(long)]
    stdin: bool,
}

#[derive(Args)]
struct DevicesOptions {
    #[command(subcommand)]
    action: DeviceAction,
    /// Authorized client certificates directory (defaults to ~/.config/xbridge/authorized_clients).
    #[arg(long)]
    dir: Option<PathBuf>,
    /// Optional shared node-readable authorized directory (defaults to /var/lib/xbridge-auth/<UID> if present).
    #[arg(long)]
    extra_dir: Option<PathBuf>,
    /// Optional node gateway TLS directory containing paired_clients.json (defaults to ~/.config/xbridge/node-tls).
    #[arg(long)]
    node_tls_dir: Option<PathBuf>,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
enum DeviceAction {
    /// List all paired device certificates and their SHA-256 fingerprints.
    List,
    /// Revoke a paired device certificate by filename or SHA-256 fingerprint prefix.
    Revoke { target: String },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Profile {
    #[default]
    Default,
    Eda,
}

impl std::str::FromStr for Profile {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim() {
            "default" => Ok(Self::Default),
            "eda" => Ok(Self::Eda),
            other => Err(format!("expected 'default' or 'eda', got '{other}'")),
        }
    }
}

#[derive(Args)]
struct Serve {
    /// Unix socket in a private directory owned by the current user.
    #[arg(long)]
    socket: PathBuf,
    /// Use a synthetic .cap recording for transport verification.
    #[arg(long, conflicts_with = "xvfb", required_unless_present = "xvfb")]
    trace: Option<PathBuf>,
    /// Use the X-Bridge Xvfb binary for persistent XFCE desktops.
    #[arg(long, requires = "profiles", required_unless_present = "trace")]
    xvfb: Option<PathBuf>,
    /// Private persistent profile directory. Files are kept after logout.
    #[arg(long, requires = "xvfb")]
    profiles: Option<PathBuf>,
    #[arg(long, default_value_t = 1920)]
    width: u32,
    #[arg(long, default_value_t = 1080)]
    height: u32,
    /// Xvfb backing capacity per session, e.g. 5120x1440 for two QHD monitors.
    #[arg(long,requires="xvfb",value_parser=xb_protocol::control::parse_size)]
    max_size: Option<Size>,
    /// Desktop environment to launch: 'auto' (<profiles>/xstartup or XFCE), 'xfce', 'mate', 'gnome', 'openbox', 'xterm', or 'xstartup'.
    #[arg(long, requires = "xvfb", default_value = "auto")]
    desktop: DesktopMode,
    /// Executable VNC-style startup script for new sessions (overrides default XFCE session command).
    #[arg(long, requires = "xvfb")]
    xstartup: Option<PathBuf>,
    /// Enable offline Fcitx5 Pinyin in new desktop profiles (Ctrl+Space).
    #[arg(long, requires = "xvfb")]
    pinyin: bool,
    /// Use the current user's real HOME, USER, SHELL, and native XFCE desktop instead of a synthetic sandbox HOME.
    #[arg(long, requires = "xvfb")]
    real_home: bool,
    /// Preset optimization bundle: 'default' (conservative) or 'eda' (full lossless pipeline).
    #[arg(
        long,
        requires = "xvfb",
        conflicts_with = "pixels",
        default_value = "default"
    )]
    profile: Profile,
    /// Disable drawing commands and send only lossless images.
    #[arg(long, requires = "xvfb")]
    pixels: bool,
    /// Split mixed-validity copies into known rectangles and lossless residuals.
    #[arg(long, requires = "xvfb", conflicts_with = "pixels")]
    split: bool,
    /// Combine compatible root copies within a single window movement update.
    #[arg(long, requires = "xvfb", conflicts_with = "pixels")]
    merge_moves: bool,
    /// Enable the experimental window tree and verified underlay. Implies --split.
    #[arg(long, requires = "xvfb", conflicts_with = "pixels")]
    layers: bool,
    /// Cache visible areas of regular pixmaps on the client. Implies --split.
    #[arg(long, requires = "xvfb", conflicts_with = "pixels")]
    pixmaps: bool,
    /// Replay reduced X11 solid raster operations and verified zero-width lines.
    #[arg(long, requires = "xvfb", conflicts_with = "pixels")]
    raster: bool,
    /// Use visible monochrome glyphs and verified binary patterns. Implies --split.
    #[arg(long, requires = "xvfb", conflicts_with = "pixels")]
    masks: bool,
    /// Compare root patches with the ordered client shadow. Costs an extra desktop.
    #[arg(long, requires = "xvfb", conflicts_with = "pixels")]
    delta: bool,
    /// Detect byte-exact axis-aligned translations within root patches. Implies --delta.
    #[arg(long, requires = "xvfb", conflicts_with = "pixels")]
    scroll: bool,
    /// Encode eligible remaining patches as opaque XEDA tiles before frame compression.
    #[arg(long, requires = "xvfb", conflicts_with = "pixels")]
    xeda: bool,
    /// Cache recurring residual root image patches across frames in bounded client surfaces.
    #[arg(long, requires = "xvfb", conflicts_with = "pixels")]
    image_cache: bool,
    /// Frame lossless compression policy: 'lz4', 'zstd1', 'zstd4', or 'auto' (rate-based).
    #[arg(long)]
    compression: Option<live::CompressionMode>,
    /// Test only. Grab the isolated X server and compare every tick to GetImage.
    #[arg(long, requires = "xvfb")]
    audit: bool,
    /// Wake idle update windows on X11 damage instead of sending continuous idle replies.
    #[arg(long, requires = "xvfb")]
    idle_wake: bool,
    /// Limit outstanding updates using ordered receipt timings (experimental).
    #[arg(long, requires = "xvfb")]
    adaptive_window: bool,
    /// Minimum spacing of consecutive detents in one direction. Set to 0 to disable.
    #[arg(long,requires="xvfb",default_value_t=4,value_parser=clap::value_parser!(u8).range(0..=8))]
    wheel_gap_ms: u8,
    /// Per-session NUMA socket affinity: 'auto' (round-robin on multi-socket), 'off', or node ID.
    #[arg(long, requires = "xvfb", default_value = "auto")]
    numa: NumaMode,
    /// Diagnostic only. Write local, per-sample counts and timings to a new CSV file.
    #[arg(long, requires = "xvfb")]
    capture_stats: Option<PathBuf>,
    #[arg(long)]
    listen: Option<SocketAddr>,
    /// Automatically generate/load server TLS credentials and enable hot-reloaded device pairing.
    #[arg(long, requires = "listen")]
    auto_tls: bool,
    /// Directory for --auto-tls server credentials (defaults to ~/.config/xbridge/tls).
    #[arg(long, requires = "auto_tls")]
    tls_dir: Option<PathBuf>,
    /// Extra DNS/IP SubjectAltNames for --auto-tls server certificate generation.
    #[arg(long, requires = "auto_tls")]
    tls_host: Vec<String>,
    /// Hot-reloaded directory of paired client .pem certificates.
    #[arg(long)]
    authorized_dir: Option<PathBuf>,
    /// Secondary directory where paired client .pem certificates are mirrored (e.g. for xbridge-node when $HOME is 0700).
    #[arg(long)]
    extra_authorized_dir: Option<PathBuf>,
    /// Public server TLS certificate PEM advertised during SSH PairDevice when an external node gateway owns TLS.
    #[arg(long)]
    public_tls_cert: Option<PathBuf>,
    /// Public TLS port advertised during SSH PairDevice when an external node gateway owns TLS.
    #[arg(long)]
    public_tls_port: Option<u16>,
    /// Password login mode on --listen: 'off', 'passwd', 'pam', or 'auto'.
    #[arg(long)]
    password_auth: Option<PasswordAuthMode>,
    /// Linux PAM service name when password-auth uses PAM.
    #[arg(long, default_value = "xbridge")]
    pam_service: String,
    /// Private PBKDF2 password file (defaults to ~/.config/xbridge/passwd).
    #[arg(long)]
    passwd_file: Option<PathBuf>,
    /// Logical owner username (defaults to current OS account name).
    #[arg(long)]
    owner_user: Option<String>,
    /// Logical owner HOME directory override (defaults to current OS account HOME).
    #[arg(long)]
    owner_home: Option<PathBuf>,
    /// Logical node name for cluster session discovery (defaults to hostname).
    #[arg(long)]
    node_name: Option<String>,
    /// Direct P2P host:port advertised for this node in cluster session discovery.
    #[arg(long)]
    advertise_endpoint: Option<String>,
    /// Shared directory for multi-node cluster session discovery.
    #[arg(long)]
    cluster_dir: Option<PathBuf>,
    #[arg(long, requires = "listen")]
    ca: Option<PathBuf>,
    #[arg(long, requires = "listen")]
    cert: Option<PathBuf>,
    #[arg(long, requires = "listen")]
    key: Option<PathBuf>,
    /// Public certificate of an authorized device. Repeat for additional devices.
    #[arg(long, requires = "listen")]
    allow_client: Vec<PathBuf>,
    /// Also accept local connections from the service account running ingress.
    #[arg(long)]
    ingress_uid: Option<u32>,
    /// Name shared with the ingress route, independent of the X11 display.
    #[arg(long, default_value = "default", requires = "ingress_uid")]
    channel: String,
}

#[derive(Clone)]
struct ConnContext {
    authenticated: bool,
    paired_fp: Option<String>,
    peer_ip: Option<IpAddr>,
    from_ingress: bool,
}

fn session_capacity(default_cap: Size, requested: Size) -> std::result::Result<Size, Denial> {
    xb_protocol::control::desktop_size(requested).map_err(|_| Denial::Geometry)?;
    let expanded = Size {
        w: default_cap.w.max(requested.w),
        h: default_cap.h.max(requested.h),
    };
    if expanded.w <= MAX_SIDE
        && expanded.h <= MAX_SIDE
        && expanded.pixels().is_ok_and(|p| p <= MAX_PIXELS)
    {
        return Ok(expanded);
    }
    let max_w = ((MAX_PIXELS / requested.h as usize) as u32)
        .min(MAX_SIDE)
        .max(requested.w);
    let w = default_cap.w.min(max_w).max(requested.w);
    let max_h = ((MAX_PIXELS / w as usize) as u32)
        .min(MAX_SIDE)
        .max(requested.h);
    let h = default_cap.h.min(max_h).max(requested.h);
    Ok(Size { w, h })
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
    password_auth: PasswordAuthMode,
    pam_service: String,
    passwd_file: PathBuf,
    limiter: AuthLimiter,
    tls_info: Arc<Mutex<Option<TlsBootstrapInfo>>>,
    node_name: String,
    cluster_dir: Option<PathBuf>,
    publisher: Option<Arc<NodePublisher>>,
}

impl Service {
    fn sync_cluster_snapshot(&self) {
        if let Some(pub_node) = &self.publisher {
            let _ = pub_node.publish(&self.registry.list_with_viewers());
        }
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
        wire.accept_hello().await?;
        for _ in 0..64 {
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
                        if let Err(denied) = self.limiter.check_allowed(ctx.peer_ip, &req.user) {
                            log_auth_attempt(&req.user, ctx.peer_ip, "rate_limited");
                            wire.control(Denied(denied)).await?;
                            continue;
                        }
                        let ok = if req.user == self.owner_user {
                            verify_secret(
                                self.password_auth,
                                Some(&self.passwd_file),
                                None,
                                &self.pam_service,
                                &req.user,
                                &req.password,
                                ctx.peer_ip,
                            )
                            .await
                            .unwrap_or(false)
                        } else {
                            false
                        };
                        self.limiter.record(ctx.peer_ip, &req.user, ok);
                        if !ok {
                            log_auth_attempt(&req.user, ctx.peer_ip, "fail");
                            wire.control(Denied(Denial::Unauthorized)).await?;
                            continue;
                        }
                        log_auth_attempt(&self.owner_user, ctx.peer_ip, "ok");
                        let fp = match &req.pair {
                            Some(pair) => {
                                let saved = save_paired_cert(&self.authorized_dir, pair)?;
                                self.cert_cache.invalidate(&self.authorized_dir);
                                Some(saved)
                            }
                            None => None,
                        };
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
                PairDevice(pair) => {
                    let fp = save_paired_cert(&self.authorized_dir, &pair)?;
                    self.cert_cache.invalidate(&self.authorized_dir);
                    if let Some(extra) = &self.extra_authorized_dir {
                        let _ = save_paired_cert(extra, &pair);
                        self.cert_cache.invalidate(extra);
                    }
                    ctx.paired_fp = Some(fp);
                    let boot = match self.tls_info.lock().unwrap().clone() {
                        Some(info) => TlsBootstrap {
                            fingerprint: info.fingerprint,
                            server_cert_der: info.cert_der,
                            tls_port: info.port,
                        },
                        None => match (&self.public_tls_cert, self.public_tls_port) {
                            (Some(cert_path), Some(port)) if port != 0 => {
                                let raw = fs::read(cert_path).with_context(|| {
                                    format!(
                                        "reading gateway public TLS certificate {}",
                                        cert_path.display()
                                    )
                                })?;
                                let der = parse_pem_cert(&raw)?;
                                TlsBootstrap {
                                    fingerprint: fingerprint_sha256(&der),
                                    server_cert_der: der,
                                    tls_port: port,
                                }
                            }
                            _ => bail!("TLS listener is not active on this server"),
                        },
                    };
                    Ok(Paired(boot))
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
                            let ex = self.publisher.as_ref().map(|p| p.instance_id.as_str());
                            for remote in read_user_cluster_sessions(cdir, Some(uid()), ex) {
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
                            Some(c) => session_capacity(c.capacity, target_size).map(|cap| {
                                c.size = target_size;
                                c.capacity = cap;
                            }),
                            None => xb_protocol::control::desktop_size(target_size)
                                .map(|_| ())
                                .map_err(|_| Denial::Geometry),
                        };
                        match cap_res {
                            Err(denied) => Err(denied),
                            Ok(()) => {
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
                                if res.is_ok() {
                                    self.sync_cluster_snapshot();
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
                        Some(c) => session_capacity(c.capacity, size).map(|cap| {
                            c.size = size;
                            c.capacity = cap;
                        }),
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
                            if res.is_ok() {
                                self.sync_cluster_snapshot();
                            }
                            res
                        }
                    }
                }
                Get(id) => self.registry.get(id).map(Details),
                Bind(ticket, channel) if self.live.is_some() => {
                    match self.registry.bind(&ticket, channel) {
                        Err(reason) => Err(reason),
                        Ok(binding) => {
                            let Some(display) = binding.display.upgrade() else {
                                wire.control(Denied(Denial::Unavailable)).await?;
                                return Ok(());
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
                                        result=files::serve(&mut stream,folders,&binding.active)=>result,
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
                                    return tokio::select! {
                                        biased;
                                        _ = cancelled.changed() => Ok(()),
                                        result = clipboard.serve(&mut wire, epoch, binding.active.clone()) => result,
                                    };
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
                        self.sync_cluster_snapshot();
                    }
                    res
                }
                Attach(id) => match self.registry.attach(id) {
                    Err(denied) => Err(denied),
                    Ok(lease) => {
                        self.sync_cluster_snapshot();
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
                                self.sync_cluster_snapshot();
                                Ok(Detached(stamp))
                            }
                            live::LiveOutcome::Evicted => {
                                self.sync_cluster_snapshot();
                                let _ = wire.finish().await;
                                return Ok(());
                            }
                            live::LiveOutcome::Completed(stamp) => {
                                self.registry.reap();
                                self.sync_cluster_snapshot();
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
                    let is_admin = ctx.from_ingress && assistant.contains("(管理员)");
                    let label = if ctx.from_ingress && !assistant.trim().is_empty() {
                        assistant
                    } else {
                        format!("{} (协同)", self.owner_user)
                    };
                    match self.registry.attach_shadow(id, access, label, is_admin) {
                        Err(denied) => Err(denied),
                        Ok(lease) => {
                            self.sync_cluster_snapshot();
                            wire.control(Attached(lease.info.clone())).await?;
                            let outcome = live::serve(&mut wire, &lease, &self.render).await?;
                            drop(lease);
                            match outcome {
                                live::LiveOutcome::Detached(stamp) => {
                                    self.sync_cluster_snapshot();
                                    Ok(Detached(stamp))
                                }
                                live::LiveOutcome::Evicted => {
                                    self.sync_cluster_snapshot();
                                    let _ = wire.finish().await;
                                    return Ok(());
                                }
                                live::LiveOutcome::Completed(stamp) => {
                                    self.registry.reap();
                                    self.sync_cluster_snapshot();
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

fn uid() -> u32 {
    rustix::process::getuid().as_raw()
}

async fn drain_after_complete(wire: &mut Wire, stamp: xb_protocol::Stamp) -> bool {
    let drain_until = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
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

fn private_dir(path: &Path) -> Result<()> {
    ensure!(path.is_absolute(), "use an absolute socket path");
    let m = fs::symlink_metadata(path.parent().context("expected socket directory")?)?;
    ensure!(
        m.is_dir() && m.uid() == uid() && m.mode() & 0o077 == 0,
        "socket directory must be private and owned by this user"
    );
    Ok(())
}

async fn gateway(path: &Path) -> Result<()> {
    private_dir(path)?;
    let socket = UnixStream::connect(path).await?;
    ensure!(socket.peer_cred()?.uid() == uid(), "wrong service owner");
    let (mut read, mut write) = socket.into_split();
    // Stdin can remain open while the remote service exits. A plain OS
    // reader thread may be abandoned on shutdown, unlike a Tokio blocking task.
    let mut output = tokio::io::stdout();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    std::thread::spawn(move || {
        use std::io::Read;
        let mut input = std::io::stdin().lock();
        loop {
            let mut buf = vec![0u8; 64 * 1024];
            let Ok(n) = input.read(&mut buf) else { break };
            if n == 0 {
                break;
            }
            buf.truncate(n);
            if tx.blocking_send(buf).is_err() {
                break;
            }
        }
    });
    let task = tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        while let Some(buf) = rx.recv().await {
            write.write_all(&buf).await?;
        }
        write.shutdown().await
    });
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = read.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        output.write_all(&buf[..n]).await?;
        output.flush().await?;
    }
    task.abort();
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

async fn serve(mut args: Serve) -> Result<()> {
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
            .unwrap_or_else(|| "C.UTF-8".to_owned());
        Some(RealUser {
            user: owner_user.clone(),
            home: owner_home.clone(),
            shell,
            lang,
        })
    } else {
        None
    };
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
        )?;
        Some(Launch {
            server: server.canonicalize()?,
            profiles,
            real_home: real_home_user,
            size,
            capacity,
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
    let passwd_file = args
        .passwd_file
        .clone()
        .unwrap_or_else(|| cfg_root.join("passwd"));
    let effective_pw_auth = args.password_auth.unwrap_or(if args.auto_tls {
        PasswordAuthMode::Auto
    } else {
        PasswordAuthMode::Off
    });
    let node_name = args.node_name.clone().unwrap_or_else(default_node_name);
    let cluster_dir = args.cluster_dir.clone().or_else(|| {
        if live.is_some() {
            Some(cluster_nodes_dir(&owner_home))
        } else {
            None
        }
    });
    let cert_cache = AuthorizedCertCache::default();
    let tls_info: Arc<Mutex<Option<TlsBootstrapInfo>>> = Arc::new(Mutex::new(None));

    let use_dynamic_tls = args.auto_tls
        || args.authorized_dir.is_some()
        || effective_pw_auth != PasswordAuthMode::Off;
    let native = if let Some(addr) = args.listen {
        let tcp = TcpListener::bind(addr).await?;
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
            let mut static_allowed = BTreeSet::new();
            for p in &args.allow_client {
                static_allowed.insert(parse_pem_cert(&fs::read(p)?)?);
            }
            let static_allowed = Arc::new(static_allowed);
            let cache_for_gate = cert_cache.clone();
            let dir_for_gate = authorized_dir.clone();
            let my_uid = uid();
            let gate = DynamicTlsGate::new(
                args.ca.as_deref(),
                &cert_path,
                &key_path,
                effective_pw_auth != PasswordAuthMode::Off,
                move |der| {
                    if static_allowed.contains(der)
                        || cache_for_gate.contains_in_dir(&dir_for_gate, Some(my_uid), der)
                    {
                        Some(())
                    } else {
                        None
                    }
                },
            )?;
            *tls_info.lock().unwrap() = Some(TlsBootstrapInfo {
                fingerprint: srv_fp,
                cert_der: srv_der,
                port: local_port,
            });
            Some((tcp, NativeGate::Dynamic(gate)))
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
            Some((tcp, NativeGate::Strict(gate)))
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
        )?,
        owner_user,
        authorized_dir,
        extra_authorized_dir: args.extra_authorized_dir,
        public_tls_cert: args.public_tls_cert,
        public_tls_port: args.public_tls_port,
        cert_cache,
        password_auth: effective_pw_auth,
        pam_service: args.pam_service,
        passwd_file,
        limiter: AuthLimiter::default(),
        tls_info: tls_info.clone(),
        node_name,
        cluster_dir,
        publisher,
    };
    service.sync_cluster_snapshot();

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
        l.local_addr()?.to_string()
    } else {
        "off".to_string()
    };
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
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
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
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                bg.sync_cluster_snapshot();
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
                                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                                return;
                            }
                        },
                        NativeGate::Dynamic(g) => match g.accept(stream).await {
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
                                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                                return;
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

fn resolve_local_socket_with(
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

fn resolve_local_socket(explicit: Option<PathBuf>) -> PathBuf {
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

const DEFAULT_ACTIVATE_SOCKET: &str = "/run/xbridge-activate/activate.sock";

fn is_cold_start_connect_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|ioe| {
            matches!(
                ioe.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            )
        })
    })
}

async fn send_activate_request(activate_sock: &Path, payload: &str) -> Result<bool> {
    let mut stream = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        UnixStream::connect(activate_sock),
    )
    .await
    .context("activator socket connect timeout")?
    .with_context(|| format!("connecting to activator {}", activate_sock.display()))?;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        stream.write_all(payload.as_bytes()).await?;
        stream.flush().await
    })
    .await
    .context("activator write timeout")??;
    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        reader.read_line(&mut line),
    )
    .await
    .context("activator response timeout")??;
    Ok(line.trim() == "OK")
}

async fn try_activate_local_service(activate_sock: &Path, my_uid: u32) -> Result<()> {
    let uid_req = format!("{my_uid}\n");
    if send_activate_request(activate_sock, &uid_req).await? {
        return Ok(());
    }
    if send_activate_request(activate_sock, "ACTIVATE\n").await? {
        return Ok(());
    }
    bail!(
        "local service activation via {} was rejected",
        activate_sock.display()
    )
}

async fn connect_local_socket(path: &Path) -> Result<Wire> {
    private_dir(path)?;
    let socket = UnixStream::connect(path)
        .await
        .with_context(|| format!("connecting to local service socket {}", path.display()))?;
    ensure!(socket.peer_cred()?.uid() == uid(), "wrong service owner");
    let mut wire = Wire::new(socket);
    wire.hello().await?;
    Ok(wire)
}

async fn local_wire(explicit: Option<PathBuf>) -> Result<Wire> {
    let has_explicit =
        explicit.is_some() || std::env::var_os("XBRIDGE_SOCKET").is_some_and(|v| !v.is_empty());
    let path = resolve_local_socket(explicit);
    match connect_local_socket(&path).await {
        Ok(wire) => Ok(wire),
        Err(first_err) => {
            let activate_path = Path::new(DEFAULT_ACTIVATE_SOCKET);
            if has_explicit
                || !is_cold_start_connect_error(&first_err)
                || fs::symlink_metadata(activate_path).is_err()
            {
                return Err(first_err);
            }
            try_activate_local_service(activate_path, uid()).await?;
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(4);
            loop {
                let candidate = resolve_local_socket(None);
                match connect_local_socket(&candidate).await {
                    Ok(wire) => return Ok(wire),
                    Err(err) => {
                        if tokio::time::Instant::now() >= deadline {
                            return Err(
                                err.context("activated local user service did not become ready")
                            );
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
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
    let mut wire = local_wire(args.conn.socket).await?;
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
    let mut wire = local_wire(args.conn.socket).await?;
    let req = match (args.desktop_profile, args.size) {
        (Some(profile), size) => Control::CreateDesktop {
            name: args.name,
            size,
            profile: Some(profile),
        },
        (None, Some(sz)) => Control::CreateSized(args.name, sz),
        (None, None) => Control::Create(args.name),
    };
    let Control::Details(info) = wire.request(req).await? else {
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
    let mut wire = local_wire(args.socket).await?;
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
        None => authorized_dir_for_home(&current_os_account()?.home),
    };
    let extra_dir = match args.extra_dir {
        Some(d) => Some(d),
        None if !custom_dir => {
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
            if let Some(extra) = &extra_dir
                && let Ok(more) = revoke_paired_device(extra, &target)
            {
                revoked_fps.extend(more);
            }
            let node_idx = match args.node_tls_dir {
                Some(d) => Some(d.join("paired_clients.json")),
                None => default_user_config_dir()
                    .ok()
                    .map(|d| d.join("node-tls/paired_clients.json")),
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

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    ensure!(uid() != 0, "use an unprivileged desktop account");
    match Options::parse().command {
        Action::InitTls(args) => provision::create(args),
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
}

#[cfg(test)]
mod tests {
    use super::*;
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
        // Xvfb mode must fail rather than silently using /tmp when HOME cannot be determined.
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
        // Trace mode falls back to socket.parent(), never /tmp.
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

        // 1. Default when nothing exists: /run/xbridge-<uid>/service.sock
        assert_eq!(
            resolve_local_socket_with(None, None, fake_uid, None, None),
            PathBuf::from(format!("/run/xbridge-{fake_uid}/service.sock"))
        );

        // 2. $HOME/.local/share/xbridge/run/xbridge/service.sock
        let fake_home = root.join("home");
        let home_sock = fake_home.join(".local/share/xbridge/run/xbridge/service.sock");
        fs::create_dir_all(home_sock.parent().unwrap())?;
        fs::write(&home_sock, b"")?;
        assert_eq!(
            resolve_local_socket_with(None, None, fake_uid, None, Some(fake_home.clone())),
            home_sock
        );

        // 3. /tmp/xbridge-run-<uid>/xbridge/service.sock takes precedence over $HOME fallback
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

        // 4. $XDG_RUNTIME_DIR/xbridge/service.sock takes precedence over /tmp fallback
        let fake_xdg = root.join("xdg");
        let xdg_sock = fake_xdg.join("xbridge/service.sock");
        fs::create_dir_all(xdg_sock.parent().unwrap())?;
        fs::write(&xdg_sock, b"")?;
        assert_eq!(
            resolve_local_socket_with(None, None, fake_uid, Some(fake_xdg), Some(fake_home),),
            xdg_sock
        );

        let _ = fs::remove_dir_all(format!("/tmp/xbridge-run-{fake_uid}"));
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[tokio::test]
    async fn service_handles_list_catalog_and_create_desktop() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("xb-srv-cat-{}", getrandom::u64().unwrap_or(13)));
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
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
            password_auth: PasswordAuthMode::Off,
            pam_service: "xbridge".into(),
            passwd_file: dir.join("passwd"),
            limiter: AuthLimiter::default(),
            tls_info: Arc::new(Mutex::new(None)),
            node_name: "cad09".into(),
            cluster_dir: None,
            publisher: None,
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

        client.finish().await?;
        srv_task.await??;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn dynamic_session_capacity_handles_ultrawide_portrait_and_dual_4k() {
        let def = Size { w: 4096, h: 2160 };
        // Standard 1080p preserves full 4096x2160 resize headroom
        assert_eq!(
            session_capacity(def, Size { w: 1920, h: 1080 }),
            Ok(Size { w: 4096, h: 2160 })
        );
        // 32:9 Super-Ultrawide 5120x1440 -> expands to 5120x2160 (11.06 MP <= 16.58 MP)
        let uw = session_capacity(def, Size { w: 5120, h: 1440 }).unwrap();
        assert!(uw.w >= 5120 && uw.h >= 1440 && uw.pixels().unwrap() <= MAX_PIXELS);
        assert_eq!(uw, Size { w: 5120, h: 2160 });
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

        // 1. Explicit --cert and --key prioritize over --auto-tls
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

        // 2. read_display_number prefers .run/display and falls back to .run/status and XDG profiles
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
    async fn cold_start_activator_supports_uid_and_activate_handshakes() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("xb-act-test-{}", getrandom::u64().unwrap_or(88)));
        fs::DirBuilder::new().mode(0o700).create(&root)?;

        // Mock 1: standard systemd xb-activate (<uid>\n -> OK\n)
        let sock1 = root.join("activate1.sock");
        let listener1 = UnixListener::bind(&sock1)?;
        let expected_uid = uid();
        let t1 = tokio::spawn(async move {
            let (stream, _) = listener1.accept().await?;
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await?;
            assert_eq!(line, format!("{expected_uid}\n"));
            let mut s = reader.into_inner();
            s.write_all(b"OK\n").await?;
            Ok::<_, anyhow::Error>(())
        });
        try_activate_local_service(&sock1, expected_uid).await?;
        t1.await??;

        // Mock 2: fallback "ACTIVATE\n" protocol
        let sock2 = root.join("activate2.sock");
        let listener2 = UnixListener::bind(&sock2)?;
        let t2 = tokio::spawn(async move {
            for attempt in 0..2 {
                let (stream, _) = listener2.accept().await?;
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).await?;
                let mut s = reader.into_inner();
                if attempt == 0 {
                    s.write_all(b"ERR unknown\n").await?;
                } else {
                    assert_eq!(line, "ACTIVATE\n");
                    s.write_all(b"OK\n").await?;
                }
            }
            Ok::<_, anyhow::Error>(())
        });
        try_activate_local_service(&sock2, expected_uid).await?;
        t2.await??;

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
