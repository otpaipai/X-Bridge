//! Managed Xvfb and its private capture/control handles. This module never
//! uses the inherited DISPLAY, authority file, desktop bus or default home.
mod numa;
mod wake;
use anyhow::{Context, Result, ensure};
pub use numa::{NumaMode, NumaPolicy};
use rustix::{
    fs::{AtFlags, MemfdFlags, SealFlags, fcntl_add_seals, memfd_create, unlinkat},
    io::retry_on_intr,
    net::{AddressFamily, SocketFlags, SocketType, socketpair, sockopt::socket_peercred},
    process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid},
};
use std::{
    collections::BTreeSet,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{Read, Write},
    os::unix::{
        fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt},
        net::UnixStream,
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
pub use wake::Wake;
use x11rb::{
    connection::Connection,
    protocol::{
        Event,
        xfixes::{ConnectionExt as _, CursorNotifyMask},
        xproto::{
            BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ConnectionExt as _, ImageFormat,
            KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT,
        },
        xtest::ConnectionExt as _,
    },
    rust_connection::{DefaultStream, RustConnection},
};
use xb_capture::{Capture, FORCED, HEADER_SIZE, IMAGE_OFFSET, OP_SIZE, PIXELS, scene::MAX_TREE};
use xb_protocol::{
    MAX_OPS, Size,
    control::Id,
    live::{CursorShape, Input},
};

const WAIT: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DesktopMode {
    #[default]
    Auto,
    Xfce,
    Mate,
    Gnome,
    Openbox,
    Xterm,
    Xstartup,
}

impl std::str::FromStr for DesktopMode {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim() {
            "auto" => Ok(Self::Auto),
            "xfce" => Ok(Self::Xfce),
            "mate" => Ok(Self::Mate),
            "gnome" => Ok(Self::Gnome),
            "openbox" => Ok(Self::Openbox),
            "xterm" => Ok(Self::Xterm),
            "xstartup" => Ok(Self::Xstartup),
            other => Err(format!(
                "expected 'auto', 'xfce', 'mate', 'gnome', 'openbox', 'xterm', or 'xstartup', got '{other}'"
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub enum DesktopSession {
    Auto { profiles: PathBuf },
    Xfce,
    Mate,
    Gnome,
    Openbox,
    Xterm,
    Script(PathBuf),
}

fn validate_xstartup(path: &Path) -> Result<PathBuf> {
    let canonical = path
        .canonicalize()
        .with_context(|| format!("xstartup script {}", path.display()))?;
    let m = fs::metadata(&canonical)?;
    let me = rustix::process::getuid().as_raw();
    ensure!(
        m.is_file(),
        "xstartup must be a regular file: {}",
        canonical.display()
    );
    ensure!(
        m.uid() == me || m.uid() == 0,
        "xstartup must be owned by current user or root: {}",
        canonical.display()
    );
    ensure!(
        m.mode() & 0o111 != 0,
        "xstartup must be executable (chmod +x {})",
        canonical.display()
    );
    ensure!(
        m.mode() & 0o022 == 0,
        "xstartup must not be group/world-writable (chmod 700 {})",
        canonical.display()
    );
    Ok(canonical)
}

impl DesktopSession {
    pub fn resolve(mode: DesktopMode, xstartup: Option<&Path>, profiles: &Path) -> Result<Self> {
        if let Some(script) = xstartup {
            ensure!(
                matches!(mode, DesktopMode::Auto | DesktopMode::Xstartup),
                "--xstartup can only be combined with --desktop auto or --desktop xstartup"
            );
            return Ok(Self::Script(validate_xstartup(script)?));
        }
        let check_bin = |bin: &str, flag: &str| -> Result<()> {
            ensure!(
                Path::new(bin).is_file(),
                "--desktop {flag} requires {bin} to be installed"
            );
            Ok(())
        };
        match mode {
            DesktopMode::Auto => {
                let candidate = profiles.join("xstartup");
                if candidate.exists() {
                    validate_xstartup(&candidate)?;
                } else {
                    check_bin("/usr/bin/xfce4-session", "auto (xfce fallback)")?;
                }
                Ok(Self::Auto {
                    profiles: profiles.to_path_buf(),
                })
            }
            DesktopMode::Xfce => {
                check_bin("/usr/bin/xfce4-session", "xfce")?;
                Ok(Self::Xfce)
            }
            DesktopMode::Mate => {
                check_bin("/usr/bin/mate-session", "mate")?;
                Ok(Self::Mate)
            }
            DesktopMode::Gnome => {
                check_bin("/usr/bin/gnome-session", "gnome")?;
                Ok(Self::Gnome)
            }
            DesktopMode::Openbox => {
                check_bin("/usr/bin/openbox-session", "openbox")?;
                Ok(Self::Openbox)
            }
            DesktopMode::Xterm => {
                check_bin("/usr/bin/xterm", "xterm")?;
                Ok(Self::Xterm)
            }
            DesktopMode::Xstartup => {
                Ok(Self::Script(validate_xstartup(&profiles.join("xstartup"))?))
            }
        }
    }

    fn launch_command(&self) -> Result<(&'static str, PathBuf)> {
        match self {
            Self::Auto { profiles } => {
                let candidate = profiles.join("xstartup");
                if candidate.exists() {
                    Ok(("X-Bridge", validate_xstartup(&candidate)?))
                } else {
                    Ok(("XFCE", PathBuf::from("/usr/bin/xfce4-session")))
                }
            }
            Self::Xfce => Ok(("XFCE", PathBuf::from("/usr/bin/xfce4-session"))),
            Self::Mate => Ok(("MATE", PathBuf::from("/usr/bin/mate-session"))),
            Self::Gnome => Ok(("GNOME", PathBuf::from("/usr/bin/gnome-session"))),
            Self::Openbox => Ok(("Openbox", PathBuf::from("/usr/bin/openbox-session"))),
            Self::Xterm => Ok(("X-Bridge", PathBuf::from("/usr/bin/xterm"))),
            Self::Script(path) => Ok(("X-Bridge", validate_xstartup(path)?)),
        }
    }
}

#[derive(Clone)]
pub struct Launch {
    pub server: PathBuf,
    pub profiles: PathBuf,
    pub size: Size,
    pub capacity: Size,
    pub desktop: DesktopSession,
    pub pinyin: bool,
    pub pixels: bool,
    pub split: bool,
    pub layers: bool,
    pub pixmaps: bool,
    pub raster: bool,
    pub masks: bool,
    pub audit: bool,
    pub idle_wake: bool,
    pub wheel_gap_ms: u8,
    pub capture_stats: bool,
    pub numa: NumaPolicy,
}

struct Group(Child);
impl Group {
    fn start(cmd: &mut Command) -> Result<Self> {
        let child = cmd.process_group(0).spawn()?;
        Ok(Self(child))
    }
    // Keep the group leader waitable until the final signal. Reaping the
    // child here would allow its PID to be recycled before cleanup.
    fn exited(&self) -> rustix::io::Result<bool> {
        let id = Pid::from_child(&self.0);
        let opts = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        Ok(retry_on_intr(|| waitid(WaitId::Pid(id), opts))?.is_some())
    }
    fn alive(&self) -> Result<()> {
        ensure!(!self.exited()?, "desktop child exited");
        Ok(())
    }
}
impl Drop for Group {
    fn drop(&mut self) {
        if self.exited().is_err() {
            return;
        }
        let pid = Pid::from_child(&self.0);
        let _ = kill_process_group(pid, Signal::TERM);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && self.exited() == Ok(false) {
            thread::sleep(Duration::from_millis(10));
        }
        // dbus-run-session can exit before the other members of its group.
        let _ = kill_process_group(pid, Signal::KILL);
        let _ = self.0.wait();
    }
}

// Keep a handle to the original directory even if the profile is renamed.
// This also covers a failed launch before a Display has been constructed.
struct RuntimeFiles(File);
impl Drop for RuntimeFiles {
    fn drop(&mut self) {
        for name in ["status", "numa", "desktop", "Xauthority"] {
            let _ = unlinkat(&self.0, name, AtFlags::empty());
        }
    }
}

struct Slot {
    wake: Option<Wake>,
    file: File,
    channel: UnixStream,
    sequence: u32,
    size: Size,
    tree_capacity: usize,
    mask_capacity: usize,
    stats_bytes: usize,
    pixmaps: bool,
    raster: bool,
}
impl Slot {
    fn new(size: Size, cmd: &mut Command, config: &Launch) -> Result<Self> {
        let file = File::from(memfd_create(
            "xbridge-live",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?);
        if config.pixmaps {
            cmd.env("XB_VISIBLE_PIXMAPS", "1");
        }
        if config.raster {
            cmd.env("XB_RASTER", "1");
        }
        let tree_capacity = if config.layers {
            cmd.env("XB_SCENE", "1");
            MAX_TREE
        } else {
            0
        };
        let mask_capacity = if config.masks {
            cmd.env("XB_MASKS", "1");
            xb_protocol::MAX_MASK_ROWS * 4
        } else {
            0
        };
        let stats_bytes = if config.capture_stats {
            cmd.env("XB_CAPTURE_METRICS", "1");
            xb_capture::metrics::BYTES
        } else {
            0
        };
        let extensions = tree_capacity + mask_capacity + stats_bytes;
        file.set_len((IMAGE_OFFSET + config.capacity.pixels()? * 4 + extensions) as u64)?;
        fcntl_add_seals(&file, SealFlags::GROW | SealFlags::SHRINK | SealFlags::SEAL)?;
        let (ours, theirs) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )?;
        let channel = UnixStream::from(ours);
        channel.set_read_timeout(Some(WAIT))?;
        channel.set_write_timeout(Some(WAIT))?;
        let wake = if config.idle_wake {
            cmd.env("XB_IDLE_WAKE", "1");
            Some(Wake::new(&channel)?)
        } else {
            None
        };
        cmd.env("XB_LIVE_CAPTURE", "1")
            .stdin(Stdio::from(file.try_clone()?))
            .stdout(Stdio::from(theirs));
        Ok(Self {
            wake,
            file,
            channel,
            sequence: 0,
            size,
            tree_capacity,
            mask_capacity,
            stats_bytes,
            pixmaps: config.pixmaps,
            raster: config.raster,
        })
    }

    fn resize(&mut self, size: Size) -> Result<()> {
        xb_protocol::control::desktop_size(size)?;
        // Request 0 is reserved for a geometry change between publications.
        let geometry = size.w | (size.h << 16);
        let mut request = [0u8; 8];
        request[4..].copy_from_slice(&geometry.to_le_bytes());
        self.channel.write_all(&request)?;
        let mut ack = [0; 4];
        self.channel.read_exact(&mut ack)?;
        ensure!(
            u32::from_le_bytes(ack) == geometry,
            "Xvfb rejected geometry"
        );
        self.size = size;
        Ok(())
    }

    fn capture(&mut self, epoch: u64, reset: bool, pixels: bool, arm: bool) -> Result<Capture> {
        const ARM_WAKE: u32 = 64;
        let id = self
            .sequence
            .checked_add(1)
            .context("capture sequence exhausted")?;
        let flags = if reset { FORCED } else { 0 } | if pixels { PIXELS } else { 0 };
        let flags = if arm && self.wake.is_some() {
            flags | ARM_WAKE
        } else {
            flags
        };
        let mut request = [0; 8];
        request[..4].copy_from_slice(&id.to_le_bytes());
        request[4..].copy_from_slice(&flags.to_le_bytes());
        self.channel.write_all(&request)?;
        let mut ack = [0; 4];
        self.channel.read_exact(&mut ack)?;
        ensure!(u32::from_le_bytes(ack) == id, "lost live snapshot");
        // The producer cannot touch the record or pixel data until the next
        // control request. Read only the valid bytes, with no shared Rust references.
        let mut data = vec![0; HEADER_SIZE];
        self.file.read_exact_at(&mut data, 0)?;
        ensure!(data[..4] == ack, "mismatched shared memory publication");
        let count = u32::from_le_bytes(data[32..36].try_into()?) as usize;
        let bytes = u32::from_le_bytes(data[36..40].try_into()?) as usize;
        let tree = u32::from_le_bytes(data[68..72].try_into()?) as usize;
        let masks = u32::from_le_bytes(data[84..88].try_into()?) as usize;
        ensure!(
            count <= MAX_OPS
                && bytes <= self.size.pixels()? * 4
                && tree <= self.tree_capacity
                && masks <= self.mask_capacity,
            "slot overrun"
        );
        ensure!(
            u32::from_le_bytes(data[92..96].try_into()?) as usize == self.stats_bytes,
            "unexpected capture metrics size"
        );
        let records = HEADER_SIZE + count * OP_SIZE;
        data.resize(records + bytes + tree + masks + self.stats_bytes, 0);
        self.file
            .read_exact_at(&mut data[HEADER_SIZE..records], HEADER_SIZE as u64)?;
        self.file
            .read_exact_at(&mut data[records..], IMAGE_OFFSET as u64)?;
        self.file.write_all_at(&[0; 4], 0)?;
        self.sequence = id;
        let mut cap = xb_capture::parse(&data, epoch)?;
        cap.validate_live(self.pixmaps, self.raster, self.mask_capacity != 0)
            .context("unexpected live resource")?;
        if self.mask_capacity != 0 {
            xb_capture::masks::patterns(&mut cap.frame)?;
        }
        ensure!(
            cap.frame.size == self.size && (!reset || cap.frame.base == 0),
            "invalid capture reset"
        );
        Ok(cap)
    }
}

fn private_directory(path: &Path) -> Result<()> {
    DirBuilder::new().mode(0o700).create(path)?;
    Ok(())
}
fn authority(file: &Path, display: u16, cookie: &[u8; 16]) -> Result<()> {
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(file)?;
    out.write_all(&0xffffu16.to_be_bytes())?; // FamilyWild on a local-only X server
    for field in [
        &[][..],
        display.to_string().as_bytes(),
        b"MIT-MAGIC-COOKIE-1",
        cookie,
    ] {
        out.write_all(&(field.len() as u16).to_be_bytes())?;
        out.write_all(field)?;
    }
    Ok(())
}
fn command(
    program: &Path,
    home: &Path,
    display: u16,
    auth: &Path,
    numa_node: Option<u32>,
) -> Result<Command> {
    let mut cmd = if let Some(node) = numa_node {
        let mut c = Command::new(NumaPolicy::numactl_path());
        c.arg(format!("--cpunodebind={node}"))
            .arg(format!("--preferred={node}"))
            .arg("--")
            .arg(program);
        c
    } else {
        Command::new(program)
    };
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(home.join(".run/session.log"))?;
    cmd.env_clear()
        .current_dir(home)
        .env("HOME", home)
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("LANG", "C.UTF-8")
        .env("SHELL", "/bin/bash")
        .env("XDG_DATA_DIRS", "/usr/local/share:/usr/share")
        .env("DISPLAY", format!(":{display}"))
        .env("XAUTHORITY", auth)
        .env("XDG_RUNTIME_DIR", home.join(".run"))
        .env("XDG_CONFIG_DIRS", home.join(".config-defaults"))
        .env("XDG_SESSION_TYPE", "x11")
        .env("XDG_CURRENT_DESKTOP", "XFCE")
        .env("LIBGL_ALWAYS_SOFTWARE", "1")
        .env("GALLIUM_DRIVER", "llvmpipe")
        .env("NO_AT_BRIDGE", "1")
        // Some XFCE components start gvfsd over D-Bus even with local GIO.
        // A FUSE mount under .run would outlive an abruptly stopped session.
        .env("GVFS_DISABLE_FUSE", "1")
        .env("GIO_USE_VFS", "local")
        .env("GIO_USE_VOLUME_MONITOR", "unix")
        .env("GTK_USE_PORTAL", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log));
    Ok(cmd)
}

fn connect(server: &mut Group, display: u16, cookie: &[u8; 16]) -> Result<RustConnection> {
    let end = Instant::now() + WAIT;
    let path = format!("/tmp/.X11-unix/X{display}");
    loop {
        server.alive()?;
        if let Ok(socket) = UnixStream::connect(&path) {
            let cred = socket_peercred(&socket)?;
            // Check ownership before disclosing a cookie to this Unix socket.
            ensure!(
                cred.uid == rustix::process::getuid() && cred.pid == Pid::from_child(&server.0),
                "display socket is not the spawned server"
            );
            let (stream, _) = DefaultStream::from_unix_stream(socket)?;
            let c = RustConnection::connect_to_stream_with_auth_info(
                stream,
                0,
                b"MIT-MAGIC-COOKIE-1".to_vec(),
                cookie.to_vec(),
            )?;
            c.xtest_get_version(2, 2)?.reply()?;
            return Ok(c);
        }
        ensure!(Instant::now() < end, "X server not ready");
        thread::sleep(Duration::from_millis(20));
    }
}

// A network burst can give two scroll detents the same X11 timestamp.
// Some toolkits then invoke just one action. Only space consecutive presses
// in the same direction. Never delay a release, a key, or an ordinary click.
struct WheelPacing {
    gap_ms: u8,
    last: Option<(u8, Instant)>,
}

impl WheelPacing {
    fn delay(&self, button: u8, now: Instant) -> u32 {
        if let Some((previous, when)) = self.last
            && previous == button
        {
            let elapsed = now.saturating_duration_since(when).as_millis();
            u128::from(self.gap_ms).saturating_sub(elapsed) as u32
        } else {
            0
        }
    }
}

pub struct Display {
    // Declaration order ensures the desktop stops before its X server.
    desktop: Group,
    server: Group,
    conn: RustConnection,
    slot: Slot,
    capacity: Size,
    root: u32,
    keys: BTreeSet<u8>,
    buttons: BTreeSet<u8>,
    wheel: WheelPacing,
    cursor_selected: bool,
    pixels: bool,
    audit: bool,
    _runtime_files: RuntimeFiles,
    pub folders: crate::files::Folders,
    pub clipboard: crate::clipboard::Service,
}
impl Display {
    pub fn launch(config: &Launch, id: Id) -> Result<Self> {
        numa::check_shm_capacity(config.capacity)?;
        let numa_node = config.numa.assign();
        let home = config.profiles.join(id.to_string());
        private_directory(&home)?;
        for dir in [
            ".run",
            ".config-defaults",
            ".config",
            ".config/autostart",
            "Desktop",
            "Documents",
            "Downloads",
            "X-Bridge",
            "X-Bridge/Inbox",
            "X-Bridge/Outbox",
        ] {
            private_directory(&home.join(dir))?;
        }
        let mut cookie = [0u8; 16];
        getrandom::fill(&mut cookie).map_err(|_| anyhow::anyhow!("random source unavailable"))?;
        let mut display = 0;
        for _ in 0..64 {
            let n = 300
                + (getrandom::u32().map_err(|_| anyhow::anyhow!("random source unavailable"))?
                    % 2700) as u16;
            if !Path::new(&format!("/tmp/.X11-unix/X{n}")).exists()
                && !Path::new(&format!("/tmp/.X{n}-lock")).exists()
            {
                display = n;
                break;
            }
        }
        ensure!(display >= 300, "no available display number");
        let files = RuntimeFiles(File::open(home.join(".run"))?);
        let folders = crate::files::Folders {
            inbox: Arc::new(File::open(home.join("X-Bridge/Inbox"))?),
            outbox: Arc::new(File::open(home.join("X-Bridge/Outbox"))?),
        };
        let auth = home.join(".run/Xauthority");
        authority(&auth, display, &cookie)?;
        let size = config.size;
        let mut cmd = command(&config.server, &home, display, &auth, numa_node)?;
        if config.split {
            cmd.env("XB_SPLIT_COPIES", "1");
        }
        cmd.arg(format!(":{display}"))
            .args(["-nolisten", "tcp", "-noreset", "-auth"])
            .arg(&auth)
            .args(["-screen", "0"])
            .arg(format!("{}x{}x24", config.capacity.w, config.capacity.h))
            .arg("-nocursor");
        let mut slot = Slot::new(size, &mut cmd, config)?;
        let mut server = Group::start(&mut cmd)?;
        drop(cmd);
        let conn = connect(&mut server, display, &cookie)?;
        // Some window managers and CAD tools hold XGrabServer from press
        // until release. Our input X connection must remain dispatchable
        // during that grab or even a disconnect cannot release the button.
        conn.xtest_grab_control(true)?.check()?;
        // A separate X connection keeps asynchronous selection requests out
        // of the capture and input stream, including while disconnected.
        let clipboard = crate::clipboard::Service::start(connect(&mut server, display, &cookie)?)?;
        let screen = &conn.setup().roots[0];
        ensure!(
            screen.root_depth == 24
                && u32::from(screen.width_in_pixels) == config.capacity.w
                && u32::from(screen.height_in_pixels) == config.capacity.h,
            "unexpected X11 geometry"
        );
        let root = screen.root;
        conn.xfixes_query_version(5, 0)?.reply()?;
        if let Some(wake) = &mut slot.wake {
            wake.watch_events(conn.stream())?;
        }
        slot.resize(size)?;
        slot.capture(1, true, config.pixels, false)
            .context("checking live Xvfb ABI")?;
        // libxfce4util can append its compiled-in system search path even
        // with XDG_CONFIG_DIRS set. Mask system desktop autostarts only inside
        // this new profile. The session manager starts our explicit components.
        for directory in ["/etc/xdg/autostart", "/usr/local/etc/xdg/autostart"] {
            if let Ok(entries) = fs::read_dir(directory) {
                for file in entries {
                    let name = file?.file_name();
                    if Path::new(&name).extension().is_some_and(|e| e == "desktop") {
                        fs::write(
                            home.join(".config/autostart").join(name),
                            "[Desktop Entry]\nType=Application\nName=Disabled\nHidden=true\n",
                        )?;
                    }
                }
            }
        }
        let settings = home.join(".config/xfce4/xfconf/xfce-perchannel-xml");
        fs::create_dir_all(&settings)?;
        fs::write(
            settings.join("xfce4-session.xml"),
            include_str!("../config/xfce4-session.xml"),
        )?;
        fs::write(
            settings.join("xfwm4.xml"),
            include_str!("../config/xfwm4.xml"),
        )?;
        fs::write(
            settings.join("xfce4-panel.xml"),
            include_str!("../config/xfce4-panel.xml"),
        )?;
        fs::write(
            settings.join("xfce4-desktop.xml"),
            include_str!("../config/xfce4-desktop.xml"),
        )?;
        let mut run = command(
            Path::new("/usr/bin/dbus-run-session"),
            &home,
            display,
            &auth,
            numa_node,
        )?;
        if config.pinyin {
            // Keep the IM, its dictionaries and its bus in the new profile.
            // Do not inherit a host IM address or run cloud prediction.
            private_directory(&home.join(".config/fcitx5"))?;
            fs::write(
                home.join(".config/fcitx5/profile"),
                include_str!("../config/fcitx5.profile"),
            )?;
            fs::write(
                home.join(".config/autostart/xbridge-pinyin.desktop"),
                include_str!("../config/xbridge-pinyin.desktop"),
            )?;
            run.env("XMODIFIERS", "@im=fcitx")
                .env("GTK_IM_MODULE", "fcitx")
                .env("QT_IM_MODULE", "fcitx");
        }
        let (desktop_env, program) = config.desktop.launch_command()?;
        run.env("XDG_CURRENT_DESKTOP", desktop_env)
            .arg("--")
            .arg(program);
        let desktop = Group::start(&mut run)?;
        fs::write(
            home.join(".run/status"),
            format!("{display} {} {}\n", server.0.id(), desktop.0.id()),
        )?;
        fs::write(home.join(".run/desktop"), format!("{desktop_env}\n"))?;
        if let Some(node) = numa_node {
            fs::write(home.join(".run/numa"), format!("{node}\n"))?;
        }
        Ok(Self {
            desktop,
            server,
            conn,
            slot,
            capacity: config.capacity,
            root,
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
            wheel: WheelPacing {
                gap_ms: config.wheel_gap_ms,
                last: None,
            },
            cursor_selected: false,
            pixels: config.pixels,
            audit: config.audit,
            _runtime_files: files,
            folders,
            clipboard,
        })
    }

    pub fn finished(&self) -> bool {
        self.server.exited() == Ok(true) || self.desktop.exited() == Ok(true)
    }

    pub fn current_size(&self) -> Size {
        self.slot.size
    }

    pub fn set_assistants_property(&mut self, text: &str) {
        use x11rb::protocol::xproto::PropMode;
        if self.finished() {
            return;
        }
        let Ok(prop_cookie) = self.conn.intern_atom(false, b"_XBRIDGE_ASSISTANTS") else {
            return;
        };
        let Ok(utf8_cookie) = self.conn.intern_atom(false, b"UTF8_STRING") else {
            return;
        };
        let (Ok(prop), Ok(utf8)) = (prop_cookie.reply(), utf8_cookie.reply()) else {
            return;
        };
        if text.is_empty() {
            let _ = self.conn.delete_property(self.root, prop.atom);
        } else {
            let _ = self.conn.change_property(
                PropMode::REPLACE,
                self.root,
                prop.atom,
                utf8.atom,
                8,
                text.len() as u32,
                text.as_bytes(),
            );
        }
        let _ = self.conn.flush();
    }

    pub fn resize(&mut self, size: Size) -> Result<Size> {
        if size != self.slot.size && size.w <= self.capacity.w && size.h <= self.capacity.h {
            self.release()?;
            self.conn.get_input_focus()?.reply()?;
            self.slot.resize(size)?;
        }
        Ok(self.slot.size)
    }

    pub fn cursor(&mut self, reset: bool) -> Result<Option<CursorShape>> {
        let mut changed = reset;
        if !self.cursor_selected {
            self.conn
                .xfixes_select_cursor_input(self.root, CursorNotifyMask::DISPLAY_CURSOR)?
                .check()?;
            self.cursor_selected = true;
            changed = true;
        }
        // Multiple pointer changes between polls require only the last image.
        for _ in 0..256 {
            let Some(event) = self.conn.poll_for_event()? else {
                break;
            };
            if matches!(event, Event::XfixesCursorNotify(_)) {
                changed = true;
            }
        }
        if !changed {
            return Ok(None);
        }
        let Ok(reply) = self.conn.xfixes_get_cursor_image()?.reply() else {
            return Ok(Some(CursorShape::default()));
        };
        let shape = CursorShape {
            width: reply.width,
            height: reply.height,
            xhot: reply.xhot,
            yhot: reply.yhot,
            argb: reply.cursor_image,
        };
        Ok(Some(if shape.check().is_ok() {
            shape
        } else {
            CursorShape::default()
        }))
    }

    pub fn disconnect(&mut self) -> Result<()> {
        if self.finished() {
            return Ok(());
        }
        self.release()?;
        if self.cursor_selected {
            self.conn
                .xfixes_select_cursor_input(self.root, CursorNotifyMask::default())?
                .check()?;
            self.cursor_selected = false;
        }
        Ok(())
    }

    pub fn input(&mut self, events: &[Input]) -> Result<()> {
        for event in events {
            let (kind, detail, x, y) = match *event {
                Input::Motion { x, y } => (MOTION_NOTIFY_EVENT, 0, x as i16, y as i16),
                Input::Button { button, down } => {
                    if down {
                        self.buttons.insert(button);
                    } else {
                        self.buttons.remove(&button);
                    }
                    (
                        if down {
                            BUTTON_PRESS_EVENT
                        } else {
                            BUTTON_RELEASE_EVENT
                        },
                        button,
                        0,
                        0,
                    )
                }
                Input::Key { code, down } => {
                    if down {
                        self.keys.insert(code);
                    } else {
                        self.keys.remove(&code);
                    }
                    (
                        if down {
                            KEY_PRESS_EVENT
                        } else {
                            KEY_RELEASE_EVENT
                        },
                        code,
                        0,
                        0,
                    )
                }
                Input::ReleaseAll => {
                    self.release()?;
                    continue;
                }
            };
            let wheel = kind == BUTTON_PRESS_EVENT && (4..=7).contains(&detail);
            // XTEST orders the next request after this one on this client
            // connection. The X server can keep dispatching other clients.
            let delay = if wheel {
                self.wheel.delay(detail, Instant::now())
            } else {
                0
            };
            self.conn
                .xtest_fake_input(kind, detail, delay, self.root, x, y, 0)?
                .check()?;
            if wheel {
                self.wheel.last = Some((detail, Instant::now()));
            }
        }
        self.conn.flush()?;
        Ok(())
    }

    pub fn release(&mut self) -> Result<()> {
        self.wheel.last = None;
        // Complete a drag with the modifiers that were active at disconnect.
        for button in std::mem::take(&mut self.buttons) {
            self.conn
                .xtest_fake_input(BUTTON_RELEASE_EVENT, button, 0, self.root, 0, 0, 0)?
                .check()?;
        }
        for code in std::mem::take(&mut self.keys) {
            self.conn
                .xtest_fake_input(KEY_RELEASE_EVENT, code, 0, self.root, 0, 0, 0)?
                .check()?;
        }
        self.conn.flush()?;
        Ok(())
    }

    pub fn masks_enabled(&self) -> bool {
        self.slot.mask_capacity != 0
    }

    pub fn wake(&self) -> Option<Wake> {
        self.slot.wake.clone()
    }

    pub fn update(
        &mut self,
        epoch: u64,
        full: bool,
        events: &[Input],
        arm: bool,
    ) -> Result<(Capture, Option<Vec<u8>>)> {
        self.desktop.alive()?;
        self.server.alive()?;
        self.input(events)?;
        if !self.audit {
            return Ok((self.slot.capture(epoch, full, self.pixels, arm)?, None));
        }
        // Test-only barrier: exclude X11 client writes between the private
        // capture and the independent protocol GetImage. No network I/O here.
        self.conn.grab_server()?.check()?;
        let result = (|| -> Result<_> {
            let capture = self.slot.capture(epoch, full, self.pixels, arm)?;
            let frame = &capture.frame;
            let mut pixels = self
                .conn
                .get_image(
                    ImageFormat::Z_PIXMAP,
                    self.root,
                    0,
                    0,
                    frame.size.w as u16,
                    frame.size.h as u16,
                    0xffffff,
                )?
                .reply()?
                .data;
            ensure!(pixels.len() == frame.size.pixels()? * 4);
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
            Ok((capture, Some(pixels)))
        })();
        self.conn.ungrab_server()?.check()?;
        result
    }
}
impl Drop for Display {
    fn drop(&mut self) {
        if !self.finished() {
            let _ = self.release();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_gap_only_fills_the_remaining_time_in_the_same_direction() {
        let now = Instant::now();
        let mut window = WheelPacing {
            gap_ms: 4,
            last: None,
        };
        assert_eq!(window.delay(4, now), 0);
        for button in 4..=7 {
            window.last = Some((button, now));
            assert_eq!(window.delay(button, now), 4);
            assert_eq!(window.delay(button, now + Duration::from_micros(2950)), 2);
            assert_eq!(window.delay(button, now + Duration::from_millis(4)), 0);
            assert_eq!(window.delay(button, now + Duration::from_secs(100)), 0);
            for d in 4..=7 {
                assert_eq!(window.delay(d, now), if button == d { 4 } else { 0 });
            }
        }
        window.gap_ms = 0;
        assert_eq!(window.delay(7, now), 0);
    }
}
