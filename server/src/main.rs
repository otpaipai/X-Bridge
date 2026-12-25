//! Per-user Linux service and fixed OpenSSH subsystem.
#![forbid(unsafe_code)]
mod clipboard;
mod display;
mod files;
mod ingress;
mod live;
mod provision;
mod sessions;
mod trace;

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use display::{DesktopMode, DesktopSession, Launch, NumaMode, NumaPolicy};
use serde_json::json;
use sessions::Registry;
use std::{
    fs,
    io::Write,
    net::SocketAddr,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{
    net::{TcpListener, UnixListener, UnixStream},
    sync::Semaphore,
};
use trace::Trace;
use xb_protocol::control::{Channel, Control, Denial};
use xb_protocol::{MAX_PIXELS, Size};
use xb_transport::{TlsGate, Wire};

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
    #[arg(long,requires_all=["ca","cert","key","allow_client"])]
    listen: Option<SocketAddr>,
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
struct Service {
    registry: Registry,
    trace: Option<Arc<Trace>>,
    live: Option<Launch>,
    size: Size,
    launch_limit: Arc<Semaphore>,
    render: live::RenderOptions,
}

impl Service {
    fn local(&self, stream: UnixStream, owner: u32, limit: &Arc<Semaphore>) {
        if stream.peer_cred().map(|cred| cred.uid()).ok() != Some(owner) {
            return;
        }
        let Ok(permit) = limit.clone().try_acquire_owned() else {
            return;
        };
        let worker = self.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(e) = worker.handle(Wire::new(stream)).await {
                eprintln!("local stream ended: {e}");
            }
        });
    }

    async fn handle(&self, mut wire: Wire) -> Result<()> {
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
            let result = match message {
                List => Ok(Sessions(self.registry.list())),
                CreateSized(_, size)
                    if self
                        .live
                        .as_ref()
                        .is_none_or(|c| size.w > c.capacity.w || size.h > c.capacity.h) =>
                {
                    Err(Denial::Geometry)
                }
                Create(_) | CreateSized(_, _) => {
                    let (name, size) = match message {
                        Create(name) => (name, self.size),
                        CreateSized(name, size) => (name, size),
                        _ => unreachable!(),
                    };
                    let pool = self.registry.clone();
                    let mut config = self.live.clone();
                    if let Some(c) = &mut config {
                        c.size = size;
                    }
                    match self.launch_limit.clone().try_acquire_owned() {
                        Ok(ticket) => {
                            tokio::task::spawn_blocking(move || {
                                let _ticket = ticket;
                                pool.create(name, size, config.as_ref()).map(Details)
                            })
                            .await?
                        }
                        Err(_) => Err(Denial::Capacity),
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
                    tokio::task::spawn_blocking(move || {
                        pool.terminate(id, expected).map(|()| Terminated(id))
                    })
                    .await?
                }
                Attach(id) => match self.registry.attach(id) {
                    Err(denied) => Err(denied),
                    Ok(lease) => {
                        wire.control(Attached(lease.info.clone())).await?;
                        let stamp = match &self.trace {
                            Some(trace) => trace.serve(&mut wire, lease.info.epoch).await?,
                            None => live::serve(&mut wire, &lease, &self.render).await?,
                        };
                        drop(lease);
                        Ok(Detached(stamp))
                    }
                },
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
        let capacity = args.max_size.unwrap_or({
            if size.w <= 4096 && size.h <= 2160 {
                Size { w: 4096, h: 2160 }
            } else {
                size
            }
        });
        ensure!(
            capacity.w >= size.w && capacity.h >= size.h,
            "desktop exceeds --max-size"
        );
        let desktop = DesktopSession::resolve(args.desktop, args.xstartup.as_deref(), &profiles)?;
        Some(Launch {
            server: server.canonicalize()?,
            profiles,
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
    };
    let native = if let Some(addr) = args.listen {
        let gate = TlsGate::new(
            args.ca.as_deref().context("CA")?,
            args.cert.as_deref().context("server cert")?,
            args.key.as_deref().context("key")?,
            args.allow_client.into_iter().map(|path| (path, ())),
        )?;
        Some((TcpListener::bind(addr).await?, gate))
    } else {
        None
    };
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
    let auth = Arc::new(Semaphore::new(8));
    let connections = Arc::new(Semaphore::new(16));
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
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            _=tokio::signal::ctrl_c()=>break,
            _=term.recv()=>break,
            local=listener.accept()=>service.local(local?.0, uid(), &connections),
            relay=async{routed.as_ref().unwrap().0.accept().await},if routed.is_some()=>{
                service.local(relay?.0, routed.as_ref().unwrap().1, &connections)
            }
            socket=async{native.as_ref().unwrap().0.accept().await},if native.is_some()=>{
                let (stream,_)=socket?;
                let Ok(ticket)=auth.clone().try_acquire_owned() else {continue;};
                let gate=native.as_ref().unwrap().1.clone();
                let worker=service.clone();
                let connections=connections.clone();
                tokio::spawn(async move{
                    let wire=match gate.accept(stream).await{
                        Ok((stream,()))=>Wire::new(stream),
                        Err(_)=>{
                            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                            return;
                        }
                    };
                    drop(ticket);
                    let Ok(permit)=connections.try_acquire_owned() else{return;};
                    let _permit=permit;
                    if let Err(e)=worker.handle(wire).await{
                        eprintln!("TLS stream ended: {e}");
                    }
                });
            }
        }
    }
    Ok(())
}

fn resolve_local_socket(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(p) = explicit {
        return p;
    }
    if let Some(env_sock) = std::env::var_os("XBRIDGE_SOCKET").filter(|v| !v.is_empty()) {
        return PathBuf::from(env_sock);
    }
    let systemd_sock = PathBuf::from(format!("/run/xbridge-{}/service.sock", uid()));
    if systemd_sock.exists() {
        return systemd_sock;
    }
    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        let candidate = PathBuf::from(xdg).join("xbridge/service.sock");
        if candidate.exists() {
            return candidate;
        }
    }
    systemd_sock
}

