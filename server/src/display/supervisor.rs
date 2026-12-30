//! Process-group supervisor, `Xvfb -displayfd` launcher, `X11SocketCleanup`,
//! `RuntimeFiles`, and `ProfileCleanup` ownership.
use super::{
    catalog::{Launch, RealUser},
    numa::NumaPolicy,
    slot::Slot,
    xauth::authority,
};
use anyhow::{Context, Result, ensure};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{AtFlags, unlinkat},
    io::{Errno, FdFlags, fcntl_setfd, retry_on_intr},
    net::sockopt::socket_peercred,
    process::{
        Pid, Signal, WaitId, WaitIdOptions, getuid, kill_process_group, test_kill_process_group,
        waitid,
    },
};
use std::{
    fs::{self, File, OpenOptions},
    io::{PipeReader, Read},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{MetadataExt, OpenOptionsExt},
            net::UnixStream,
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};
use x11rb::{
    protocol::xtest::ConnectionExt as _,
    rust_connection::{DefaultStream, RustConnection},
};

pub(super) const WAIT: Duration = Duration::from_secs(4);

pub(super) struct Group(pub(super) Child);

impl Group {
    pub(super) fn start(cmd: &mut Command) -> Result<Self> {
        let child = cmd.process_group(0).spawn()?;
        Ok(Self(child))
    }

    // Keep the group leader waitable until the final signal. Reaping the
    // child here would allow its PID to be recycled before cleanup.
    pub(super) fn exited(&self) -> rustix::io::Result<bool> {
        let id = Pid::from_child(&self.0);
        let opts = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        Ok(retry_on_intr(|| waitid(WaitId::Pid(id), opts))?.is_some())
    }

    pub(super) fn check_startup(&self, server: &Self, grace: Duration) -> Result<()> {
        let start = Instant::now();
        loop {
            ensure!(
                !self.exited()?,
                "xstartup exited after {:?}. Keep the final desktop or terminal in the foreground (exec xterm)",
                start.elapsed()
            );
            server.alive()?;
            let remaining = grace.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Ok(());
            }
            thread::sleep(remaining.min(Duration::from_millis(25)));
        }
    }

    pub(super) fn alive(&self) -> Result<()> {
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
        while Instant::now() < deadline {
            // Reap the leader zombie once it exits so `test_kill_process_group`
            // reflects remaining live processes in the group; Linux holds the
            // PGID reference in the kernel until every group member exits.
            let _ = self.0.try_wait();
            if test_kill_process_group(pid) == Err(Errno::SRCH) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.0.try_wait();
        if test_kill_process_group(pid) != Err(Errno::SRCH) {
            let _ = kill_process_group(pid, Signal::KILL);
        }
        let _ = self.0.wait();
    }
}

// Keep a handle to the original directory even if the profile is renamed.
// This also covers a failed launch before a Display has been constructed.
pub(super) struct RuntimeFiles(pub(super) File);

impl Drop for RuntimeFiles {
    fn drop(&mut self) {
        for name in [
            "status",
            "display",
            "numa",
            "desktop",
            "Xauthority",
            "Xauthority.tmp",
            "ICEauthority",
            "xsession-errors",
            "xbridge-login.sh",
            "xbridge-xsession.sh",
            "xbridge-exec.sh",
            "xbridge-profile.sh",
            "xbridge-vgl.sh",
        ] {
            let _ = unlinkat(&self.0, name, AtFlags::empty());
        }
    }
}

/// Removes an ephemeral session profile directory on drop. Stored as the
/// **final** field of `Display` so `std::fs::remove_dir_all` executes strictly
/// after `desktop`, `_xauth_sync`, `server`, and `_socket_cleanup` have exited
/// and been reaped via `waitpid`.
pub(crate) struct ProfileCleanup(Option<PathBuf>);

impl ProfileCleanup {
    pub(crate) fn empty() -> Self {
        Self(None)
    }

    pub(crate) fn attach(&mut self, dir: PathBuf) {
        self.0 = Some(dir);
    }
}

