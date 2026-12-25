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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XsessionSpec {
    pub desktop_session: String,
    pub xdg_current_desktop: String,
    pub exec_cmd: String,
}

#[derive(Debug, Clone)]
pub enum DesktopSession {
    Auto {
        profiles: PathBuf,
        user_home: Option<PathBuf>,
    },
    Mode(DesktopMode),
    Script(PathBuf),
}

fn find_in_std_path(prog: &str) -> Option<PathBuf> {
    if prog.is_empty() || prog.contains('\0') {
        return None;
    }
    if prog.contains('/') {
        let p = PathBuf::from(prog);
        return (p.is_file() && is_executable_file(&p)).then_some(p);
    }
    for dir in [
        "/usr/local/bin",
        "/usr/bin",
        "/bin",
        "/usr/libexec",
        "/usr/lib/xorg",
    ] {
        let candidate = Path::new(dir).join(prog);
        if candidate.is_file() && is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && (m.mode() & 0o111 != 0))
}

fn parse_xsession_desktop_text(stem: &str, text: &str) -> Option<XsessionSpec> {
    let mut in_entry = false;
    let mut hidden = false;
    let mut exec_raw: Option<String> = None;
    let mut try_exec: Option<String> = None;
    let mut desktop_names: Option<String> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim();
            let val = v.trim();
            match key {
                "Hidden" | "NoDisplay" if val.eq_ignore_ascii_case("true") => hidden = true,
                "Exec" if !val.is_empty() => exec_raw = Some(val.to_owned()),
                "TryExec" if !val.is_empty() => try_exec = Some(val.to_owned()),
                "DesktopNames" if !val.is_empty() => desktop_names = Some(val.to_owned()),
                _ => {}
            }
        }
    }
    if hidden {
        return None;
    }
    let exec_cmd = exec_raw?;
    if matches!(exec_cmd.as_str(), "default" | "custom") || exec_cmd.chars().any(|c| c.is_control())
    {
        return None;
    }
    if let Some(te) = &try_exec {
        find_in_std_path(te)?;
    }
    let first_tok = exec_cmd.split_whitespace().next()?;
    find_in_std_path(first_tok)?;

    let xdg_current_desktop = desktop_names
        .map(|dn| {
            dn.split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(":")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| stem.to_ascii_uppercase());

    Some(XsessionSpec {
        desktop_session: stem.to_owned(),
        xdg_current_desktop,
        exec_cmd,
    })
}

fn load_xsession_by_stems(xsessions_dir: &Path, stems: &[&str]) -> Option<XsessionSpec> {
    for stem in stems {
        let path = xsessions_dir.join(format!("{stem}.desktop"));
        if let Ok(text) = fs::read_to_string(&path)
            && let Some(spec) = parse_xsession_desktop_text(stem, &text)
        {
            return Some(spec);
        }
    }
    None
}