async fn local_wire(explicit: Option<PathBuf>) -> Result<Wire> {
    let path = resolve_local_socket(explicit);
    private_dir(&path)?;
    let socket = UnixStream::connect(&path)
        .await
        .with_context(|| format!("connecting to local service socket {}", path.display()))?;
    ensure!(socket.peer_cred()?.uid() == uid(), "wrong service owner");
    let mut wire = Wire::new(socket);
    wire.hello().await?;
    Ok(wire)
}

fn read_display_number(profiles: Option<&Path>, id: xb_protocol::control::Id) -> Option<String> {
    let status = profiles?.join(id.to_string()).join(".run/status");
    let text = fs::read_to_string(status).ok()?;
    let disp = text.split_whitespace().next()?;
    Some(format!(":{disp}"))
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
    let req = match args.size {
        Some(sz) => Control::CreateSized(args.name, sz),
        None => Control::Create(args.name),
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
    if target.busy {
        let _ = wire.finish().await;
        bail!(
            "session '{}' ({}) is currently attached; detach viewer first",
            target.name,
            target.id
        );
    }
    let reply = wire
        .request(Control::Terminate(target.id, target.epoch))
        .await?;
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

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    ensure!(uid() != 0, "use an unprivileged desktop account");
    match Options::parse().command {
        Action::InitTls(args) => provision::create(args),
        Action::Serve(args) => serve(*args).await,
        Action::Ingress(args) => ingress::run(args).await,
        Action::Gateway { socket } => {
            let path = resolve_local_socket(socket);
            gateway(&path).await
        }
        Action::List(args) => local_list(args).await,
        Action::Create(args) => local_create(args).await,
        Action::Kill(args) => local_kill(args).await,
    }
}