impl Drop for ProfileCleanup {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

pub(super) fn is_pid_alive_for_uid(pid: u32, uid: u32) -> bool {
    if pid <= 1 {
        return false;
    }
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    let Ok(meta) = fs::symlink_metadata(&proc_dir) else {
        return false;
    };
    if meta.uid() != uid {
        return false;
    }
    if let Ok(status) = fs::read_to_string(proc_dir.join("status")) {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("State:") {
                return !rest.trim_start().starts_with('Z');
            }
        }
    }
    true
}

pub(super) fn unlink_stale_x11_endpoints(display_num: u32, my_uid: u32) {
    let lock_path = PathBuf::from(format!("/tmp/.X{display_num}-lock"));
    if let Ok(meta) = fs::symlink_metadata(&lock_path)
        && meta.uid() == my_uid
    {
        let foreign_live = fs::read_to_string(&lock_path)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .is_some_and(|pid| is_pid_alive_for_uid(pid, my_uid));
        if !foreign_live {
            let _ = fs::remove_file(&lock_path);
        }
    }
    let sock_path = PathBuf::from(format!("/tmp/.X11-unix/X{display_num}"));
    if let Ok(meta) = fs::symlink_metadata(&sock_path)
        && meta.uid() == my_uid
        && UnixStream::connect(&sock_path).is_err()
    {
        let _ = fs::remove_file(&sock_path);
    }
}

pub(super) struct X11SocketCleanup {
    pub(super) display_num: u32,
}

impl Drop for X11SocketCleanup {
    fn drop(&mut self) {
        unlink_stale_x11_endpoints(self.display_num, getuid().as_raw());
    }
}

pub(crate) fn resolve_fallback_utf8_locale(locale_root: &Path) -> &'static str {
    if locale_root.join("C.UTF-8").exists() || locale_root.join("C.utf8").exists() {
        "C.UTF-8"
    } else if locale_root.join("en_US.utf8").exists()
        || locale_root.join("en_US.UTF-8").exists()
        || locale_root.join("locale-archive").exists()
    {
        "en_US.UTF-8"
    } else {
        "C"
    }
}

pub(crate) fn fallback_utf8_locale() -> &'static str {
    resolve_fallback_utf8_locale(Path::new("/usr/lib/locale"))
}

pub(super) fn command(
    program: &Path,
    session_dir: &Path,
    real_user: Option<&RealUser>,
    display: Option<u32>,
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
    let xdg_data_dirs = format!(
        "{}:/usr/local/share:/usr/share",
        session_dir.join(".local/share").display()
    );
    cmd.env_clear();
    cmd.env("TERM", "xterm-256color");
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
            .env("XDG_DATA_DIRS", &xdg_data_dirs)
            .env("XDG_CONFIG_HOME", session_dir.join(".config"))
            .env("XDG_CACHE_HOME", session_dir.join(".cache"));
    } else {
        cmd.current_dir(session_dir)
            .env("HOME", session_dir)
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("LANG", fallback_utf8_locale())
            .env("SHELL", "/bin/bash")
            .env("XDG_DATA_DIRS", &xdg_data_dirs)
            .env("XDG_CONFIG_DIRS", session_dir.join(".config-defaults"))
            .env("XDG_CURRENT_DESKTOP", "XFCE");
    }
    if let Some(d) = display {
        cmd.env("DISPLAY", format!(":{d}"));
    }
    cmd.env("XAUTHORITY", auth)
        .env("XDG_RUNTIME_DIR", session_dir.join(".run"))
        .env("ICEAUTHORITY", session_dir.join(".run/ICEauthority"))
        .env("ERRFILE", session_dir.join(".run/xsession-errors"))
        .env("XDG_SESSION_TYPE", "x11")
        // Keep software GLX for Xvfb and `opengl=auto` fallbacks; `xbridge-vgl.sh`
        // unsets these when VirtualGL is active and re-exports LIBGL_ALWAYS_SOFTWARE=1
        // for explicit `opengl=software`.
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