fn resolve_xsession_spec(mode: DesktopMode) -> Result<XsessionSpec> {
    let dir = Path::new("/usr/share/xsessions");
    match mode {
        DesktopMode::Xfce => {
            if let Some(s) = load_xsession_by_stems(dir, &["xfce", "xubuntu"]) {
                return Ok(s);
            }
            for (cmd, bin) in [
                ("startxfce4", "/usr/bin/startxfce4"),
                ("/usr/bin/xfce4-session", "/usr/bin/xfce4-session"),
            ] {
                if is_executable_file(Path::new(bin)) {
                    return Ok(XsessionSpec {
                        desktop_session: "xfce".into(),
                        xdg_current_desktop: "XFCE".into(),
                        exec_cmd: cmd.into(),
                    });
                }
            }
            anyhow::bail!("--desktop xfce requires xfce4-session / startxfce4 to be installed")
        }
        DesktopMode::Mate => {
            if let Some(s) = load_xsession_by_stems(dir, &["mate"]) {
                return Ok(s);
            }
            if is_executable_file(Path::new("/usr/bin/mate-session")) {
                return Ok(XsessionSpec {
                    desktop_session: "mate".into(),
                    xdg_current_desktop: "MATE".into(),
                    exec_cmd: "/usr/bin/mate-session".into(),
                });
            }
            anyhow::bail!("--desktop mate requires /usr/bin/mate-session to be installed")
        }
        DesktopMode::Gnome => {
            if let Some(s) = load_xsession_by_stems(
                dir,
                &[
                    "gnome-flashback-metacity",
                    "gnome-classic",
                    "gnome-classic-xorg",
                    "gnome-xorg",
                    "ubuntu-xorg",
                    "gnome",
                ],
            ) {
                return Ok(s);
            }
            if is_executable_file(Path::new("/usr/bin/gnome-session")) {
                return Ok(XsessionSpec {
                    desktop_session: "gnome".into(),
                    xdg_current_desktop: "GNOME".into(),
                    exec_cmd: "/usr/bin/gnome-session".into(),
                });
            }
            anyhow::bail!("--desktop gnome requires /usr/bin/gnome-session to be installed")
        }
        DesktopMode::Openbox => {
            if let Some(s) = load_xsession_by_stems(dir, &["openbox"]) {
                return Ok(s);
            }
            if is_executable_file(Path::new("/usr/bin/openbox-session")) {
                return Ok(XsessionSpec {
                    desktop_session: "openbox".into(),
                    xdg_current_desktop: "OPENBOX".into(),
                    exec_cmd: "/usr/bin/openbox-session".into(),
                });
            }
            anyhow::bail!("--desktop openbox requires /usr/bin/openbox-session to be installed")
        }
        DesktopMode::Xterm => {
            ensure!(
                is_executable_file(Path::new("/usr/bin/xterm")),
                "--desktop xterm requires /usr/bin/xterm to be installed"
            );
            Ok(XsessionSpec {
                desktop_session: "xterm".into(),
                xdg_current_desktop: "X-Bridge".into(),
                exec_cmd: "/usr/bin/xterm".into(),
            })
        }
        DesktopMode::Auto => {
            if let Some(s) = load_xsession_by_stems(
                dir,
                &[
                    "xfce",
                    "xubuntu",
                    "mate",
                    "gnome-flashback-metacity",
                    "gnome-classic",
                    "gnome-classic-xorg",
                    "cinnamon2d",
                    "cinnamon",
                    "lxqt",
                    "lxde",
                    "openbox",
                    "plasma",
                    "plasmax11",
                    "gnome-xorg",
                    "gnome",
                ],
            ) {
                return Ok(s);
            }
            if let Ok(entries) = fs::read_dir(dir) {
                let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
                paths.sort();
                for p in paths {
                    if p.extension().is_some_and(|e| e == "desktop")
                        && let Some(stem) = p.file_stem().and_then(|s| s.to_str())
                        && !stem.contains("wayland")
                        && let Ok(text) = fs::read_to_string(&p)
                        && let Some(spec) = parse_xsession_desktop_text(stem, &text)
                    {
                        return Ok(spec);
                    }
                }
            }
            for fallback in [
                DesktopMode::Xfce,
                DesktopMode::Mate,
                DesktopMode::Openbox,
                DesktopMode::Gnome,
                DesktopMode::Xterm,
            ] {
                if let Ok(spec) = resolve_xsession_spec(fallback) {
                    return Ok(spec);
                }
            }
            anyhow::bail!(
                "no X11 desktop session found in /usr/share/xsessions (install xfce4, mate, or xterm)"
            )
        }
        DesktopMode::Xstartup => anyhow::bail!("xstartup handled separately"),
    }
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

fn find_auto_xstartup(profiles: &Path, user_home: Option<&Path>) -> Result<Option<PathBuf>> {
    if let Some(h) = user_home {
        let user_script = h.join(".config/xbridge/xstartup");
        if user_script.exists() {
            return Ok(Some(validate_xstartup(&user_script)?));
        }
    }
    let profile_script = profiles.join("xstartup");
    if profile_script.exists() {
        return Ok(Some(validate_xstartup(&profile_script)?));
    }
    if user_home.is_some() {
        let global_script = Path::new("/etc/xbridge/xstartup");
        if global_script.exists() {
            return Ok(Some(validate_xstartup(global_script)?));
        }
    }
    Ok(None)
}

enum LaunchTarget {
    Script(PathBuf),
    Xsession(XsessionSpec),
}

impl DesktopSession {
    pub fn resolve(
        mode: DesktopMode,
        xstartup: Option<&Path>,
        profiles: &Path,
        user_home: Option<&Path>,
    ) -> Result<Self> {
        if let Some(script) = xstartup {
            ensure!(
                matches!(mode, DesktopMode::Auto | DesktopMode::Xstartup),
                "--xstartup can only be combined with --desktop auto or --desktop xstartup"
            );
            return Ok(Self::Script(validate_xstartup(script)?));
        }
        match mode {
            DesktopMode::Auto => {
                if find_auto_xstartup(profiles, user_home)?.is_none() {
                    let _ = resolve_xsession_spec(DesktopMode::Auto)?;
                }
                Ok(Self::Auto {
                    profiles: profiles.to_path_buf(),
                    user_home: user_home.map(Path::to_path_buf),
                })
            }
            DesktopMode::Xstartup => {
                if let Some(found) = find_auto_xstartup(profiles, user_home)? {
                    Ok(Self::Script(found))
                } else {
                    Ok(Self::Script(validate_xstartup(&profiles.join("xstartup"))?))
                }
            }
            other => {
                let _ = resolve_xsession_spec(other)?;
                Ok(Self::Mode(other))
            }
        }
    }

    fn resolve_target(&self, sandbox_only: bool) -> Result<LaunchTarget> {
        match self {
            Self::Script(path) => Ok(LaunchTarget::Script(validate_xstartup(path)?)),
            Self::Auto {
                profiles,
                user_home,
            } => {
                let home_opt = if sandbox_only {
                    None
                } else {
                    user_home.as_deref()
                };
                if let Some(script) = find_auto_xstartup(profiles, home_opt)? {
                    return Ok(LaunchTarget::Script(script));
                }
                if sandbox_only && is_executable_file(Path::new("/usr/bin/xfce4-session")) {
                    return Ok(LaunchTarget::Xsession(XsessionSpec {
                        desktop_session: "xfce".into(),
                        xdg_current_desktop: "XFCE".into(),
                        exec_cmd: "/usr/bin/xfce4-session".into(),
                    }));
                }
                Ok(LaunchTarget::Xsession(resolve_xsession_spec(
                    DesktopMode::Auto,
                )?))
            }
            Self::Mode(DesktopMode::Xfce) if sandbox_only => {
                ensure!(
                    is_executable_file(Path::new("/usr/bin/xfce4-session")),
                    "--desktop xfce requires /usr/bin/xfce4-session"
                );
                Ok(LaunchTarget::Xsession(XsessionSpec {
                    desktop_session: "xfce".into(),
                    xdg_current_desktop: "XFCE".into(),
                    exec_cmd: "/usr/bin/xfce4-session".into(),
                }))
            }
            Self::Mode(m) => Ok(LaunchTarget::Xsession(resolve_xsession_spec(*m)?)),
        }
    }
}

#[derive(Clone)]
pub struct RealUser {
    pub user: String,
    pub home: PathBuf,
    pub shell: PathBuf,
    pub lang: String,
}

#[derive(Clone)]
pub struct Launch {
    pub server: PathBuf,
    pub profiles: PathBuf,
    pub real_home: Option<RealUser>,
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
        for name in [
            "status",
            "numa",
            "desktop",
            "Xauthority",
            "xbridge-login.sh",
            "xbridge-xsession.sh",
        ] {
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
fn ensure_private_directory(path: &Path) -> Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    Ok(())
}

fn copy_tree_bounded(src: &Path, dst: &Path, budget: &mut usize) -> Result<()> {
    if !src.is_dir() || *budget == 0 {
        return Ok(());
    }
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_tree_bounded(&from, &to, budget)?;
        } else if ty.is_file() {
            let len = entry.metadata()?.len() as usize;
            if len <= 2 * 1024 * 1024 && len <= *budget {
                *budget -= len;
                let _ = fs::copy(&from, &to);
            }
        }
    }
    Ok(())
}

