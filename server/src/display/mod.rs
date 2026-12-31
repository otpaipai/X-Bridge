//! Managed Xvfb and its private capture/control handles. This module never
//! uses the inherited DISPLAY, authority file, desktop bus or default home.
mod catalog;
mod numa;
mod seed;
mod slot;
mod supervisor;
mod wake;
mod x11;
mod xauth;

use anyhow::{Context, Result, ensure};
pub use catalog::{DesktopMode, DesktopSession, Launch, RealUser};
#[allow(unused_imports)]
pub use catalog::{ProfileOption, XsessionSpec};
pub use numa::{NumaMode, NumaPolicy};
#[allow(unused_imports)]
pub use seed::sweep_orphan_profiles;
#[cfg(test)]
pub(crate) use supervisor::ProfileCleanup;
pub(crate) use supervisor::fallback_utf8_locale;
pub use wake::Wake;

use catalog::LaunchTarget;
use seed::{
    build_real_user_session_scripts, ensure_private_directory, is_plasma_desktop,
    private_directory, seed_autostarts, seed_real_user_config, seed_xfce_settings,
    sweep_orphan_profiles_once, write_lock_screen_guards,
};
use slot::Slot;
pub(crate) use slot::env_flag_enabled;
use std::{
    collections::BTreeSet,
    fs::{self, File},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
#[cfg(not(test))]
use supervisor::ProfileCleanup;
use supervisor::{
    Group, RuntimeFiles, X11SocketCleanup, command, connect, launch_xvfb_displayfd,
    launch_xvfb_fallback,
};
use x11::{
    DisplayAtoms, WheelPacing, XkbLockSync, fetch_cursor, release_all, send_input_batch,
    set_assistants_property,
};
use x11rb::{
    connection::Connection,
    protocol::{
        xfixes::{ConnectionExt as _, CursorNotifyMask},
        xproto::{ConnectionExt as _, ImageFormat},
        xtest::ConnectionExt as _,
    },
    rust_connection::RustConnection,
};
use xauth::{RealHomeXauthGuard, authority, authority_wildcard};
use xb_capture::Capture;
use xb_protocol::{
    Size,
    control::Id,
    live::{CursorShape, Input},
};

/// Input state has a single serial order, independent of capture and XFixes.
/// The only nested lock order is Display -> Injector. An input worker must
/// release its guard before inspecting the display or session registry.
pub(crate) struct Injector {
    conn: RustConnection,
    root: u32,
    keys: BTreeSet<u8>,
    buttons: BTreeSet<u8>,
    wheel: WheelPacing,
    xkb: XkbLockSync,
}

impl Injector {
    pub fn input(&mut self, events: &[Input]) -> Result<()> {
        send_input_batch(
            &self.conn,
            self.root,
            &mut self.buttons,
            &mut self.keys,
            &mut self.wheel,
            &mut self.xkb,
            events,
        )
    }

    pub fn release(&mut self) -> Result<()> {
        release_all(
            &self.conn,
            self.root,
            &mut self.buttons,
            &mut self.keys,
            &mut self.wheel,
        )
    }
}

pub struct Display {
    // Declaration order ensures:
    // 1. desktop stops first
    // 2. ~/.Xauthority entry is removed while our Xvfb still reserves :display_num
    // 3. Xvfb stops
    // 4. stale /tmp/.X<N>-lock & /tmp/.X11-unix/X<N> left by SIGKILL are unlinked
    // 5. runtime files and owned profile directory are cleaned strictly after
    //    Xvfb/XFCE have exited and been waitpid'd
    desktop: Group,
    _xauth_sync: Option<RealHomeXauthGuard>,
    server: Group,
    _socket_cleanup: X11SocketCleanup,
    conn: RustConnection,
    slot: Slot,
    display_num: u32,
    capacity: Size,
    root: u32,
    pub(crate) injector: Arc<Mutex<Injector>>,
    atoms: DisplayAtoms,
    cursor_selected: bool,
    pixels: bool,
    audit: bool,
    _runtime_files: RuntimeFiles,
    pub folders: crate::files::Folders,
    pub desktop_info: xb_protocol::control::DesktopInfo,
    pub clipboard: crate::clipboard::Service,
    cleanup_dir: ProfileCleanup,
}

impl Display {
    pub fn launch(config: &Launch, id: Id) -> Result<Self> {
        sweep_orphan_profiles_once(&config.profiles);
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
        let _ = write_lock_screen_guards(&home)?;
        let real_user = config.real_home.as_ref().filter(|u| u.home.is_dir());
        if real_user.is_some() {
            let _ = fs::write(home.join(".xbridge-ephemeral"), b"1\n");
        }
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
        let run_dir = home.join(".run");
        let files = RuntimeFiles(File::open(&run_dir)?);
        let folders = crate::files::Folders {
            inbox: Arc::new(File::open(exchange_base.join("X-Bridge/Inbox"))?),
            outbox: Arc::new(File::open(exchange_base.join("X-Bridge/Outbox"))?),
        };
        let auth = run_dir.join("Xauthority");
        authority_wildcard(&auth, &cookie)?;
        let size = config.size;
        let (server_init, mut slot, display) =
            match launch_xvfb_displayfd(config, &home, real_user, &auth, numa_node) {
                Ok(ok) => ok,
                Err(err) => {
                    let log_txt =
                        fs::read_to_string(run_dir.join("session.log")).unwrap_or_default();
                    if log_txt.contains("Unrecognized option") && log_txt.contains("-displayfd") {
                        launch_xvfb_fallback(config, &home, real_user, &auth, &cookie, numa_node)?
                    } else {
                        return Err(err);
                    }
                }
            };
        // Bind socket_cleanup BEFORE server so reverse local drop order cleans up
        // stale sockets AFTER Xvfb stops if a later step in launch() fails.
        let socket_cleanup = X11SocketCleanup {
            display_num: display,
        };
        let mut server = server_init;
        authority(&auth, display, &cookie)?;
        fs::write(run_dir.join("display"), format!(":{display}\n"))?;
        let conn = connect(&mut server, display, &cookie)?;
        let xauth_sync =
            real_user.and_then(|real| RealHomeXauthGuard::sync_add(&real.home, display, &cookie));
        // Some window managers and CAD tools hold XGrabServer from press
        // until release. Our input X connection must remain dispatchable
        // during that grab or even a disconnect cannot release the button.
        conn.xtest_grab_control(true)?.check()?;
        let input_conn = connect(&mut server, display, &cookie)?;
        input_conn.xtest_grab_control(true)?.check()?;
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
        let atoms = DisplayAtoms::intern(&conn)?;
        conn.xfixes_query_version(5, 0)?.reply()?;
        if let Some(wake) = &mut slot.wake {
            wake.watch_events(conn.stream())?;
        }
        slot.resize(size)?;
        slot.capture(1, true, config.pixels, false)
            .context("checking live Xvfb ABI")?;
        seed_autostarts(&home, real_user.is_some())?;
        seed_xfce_settings(&home, real_user.is_some())?;
        let mut run = command(
            Path::new("/usr/bin/dbus-run-session"),
            &home,
            real_user,
            Some(display),
            &auth,
            numa_node,
        )?;
        if config.pinyin {
            // Keep the IM, its dictionaries and its bus in the new profile.
            // Do not inherit a host IM address or run cloud prediction.
            private_directory(&home.join(".config/fcitx5"))?;
            fs::write(
                home.join(".config/fcitx5/profile"),
                include_str!("../../config/fcitx5.profile"),
            )?;
            fs::write(
                home.join(".config/autostart/org.fcitx.Fcitx5.desktop"),
                "[Desktop Entry]\nType=Application\nName=Disabled\nHidden=true\n",
            )?;
            fs::write(
                home.join(".config/autostart/xbridge-pinyin.desktop"),
                include_str!("../../config/xbridge-pinyin.desktop"),
            )?;
            run.env("XMODIFIERS", "@im=fcitx")
                .env("GTK_IM_MODULE", "fcitx")
                .env("QT_IM_MODULE", "fcitx")
                .env("CLUTTER_IM_MODULE", "fcitx")
                .env("SDL_IM_MODULE", "fcitx");
        }
        let target = config
            .desktop
            .resolve_target(&run_dir, real_user.is_none())?;
        // gnome-session can keep running with only its welcome window when
        // Shell cannot start. Check the actual Xvfb, not the host display.
        if let LaunchTarget::Xsession(spec) = &target
            && spec.uses_gnome_shell()
        {
            let glx = conn.query_extension(b"GLX")?;
            let composite = conn.query_extension(b"Composite")?;
            ensure!(
                glx.reply()?.present,
                "GNOME Shell needs GLX on Xvfb. Check swrast_dri.so (mesa-dri-drivers on EL, libgl1-mesa-dri on Debian)"
            );
            ensure!(
                composite.reply()?.present,
                "GNOME Shell needs Composite on Xvfb. Enable composite=on for this profile"
            );
        }
        // Only a custom xstartup needs the longer probation. Built-in
        // desktop entries and generated profiles keep their usual latency.
        let startup_check = match (&target, &config.desktop) {
            (LaunchTarget::Script { .. }, DesktopSession::InlineScript { .. }) => 500,
            (LaunchTarget::Script { .. }, _) => 3000,
            _ => 0,
        };
        let desktop_env = if let Some(real) = real_user {
            let (label, login_entry) = build_real_user_session_scripts(
                &home,
                real,
                display,
                &auth,
                &target,
                config.pinyin,
            )?;
            if let LaunchTarget::Xsession(spec) = &target
                && is_plasma_desktop(&spec.desktop_session, &spec.xdg_current_desktop)
            {
                run.env("KWIN_COMPOSE", "N");
            }
            run.env("XDG_CURRENT_DESKTOP", &label)
                .arg("--")
                .arg(login_entry);
            label
        } else {
            match target {
                LaunchTarget::Script { label, path, .. } => {
                    run.env("XDG_CURRENT_DESKTOP", &label).arg("--").arg(path);
                    label
                }
                LaunchTarget::Xsession(spec) => {
                    let (prog, args) = spec
                        .exec_args
                        .split_first()
                        .context("empty desktop command")?;
                    if is_plasma_desktop(&spec.desktop_session, &spec.xdg_current_desktop) {
                        run.env("KWIN_COMPOSE", "N");
                    }
                    run.env("XDG_CURRENT_DESKTOP", &spec.xdg_current_desktop)
                        .arg("--")
                        .arg(prog);
                    for a in args {
                        run.arg(a);
                    }
                    spec.xdg_current_desktop
                }
            }
        };
        let desktop = Group::start(&mut run)?;
        if startup_check > 0 {
            // This is the blocking launch worker. Never publish a transient
            // desktop to a client or the cluster registry while probing it.
            desktop.check_startup(&server, std::time::Duration::from_millis(startup_check))?;
        }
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
            _xauth_sync: xauth_sync,
            server,
            _socket_cleanup: socket_cleanup,
            conn,
            slot,
            display_num: display,
            capacity: config.capacity,
            root,
            injector: Arc::new(Mutex::new(Injector {
                conn: input_conn,
                root,
                keys: BTreeSet::new(),
                buttons: BTreeSet::new(),
                wheel: WheelPacing {
                    gap_ms: config.wheel_gap_ms,
                    last: None,
                },
                xkb: XkbLockSync::Unprobed,
            })),
            atoms,
            cursor_selected: false,
            pixels: config.pixels,
            audit: config.audit,
            _runtime_files: files,
            folders,
            desktop_info: xb_protocol::control::DesktopInfo {
                id,
                node: String::new(),
                display,
                capacity: config.capacity,
                exchange: exchange_base
                    .join("X-Bridge")
                    .to_string_lossy()
                    .into_owned(),
                authority: auth.to_string_lossy().into_owned(),
            },
            clipboard,
            cleanup_dir: ProfileCleanup::empty(),
        })
    }

    #[allow(dead_code)]
    pub fn attach_cleanup_dir(&mut self, dir: PathBuf) {
        self.cleanup_dir.attach(dir);
    }

    #[allow(dead_code)]
    pub fn display_string(&self) -> String {
        format!(":{}", self.display_num)
    }

    pub fn finished(&self) -> bool {
        self.server.exited() == Ok(true) || self.desktop.exited() == Ok(true)
    }

    pub fn current_size(&self) -> Size {
        self.slot.size
    }

    pub fn set_assistants_property(&mut self, text: &str) {
        if self.finished() {
            return;
        }
        set_assistants_property(&self.conn, self.root, self.atoms, text);
    }

    pub fn resize(&mut self, size: Size) -> Result<Size> {
        if (size != self.slot.size || self.slot.has_pending_recovery())
            && size.w <= self.capacity.w
            && size.h <= self.capacity.h
        {
            // Freeze input until Xvfb has committed the new coordinate space.
            let mut input = self.injector.lock().unwrap();
            input.release()?;
            self.conn.get_input_focus()?.reply()?;
            self.slot.resize(size)?;
        }
        Ok(self.slot.size)
    }

    pub fn cursor(&mut self, reset: bool) -> Result<Option<CursorShape>> {
        fetch_cursor(&self.conn, self.root, &mut self.cursor_selected, reset)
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

    pub fn input(&self, events: &[Input]) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        self.injector.lock().unwrap().input(events)
    }

    pub fn release(&self) -> Result<()> {
        self.injector.lock().unwrap().release()
    }

    pub fn masks_enabled(&self) -> bool {
        self.slot.mask_capacity != 0
    }

    pub fn alpha_enabled(&self) -> bool {
        self.slot.alpha_capacity != 0
    }

    pub fn layers_enabled(&self) -> bool {
        self.slot.layer_capacity != 0
    }

    pub fn wake(&self) -> Option<Wake> {
        self.slot.wake.clone()
    }

    pub fn image_pool(&self) -> Option<xb_capture::ImagePool> {
        self.slot.image_pool()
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