pub(super) fn read_displayfd(
    mut reader: PipeReader,
    server: &Group,
    timeout: Duration,
) -> Result<u32> {
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::with_capacity(16);
    loop {
        let now = Instant::now();
        ensure!(now < deadline, "timed out waiting for Xvfb -displayfd");
        let step = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(50));
        let ts: Timespec = step.try_into()?;
        let mut fds = [PollFd::new(&reader, PollFlags::IN)];
        retry_on_intr(|| poll(&mut fds, Some(&ts)))?;
        if fds[0].revents().is_empty() {
            server.alive()?;
            continue;
        }
        let mut byte = [0u8; 16];
        let n = reader.read(&mut byte)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&byte[..n]);
        ensure!(buf.len() <= 32, "oversized -displayfd response");
        if buf.contains(&b'\n') {
            break;
        }
    }
    let line = std::str::from_utf8(&buf).context("non-UTF8 -displayfd output")?;
    let trimmed = line.lines().next().unwrap_or("").trim();
    ensure!(!trimmed.is_empty(), "Xvfb exited before writing -displayfd");
    trimmed
        .parse::<u32>()
        .with_context(|| format!("invalid display number '{trimmed}' from -displayfd"))
}

pub(super) fn launch_xvfb_displayfd(
    config: &Launch,
    home: &Path,
    real_user: Option<&RealUser>,
    auth: &Path,
    numa_node: Option<u32>,
) -> Result<(Group, Slot, u32)> {
    static DISPLAYFD_SPAWN_LOCK: Mutex<()> = Mutex::new(());
    let (read_end, write_end) = std::io::pipe()?;
    let raw_wfd = write_end.as_raw_fd();
    ensure!(raw_wfd >= 3, "unexpected low pipe descriptor {raw_wfd}");
    let mut cmd = command(&config.server, home, real_user, None, auth, numa_node)?;
    if config.split {
        cmd.env("XB_SPLIT_COPIES", "1");
    }
    if !config.composite {
        cmd.args(["-extension", "COMPOSITE"]);
    }
    cmd.args(["-displayfd", &raw_wfd.to_string()])
        .args(["-nolisten", "tcp", "-noreset", "-s", "0", "-dpms", "-auth"])
        .arg(auth)
        .args(["-screen", "0"])
        .arg(format!("{}x{}x24", config.capacity.w, config.capacity.h))
        .arg("-nocursor");
    let slot = Slot::new(config.size, &mut cmd, config)?;
    let server = {
        let _guard = DISPLAYFD_SPAWN_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        fcntl_setfd(&write_end, FdFlags::empty())?;
        let started = Group::start(&mut cmd);
        drop(write_end);
        started?
    };
    drop(cmd);
    let display = read_displayfd(read_end, &server, WAIT)?;
    Ok((server, slot, display))
}

pub(super) fn launch_xvfb_fallback(
    config: &Launch,
    home: &Path,
    real_user: Option<&RealUser>,
    auth: &Path,
    cookie: &[u8; 16],
    numa_node: Option<u32>,
) -> Result<(Group, Slot, u32)> {
    let mut display = 0u32;
    for _ in 0..64 {
        let n = 300
            + (getrandom::u32().map_err(|_| anyhow::anyhow!("random source unavailable"))? % 2700);
        if fs::symlink_metadata(format!("/tmp/.X11-unix/X{n}")).is_err()
            && fs::symlink_metadata(format!("/tmp/.X{n}-lock")).is_err()
        {
            display = n;
            break;
        }
    }
    ensure!(display >= 300, "no available display number");
    authority(auth, display, cookie)?;
    let mut cmd = command(
        &config.server,
        home,
        real_user,
        Some(display),
        auth,
        numa_node,
    )?;
    if config.split {
        cmd.env("XB_SPLIT_COPIES", "1");
    }
    if !config.composite {
        cmd.args(["-extension", "COMPOSITE"]);
    }
    cmd.arg(format!(":{display}"))
        .args(["-nolisten", "tcp", "-noreset", "-s", "0", "-dpms", "-auth"])
        .arg(auth)
        .args(["-screen", "0"])
        .arg(format!("{}x{}x24", config.capacity.w, config.capacity.h))
        .arg("-nocursor");
    let slot = Slot::new(config.size, &mut cmd, config)?;
    let server = Group::start(&mut cmd)?;
    Ok((server, slot, display))
}