fn monitorscreen_has_valid_image(xml: &str) -> bool {
    let Some(pos) = xml.find("name=\"monitorscreen\"") else {
        return false;
    };
    let tail = &xml[pos..];
    for line in tail.lines().take(24) {
        if line.contains("last-image")
            && let Some(idx) = line.find("value=\"")
        {
            let rest = &line[idx + 7..];
            if let Some(end) = rest.find('"') {
                return Path::new(&rest[..end]).is_file();
            }
        }
    }
    false
}

fn find_first_image_in_dir(dir: &Path) -> Option<String> {
    let entries = fs::read_dir(dir).ok()?;
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
                    matches!(
                        ext.to_ascii_lowercase().as_str(),
                        "svg" | "png" | "jpg" | "jpeg"
                    )
                })
        })
        .collect();
    files.sort();
    files
        .into_iter()
        .find_map(|p| p.to_str().map(str::to_owned))
        .filter(|s| !s.contains(['<', '>', '&', '"']))
}

fn resolve_existing_wallpaper(existing_xml: Option<&str>) -> Option<String> {
    if let Some(xml) = existing_xml {
        for line in xml.lines() {
            if line.contains("last-image")
                && let Some(idx) = line.find("value=\"")
            {
                let rest = &line[idx + 7..];
                if let Some(end) = rest.find('"') {
                    let candidate = &rest[..end];
                    if !candidate.contains(['<', '>', '&', '"']) && Path::new(candidate).is_file() {
                        return Some(candidate.to_owned());
                    }
                }
            }
        }
    }
    for candidate in [
        "/usr/share/xfce4/backdrops/greybird-wall.svg",
        "/usr/share/backgrounds/greybird.svg",
        "/usr/share/backgrounds/xfce/xfce-shapes.svg",
        "/usr/share/backgrounds/xfce/xfce-blue.jpg",
        "/usr/share/backgrounds/xfce/xfce-teal.svg",
        "/usr/share/backgrounds/default.png",
        "/usr/share/backgrounds/images/default.png",
        "/usr/share/xfce4/backdrops/xubuntu-wallpaper.png",
    ] {
        if Path::new(candidate).is_file() {
            return Some(candidate.to_owned());
        }
    }
    for dir in [
        "/usr/share/xfce4/backdrops",
        "/usr/share/backgrounds/xfce",
        "/usr/share/backgrounds",
    ] {
        if let Some(found) = find_first_image_in_dir(Path::new(dir)) {
            return Some(found);
        }
    }
    None
}

fn ensure_valid_xfce_desktop_xml(settings: &Path) -> Result<()> {
    let path = settings.join("xfce4-desktop.xml");
    let existing = fs::read_to_string(&path).ok();
    if existing
        .as_deref()
        .is_some_and(monitorscreen_has_valid_image)
    {
        return Ok(());
    }
    let Some(wallpaper) = resolve_existing_wallpaper(existing.as_deref()) else {
        fs::write(&path, include_str!("../config/xfce4-desktop.xml"))?;
        return Ok(());
    };
    let mut monitors = String::new();
    for mon in ["monitorscreen", "monitor0", "monitorVNC-0"] {
        monitors.push_str(&format!("      <property name=\"{mon}\" type=\"empty\">\n"));
        for ws in ["workspace0", "workspace1", "workspace2", "workspace3"] {
            monitors.push_str(&format!(
                "        <property name=\"{ws}\" type=\"empty\">\n\
                           <property name=\"color-style\" type=\"int\" value=\"0\"/>\n\
                           <property name=\"image-style\" type=\"int\" value=\"5\"/>\n\
                           <property name=\"last-image\" type=\"string\" value=\"{wallpaper}\"/>\n\
                         </property>\n"
            ));
        }
        monitors.push_str("      </property>\n");
    }
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <channel name=\"xfce4-desktop\" version=\"1.0\">\n\
           <property name=\"backdrop\" type=\"empty\">\n\
             <property name=\"screen0\" type=\"empty\">\n\
         {monitors}\
             </property>\n\
           </property>\n\
         </channel>\n"
    );
    fs::write(&path, xml)?;
    Ok(())
}