pub(super) fn connect(
    server: &mut Group,
    display: u32,
    cookie: &[u8; 16],
) -> Result<RustConnection> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::{catalog::temp_test_dir, seed::sh_quote};

    #[test]
    fn group_drop_waits_for_non_leader_pgid_children_on_sigterm() {
        let root = temp_test_dir("pgid");
        let done_file = root.join("flushed.txt");
        let script = format!(
            "python3 -c 'import signal, time, pathlib, sys; \
             signal.signal(signal.SIGTERM, lambda *a: (time.sleep(0.15), pathlib.Path(sys.argv[1]).write_text(\"ok\"), sys.exit(0))); \
             pathlib.Path(sys.argv[2]).write_text(\"ready\"); \
             time.sleep(10)' {} {} & exit 0",
            sh_quote(&done_file.to_string_lossy()),
            sh_quote(&root.join("ready.txt").to_string_lossy()),
        );
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(script);
        let group = Group::start(&mut cmd).unwrap();
        let wait_ready = Instant::now() + Duration::from_secs(2);
        while !root.join("ready.txt").exists() && Instant::now() < wait_ready {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(root.join("ready.txt").exists());
        // Ensure leader `/bin/sh` has already exited before drop!
        thread::sleep(Duration::from_millis(30));
        drop(group);
        assert_eq!(
            fs::read_to_string(&done_file).ok().as_deref(),
            Some("ok"),
            "Group::drop killed non-leader PGID child before SIGTERM flush completed"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn profile_cleanup_drops_after_group_exits() {
        struct Holder {
            _group: Group,
            _cleanup: ProfileCleanup,
        }
        let root = temp_test_dir("cleanup-order");
        let profile = root.join("ephem");
        fs::create_dir_all(&profile).unwrap();
        let existed_at_sigterm = root.join("existed.txt");
        let script = format!(
            "python3 -c 'import signal, pathlib, sys, time; \
             profile = pathlib.Path(sys.argv[1]); \
             out = pathlib.Path(sys.argv[2]); \
             signal.signal(signal.SIGTERM, lambda *a: (out.write_text(\"yes\" if profile.exists() else \"no\"), sys.exit(0))); \
             pathlib.Path(sys.argv[3]).write_text(\"ready\"); \
             time.sleep(10)' {} {} {}",
            sh_quote(&profile.to_string_lossy()),
            sh_quote(&existed_at_sigterm.to_string_lossy()),
            sh_quote(&root.join("ready.txt").to_string_lossy()),
        );
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(script);
        let mut cleanup = ProfileCleanup::empty();
        cleanup.attach(profile.clone());
        let holder = Holder {
            _group: Group::start(&mut cmd).unwrap(),
            _cleanup: cleanup,
        };
        let wait_ready = Instant::now() + Duration::from_secs(2);
        while !root.join("ready.txt").exists() && Instant::now() < wait_ready {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(root.join("ready.txt").exists());
        drop(holder);
        assert_eq!(
            fs::read_to_string(&existed_at_sigterm).ok().as_deref(),
            Some("yes"),
            "profile dir was removed before Group exited"
        );
        assert!(!profile.exists(), "ProfileCleanup did not remove dir");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fallback_utf8_locale_prefers_c_utf8_then_en_us() {
        let root = temp_test_dir("locale-fallback");
        assert_eq!(resolve_fallback_utf8_locale(&root), "C");

        fs::write(root.join("locale-archive"), b"").unwrap();
        assert_eq!(resolve_fallback_utf8_locale(&root), "en_US.UTF-8");

        fs::create_dir(root.join("C.utf8")).unwrap();
        assert_eq!(resolve_fallback_utf8_locale(&root), "C.UTF-8");

        let _ = fs::remove_dir_all(&root);
    }
}