fn seed_real_user_config(session_dir: &Path, real_home: &Path) -> Result<()> {
    let session_cfg = session_dir.join(".config");
    let user_cfg = real_home.join(".config");
    if !user_cfg.is_dir() {
        return Ok(());
    }
    if let Ok(entries) = fs::read_dir(&user_cfg) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(s) = name.to_str() else {
                continue;
            };
            if matches!(
                s,
                "autostart" | "xfce4" | "fcitx5" | "dconf" | "pulse" | "systemd"
            ) {
                continue;
            }
            let target = session_cfg.join(&name);
            if fs::symlink_metadata(&target).is_err() {
                let _ = std::os::unix::fs::symlink(entry.path(), &target);
            }
        }
    }
    for subdir in ["xfce4", "dconf"] {
        let src = user_cfg.join(subdir);
        let dst = session_cfg.join(subdir);
        if src.is_dir() && !dst.exists() {
            let mut budget = 8 * 1024 * 1024;
            let _ = copy_tree_bounded(&src, &dst, &mut budget);
        }
    }
    Ok(())
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn write_executable_script(path: &Path, body: &str) -> Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o700)
        .open(path)?;
    f.write_all(body.as_bytes())?;
    f.sync_all()?;
    Ok(())
}

/// Generate the ETX-style cross-distro login-shell + native `Xsession` wrapper
/// scripts inside `<session_dir>/.run/`:
/// 1. `xbridge-login.sh` preserves the isolated `dbus-run-session` bus address and
///    invokes the user's real login shell (`bash`/`zsh`/`sh`/`ksh`/`fish` `-l`, or
///    `tcsh`/`csh` sourcing `/etc/csh.login` + `~/.login`) so `/etc/profile.d/*`
///    (EDA Environment Modules, license vars, distro XDG paths) and user dotfiles load.
/// 2. `xbridge-xsession.sh` re-pins this session's `DISPLAY`, `XAUTHORITY`, isolated
///    D-Bus bus, and `XDG_RUNTIME_DIR`/`XDG_CONFIG_HOME`/`XDG_CACHE_HOME` (protecting
///    against stray `setenv DISPLAY` in user dotfiles), applies system keyboard layout
///    and lightweight WM compositing hooks, then execs `/etc/X11/Xsession` (Debian/Ubuntu),
///    `/etc/X11/xinit/Xsession` (RHEL/Rocky/CentOS/Fedora), or the session command directly.
fn build_real_user_session_scripts(
    session_dir: &Path,
    real: &RealUser,
    display: u16,
    auth: &Path,
    target: &LaunchTarget,
    pinyin: bool,
) -> Result<(String, PathBuf)> {
    let run_dir = session_dir.join(".run");
    let cfg_dir = session_dir.join(".config");
    let cache_dir = session_dir.join(".cache");
    let xsession_script = run_dir.join("xbridge-xsession.sh");
    let login_script = run_dir.join("xbridge-login.sh");

    let (desktop_label, desktop_session, xdg_current, launch_tail) = match target {
        LaunchTarget::Script(script) => (
            "X-Bridge".to_owned(),
            "xbridge".to_owned(),
            "X-Bridge".to_owned(),
            format!("exec {}", sh_quote(&script.to_string_lossy())),
        ),
        LaunchTarget::Xsession(spec) => {
            let quoted_exec = sh_quote(&spec.exec_cmd);
            let tail = format!(
                "if [ \"{ds}\" = \"mate\" ] && command -v gsettings >/dev/null 2>&1; then\n\
                   gsettings set org.mate.Marco.general compositing-manager false >/dev/null 2>&1 || true\n\
                 elif [ \"{ds}\" = \"gnome-flashback-metacity\" ] && command -v gsettings >/dev/null 2>&1; then\n\
                   gsettings set org.gnome.metacity compositing-manager false >/dev/null 2>&1 || true\n\
                 fi\n\
                 if [ \"{ds}\" != \"xterm\" ] && [ -r /etc/X11/Xsession ]; then\n\
                   exec /bin/sh /etc/X11/Xsession {quoted_exec}\n\
                 elif [ \"{ds}\" != \"xterm\" ] && [ -x /etc/X11/xinit/Xsession ]; then\n\
                   exec /etc/X11/xinit/Xsession {raw_exec}\n\
                 else\n\
                   if [ -x /usr/bin/xrdb ]; then\n\
                     [ -r /etc/X11/Xresources ] && /usr/bin/xrdb -merge /etc/X11/Xresources >/dev/null 2>&1 || true\n\
                     [ -r \"$HOME/.Xresources\" ] && /usr/bin/xrdb -merge \"$HOME/.Xresources\" >/dev/null 2>&1 || true\n\
                   fi\n\
                   exec {raw_exec}\n\
                 fi",
                ds = spec.desktop_session,
                quoted_exec = quoted_exec,
                raw_exec = spec.exec_cmd,
            );
            (
                spec.xdg_current_desktop.clone(),
                spec.desktop_session.clone(),
                spec.xdg_current_desktop.clone(),
                tail,
            )
        }
    };

    let pinyin_block = if pinyin {
        "export XMODIFIERS='@im=fcitx'\n\
         export GTK_IM_MODULE='fcitx'\n\
         export QT_IM_MODULE='fcitx'\n"
    } else {
        ""
    };

    let xsession_body = format!(
        "#!/bin/sh\n\
         export HOME={home}\n\
         export USER={user}\n\
         export USERNAME={user}\n\
         export LOGNAME={user}\n\
         export SHELL={shell}\n\
         export LANG={lang}\n\
         export DISPLAY=':{display}'\n\
         export XAUTHORITY={auth}\n\
         if [ -n \"${{XB_ISOLATED_DBUS:-}}\" ]; then\n\
           export DBUS_SESSION_BUS_ADDRESS=\"$XB_ISOLATED_DBUS\"\n\
         fi\n\
         export XDG_RUNTIME_DIR={run_dir}\n\
         export XDG_CONFIG_HOME={cfg_dir}\n\
         export XDG_CACHE_HOME={cache_dir}\n\
         export XDG_SESSION_TYPE='x11'\n\
         export DESKTOP_SESSION={ds}\n\
         export GDMSESSION={ds}\n\
         export XDG_SESSION_DESKTOP={ds}\n\
         export XDG_CURRENT_DESKTOP={xdg_cur}\n\
         unset WAYLAND_DISPLAY XDG_SEAT XDG_SEAT_PATH XDG_SESSION_ID XDG_SESSION_PATH XDG_VTNR\n\
         {pinyin_block}\
         cd {home} || true\n\
         if [ -x /usr/bin/setxkbmap ]; then\n\
           if [ -r /etc/default/keyboard ]; then\n\
             (\n\
               . /etc/default/keyboard\n\
               if [ -n \"${{XKBLAYOUT:-}}\" ]; then\n\
                 /usr/bin/setxkbmap ${{XKBMODEL:+-model \"$XKBMODEL\"}} -layout \"$XKBLAYOUT\" ${{XKBVARIANT:+-variant \"$XKBVARIANT\"}} ${{XKBOPTIONS:+-option \"$XKBOPTIONS\"}} >/dev/null 2>&1 || true\n\
               fi\n\
             )\n\
           elif [ -r /etc/vconsole.conf ]; then\n\
             (\n\
               . /etc/vconsole.conf\n\
               LAYOUT=\"${{XKBLAYOUT:-${{KEYMAP%%-*}}}}\"\n\
               if [ -n \"$LAYOUT\" ]; then\n\
                 /usr/bin/setxkbmap -layout \"$LAYOUT\" >/dev/null 2>&1 || true\n\
               fi\n\
             )\n\
           fi\n\
         fi\n\
         {launch_tail}\n",
        home = sh_quote(&real.home.to_string_lossy()),
        user = sh_quote(&real.user),
        shell = sh_quote(&real.shell.to_string_lossy()),
        lang = sh_quote(&real.lang),
        display = display,
        auth = sh_quote(&auth.to_string_lossy()),
        run_dir = sh_quote(&run_dir.to_string_lossy()),
        cfg_dir = sh_quote(&cfg_dir.to_string_lossy()),
        cache_dir = sh_quote(&cache_dir.to_string_lossy()),
        ds = sh_quote(&desktop_session),
        xdg_cur = sh_quote(&xdg_current),
        pinyin_block = pinyin_block,
        launch_tail = launch_tail,
    );
    write_executable_script(&xsession_script, &xsession_body)?;

    let shell_name = real
        .shell
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("sh");
    let shell_str = sh_quote(&real.shell.to_string_lossy());
    let xs_str = sh_quote(&xsession_script.to_string_lossy());
    let invoke_line = match shell_name {
        "csh" | "tcsh" => format!(
            "exec {shell_str} -c \"if ( -r /etc/csh.login ) source /etc/csh.login; if ( -r ~/.login ) source ~/.login; exec {xs_str}\""
        ),
        "bash" | "zsh" | "ksh" | "mksh" | "fish" | "sh" | "dash" => {
            format!("exec {shell_str} -l -c \"exec {xs_str}\"")
        }
        _ => format!("exec /bin/sh -l -c \"exec {xs_str}\""),
    };
    let login_body = format!(
        "#!/bin/sh\n\
         export XB_ISOLATED_DBUS=\"${{DBUS_SESSION_BUS_ADDRESS:-}}\"\n\
         {invoke_line}\n"
    );
    write_executable_script(&login_script, &login_body)?;
    Ok((desktop_label, login_script))
}

fn command(
    program: &Path,
    session_dir: &Path,
    real_user: Option<&RealUser>,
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
        .open(session_dir.join(".run/session.log"))?;
    cmd.env_clear();
    if let Some(real) = real_user
        && real.home.is_dir()
    {
        // Minimal bootstrap environment: let the user's Login Shell (/etc/profile.d/*,
        // ~/.profile, ~/.cshrc) and the OS native Xsession/startxfce4 scripts populate
        // distro-authentic PATH, XDG_DATA_DIRS, XDG_CONFIG_DIRS, XDG_MENU_PREFIX, and
        // EDA Environment Modules across Ubuntu, Debian, RHEL, Rocky, and SLES.
        cmd.current_dir(&real.home)
            .env("HOME", &real.home)
            .env("USER", &real.user)
            .env("USERNAME", &real.user)
            .env("LOGNAME", &real.user)
            .env(
                "PATH",
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            )
            .env("LANG", &real.lang)
            .env("SHELL", &real.shell)
            .env("XDG_CONFIG_HOME", session_dir.join(".config"))
            .env("XDG_CACHE_HOME", session_dir.join(".cache"));
    } else {
        cmd.current_dir(session_dir)
            .env("HOME", session_dir)
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .env("SHELL", "/bin/bash")
            .env("XDG_DATA_DIRS", "/usr/local/share:/usr/share")
            .env("XDG_CONFIG_DIRS", session_dir.join(".config-defaults"))
            .env("XDG_CURRENT_DESKTOP", "XFCE");
    }
    cmd.env("DISPLAY", format!(":{display}"))
        .env("XAUTHORITY", auth)
        .env("XDG_RUNTIME_DIR", session_dir.join(".run"))
        .env("XDG_SESSION_TYPE", "x11")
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
            ".cache",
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
        let real_user = config.real_home.as_ref().filter(|u| u.home.is_dir());
        let exchange_base = if let Some(real) = real_user {
            let _ = ensure_private_directory(&real.home.join("Desktop"));
            ensure_private_directory(&real.home.join("X-Bridge/Inbox"))?;
            ensure_private_directory(&real.home.join("X-Bridge/Outbox"))?;
            let _ = seed_real_user_config(&home, &real.home);
            &real.home
        } else {
            &home
        };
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
            inbox: Arc::new(File::open(exchange_base.join("X-Bridge/Inbox"))?),
            outbox: Arc::new(File::open(exchange_base.join("X-Bridge/Outbox"))?),
        };
        let auth = home.join(".run/Xauthority");
        authority(&auth, display, &cookie)?;
        let size = config.size;
        let mut cmd = command(&config.server, &home, real_user, display, &auth, numa_node)?;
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
        if real_user.is_some() {
            // In real-home desktop mode, keep normal XFCE desktop autostarts so the
            // session matches native VNC/X11 XFCE, masking only screen lockers and
            // heavy background indexers inappropriate for virtual framebuffers.
            for blocked in [
                "light-locker.desktop",
                "xfce4-screensaver.desktop",
                "xscreensaver.desktop",
                "gnome-screensaver.desktop",
                "org.gnome.SettingsDaemon.ScreensaverProxy.desktop",
                "localsearch-3.desktop",
                "tracker-miner-fs-3.desktop",
            ] {
                fs::write(
                    home.join(".config/autostart").join(blocked),
                    "[Desktop Entry]\nType=Application\nName=Disabled\nHidden=true\n",
                )?;
            }
        } else {
            // libxfce4util can append its compiled-in system search path even
            // with XDG_CONFIG_DIRS set. Mask system desktop autostarts only inside
            // this synthetic test profile.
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
        }
        let settings = home.join(".config/xfce4/xfconf/xfce-perchannel-xml");
        fs::create_dir_all(&settings)?;
        if real_user.is_some() {
            fs::write(
                settings.join("xfce4-session.xml"),
                include_str!("../config/xfce4-session-user.xml"),
            )?;
            if !settings.join("xfwm4.xml").exists() {
                fs::write(
                    settings.join("xfwm4.xml"),
                    include_str!("../config/xfwm4.xml"),
                )?;
            }
            ensure_valid_xfce_desktop_xml(&settings)?;
        } else {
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
        }
        let mut run = command(
            Path::new("/usr/bin/dbus-run-session"),
            &home,
            real_user,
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
        let desktop_env = if let Some(real) = real_user {
            let target = config.desktop.resolve_target(false)?;
            let (label, login_entry) = build_real_user_session_scripts(
                &home,
                real,
                display,
                &auth,
                &target,
                config.pinyin,
            )?;
            run.env("XDG_CURRENT_DESKTOP", &label)
                .arg("--")
                .arg(login_entry);
            label
        } else {
            let target = config.desktop.resolve_target(true)?;
            match target {
                LaunchTarget::Script(script) => {
                    run.env("XDG_CURRENT_DESKTOP", "X-Bridge")
                        .arg("--")
                        .arg(script);
                    "X-Bridge".to_owned()
                }
                LaunchTarget::Xsession(spec) => {
                    let mut parts = spec.exec_cmd.split_whitespace();
                    let prog = parts.next().context("empty desktop command")?;
                    run.env("XDG_CURRENT_DESKTOP", &spec.xdg_current_desktop)
                        .arg("--")
                        .arg(prog);
                    for a in parts {
                        run.arg(a);
                    }
                    spec.xdg_current_desktop
                }
            }
        };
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

    #[test]
    fn xsession_desktop_parser_handles_desktop_names_exec_and_hidden() {
        let xfce = "\
[Desktop Entry]\n\
Name=Xfce Session\n\
Exec=sh\n\
DesktopNames=XFCE;\n\
Type=Application\n";
        let spec = parse_xsession_desktop_text("xfce", xfce).unwrap();
        assert_eq!(spec.desktop_session, "xfce");
        assert_eq!(spec.xdg_current_desktop, "XFCE");
        assert_eq!(spec.exec_cmd, "sh");

        let multi = "\
[Desktop Entry]\n\
Exec=/bin/sh --version\n\
DesktopNames=GNOME-Flashback;GNOME;\n";
        let spec2 = parse_xsession_desktop_text("gnome-flashback-metacity", multi).unwrap();
        assert_eq!(spec2.xdg_current_desktop, "GNOME-Flashback:GNOME");
        assert_eq!(spec2.exec_cmd, "/bin/sh --version");

        let hidden = "[Desktop Entry]\nExec=sh\nHidden=true\n";
        assert!(parse_xsession_desktop_text("hidden", hidden).is_none());

        let default_placeholder = "[Desktop Entry]\nExec=default\n";
        assert!(parse_xsession_desktop_text("lightdm-xsession", default_placeholder).is_none());
    }

    #[test]
    fn shell_single_quoting_escapes_embedded_quotes_safely() {
        assert_eq!(sh_quote("/home/otao"), "'/home/otao'");
        assert_eq!(sh_quote("a'b"), "'a'\\''b'");
    }
}
