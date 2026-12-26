//! Managed Xvfb and its private capture/control handles. This module never
//! uses the inherited DISPLAY, authority file, desktop bus or default home.
mod numa;
mod wake;
use anyhow::{Context, Result, ensure};
pub use numa::{NumaMode, NumaPolicy};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{AtFlags, MemfdFlags, SealFlags, fcntl_add_seals, memfd_create, unlinkat},
    io::{Errno, FdFlags, fcntl_setfd, retry_on_intr},
    net::{AddressFamily, SocketFlags, SocketType, socketpair, sockopt::socket_peercred},
    process::{
        Pid, Signal, WaitId, WaitIdOptions, getgid, getuid, kill_process_group,
        test_kill_process_group, waitid,
    },
};
use std::{
    collections::BTreeSet,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{IoSlice, PipeReader, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt},
            net::UnixStream,
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};
pub use wake::Wake;
use x11rb::{
    connection::{Connection, RequestConnection},
    errors::ParseError,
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
    x11_utils::TryParse,
};
use xb_capture::{Capture, FORCED, HEADER_SIZE, IMAGE_OFFSET, OP_SIZE, PIXELS, scene::MAX_TREE};
use xb_protocol::{
    MAX_OPS, Size,
    control::Id,
    live::{CursorShape, Input},
};

const WAIT: Duration = Duration::from_secs(4);
#[allow(dead_code)]
const MAX_PROFILE_OPTIONS: usize = 32;
const MAX_PROFILE_ID_BYTES: usize = 32;
const MAX_PROFILE_LABEL_BYTES: usize = 64;
const MAX_COPY_DEPTH: usize = 8;

const REAL_HOME_BLOCKED_AUTOSTARTS: &[&str] = &[
    "light-locker.desktop",
    "xfce4-screensaver.desktop",
    "xscreensaver.desktop",
    "gnome-screensaver.desktop",
    "mate-screensaver.desktop",
    "org.gnome.SettingsDaemon.ScreensaverProxy.desktop",
    "xfce4-power-manager.desktop",
    "mate-power-manager.desktop",
    "localsearch-3.desktop",
    "tracker-miner-fs-3.desktop",
    "tracker-miner-fs.desktop",
    "baloo_file.desktop",
    "xiccd.desktop",
    "update-notifier.desktop",
    "spice-vdagent.desktop",
];

const MASKED_SCREENSAVER_DBUS_SERVICES: &[&str] = &[
    "org.xfce.ScreenSaver",
    "org.freedesktop.ScreenSaver",
    "org.mate.ScreenSaver",
    "org.gnome.ScreenSaver",
];

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileOption {
    pub id: String,
    pub label: String,
}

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
    pub name: String,
    pub desktop_session: String,
    pub xdg_current_desktop: String,
    pub exec_cmd: String,
    pub exec_args: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum DesktopSession {
    Auto {
        profiles: PathBuf,
        user_home: Option<PathBuf>,
    },
    Mode(DesktopMode),
    Script(PathBuf),
    Xsession(XsessionSpec),
    InlineScript {
        label: String,
        desktop_session: String,
        shell_body: String,
    },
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
        "/snap/bin",
        "/usr/libexec",
        "/usr/lib/xorg",
    ] {
        let candidate = Path::new(dir).join(prog);
        if candidate.is_file() && is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    if let Some(path_os) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_os) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join(prog);
            if candidate.is_file() && is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && (m.mode() & 0o111 != 0))
}

fn is_excluded_xsession_stem(stem: &str) -> bool {
    let lower = stem.to_ascii_lowercase();
    lower.contains("wayland")
        || lower.contains("compiz")
        || matches!(lower.as_str(), "default" | "custom")
}

fn unescape_desktop_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('s') => out.push(' '),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn strip_exec_field_codes(token: &str) -> Option<String> {
    let mut out = String::with_capacity(token.len());
    let mut stripped_code = false;
    let mut chars = token.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.next() {
                Some('%') => out.push('%'),
                Some(
                    'f' | 'F' | 'u' | 'U' | 'd' | 'D' | 'n' | 'N' | 'i' | 'c' | 'k' | 'v' | 'm',
                ) => {
                    stripped_code = true;
                }
                Some(other) => {
                    out.push('%');
                    out.push(other);
                }
                None => out.push('%'),
            }
        } else {
            out.push(c);
        }
    }
    if out.is_empty() && stripped_code {
        None
    } else {
        Some(out)
    }
}

fn tokenize_desktop_exec(raw: &str) -> Option<Vec<String>> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    // First apply Desktop Entry `string` escapes while preserving `\s`/`\t` inside
    // unquoted tokens so `Exec=/opt/my\sapp/bin` stays a single argument, and
    // handling both single-escaped `\"` and double-escaped `\\\"` inside quotes.
    let mut pre = String::with_capacity(raw.len());
    let mut in_quotes = false;
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                pre.push('"');
            }
            '\\' => match chars.next() {
                Some('s') => {
                    if in_quotes {
                        pre.push(' ');
                    } else {
                        pre.push_str("\\ ");
                    }
                }
                Some('n') => pre.push('\n'),
                Some('t') => {
                    if in_quotes {
                        pre.push('\t');
                    } else {
                        pre.push_str("\\\t");
                    }
                }
                Some('r') => pre.push('\r'),
                Some('\\') => pre.push('\\'),
                Some(other) => {
                    pre.push('\\');
                    pre.push(other);
                }
                None => return None,
            },
            other => pre.push(other),
        }
    }

    let mut raw_tokens = Vec::new();
    let mut cur = String::new();
    let mut has_tok = false;
    let mut quoted = false;
    let mut it = pre.chars();
    while let Some(c) = it.next() {
        if quoted {
            match c {
                '"' => quoted = false,
                '\\' => {
                    let escaped = it.next()?;
                    cur.push(escaped);
                }
                other => cur.push(other),
            }
        } else {
            match c {
                ' ' | '\t' => {
                    if has_tok {
                        raw_tokens.push(std::mem::take(&mut cur));
                        has_tok = false;
                    }
                }
                '"' => {
                    quoted = true;
                    has_tok = true;
                }
                '\\' => {
                    let escaped = it.next()?;
                    cur.push(escaped);
                    has_tok = true;
                }
                other => {
                    cur.push(other);
                    has_tok = true;
                }
            }
        }
    }
    if quoted {
        return None;
    }
    if has_tok {
        raw_tokens.push(cur);
    }

    let mut tokens = Vec::with_capacity(raw_tokens.len());
    for tok in raw_tokens {
        if tok.contains('\0') {
            return None;
        }
        if let Some(cleaned) = strip_exec_field_codes(&tok) {
            tokens.push(cleaned);
        }
    }
    (!tokens.is_empty()).then_some(tokens)
}

fn is_env_assignment(tok: &str) -> bool {
    let Some((key, _)) = tok.split_once('=') else {
        return false;
    };
    let mut bytes = key.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn resolve_exec_target_binary(tokens: &[String]) -> Option<PathBuf> {
    let mut idx = 0;
    while idx < tokens.len() && is_env_assignment(&tokens[idx]) {
        idx += 1;
    }
    let first = tokens.get(idx)?;
    let is_env_cmd = first == "env"
        || Path::new(first)
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s == "env");
    if is_env_cmd {
        find_in_std_path(first)?;
        idx += 1;
        while idx < tokens.len() {
            let arg = tokens[idx].as_str();
            if arg == "--" {
                idx += 1;
                break;
            }
            if matches!(arg, "-i" | "--ignore-environment" | "-0" | "--null") {
                idx += 1;
                continue;
            }
            if matches!(arg, "-u" | "--unset" | "-C" | "--chdir" | "-S") {
                idx += 2;
                continue;
            }
            if arg.starts_with("-u")
                || arg.starts_with("--unset=")
                || arg.starts_with("--chdir=")
                || arg.starts_with("-C")
                || arg.starts_with("-S")
            {
                idx += 1;
                continue;
            }
            if is_env_assignment(arg) {
                idx += 1;
                continue;
            }
            break;
        }
        while idx < tokens.len() && is_env_assignment(&tokens[idx]) {
            idx += 1;
        }
        let target = tokens.get(idx)?;
        find_in_std_path(target)
    } else {
        find_in_std_path(first)
    }
}

fn parse_xsession_desktop_text(stem: &str, text: &str) -> Option<XsessionSpec> {
    let mut in_entry = false;
    let mut hidden = false;
    let mut name_raw: Option<String> = None;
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
                "Name" if !val.is_empty() => name_raw = Some(unescape_desktop_string(val)),
                "Exec" if !val.is_empty() => exec_raw = Some(val.to_owned()),
                "TryExec" if !val.is_empty() => {
                    if val.chars().any(char::is_control) {
                        return None;
                    }
                    try_exec = Some(unescape_desktop_string(val));
                }
                "DesktopNames" if !val.is_empty() => {
                    desktop_names = Some(unescape_desktop_string(val));
                }
                _ => {}
            }
        }
    }
    if hidden {
        return None;
    }
    let exec_str = exec_raw?;
    let mut exec_args = tokenize_desktop_exec(&exec_str)?;
    if exec_args.len() == 1 && matches!(exec_args[0].as_str(), "default" | "custom") {
        return None;
    }
    if let Some(te) = &try_exec {
        find_in_std_path(te.trim())?;
    }
    resolve_exec_target_binary(&exec_args)?;
    if is_env_assignment(&exec_args[0]) {
        let env_bin = find_in_std_path("env")?;
        exec_args.insert(0, env_bin.to_string_lossy().into_owned());
    }
    let exec_cmd = exec_args.join(" ");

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

    let name = name_raw
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| stem.to_owned());

    Some(XsessionSpec {
        name,
        desktop_session: stem.to_owned(),
        xdg_current_desktop,
        exec_cmd,
        exec_args,
    })
}

fn make_builtin_spec(
    name: &str,
    desktop_session: &str,
    xdg_current_desktop: &str,
    prog: &str,
) -> XsessionSpec {
    XsessionSpec {
        name: name.to_owned(),
        desktop_session: desktop_session.to_owned(),
        xdg_current_desktop: xdg_current_desktop.to_owned(),
        exec_cmd: prog.to_owned(),
        exec_args: vec![prog.to_owned()],
    }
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
                    return Ok(make_builtin_spec("Xfce Session", "xfce", "XFCE", cmd));
                }
            }
            anyhow::bail!("--desktop xfce requires xfce4-session / startxfce4 to be installed")
        }
        DesktopMode::Mate => {
            if let Some(s) = load_xsession_by_stems(dir, &["mate"]) {
                return Ok(s);
            }
            if is_executable_file(Path::new("/usr/bin/mate-session")) {
                return Ok(make_builtin_spec(
                    "MATE",
                    "mate",
                    "MATE",
                    "/usr/bin/mate-session",
                ));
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
                return Ok(make_builtin_spec(
                    "GNOME",
                    "gnome",
                    "GNOME",
                    "/usr/bin/gnome-session",
                ));
            }
            anyhow::bail!("--desktop gnome requires /usr/bin/gnome-session to be installed")
        }
        DesktopMode::Openbox => {
            if let Some(s) = load_xsession_by_stems(dir, &["openbox"]) {
                return Ok(s);
            }
            if is_executable_file(Path::new("/usr/bin/openbox-session")) {
                return Ok(make_builtin_spec(
                    "Openbox",
                    "openbox",
                    "OPENBOX",
                    "/usr/bin/openbox-session",
                ));
            }
            anyhow::bail!("--desktop openbox requires /usr/bin/openbox-session to be installed")
        }
        DesktopMode::Xterm => {
            ensure!(
                is_executable_file(Path::new("/usr/bin/xterm")),
                "--desktop xterm requires /usr/bin/xterm to be installed"
            );
            Ok(make_builtin_spec(
                "Terminal Only (XTerm)",
                "xterm",
                "X-Bridge",
                "/usr/bin/xterm",
            ))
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
                        && !is_excluded_xsession_stem(stem)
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

fn validate_xstartup_for_ids(path: &Path, current_uid: u32, current_gid: u32) -> Result<PathBuf> {
    let canonical = path
        .canonicalize()
        .with_context(|| format!("xstartup script {}", path.display()))?;
    let m = fs::metadata(&canonical)?;
    ensure!(
        m.is_file(),
        "xstartup must be a regular file: {}",
        canonical.display()
    );
    ensure!(
        m.uid() == current_uid || m.uid() == 0,
        "xstartup must be owned by current user or root: {}",
        canonical.display()
    );
    ensure!(
        m.mode() & 0o111 != 0,
        "xstartup must be executable (chmod +x {})",
        canonical.display()
    );
    ensure!(
        m.mode() & 0o002 == 0,
        "xstartup must not be world-writable (chmod o-w {})",
        canonical.display()
    );
    if m.mode() & 0o020 != 0 {
        ensure!(
            m.gid() == current_gid || m.gid() == 0,
            "xstartup must not be group-writable by another group (chmod g-w {})",
            canonical.display()
        );
    }
    if let Some(parent) = canonical.parent() {
        let pm = fs::metadata(parent)
            .with_context(|| format!("xstartup parent directory {}", parent.display()))?;
        ensure!(
            pm.uid() == current_uid || pm.uid() == 0,
            "xstartup parent directory must be owned by current user or root: {}",
            parent.display()
        );
        ensure!(
            (pm.mode() & 0o002 == 0) || (pm.mode() & 0o1000 != 0),
            "xstartup parent directory must not be world-writable without sticky bit: {}",
            parent.display()
        );
    }
    Ok(canonical)
}

fn validate_xstartup(path: &Path) -> Result<PathBuf> {
    validate_xstartup_for_ids(path, getuid().as_raw(), getgid().as_raw())
}

fn xstartup_candidates(profiles: &Path, user_home: Option<&Path>) -> Vec<PathBuf> {
    let mut cands = Vec::with_capacity(3);
    if let Some(h) = user_home {
        cands.push(h.join(".config/xbridge/xstartup"));
    }
    cands.push(profiles.join("xstartup"));
    if user_home.is_some() {
        cands.push(PathBuf::from("/etc/xbridge/xstartup"));
    }
    cands
}

fn find_auto_xstartup(
    profiles: &Path,
    user_home: Option<&Path>,
    warn_on_invalid: bool,
) -> Option<PathBuf> {
    for candidate in xstartup_candidates(profiles, user_home) {
        if fs::symlink_metadata(&candidate).is_ok() {
            match validate_xstartup(&candidate) {
                Ok(valid) => return Some(valid),
                Err(err) => {
                    if warn_on_invalid {
                        eprintln!(
                            "warning: skipping invalid xstartup {}: {err:#}",
                            candidate.display()
                        );
                    }
                }
            }
        }
    }
    None
}

fn find_explicit_xstartup(profiles: &Path, user_home: Option<&Path>) -> Result<PathBuf> {
    for candidate in xstartup_candidates(profiles, user_home) {
        if fs::symlink_metadata(&candidate).is_ok() {
            return validate_xstartup(&candidate);
        }
    }
    validate_xstartup(&profiles.join("xstartup"))
}

fn is_valid_profile_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_PROFILE_ID_BYTES
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn sanitize_profile_label(raw: &str) -> Option<String> {
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    let truncated = truncate_utf8_bytes(trimmed, MAX_PROFILE_LABEL_BYTES).trim_end();
    (!truncated.is_empty()).then(|| truncated.to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AdminProfileAction {
    Exec(String),
    Desktop(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AdminProfileConf {
    id: String,
    label: String,
    action: AdminProfileAction,
}

fn strip_matching_quotes(val: &str) -> &str {
    if val.len() >= 2
        && ((val.starts_with('"') && val.ends_with('"'))
            || (val.starts_with('\'') && val.ends_with('\'')))
    {
        &val[1..val.len() - 1]
    } else {
        val
    }
}

fn parse_admin_profile_conf_text(default_id: &str, text: &str) -> Option<AdminProfileConf> {
    let mut id: Option<String> = None;
    let mut label: Option<String> = None;
    let mut exec_cmd: Option<String> = None;
    let mut desktop_ref: Option<String> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with('#')
            || line.starts_with(';')
            || (line.starts_with('[') && line.ends_with(']'))
        {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = strip_matching_quotes(v.trim()).trim();
        if val.is_empty() || val.contains('\0') {
            continue;
        }
        match key {
            "id" => id = Some(val.to_owned()),
            "label" => label = Some(val.to_owned()),
            "exec" => exec_cmd = Some(val.to_owned()),
            "desktop" => desktop_ref = Some(val.to_owned()),
            _ => {}
        }
    }

    let resolved_id = id.unwrap_or_else(|| default_id.to_owned());
    if !is_valid_profile_id(&resolved_id) || resolved_id == "auto" {
        return None;
    }
    let raw_label = label.unwrap_or_else(|| resolved_id.clone());
    let resolved_label = sanitize_profile_label(&raw_label)?;
    let action = if let Some(cmd) = exec_cmd {
        if cmd.chars().any(char::is_control) {
            return None;
        }
        AdminProfileAction::Exec(cmd)
    } else {
        let desk = desktop_ref?;
        if !is_valid_profile_id(&desk) {
            return None;
        }
        AdminProfileAction::Desktop(desk)
    };
    Some(AdminProfileConf {
        id: resolved_id,
        label: resolved_label,
        action,
    })
}

fn is_valid_root_owned_file_meta(uid: u32, mode: u32, is_file: bool) -> bool {
    is_file && uid == 0 && (mode & 0o022 == 0)
}

fn load_admin_profiles_from_dir(dir: &Path, require_root: bool) -> Vec<AdminProfileConf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    let mut out = Vec::new();
    for p in paths {
        if !p.extension().is_some_and(|e| e == "conf") {
            continue;
        }
        let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(meta) = fs::metadata(&p) else {
            continue;
        };
        if require_root && !is_valid_root_owned_file_meta(meta.uid(), meta.mode(), meta.is_file()) {
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        if let Ok(text) = fs::read_to_string(&p)
            && let Some(conf) = parse_admin_profile_conf_text(stem, &text)
        {
            out.push(conf);
        }
    }
    out
}

fn light_eda_script_body() -> Option<String> {
    if !is_executable_file(Path::new("/usr/bin/xfwm4")) {
        return None;
    }
    let term = if is_executable_file(Path::new("/usr/bin/xfce4-terminal")) {
        "/usr/bin/xfce4-terminal"
    } else if is_executable_file(Path::new("/usr/bin/xterm")) {
        "/usr/bin/xterm"
    } else {
        return None;
    };
    Some(format!("/usr/bin/xfwm4 --compositor=off &\nexec {term}"))
}

#[allow(dead_code)]
fn scan_installed_xsession_specs(xsessions_dir: &Path) -> Vec<(String, XsessionSpec)> {
    let Ok(entries) = fs::read_dir(xsessions_dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    let mut out = Vec::new();
    for p in paths {
        if !p.extension().is_some_and(|e| e == "desktop") {
            continue;
        }
        let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if !is_valid_profile_id(stem) || is_excluded_xsession_stem(stem) {
            continue;
        }
        if let Ok(text) = fs::read_to_string(&p)
            && let Some(spec) = parse_xsession_desktop_text(stem, &text)
        {
            out.push((stem.to_owned(), spec));
        }
    }
    out
}

fn resolve_named_xsession_or_mode(xsessions_dir: &Path, id: &str) -> Result<DesktopSession> {
    ensure!(
        !is_excluded_xsession_stem(id),
        "desktop session '{id}' is excluded on virtual X11 displays"
    );
    match id {
        "xfce" => {
            let _ = resolve_xsession_spec(DesktopMode::Xfce)?;
            return Ok(DesktopSession::Mode(DesktopMode::Xfce));
        }
        "mate" => {
            let _ = resolve_xsession_spec(DesktopMode::Mate)?;
            return Ok(DesktopSession::Mode(DesktopMode::Mate));
        }
        "gnome" => {
            let _ = resolve_xsession_spec(DesktopMode::Gnome)?;
            return Ok(DesktopSession::Mode(DesktopMode::Gnome));
        }
        "openbox" => {
            let _ = resolve_xsession_spec(DesktopMode::Openbox)?;
            return Ok(DesktopSession::Mode(DesktopMode::Openbox));
        }
        "xterm" => {
            let _ = resolve_xsession_spec(DesktopMode::Xterm)?;
            return Ok(DesktopSession::Mode(DesktopMode::Xterm));
        }
        _ => {}
    }
    let desktop_file = xsessions_dir.join(format!("{id}.desktop"));
    if let Ok(text) = fs::read_to_string(&desktop_file)
        && let Some(spec) = parse_xsession_desktop_text(id, &text)
    {
        return Ok(DesktopSession::Xsession(spec));
    }
    anyhow::bail!("unknown or unavailable desktop profile '{id}'")
}

enum LaunchTarget {
    Script {
        label: String,
        desktop_session: String,
        path: PathBuf,
    },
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
                if find_auto_xstartup(profiles, user_home, true).is_none() {
                    let _ = resolve_xsession_spec(DesktopMode::Auto)?;
                }
                Ok(Self::Auto {
                    profiles: profiles.to_path_buf(),
                    user_home: user_home.map(Path::to_path_buf),
                })
            }
            DesktopMode::Xstartup => Ok(Self::Script(find_explicit_xstartup(profiles, user_home)?)),
            other => {
                let _ = resolve_xsession_spec(other)?;
                Ok(Self::Mode(other))
            }
        }
    }

    fn resolve_target(&self, run_dir: &Path, sandbox_only: bool) -> Result<LaunchTarget> {
        match self {
            Self::Script(path) => Ok(LaunchTarget::Script {
                label: "X-Bridge".to_owned(),
                desktop_session: "xbridge".to_owned(),
                path: validate_xstartup(path)?,
            }),
            Self::InlineScript {
                label,
                desktop_session,
                shell_body,
            } => {
                let script_path = run_dir.join("xbridge-profile.sh");
                write_executable_script(&script_path, &format!("#!/bin/sh\n{shell_body}\n"))?;
                Ok(LaunchTarget::Script {
                    label: label.clone(),
                    desktop_session: desktop_session.clone(),
                    path: script_path,
                })
            }
            Self::Xsession(spec) => {
                if sandbox_only
                    && spec.desktop_session == "xfce"
                    && is_executable_file(Path::new("/usr/bin/xfce4-session"))
                {
                    return Ok(LaunchTarget::Xsession(make_builtin_spec(
                        &spec.name,
                        "xfce",
                        "XFCE",
                        "/usr/bin/xfce4-session",
                    )));
                }
                Ok(LaunchTarget::Xsession(spec.clone()))
            }
            Self::Auto {
                profiles,
                user_home,
            } => {
                let home_opt = if sandbox_only {
                    None
                } else {
                    user_home.as_deref()
                };
                if let Some(script) = find_auto_xstartup(profiles, home_opt, true) {
                    return Ok(LaunchTarget::Script {
                        label: "X-Bridge".to_owned(),
                        desktop_session: "xbridge".to_owned(),
                        path: script,
                    });
                }
                if sandbox_only && is_executable_file(Path::new("/usr/bin/xfce4-session")) {
                    return Ok(LaunchTarget::Xsession(make_builtin_spec(
                        "Xfce Session",
                        "xfce",
                        "XFCE",
                        "/usr/bin/xfce4-session",
                    )));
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
                Ok(LaunchTarget::Xsession(make_builtin_spec(
                    "Xfce Session",
                    "xfce",
                    "XFCE",
                    "/usr/bin/xfce4-session",
                )))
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

impl Launch {
    #[allow(dead_code)]
    pub fn available_profiles(&self) -> Vec<ProfileOption> {
        self.available_profiles_in(
            Path::new("/etc/xbridge/profiles.d"),
            Path::new("/usr/share/xsessions"),
            true,
        )
    }

    #[allow(dead_code)]
    fn available_profiles_in(
        &self,
        profiles_d: &Path,
        xsessions_dir: &Path,
        require_root_conf: bool,
    ) -> Vec<ProfileOption> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        let mut push = |id: String, raw_label: &str| {
            if out.len() >= MAX_PROFILE_OPTIONS || !is_valid_profile_id(&id) {
                return;
            }
            let Some(label) = sanitize_profile_label(raw_label) else {
                return;
            };
            if seen.insert(id.clone()) {
                out.push(ProfileOption { id, label });
            }
        };

        // 1) Default auto profile
        push("auto".to_owned(), "Default Desktop (Auto)");

        // 2) Admin profiles in /etc/xbridge/profiles.d/*.conf
        for conf in load_admin_profiles_from_dir(profiles_d, require_root_conf) {
            let usable = match &conf.action {
                AdminProfileAction::Exec(cmd) => !cmd.trim().is_empty(),
                AdminProfileAction::Desktop(desk) => {
                    resolve_named_xsession_or_mode(xsessions_dir, desk).is_ok()
                }
            };
            if usable {
                push(conf.id, &conf.label);
            }
        }

        // 3) Installed /usr/share/xsessions/*.desktop entries
        for (stem, spec) in scan_installed_xsession_specs(xsessions_dir) {
            push(stem, &spec.name);
        }

        // 4) Lightweight EDA (xfwm4 + terminal)
        if light_eda_script_body().is_some() {
            push("light-eda".to_owned(), "Lightweight EDA (xfwm4 + terminal)");
        }

        // 5) Terminal Only (XTerm)
        if is_executable_file(Path::new("/usr/bin/xterm")) {
            push("xterm".to_owned(), "Terminal Only (XTerm)");
        }

        // 6) Custom Script (xstartup)
        let has_xstartup = match &self.desktop {
            DesktopSession::Script(p) => validate_xstartup(p).is_ok(),
            _ => find_auto_xstartup(
                &self.profiles,
                self.real_home.as_ref().map(|u| u.home.as_path()),
                false,
            )
            .is_some(),
        };
        if has_xstartup {
            push("xstartup".to_owned(), "Custom Script (xstartup)");
        }

        out
    }

    pub fn with_profile(&self, profile_id: Option<&str>) -> Result<Self> {
        self.with_profile_in(
            profile_id,
            Path::new("/etc/xbridge/profiles.d"),
            Path::new("/usr/share/xsessions"),
            true,
        )
    }

    fn with_profile_in(
        &self,
        profile_id: Option<&str>,
        profiles_d: &Path,
        xsessions_dir: &Path,
        require_root_conf: bool,
    ) -> Result<Self> {
        let pid = profile_id.map(str::trim).unwrap_or("");
        if pid.is_empty() || pid == "auto" {
            return Ok(self.clone());
        }
        ensure!(
            is_valid_profile_id(pid),
            "invalid desktop profile id '{pid}'"
        );

        let mut cloned = self.clone();

        for conf in load_admin_profiles_from_dir(profiles_d, require_root_conf) {
            if conf.id == pid {
                cloned.desktop = match conf.action {
                    AdminProfileAction::Exec(shell_body) => DesktopSession::InlineScript {
                        label: "X-Bridge".to_owned(),
                        desktop_session: conf.id,
                        shell_body,
                    },
                    AdminProfileAction::Desktop(desk) => {
                        resolve_named_xsession_or_mode(xsessions_dir, &desk)?
                    }
                };
                return Ok(cloned);
            }
        }

        match pid {
            "light-eda" => {
                let shell_body = light_eda_script_body().ok_or_else(|| {
                    anyhow::anyhow!(
                        "desktop profile 'light-eda' requires /usr/bin/xfwm4 and xfce4-terminal or xterm"
                    )
                })?;
                cloned.desktop = DesktopSession::InlineScript {
                    label: "X-Bridge".to_owned(),
                    desktop_session: "light-eda".to_owned(),
                    shell_body,
                };
                return Ok(cloned);
            }
            "xterm" => {
                let _ = resolve_xsession_spec(DesktopMode::Xterm)?;
                cloned.desktop = DesktopSession::Mode(DesktopMode::Xterm);
                return Ok(cloned);
            }
            "xstartup" => {
                let script = match &self.desktop {
                    DesktopSession::Script(existing) => validate_xstartup(existing)?,
                    _ => find_explicit_xstartup(
                        &self.profiles,
                        self.real_home.as_ref().map(|u| u.home.as_path()),
                    )?,
                };
                cloned.desktop = DesktopSession::Script(script);
                return Ok(cloned);
            }
            _ => {}
        }

        cloned.desktop = resolve_named_xsession_or_mode(xsessions_dir, pid)?;
        Ok(cloned)
    }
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
struct RuntimeFiles(File);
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

fn write_authority_record(out: &mut File, display_field: &[u8], cookie: &[u8; 16]) -> Result<()> {
    out.write_all(&0xffffu16.to_be_bytes())?; // FamilyWild on a local-only X server
    for field in [&[][..], display_field, b"MIT-MAGIC-COOKIE-1", cookie] {
        out.write_all(&(field.len() as u16).to_be_bytes())?;
        out.write_all(field)?;
    }
    Ok(())
}

fn authority_wildcard(file: &Path, cookie: &[u8; 16]) -> Result<()> {
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(file)?;
    write_authority_record(&mut out, b"", cookie)?;
    out.sync_all()?;
    Ok(())
}

fn authority(file: &Path, display: u32, cookie: &[u8; 16]) -> Result<()> {
    let tmp = file.with_file_name("Xauthority.tmp");
    let _ = fs::remove_file(&tmp);
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let disp_str = display.to_string();
    write_authority_record(&mut out, disp_str.as_bytes(), cookie)?;
    out.sync_all()?;
    drop(out);
    fs::rename(&tmp, file)?;
    Ok(())
}

fn write_lock_screen_guards(session_dir: &Path) -> Result<PathBuf> {
    let xdg_data_dir = session_dir.join(".local/share");
    ensure_private_directory(&xdg_data_dir.join("applications"))?;
    ensure_private_directory(&xdg_data_dir.join("dbus-1/services"))?;
    fs::write(
        xdg_data_dir.join("applications/xfce4-lock-screen.desktop"),
        "[Desktop Entry]\nType=Application\nName=Lock Screen\nExec=/bin/true\nHidden=true\nNoDisplay=true\n",
    )?;
    for svc in MASKED_SCREENSAVER_DBUS_SERVICES {
        fs::write(
            xdg_data_dir
                .join("dbus-1/services")
                .join(format!("{svc}.service")),
            format!("[D-BUS Service]\nName={svc}\nExec=/bin/true\n"),
        )?;
    }
    Ok(xdg_data_dir)
}

fn is_pid_alive_for_uid(pid: u32, uid: u32) -> bool {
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

fn unlink_stale_x11_endpoints(display_num: u32, my_uid: u32) {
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

struct X11SocketCleanup {
    display_num: u32,
}

impl Drop for X11SocketCleanup {
    fn drop(&mut self) {
        unlink_stale_x11_endpoints(self.display_num, getuid().as_raw());
    }
}

fn local_hostname() -> Option<String> {
    for path in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
        if let Ok(raw) = fs::read_to_string(path) {
            let trimmed = raw.trim();
            if !trimmed.is_empty()
                && !trimmed
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace() || c == '/')
            {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn run_xauth_stdin(xauth_bin: &Path, xauth_file: &Path, script: &str) -> bool {
    for attempt in 0..3 {
        let child = Command::new(xauth_bin)
            .args(["-q", "-f"])
            .arg(xauth_file)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = child else {
            return false;
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(script.as_bytes());
        }
        let deadline = Instant::now() + Duration::from_millis(1200);
        let mut ok = false;
        let mut finished = false;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(status)) => {
                    ok = status.success();
                    finished = true;
                    break;
                }
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(_) => {
                    finished = true;
                    break;
                }
            }
        }
        if !finished {
            let _ = child.kill();
            let _ = child.wait();
        }
        if ok {
            return true;
        }
        if attempt < 2 {
            thread::sleep(Duration::from_millis(50));
        }
    }
    false
}

struct RealHomeXauthGuard {
    xauth_bin: PathBuf,
    xauth_file: PathBuf,
    display_num: u32,
    hostname: Option<String>,
}

impl RealHomeXauthGuard {
    fn sync_add(real_home: &Path, display_num: u32, cookie: &[u8; 16]) -> Option<Self> {
        let my_uid = getuid().as_raw();
        let meta = fs::symlink_metadata(real_home).ok()?;
        if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != my_uid {
            return None;
        }
        let xauth_file = real_home.join(".Xauthority");
        match fs::symlink_metadata(&xauth_file) {
            Ok(xm) => {
                if xm.file_type().is_symlink() || !xm.is_file() || xm.uid() != my_uid {
                    return None;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let _ = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&xauth_file)
                    .ok()?;
            }
            Err(_) => return None,
        }
        let xauth_bin = find_in_std_path("xauth")?;
        let hex: String = cookie.iter().map(|b| format!("{b:02x}")).collect();
        let hostname = local_hostname();
        let mut cmds = format!("add :{display_num} MIT-MAGIC-COOKIE-1 {hex}\n");
        if let Some(h) = &hostname {
            cmds.push_str(&format!(
                "add {h}/unix:{display_num} MIT-MAGIC-COOKIE-1 {hex}\n"
            ));
        }
        if !run_xauth_stdin(&xauth_bin, &xauth_file, &cmds) {
            return None;
        }
        Some(Self {
            xauth_bin,
            xauth_file,
            display_num,
            hostname,
        })
    }
}

impl Drop for RealHomeXauthGuard {
    fn drop(&mut self) {
        let my_uid = getuid().as_raw();
        let Ok(xm) = fs::symlink_metadata(&self.xauth_file) else {
            return;
        };
        if xm.file_type().is_symlink() || !xm.is_file() || xm.uid() != my_uid {
            return;
        }
        let mut cmds = format!("remove :{}\n", self.display_num);
        if let Some(h) = &self.hostname {
            cmds.push_str(&format!("remove {h}/unix:{}\n", self.display_num));
        }
        let _ = run_xauth_stdin(&self.xauth_bin, &self.xauth_file, &cmds);
    }
}

fn parse_orphan_status(dir: &Path) -> Option<(u32, u32)> {
    let text = fs::read_to_string(dir.join(".run/status")).ok()?;
    let mut parts = text.split_whitespace();
    let display = parts.next()?.parse::<u32>().ok()?;
    let xvfb_pid = parts.next()?.parse::<u32>().ok()?;
    Some((display, xvfb_pid))
}

fn parse_orphan_display(dir: &Path) -> Option<u32> {
    let text = fs::read_to_string(dir.join(".run/display")).ok()?;
    text.trim().strip_prefix(':')?.parse::<u32>().ok()
}

/// Non-destructively remove leftover `<profiles_root>/xb-rh-*` or crashed/ephemeral
/// `<profiles_root>/<32-hex>` runtime directories whose `Xvfb` PID is no longer alive.
/// Never touches a user's real `$HOME` or symlinks.
#[allow(dead_code)]
pub fn sweep_orphan_profiles(profiles_root: &Path) {
    let my_uid = getuid().as_raw();
    let Ok(root_meta) = fs::symlink_metadata(profiles_root) else {
        return;
    };
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() || root_meta.uid() != my_uid {
        return;
    }
    if let Some(env_home) = std::env::var_os("HOME").map(PathBuf::from)
        && !env_home.as_os_str().is_empty()
        && (profiles_root == env_home
            || (profiles_root.canonicalize().ok() == env_home.canonicalize().ok()
                && env_home.canonicalize().is_ok()))
    {
        return;
    }
    let Ok(entries) = fs::read_dir(profiles_root) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || meta.uid() != my_uid {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let is_xb_rh = name.starts_with("xb-rh-");
        let is_hex32 = name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit());
        if !is_xb_rh && !is_hex32 {
            continue;
        }
        let status_info = parse_orphan_status(&path);
        if let Some((_, xvfb_pid)) = status_info
            && is_pid_alive_for_uid(xvfb_pid, my_uid)
        {
            continue;
        }
        let is_ephemeral_or_crashed = is_xb_rh
            || status_info.is_some()
            || path.join(".xbridge-ephemeral").exists()
            || path.join(".run/xbridge-login.sh").exists();
        if !is_ephemeral_or_crashed {
            continue;
        }
        if let Some(disp) = status_info
            .map(|(d, _)| d)
            .or_else(|| parse_orphan_display(&path))
        {
            unlink_stale_x11_endpoints(disp, my_uid);
        }
        let _ = fs::remove_dir_all(&path);
    }
}

fn sweep_orphan_profiles_once(profiles_root: &Path) {
    static SWEPT: OnceLock<Mutex<BTreeSet<PathBuf>>> = OnceLock::new();
    let set = SWEPT.get_or_init(|| Mutex::new(BTreeSet::new()));
    if set
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(profiles_root.to_path_buf())
    {
        sweep_orphan_profiles(profiles_root);
    }
}
fn ensure_private_directory(path: &Path) -> Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    Ok(())
}

fn copy_tree_bounded(src: &Path, dst: &Path, budget: &mut usize) -> Result<()> {
    copy_tree_bounded_inner(src, dst, budget, 0)
}

fn ensure_owner_writable_file(path: &Path, base_mode: u32) {
    let mode = (base_mode & 0o777) | 0o600;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

fn copy_tree_bounded_inner(src: &Path, dst: &Path, budget: &mut usize, depth: usize) -> Result<()> {
    if depth > MAX_COPY_DEPTH || *budget == 0 {
        return Ok(());
    }
    let Ok(src_meta) = fs::metadata(src) else {
        return Ok(());
    };
    if !src_meta.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dst)?;
    if let Ok(dm) = fs::metadata(dst) {
        let _ = fs::set_permissions(dst, fs::Permissions::from_mode((dm.mode() & 0o777) | 0o700));
    }
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let Ok(meta) = fs::metadata(&from) else {
            continue;
        };
        let to = dst.join(entry.file_name());
        if meta.is_dir() {
            if depth < MAX_COPY_DEPTH {
                copy_tree_bounded_inner(&from, &to, budget, depth + 1)?;
            }
        } else if meta.is_file() {
            let len = meta.len() as usize;
            if len <= 2 * 1024 * 1024 && len <= *budget {
                *budget -= len;
                if let Ok(existing) = fs::symlink_metadata(&to)
                    && (existing.mode() & 0o200 == 0)
                {
                    let _ = fs::remove_file(&to);
                }
                if fs::copy(&from, &to).is_ok() {
                    ensure_owner_writable_file(&to, meta.mode());
                }
            }
        }
    }
    Ok(())
}

fn xml_unescape(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn xml_escape_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\'', "&apos;")
}

fn find_property_span(xml: &str, prop_name: &str) -> Option<(usize, usize)> {
    let needle_dq = format!("name=\"{prop_name}\"");
    let mut search_from = 0;
    while let Some(rel) = xml[search_from..].find(&needle_dq) {
        let attr_pos = search_from + rel;
        let Some(tag_start) = xml[..attr_pos].rfind("<property") else {
            search_from = attr_pos + needle_dq.len();
            continue;
        };
        let tag_end_rel = xml[attr_pos..].find('>')?;
        let tag_end = attr_pos + tag_end_rel;
        if xml[tag_start..tag_end].contains('>') {
            search_from = attr_pos + needle_dq.len();
            continue;
        }
        if xml[..tag_end].trim_end().ends_with('/') {
            let mut end = tag_end + 1;
            if xml[end..].starts_with('\n') {
                end += 1;
            }
            return Some((tag_start, end));
        }
        let mut depth = 1usize;
        let mut cursor = tag_end + 1;
        while cursor < xml.len() {
            let next_open = xml[cursor..].find("<property");
            let next_close = xml[cursor..].find("</property>");
            match (next_open, next_close) {
                (Some(o), Some(c)) if o < c => {
                    let open_pos = cursor + o;
                    let open_end_rel = xml[open_pos..].find('>')?;
                    let open_end = open_pos + open_end_rel;
                    if !xml[..open_end].trim_end().ends_with('/') {
                        depth += 1;
                    }
                    cursor = open_end + 1;
                }
                (_, Some(c)) => {
                    let close_end = cursor + c + "</property>".len();
                    depth -= 1;
                    if depth == 0 {
                        let mut end = close_end;
                        if xml[end..].starts_with('\n') {
                            end += 1;
                        }
                        return Some((tag_start, end));
                    }
                    cursor = close_end;
                }
                _ => return None,
            }
        }
        return None;
    }
    None
}

fn monitorscreen_has_valid_image(xml: &str) -> bool {
    let Some((start, end)) = find_property_span(xml, "monitorscreen") else {
        return false;
    };
    let block = &xml[start..end];
    for line in block.lines() {
        if line.contains("last-image")
            && let Some(idx) = line.find("value=\"")
        {
            let rest = &line[idx + 7..];
            if let Some(q) = rest.find('"') {
                let path = xml_unescape(&rest[..q]);
                if !path.contains('\0') && Path::new(&path).is_file() {
                    return true;
                }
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
        .filter(|s| !s.contains('\0'))
}

fn resolve_existing_wallpaper(existing_xml: Option<&str>) -> Option<String> {
    if let Some(xml) = existing_xml {
        for line in xml.lines() {
            if line.contains("last-image")
                && let Some(idx) = line.find("value=\"")
            {
                let rest = &line[idx + 7..];
                if let Some(end) = rest.find('"') {
                    let candidate = xml_unescape(&rest[..end]);
                    if !candidate.contains('\0') && Path::new(&candidate).is_file() {
                        return Some(candidate);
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

fn build_monitor_xml_block(mon: &str, wallpaper: Option<&str>) -> String {
    let mut out = format!("      <property name=\"{mon}\" type=\"empty\">\n");
    if let Some(wp) = wallpaper {
        let escaped = xml_escape_attr(wp);
        for ws in ["workspace0", "workspace1", "workspace2", "workspace3"] {
            out.push_str(&format!(
                "        <property name=\"{ws}\" type=\"empty\">\n\
                           <property name=\"color-style\" type=\"int\" value=\"0\"/>\n\
                           <property name=\"image-style\" type=\"int\" value=\"5\"/>\n\
                           <property name=\"last-image\" type=\"string\" value=\"{escaped}\"/>\n\
                         </property>\n"
            ));
        }
    } else {
        out.push_str(
            "        <property name=\"workspace0\" type=\"empty\">\n\
                       <property name=\"image-style\" type=\"int\" value=\"0\"/>\n\
                       <property name=\"color-style\" type=\"int\" value=\"0\"/>\n\
                       <property name=\"rgba1\" type=\"array\">\n\
                         <value type=\"double\" value=\"0.063\"/>\n\
                         <value type=\"double\" value=\"0.149\"/>\n\
                         <value type=\"double\" value=\"0.220\"/>\n\
                         <value type=\"double\" value=\"1.000\"/>\n\
                       </property>\n\
                     </property>\n",
        );
    }
    out.push_str("      </property>\n");
    out
}

fn inject_into_property_tag(
    xml: &str,
    prop_name: &str,
    payload: &str,
    indent: &str,
) -> Option<String> {
    let needle = format!("name=\"{prop_name}\"");
    let attr_pos = xml.find(&needle)?;
    let tag_start = xml[..attr_pos].rfind("<property")?;
    let tag_end = attr_pos + xml[attr_pos..].find('>')?;
    if xml[tag_start..tag_end].contains('>') {
        return None;
    }
    let mut out = String::with_capacity(xml.len() + payload.len() + 32);
    if xml[..tag_end].trim_end().ends_with('/') {
        let slash_pos = xml[..tag_end].rfind('/')?;
        out.push_str(&xml[..slash_pos]);
        out.push_str(">\n");
        out.push_str(payload);
        out.push_str(indent);
        out.push_str("</property>");
        out.push_str(&xml[tag_end + 1..]);
    } else {
        let after = if xml[tag_end + 1..].starts_with('\n') {
            tag_end + 2
        } else {
            tag_end + 1
        };
        out.push_str(&xml[..after]);
        if after == tag_end + 1 {
            out.push('\n');
        }
        out.push_str(payload);
        out.push_str(&xml[after..]);
    }
    Some(out)
}

fn patch_xfce_desktop_xml_text(existing: &str, wallpaper: Option<&str>) -> String {
    let mut xml = existing.to_owned();
    while let Some((start, end)) = find_property_span(&xml, "monitorscreen") {
        xml.replace_range(start..end, "");
    }
    let mut monitors = build_monitor_xml_block("monitorscreen", wallpaper);
    if find_property_span(&xml, "monitor0").is_none() {
        monitors.push_str(&build_monitor_xml_block("monitor0", wallpaper));
    }
    if find_property_span(&xml, "monitorVNC-0").is_none() {
        monitors.push_str(&build_monitor_xml_block("monitorVNC-0", wallpaper));
    }

    if let Some(patched) = inject_into_property_tag(&xml, "screen0", &monitors, "    ") {
        return patched;
    }
    let screen0_block = format!(
        "    <property name=\"screen0\" type=\"empty\">\n\
         {monitors}\
             </property>\n"
    );
    if let Some(patched) = inject_into_property_tag(&xml, "backdrop", &screen0_block, "  ") {
        return patched;
    }
    if let Some(close_pos) = xml.rfind("</channel>") {
        let backdrop_block = format!(
            "  <property name=\"backdrop\" type=\"empty\">\n\
             {screen0_block}\
               </property>\n"
        );
        let mut out = String::with_capacity(xml.len() + backdrop_block.len());
        out.push_str(&xml[..close_pos]);
        out.push_str(&backdrop_block);
        out.push_str(&xml[close_pos..]);
        return out;
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <channel name=\"xfce4-desktop\" version=\"1.0\">\n\
           <property name=\"backdrop\" type=\"empty\">\n\
         {screen0_block}\
           </property>\n\
         </channel>\n"
    )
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
    let wallpaper = resolve_existing_wallpaper(existing.as_deref());
    if let Some(existing_xml) = existing.as_deref() {
        let patched = patch_xfce_desktop_xml_text(existing_xml, wallpaper.as_deref());
        fs::write(&path, patched)?;
        return Ok(());
    }
    let Some(wp) = wallpaper else {
        fs::write(&path, include_str!("../config/xfce4-desktop.xml"))?;
        return Ok(());
    };
    let mut monitors = String::new();
    for mon in ["monitorscreen", "monitor0", "monitorVNC-0"] {
        monitors.push_str(&build_monitor_xml_block(mon, Some(&wp)));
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

fn patch_xfwm4_xml_text(existing: &str) -> String {
    if let Some(attr_pos) = existing.find("name=\"use_compositing\"")
        && let Some(tag_start) = existing[..attr_pos].rfind("<property")
        && let Some(tag_end_rel) = existing[attr_pos..].find('>')
    {
        let tag_end = attr_pos + tag_end_rel + 1;
        let tag = &existing[tag_start..tag_end];
        let replaced = tag
            .replace("value=\"true\"", "value=\"false\"")
            .replace("value=\"True\"", "value=\"false\"")
            .replace("value=\"1\"", "value=\"false\"");
        let mut out = String::with_capacity(existing.len() + 4);
        out.push_str(&existing[..tag_start]);
        out.push_str(&replaced);
        out.push_str(&existing[tag_end..]);
        return out;
    }
    let prop_line = "    <property name=\"use_compositing\" type=\"bool\" value=\"false\"/>\n";
    if let Some(patched) = inject_into_property_tag(existing, "general", prop_line, "  ") {
        return patched;
    }
    existing.to_owned()
}

fn ensure_xfwm4_compositing_disabled(settings: &Path) -> Result<()> {
    let path = settings.join("xfwm4.xml");
    if let Ok(existing) = fs::read_to_string(&path) {
        let patched = patch_xfwm4_xml_text(&existing);
        if patched != existing {
            fs::write(&path, patched)?;
        }
    } else {
        fs::write(&path, include_str!("../config/xfwm4.xml"))?;
    }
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
        if fs::metadata(&src).is_ok_and(|m| m.is_dir()) && !dst.exists() {
            let mut budget = 8 * 1024 * 1024;
            let _ = copy_tree_bounded(&src, &dst, &mut budget);
        }
    }
    let user_autostart = user_cfg.join("autostart");
    let session_autostart = session_cfg.join("autostart");
    if fs::metadata(&user_autostart).is_ok_and(|m| m.is_dir())
        && let Ok(entries) = fs::read_dir(&user_autostart)
    {
        fs::create_dir_all(&session_autostart)?;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.ends_with(".desktop") || REAL_HOME_BLOCKED_AUTOSTARTS.contains(&name_str) {
                continue;
            }
            let from = entry.path();
            let Ok(meta) = fs::metadata(&from) else {
                continue;
            };
            if meta.is_file() && meta.len() <= 256 * 1024 {
                let to = session_autostart.join(name_str);
                if fs::copy(&from, &to).is_ok() {
                    ensure_owner_writable_file(&to, meta.mode());
                }
            }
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

fn is_plasma_desktop(desktop_session: &str, xdg_current: &str) -> bool {
    let ds = desktop_session.to_ascii_lowercase();
    ds.starts_with("plasma")
        || xdg_current
            .split(':')
            .any(|part| part.eq_ignore_ascii_case("KDE"))
}

const XRDB_MERGE_SNIPPET: &str = "\
if command -v xrdb >/dev/null 2>&1; then\n\
  if [ -d /etc/X11/Xresources ]; then\n\
    for f in /etc/X11/Xresources/*; do\n\
      [ -f \"$f\" ] && xrdb -merge \"$f\" >/dev/null 2>&1 || true\n\
    done\n\
    unset f\n\
  elif [ -f /etc/X11/Xresources ]; then\n\
    xrdb -merge /etc/X11/Xresources >/dev/null 2>&1 || true\n\
  fi\n\
  [ -f \"$HOME/.Xresources\" ] && xrdb -merge \"$HOME/.Xresources\" >/dev/null 2>&1 || true\n\
fi";

/// Generate the ETX-style cross-distro login-shell + native `Xsession` wrapper
/// scripts inside `<session_dir>/.run/`:
/// 1. `xbridge-login.sh` preserves the isolated `dbus-run-session` bus address and
///    invokes the user's real login shell (`bash`/`zsh`/`sh`/`ksh`/`fish` `-l` via
///    positional parameters, or `tcsh`/`csh` `-l` via single-quoted heredoc) so
///    `/etc/profile.d/*` and user dotfiles load without path expansion.
/// 2. `xbridge-xsession.sh` closes stdin (`exec </dev/null`), isolates `ERRFILE`,
///    `ICEAUTHORITY`, and `session.log`, runs mandatory root-owned hooks in
///    `/etc/xbridge/pre-session.d/*.sh`, re-pins session environment variables,
///    applies Xresources/XKB/compositor hooks, and execs `Xsession` or `xstartup`.
fn build_real_user_session_scripts(
    session_dir: &Path,
    real: &RealUser,
    display: u32,
    auth: &Path,
    target: &LaunchTarget,
    pinyin: bool,
) -> Result<(String, PathBuf)> {
    let run_dir = session_dir.join(".run");
    let cfg_dir = session_dir.join(".config");
    let cache_dir = session_dir.join(".cache");
    let xdg_data_dir = session_dir.join(".local/share");
    let xsession_script = run_dir.join("xbridge-xsession.sh");
    let login_script = run_dir.join("xbridge-login.sh");

    let (desktop_label, desktop_session, xdg_current, launch_tail) = match target {
        LaunchTarget::Script {
            label,
            desktop_session,
            path,
        } => (
            label.clone(),
            desktop_session.clone(),
            label.clone(),
            format!(
                "{XRDB_MERGE_SNIPPET}\nexec {}",
                sh_quote(&path.to_string_lossy())
            ),
        ),
        LaunchTarget::Xsession(spec) => {
            let quoted_tokens = spec
                .exec_args
                .iter()
                .map(|t| sh_quote(t))
                .collect::<Vec<_>>()
                .join(" ");
            // Debian `/etc/X11/Xsession` requires `$# == 1` and ends with unquoted
            // `exec $STARTUP`. If any token contains whitespace or glob characters,
            // wrap `quoted_tokens` in a helper script so `$STARTUP` is a single word.
            let has_special_tok = spec
                .exec_args
                .iter()
                .any(|t| t.contains([' ', '\t', '*', '?', '[']));
            let quoted_debian_exec = if has_special_tok
                && !run_dir
                    .to_string_lossy()
                    .contains([' ', '\t', '*', '?', '['])
            {
                let helper = run_dir.join("xbridge-exec.sh");
                write_executable_script(&helper, &format!("#!/bin/sh\nexec {quoted_tokens}\n"))?;
                sh_quote(&helper.to_string_lossy())
            } else {
                sh_quote(&spec.exec_cmd)
            };
            let ds_q = sh_quote(&spec.desktop_session);
            let tail = format!(
                "if command -v gsettings >/dev/null 2>&1; then\n\
                   if [ {ds_q} = 'mate' ]; then\n\
                     gsettings set org.mate.Marco.general compositing-manager false >/dev/null 2>&1 || true\n\
                   fi\n\
                   if [ {ds_q} = 'gnome-flashback-metacity' ]; then\n\
                     gsettings set org.gnome.metacity compositing-manager false >/dev/null 2>&1 || true\n\
                   fi\n\
                   case {ds_q} in\n\
                     gnome*)\n\
                       gsettings set org.gnome.desktop.interface enable-animations false >/dev/null 2>&1 || true\n\
                       gsettings set org.gnome.desktop.session idle-delay 0 >/dev/null 2>&1 || true\n\
                       ;;\n\
                   esac\n\
                 fi\n\
                 if [ {ds_q} != 'xterm' ] && [ -r /etc/X11/Xsession ]; then\n\
                   if [ -w \"$XDG_RUNTIME_DIR\" ] && command -v sed >/dev/null 2>&1 \\\n\
                      && sed 's|^[[:space:]]*ERRFILE=\\$HOME/\\.xsession-errors$|ERRFILE=\"${{ERRFILE:-$HOME/.xsession-errors}}\"|' /etc/X11/Xsession > \"$XDG_RUNTIME_DIR/Xsession\" 2>/dev/null; then\n\
                     exec /bin/sh \"$XDG_RUNTIME_DIR/Xsession\" {quoted_debian_exec}\n\
                   fi\n\
                   exec /bin/sh /etc/X11/Xsession {quoted_debian_exec}\n\
                 elif [ {ds_q} != 'xterm' ] && [ -x /etc/X11/xinit/Xsession ]; then\n\
                   exec /etc/X11/xinit/Xsession {quoted_tokens}\n\
                 else\n\
                   {XRDB_MERGE_SNIPPET}\n\
                   exec {quoted_tokens}\n\
                 fi"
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
         export QT_IM_MODULE='fcitx'\n\
         export CLUTTER_IM_MODULE='fcitx'\n\
         export SDL_IM_MODULE='fcitx'\n"
    } else {
        ""
    };
    let kwin_block = if is_plasma_desktop(&desktop_session, &xdg_current) {
        "export KWIN_COMPOSE='N'\n"
    } else {
        ""
    };

    let xsession_body = format!(
        "#!/bin/sh\n\
         exec </dev/null\n\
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
         export ERRFILE=\"$XDG_RUNTIME_DIR/xsession-errors\"\n\
         export ICEAUTHORITY=\"$XDG_RUNTIME_DIR/ICEauthority\"\n\
         exec >>\"$XDG_RUNTIME_DIR/session.log\" 2>&1\n\
         export XDG_SESSION_TYPE='x11'\n\
         export DESKTOP_SESSION={ds}\n\
         export GDMSESSION={ds}\n\
         export XDG_SESSION_DESKTOP={ds}\n\
         export XDG_CURRENT_DESKTOP={xdg_cur}\n\
         unset WAYLAND_DISPLAY XDG_SEAT XDG_SEAT_PATH XDG_SESSION_ID XDG_SESSION_PATH XDG_VTNR\n\
         {pinyin_block}\
         {kwin_block}\
         if [ -d /etc/xbridge/pre-session.d ]; then\n\
           for _xb_hook in /etc/xbridge/pre-session.d/*.sh; do\n\
             if [ -f \"$_xb_hook\" ] && [ -r \"$_xb_hook\" ]; then\n\
               _xb_meta=$(/usr/bin/stat -L -c '%u %f' \"$_xb_hook\" 2>/dev/null || stat -L -c '%u %f' \"$_xb_hook\" 2>/dev/null || true)\n\
               _xb_uid=${{_xb_meta%% *}}\n\
               _xb_hex=${{_xb_meta#* }}\n\
               if [ \"$_xb_uid\" = \"0\" ] && [ -n \"$_xb_hex\" ] && [ $(( 0x$_xb_hex & 022 )) -eq 0 ]; then\n\
                 . \"$_xb_hook\"\n\
               fi\n\
             fi\n\
           done\n\
           unset _xb_hook _xb_meta _xb_uid _xb_hex\n\
         fi\n\
         export DISPLAY=':{display}'\n\
         export XAUTHORITY={auth}\n\
         if [ -n \"${{XB_ISOLATED_DBUS:-}}\" ]; then\n\
           export DBUS_SESSION_BUS_ADDRESS=\"$XB_ISOLATED_DBUS\"\n\
         fi\n\
         export XDG_RUNTIME_DIR={run_dir}\n\
         export XDG_CONFIG_HOME={cfg_dir}\n\
         export XDG_CACHE_HOME={cache_dir}\n\
         case \":${{XDG_DATA_DIRS:-}}:\" in\n\
           *:{xdg_data}:*) ;;\n\
           \"::\") export XDG_DATA_DIRS={xdg_data}:'/usr/local/share:/usr/share' ;;\n\
           *) export XDG_DATA_DIRS={xdg_data}:\"$XDG_DATA_DIRS\" ;;\n\
         esac\n\
         export ERRFILE=\"$XDG_RUNTIME_DIR/xsession-errors\"\n\
         export ICEAUTHORITY=\"$XDG_RUNTIME_DIR/ICEauthority\"\n\
         if [ \"${{XBRIDGE_CLEAN_DE_LIBS:-0}}\" = \"1\" ]; then\n\
           export XB_USER_LD_LIBRARY_PATH=\"${{LD_LIBRARY_PATH:-}}\"\n\
           unset LD_LIBRARY_PATH\n\
         fi\n\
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
         if [ -n \"${{DBUS_SESSION_BUS_ADDRESS:-}}\" ] && command -v xfconf-query >/dev/null 2>&1; then\n\
           (xfconf-query -c xfce4-session -p /general/LockCommand -n -t string -s /bin/true >/dev/null 2>&1 || true) &\n\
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
        xdg_data = sh_quote(&xdg_data_dir.to_string_lossy()),
        ds = sh_quote(&desktop_session),
        xdg_cur = sh_quote(&xdg_current),
        pinyin_block = pinyin_block,
        kwin_block = kwin_block,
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
    let fallback_posix = format!("exec /bin/sh -l -c 'exec \"$1\"' sh {xs_str}");
    let invoke_block = match shell_name {
        "csh" | "tcsh" => format!(
            "if [ -x {shell_str} ]; then\n\
               exec {shell_str} -l <<'__XBRIDGE_EOF__'\n\
             exec {xs_str}\n\
             __XBRIDGE_EOF__\n\
             else\n\
               {fallback_posix}\n\
             fi"
        ),
        "fish" => format!(
            "if [ -x {shell_str} ]; then\n\
               exec {shell_str} -l -c 'exec $argv[1]' {xs_str}\n\
             else\n\
               {fallback_posix}\n\
             fi"
        ),
        "bash" | "zsh" | "sh" | "dash" | "ksh" | "ksh93" | "mksh" | "ash" => format!(
            "if [ -x {shell_str} ]; then\n\
               exec {shell_str} -l -c 'exec \"$1\"' sh {xs_str}\n\
             else\n\
               {fallback_posix}\n\
             fi"
        ),
        _ => fallback_posix,
    };
    let login_body = format!(
        "#!/bin/sh\n\
         export XB_ISOLATED_DBUS=\"${{DBUS_SESSION_BUS_ADDRESS:-}}\"\n\
         {invoke_block}\n"
    );
    write_executable_script(&login_script, &login_body)?;
    Ok((desktop_label, login_script))
}

fn command(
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
            .env("LANG", "C.UTF-8")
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

fn read_displayfd(mut reader: PipeReader, server: &Group, timeout: Duration) -> Result<u32> {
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

fn launch_xvfb_displayfd(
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

fn launch_xvfb_fallback(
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

fn connect(server: &mut Group, display: u32, cookie: &[u8; 16]) -> Result<RustConnection> {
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

const XKB_CAPS_LOCK_MASK: u8 = 0x02;
const XKB_DEFAULT_NUM_LOCK_MASK: u8 = 0x10;
const XK_NUM_LOCK: u32 = 0xff7f;
const XKB_USE_CORE_KBD: u16 = 0x0100;
const XKB_USE_EXTENSION_REQ: u8 = 0;
const XKB_LATCH_LOCK_STATE_REQ: u8 = 5;

#[derive(Clone, Copy)]
enum XkbLockSync {
    Unprobed,
    Ready { major_opcode: u8, num_mask: u8 },
    Unavailable,
}

#[derive(Clone, Copy)]
struct RawXkbUseExtensionReply {
    supported: bool,
}

impl TryParse for RawXkbUseExtensionReply {
    fn try_parse(value: &[u8]) -> std::result::Result<(Self, &[u8]), ParseError> {
        if value.len() < 32 || value[0] != 1 {
            return Err(ParseError::InvalidValue);
        }
        Ok((
            Self {
                supported: value[1] != 0,
            },
            &value[32..],
        ))
    }
}

fn resolve_num_lock_mask(conn: &RustConnection) -> Option<u8> {
    let setup = conn.setup();
    let min_kc = setup.min_keycode;
    let max_kc = setup.max_keycode;
    if max_kc < min_kc {
        return None;
    }
    let count = max_kc.wrapping_sub(min_kc).saturating_add(1);
    let kb_cookie = conn.get_keyboard_mapping(min_kc, count).ok()?;
    let mod_cookie = conn.get_modifier_mapping().ok()?;
    let kb = kb_cookie.reply().ok()?;
    let mods = mod_cookie.reply().ok()?;
    let syms_per_kc = usize::from(kb.keysyms_per_keycode);
    let kpm = usize::from(mods.keycodes_per_modifier());
    if syms_per_kc == 0 || kpm == 0 {
        return None;
    }
    for mod_idx in 0..8usize {
        if mod_idx == 1 {
            continue; // Lock is reserved for Caps_Lock
        }
        let slice_start = mod_idx * kpm;
        let slice_end = slice_start + kpm;
        let Some(mod_kcs) = mods.keycodes.get(slice_start..slice_end) else {
            continue;
        };
        for &kc in mod_kcs {
            if kc < min_kc || kc > max_kc {
                continue;
            }
            let kc_offset = usize::from(kc - min_kc) * syms_per_kc;
            if let Some(syms) = kb.keysyms.get(kc_offset..kc_offset + syms_per_kc)
                && syms.contains(&XK_NUM_LOCK)
            {
                return Some(1u8 << mod_idx);
            }
        }
    }
    None
}

fn init_xkb_lock_sync(conn: &RustConnection) -> XkbLockSync {
    let Ok(Some(ext)) = conn.extension_information("XKEYBOARD") else {
        return XkbLockSync::Unavailable;
    };
    let len = 2u16.to_ne_bytes();
    let maj = 1u16.to_ne_bytes();
    let min = 0u16.to_ne_bytes();
    let req = [
        ext.major_opcode,
        XKB_USE_EXTENSION_REQ,
        len[0],
        len[1],
        maj[0],
        maj[1],
        min[0],
        min[1],
    ];
    let Ok(cookie) =
        conn.send_request_with_reply::<RawXkbUseExtensionReply>(&[IoSlice::new(&req)], Vec::new())
    else {
        return XkbLockSync::Unavailable;
    };
    let Ok(reply) = cookie.reply() else {
        return XkbLockSync::Unavailable;
    };
    if !reply.supported {
        return XkbLockSync::Unavailable;
    }
    let num_mask = resolve_num_lock_mask(conn).unwrap_or(XKB_DEFAULT_NUM_LOCK_MASK);
    XkbLockSync::Ready {
        major_opcode: ext.major_opcode,
        num_mask,
    }
}

fn apply_xkb_lock_state(
    conn: &RustConnection,
    xkb: &mut XkbLockSync,
    caps: bool,
    num: bool,
) -> Result<()> {
    if matches!(*xkb, XkbLockSync::Unprobed) {
        *xkb = init_xkb_lock_sync(conn);
    }
    let XkbLockSync::Ready {
        major_opcode,
        num_mask,
    } = *xkb
    else {
        return Ok(());
    };
    let affect_mod_locks = XKB_CAPS_LOCK_MASK | num_mask;
    let mod_locks = (if caps { XKB_CAPS_LOCK_MASK } else { 0 }) | (if num { num_mask } else { 0 });
    let len = 4u16.to_ne_bytes();
    let dev = XKB_USE_CORE_KBD.to_ne_bytes();
    let req = [
        major_opcode,
        XKB_LATCH_LOCK_STATE_REQ,
        len[0],
        len[1],
        dev[0],
        dev[1],
        affect_mod_locks,
        mod_locks,
        0, // lock_group
        0, // group_lock
        0, // affect_mod_latches
        0, // mod_latches
        0, // pad
        0, // latch_group
        0, // group_latch lo
        0, // group_latch hi
    ];
    conn.send_request_without_reply(&[IoSlice::new(&req)], Vec::new())?
        .check()?;
    Ok(())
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
    // Declaration order ensures:
    // 1. desktop stops first
    // 2. ~/.Xauthority entry is removed while our Xvfb still reserves :display_num
    // 3. Xvfb stops
    // 4. stale /tmp/.X<N>-lock & /tmp/.X11-unix/X<N> left by SIGKILL are unlinked
    desktop: Group,
    _xauth_sync: Option<RealHomeXauthGuard>,
    server: Group,
    _socket_cleanup: X11SocketCleanup,
    conn: RustConnection,
    slot: Slot,
    display_num: u32,
    capacity: Size,
    root: u32,
    keys: BTreeSet<u8>,
    buttons: BTreeSet<u8>,
    wheel: WheelPacing,
    xkb: XkbLockSync,
    cursor_selected: bool,
    pixels: bool,
    audit: bool,
    _runtime_files: RuntimeFiles,
    pub folders: crate::files::Folders,
    pub clipboard: crate::clipboard::Service,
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
            // session matches native VNC/X11 XFCE, masking only screen lockers,
            // power managers, and heavy background indexers inappropriate for Xvfb.
            for blocked in REAL_HOME_BLOCKED_AUTOSTARTS {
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
            for blocked in REAL_HOME_BLOCKED_AUTOSTARTS {
                fs::write(
                    home.join(".config/autostart").join(blocked),
                    "[Desktop Entry]\nType=Application\nName=Disabled\nHidden=true\n",
                )?;
            }
        }
        let settings = home.join(".config/xfce4/xfconf/xfce-perchannel-xml");
        fs::create_dir_all(&settings)?;
        if real_user.is_some() {
            fs::write(
                settings.join("xfce4-session.xml"),
                include_str!("../config/xfce4-session-user.xml"),
            )?;
            ensure_xfwm4_compositing_disabled(&settings)?;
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
                include_str!("../config/fcitx5.profile"),
            )?;
            fs::write(
                home.join(".config/autostart/org.fcitx.Fcitx5.desktop"),
                "[Desktop Entry]\nType=Application\nName=Disabled\nHidden=true\n",
            )?;
            fs::write(
                home.join(".config/autostart/xbridge-pinyin.desktop"),
                include_str!("../config/xbridge-pinyin.desktop"),
            )?;
            run.env("XMODIFIERS", "@im=fcitx")
                .env("GTK_IM_MODULE", "fcitx")
                .env("QT_IM_MODULE", "fcitx")
                .env("CLUTTER_IM_MODULE", "fcitx")
                .env("SDL_IM_MODULE", "fcitx");
        }
        let desktop_env = if let Some(real) = real_user {
            let target = config.desktop.resolve_target(&run_dir, false)?;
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
            let target = config.desktop.resolve_target(&run_dir, true)?;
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
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
            wheel: WheelPacing {
                gap_ms: config.wheel_gap_ms,
                last: None,
            },
            xkb: XkbLockSync::Unprobed,
            cursor_selected: false,
            pixels: config.pixels,
            audit: config.audit,
            _runtime_files: files,
            folders,
            clipboard,
        })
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
                Input::SyncLocks { caps, num } => {
                    apply_xkb_lock_state(&self.conn, &mut self.xkb, caps, num)?;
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
        assert_eq!(spec.name, "Xfce Session");
        assert_eq!(spec.desktop_session, "xfce");
        assert_eq!(spec.xdg_current_desktop, "XFCE");
        assert_eq!(spec.exec_cmd, "sh");
        assert_eq!(spec.exec_args, vec!["sh"]);

        let multi = "\
[Desktop Entry]\n\
Name=GNOME\\sFlashback\n\
Exec=env -u WAYLAND_DISPLAY FOO=bar \"/bin/sh\" \"--version\" %U %f %i %c %k\n\
DesktopNames=GNOME-Flashback;GNOME;\n";
        let spec2 = parse_xsession_desktop_text("gnome-flashback-metacity", multi).unwrap();
        assert_eq!(spec2.name, "GNOME Flashback");
        assert_eq!(spec2.xdg_current_desktop, "GNOME-Flashback:GNOME");
        assert_eq!(
            spec2.exec_args,
            vec![
                "env",
                "-u",
                "WAYLAND_DISPLAY",
                "FOO=bar",
                "/bin/sh",
                "--version"
            ]
        );

        let quoted = "\
[Desktop Entry]\n\
Exec=\"/bin/sh\" -c \"echo \\\"hello\\\" %%world\" %F\n";
        let spec3 = parse_xsession_desktop_text("quoted", quoted).unwrap();
        assert_eq!(
            spec3.exec_args,
            vec!["/bin/sh", "-c", "echo \"hello\" %world"]
        );

        let bare_env = "\
[Desktop Entry]\n\
Exec=FOO=1 /bin/sh -c true\n";
        let spec4 = parse_xsession_desktop_text("bare-env", bare_env).unwrap();
        assert!(spec4.exec_args[0].ends_with("/env"));
        assert_eq!(&spec4.exec_args[1..], &["FOO=1", "/bin/sh", "-c", "true"]);

        let hidden = "[Desktop Entry]\nExec=sh\nHidden=true\n";
        assert!(parse_xsession_desktop_text("hidden", hidden).is_none());

        let default_placeholder = "[Desktop Entry]\nExec=default\n";
        assert!(parse_xsession_desktop_text("lightdm-xsession", default_placeholder).is_none());

        assert!(is_excluded_xsession_stem("gnome-flashback-compiz"));
        assert!(is_excluded_xsession_stem("ubuntu-wayland"));
        assert!(is_excluded_xsession_stem("default"));
        assert!(!is_excluded_xsession_stem("gnome-flashback-metacity"));
    }

    #[test]
    fn shell_single_quoting_escapes_embedded_quotes_safely() {
        assert_eq!(sh_quote("/home/otao"), "'/home/otao'");
        assert_eq!(sh_quote("a'b"), "'a'\\''b'");
    }

    fn temp_test_dir(tag: &str) -> PathBuf {
        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).unwrap();
        let hex: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("xb-disp-test-{tag}-{hex}"));
        DirBuilder::new().mode(0o700).create(&dir).unwrap();
        dir
    }

    #[test]
    fn validate_xstartup_accepts_upg_0775_and_auto_probe_falls_back_on_invalid() {
        let root = temp_test_dir("xstartup");
        let uid = getuid().as_raw();
        let gid = getgid().as_raw();

        let script = root.join("xstartup");
        fs::write(&script, "#!/bin/sh\nexec /bin/true\n").unwrap();

        // Non-executable 0644 fails explicit validation
        fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(validate_xstartup_for_ids(&script, uid, gid).is_err());

        // Ubuntu UPG 0775 (group-write with matching GID) succeeds!
        fs::set_permissions(&script, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(validate_xstartup_for_ids(&script, uid, gid).is_ok());

        // Group-write with a foreign non-root GID fails!
        let foreign_gid = if gid == 65534 { 65533 } else { 65534 };
        if foreign_gid != 0 {
            assert!(validate_xstartup_for_ids(&script, uid, foreign_gid).is_err());
        }

        // World-write 0777 fails!
        fs::set_permissions(&script, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(validate_xstartup_for_ids(&script, uid, gid).is_err());

        // Non-sticky world-writable parent directory fails!
        let unsafe_dir = root.join("world-parent");
        fs::create_dir_all(&unsafe_dir).unwrap();
        let unsafe_script = unsafe_dir.join("xstartup");
        fs::write(&unsafe_script, "#!/bin/sh\nexec /bin/true\n").unwrap();
        fs::set_permissions(&unsafe_script, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&unsafe_dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(validate_xstartup_for_ids(&unsafe_script, uid, gid).is_err());
        // Sticky world-writable parent directory (like /tmp 01777) passes!
        fs::set_permissions(&unsafe_dir, fs::Permissions::from_mode(0o1777)).unwrap();
        assert!(validate_xstartup_for_ids(&unsafe_script, uid, gid).is_ok());

        // Auto-probe falls back when ~/.config/xbridge/xstartup forgot chmod +x
        let fake_home = root.join("home");
        let user_xbridge = fake_home.join(".config/xbridge");
        fs::create_dir_all(&user_xbridge).unwrap();
        let bad_user_xs = user_xbridge.join("xstartup");
        fs::write(&bad_user_xs, "#!/bin/sh\nexec /bin/true\n").unwrap();
        fs::set_permissions(&bad_user_xs, fs::Permissions::from_mode(0o644)).unwrap();

        let profiles = root.join("profiles");
        fs::create_dir_all(&profiles).unwrap();
        let fallback_xs = profiles.join("xstartup");
        fs::write(&fallback_xs, "#!/bin/sh\nexec /bin/true\n").unwrap();
        fs::set_permissions(&fallback_xs, fs::Permissions::from_mode(0o755)).unwrap();

        let found = find_auto_xstartup(&profiles, Some(&fake_home), false).unwrap();
        assert_eq!(found, fallback_xs.canonicalize().unwrap());

        // Explicit --desktop xstartup still returns Err on broken ~/.config/xbridge/xstartup
        assert!(
            DesktopSession::resolve(DesktopMode::Xstartup, None, &profiles, Some(&fake_home))
                .is_err()
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn login_and_xsession_scripts_prevent_path_expansion_and_handle_tcsh_fish_hooks() {
        let root = temp_test_dir("scripts");
        let tricky_session = root.join("p$EXP_dir");
        fs::create_dir_all(tricky_session.join(".run")).unwrap();
        fs::create_dir_all(tricky_session.join(".config")).unwrap();
        fs::create_dir_all(tricky_session.join(".cache")).unwrap();
        let auth = tricky_session.join(".run/Xauthority");
        fs::write(&auth, b"").unwrap();

        let marker = root.join("ran.txt");
        let custom_xs = root.join("my_xstartup.sh");
        write_executable_script(
            &custom_xs,
            &format!(
                "#!/bin/sh\nprintf '%s|%s|%s|%s' \"$DISPLAY\" \"$ICEAUTHORITY\" \"$CLUTTER_IM_MODULE\" \"$TERM\" > {}\n",
                sh_quote(&marker.to_string_lossy())
            ),
        )
        .unwrap();

        let target = LaunchTarget::Script {
            label: "X-Bridge".into(),
            desktop_session: "xbridge".into(),
            path: custom_xs,
        };

        // 1) Verify tcsh heredoc & fish argv[1] generation
        for (shell_path, expected_frag) in [
            ("/bin/tcsh", "-l <<'__XBRIDGE_EOF__'"),
            ("/usr/bin/fish", "-l -c 'exec $argv[1]'"),
            ("/bin/ksh93", "-l -c 'exec \"$1\"' sh"),
        ] {
            let user = RealUser {
                user: "edauser".into(),
                home: root.clone(),
                shell: PathBuf::from(shell_path),
                lang: "C.UTF-8".into(),
            };
            let (_, login_sh) =
                build_real_user_session_scripts(&tricky_session, &user, 412, &auth, &target, true)
                    .unwrap();
            let login_text = fs::read_to_string(&login_sh).unwrap();
            assert!(
                login_text.contains(expected_frag),
                "missing {expected_frag} in:\n{login_text}"
            );
            let status = Command::new("/bin/sh")
                .arg("-n")
                .arg(&login_sh)
                .status()
                .unwrap();
            assert!(status.success());
        }

        // 2) Execute bash login wrapper with EXP=POISONED in outer env to prove $EXP in path is never expanded!
        let bash_user = RealUser {
            user: "edauser".into(),
            home: root.clone(),
            shell: PathBuf::from("/bin/bash"),
            lang: "C.UTF-8".into(),
        };
        let (_, login_sh) =
            build_real_user_session_scripts(&tricky_session, &bash_user, 412, &auth, &target, true)
                .unwrap();
        let xsession_sh = tricky_session.join(".run/xbridge-xsession.sh");
        let xs_text = fs::read_to_string(&xsession_sh).unwrap();
        assert!(xs_text.contains("exec </dev/null\n"));
        assert!(xs_text.contains("export ERRFILE=\"$XDG_RUNTIME_DIR/xsession-errors\""));
        assert!(xs_text.contains("export ICEAUTHORITY=\"$XDG_RUNTIME_DIR/ICEauthority\""));
        assert!(xs_text.contains("export CLUTTER_IM_MODULE='fcitx'"));
        assert!(xs_text.contains("export SDL_IM_MODULE='fcitx'"));
        assert!(xs_text.contains("/etc/xbridge/pre-session.d/*.sh"));
        assert!(xs_text.contains("XBRIDGE_CLEAN_DE_LIBS"));
        assert!(xs_text.contains("[ -d /etc/X11/Xresources ]"));
        assert!(
            Command::new("/bin/sh")
                .arg("-n")
                .arg(&xsession_sh)
                .status()
                .unwrap()
                .success()
        );

        let status = Command::new(&login_sh)
            .env("EXP_dir", "POISONED")
            .env("TERM", "xterm-256color")
            .status()
            .unwrap();
        assert!(status.success());
        let recorded = fs::read_to_string(&marker).unwrap();
        assert!(recorded.starts_with(":412|"));
        assert!(recorded.contains(".run/ICEauthority|fcitx|xterm-256color"));

        // 3) Verify KDE KWIN_COMPOSE=N & GNOME gsettings & RHEL tokenized quoting
        let kde_target = LaunchTarget::Xsession(XsessionSpec {
            name: "Plasma".into(),
            desktop_session: "plasmax11".into(),
            xdg_current_desktop: "KDE".into(),
            exec_cmd: "/usr/bin/startplasma-x11 --arg".into(),
            exec_args: vec!["/usr/bin/startplasma-x11".into(), "--arg".into()],
        });
        build_real_user_session_scripts(
            &tricky_session,
            &bash_user,
            412,
            &auth,
            &kde_target,
            false,
        )
        .unwrap();
        let kde_xs = fs::read_to_string(&xsession_sh).unwrap();
        assert!(kde_xs.contains("export KWIN_COMPOSE='N'"));
        assert!(kde_xs.contains("exec /etc/X11/xinit/Xsession '/usr/bin/startplasma-x11' '--arg'"));

        let gnome_target = LaunchTarget::Xsession(XsessionSpec {
            name: "GNOME".into(),
            desktop_session: "gnome-flashback-metacity".into(),
            xdg_current_desktop: "GNOME-Flashback:GNOME".into(),
            exec_cmd: "gnome-session".into(),
            exec_args: vec!["gnome-session".into()],
        });
        build_real_user_session_scripts(
            &tricky_session,
            &bash_user,
            412,
            &auth,
            &gnome_target,
            false,
        )
        .unwrap();
        let gnome_xs = fs::read_to_string(&xsession_sh).unwrap();
        assert!(gnome_xs.contains("org.gnome.desktop.interface enable-animations false"));
        assert!(gnome_xs.contains("org.gnome.desktop.session idle-delay 0"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn xfce_xml_patching_preserves_desktop_icons_and_disables_compositing_in_place() {
        let root = temp_test_dir("xfce-xml");
        let wp = root.join("wall & art.png");
        fs::write(&wp, b"PNG").unwrap();
        let wp_xml_escaped = xml_escape_attr(&wp.to_string_lossy());

        let settings = root.join("xfce-perchannel-xml");
        fs::create_dir_all(&settings).unwrap();
        let original_desktop = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <channel name=\"xfce4-desktop\" version=\"1.0\">\n\
               <property name=\"desktop-icons\" type=\"empty\">\n\
                 <property name=\"icon-size\" type=\"uint\" value=\"48\"/>\n\
               </property>\n\
               <property name=\"backdrop\" type=\"empty\">\n\
                 <property name=\"screen0\" type=\"empty\">\n\
                   <property name=\"monitorDP-1\" type=\"empty\">\n\
                     <property name=\"workspace0\" type=\"empty\">\n\
                       <property name=\"last-image\" type=\"string\" value=\"{wp_xml_escaped}\"/>\n\
                     </property>\n\
                   </property>\n\
                 </property>\n\
               </property>\n\
             </channel>\n"
        );
        fs::write(settings.join("xfce4-desktop.xml"), &original_desktop).unwrap();

        ensure_valid_xfce_desktop_xml(&settings).unwrap();
        let patched = fs::read_to_string(settings.join("xfce4-desktop.xml")).unwrap();
        assert!(patched.contains("<property name=\"desktop-icons\" type=\"empty\">"));
        assert!(patched.contains("<property name=\"icon-size\" type=\"uint\" value=\"48\"/>"));
        assert!(patched.contains("<property name=\"monitorDP-1\" type=\"empty\">"));
        assert!(patched.contains("<property name=\"monitorscreen\" type=\"empty\">"));
        assert!(patched.contains("<property name=\"monitor0\" type=\"empty\">"));
        assert!(patched.contains(&wp_xml_escaped));
        assert!(monitorscreen_has_valid_image(&patched));

        let xfwm_orig = "\
<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<channel name=\"xfwm4\" version=\"1.0\">\n\
  <property name=\"general\" type=\"empty\">\n\
    <property name=\"theme\" type=\"string\" value=\"Greybird\"/>\n\
    <property name=\"use_compositing\" type=\"bool\" value=\"true\"/>\n\
  </property>\n\
</channel>\n";
        fs::write(settings.join("xfwm4.xml"), xfwm_orig).unwrap();
        ensure_xfwm4_compositing_disabled(&settings).unwrap();
        let xfwm_patched = fs::read_to_string(settings.join("xfwm4.xml")).unwrap();
        assert!(xfwm_patched.contains("value=\"Greybird\""));
        assert!(xfwm_patched.contains("name=\"use_compositing\" type=\"bool\" value=\"false\""));
        assert!(!xfwm_patched.contains("value=\"true\""));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_tree_follows_symlinks_fixes_readonly_modes_and_seeds_autostart() {
        let root = temp_test_dir("copy-tree");
        let real_home = root.join("real-home");
        let stow_store = root.join("stow-store");
        fs::create_dir_all(stow_store.join("xfconf/xfce-perchannel-xml")).unwrap();
        let ro_file = stow_store.join("xfconf/xfce-perchannel-xml/xfce4-session.xml");
        fs::write(&ro_file, "<channel/>").unwrap();
        fs::set_permissions(&ro_file, fs::Permissions::from_mode(0o444)).unwrap();
        // Self-referential symlink cycle must terminate cleanly at MAX_COPY_DEPTH
        std::os::unix::fs::symlink(&stow_store, stow_store.join("cycle")).unwrap();

        fs::create_dir_all(real_home.join(".config/autostart")).unwrap();
        std::os::unix::fs::symlink(&stow_store, real_home.join(".config/xfce4")).unwrap();
        fs::write(
            real_home.join(".config/autostart/my-eda-tray.desktop"),
            "[Desktop Entry]\nExec=/bin/true\n",
        )
        .unwrap();
        fs::write(
            real_home.join(".config/autostart/mate-screensaver.desktop"),
            "[Desktop Entry]\nExec=mate-screensaver\n",
        )
        .unwrap();

        let session_dir = root.join("session");
        fs::create_dir_all(session_dir.join(".config/autostart")).unwrap();
        seed_real_user_config(&session_dir, &real_home).unwrap();

        let copied = session_dir.join(".config/xfce4/xfconf/xfce-perchannel-xml/xfce4-session.xml");
        assert!(copied.is_file());
        let copied_mode = fs::metadata(&copied).unwrap().mode();
        assert_ne!(copied_mode & 0o200, 0, "copied file must be owner-writable");
        // Overwriting copied file must succeed without EACCES
        fs::write(&copied, "<overwritten/>").unwrap();

        assert!(
            session_dir
                .join(".config/autostart/my-eda-tray.desktop")
                .is_file()
        );
        assert!(
            !session_dir
                .join(".config/autostart/mate-screensaver.desktop")
                .exists()
        );

        let _ = fs::remove_dir_all(&root);
    }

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
    fn profile_catalog_and_with_profile_handle_admin_conf_xsessions_and_utf8_truncation() {
        let root = temp_test_dir("profiles-cat");
        let profiles_d = root.join("profiles.d");
        let xsessions_d = root.join("xsessions");
        let profiles_root = root.join("profiles");
        fs::create_dir_all(&profiles_d).unwrap();
        fs::create_dir_all(&xsessions_d).unwrap();
        fs::create_dir_all(&profiles_root).unwrap();

        fs::write(
            profiles_d.join("01-cad.conf"),
            "id=cad-env\nlabel=轻量 EDA 环境 (xfwm4 + 终端) — 超长标签测试截断安全边界验证文字文字文字文字\nexec=/bin/sh -c true\n",
        )
        .unwrap();
        fs::write(
            xsessions_d.join("custom-wm.desktop"),
            "[Desktop Entry]\nName=Custom Window Manager\nExec=/bin/sh\n",
        )
        .unwrap();
        fs::write(
            xsessions_d.join("gnome-flashback-compiz.desktop"),
            "[Desktop Entry]\nName=Compiz\nExec=/bin/sh\n",
        )
        .unwrap();
        let xs_script = profiles_root.join("xstartup");
        write_executable_script(&xs_script, "#!/bin/sh\nexec /bin/true\n").unwrap();

        let launch = Launch {
            server: PathBuf::from("/bin/true"),
            profiles: profiles_root.clone(),
            real_home: None,
            size: Size { w: 1280, h: 800 },
            capacity: Size { w: 1920, h: 1080 },
            desktop: DesktopSession::Auto {
                profiles: profiles_root,
                user_home: None,
            },
            pinyin: false,
            pixels: false,
            split: false,
            layers: false,
            pixmaps: false,
            raster: false,
            masks: false,
            audit: false,
            idle_wake: false,
            wheel_gap_ms: 4,
            capture_stats: false,
            numa: NumaPolicy::resolve(NumaMode::Off).unwrap(),
        };

        let host_catalog = launch.available_profiles();
        assert_eq!(host_catalog[0].id, "auto");
        assert!(launch.with_profile(None).is_ok());

        let catalog = launch.available_profiles_in(&profiles_d, &xsessions_d, false);
        assert_eq!(catalog[0].id, "auto");
        let cad = catalog.iter().find(|p| p.id == "cad-env").unwrap();
        assert!(cad.label.len() <= 64);
        assert!(catalog.iter().any(|p| p.id == "custom-wm"));
        assert!(!catalog.iter().any(|p| p.id.contains("compiz")));
        assert!(catalog.iter().any(|p| p.id == "xstartup"));

        assert!(
            launch
                .with_profile_in(None, &profiles_d, &xsessions_d, false)
                .is_ok()
        );
        assert!(
            launch
                .with_profile_in(Some("auto"), &profiles_d, &xsessions_d, false)
                .is_ok()
        );
        assert!(
            launch
                .with_profile_in(Some("cad-env"), &profiles_d, &xsessions_d, false)
                .is_ok()
        );
        assert!(
            launch
                .with_profile_in(Some("custom-wm"), &profiles_d, &xsessions_d, false)
                .is_ok()
        );
        assert!(
            launch
                .with_profile_in(Some("xstartup"), &profiles_d, &xsessions_d, false)
                .is_ok()
        );
        assert!(
            launch
                .with_profile_in(
                    Some("gnome-flashback-compiz"),
                    &profiles_d,
                    &xsessions_d,
                    false
                )
                .is_err()
        );
        assert!(
            launch
                .with_profile_in(Some("../bad"), &profiles_d, &xsessions_d, false)
                .is_err()
        );
        assert!(
            launch
                .with_profile_in(Some("does-not-exist"), &profiles_d, &xsessions_d, false)
                .is_err()
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn lock_screen_guards_mask_desktop_entry_dbus_services_and_autostarts() {
        let root = temp_test_dir("lock-guard");
        let xdg_data = write_lock_screen_guards(&root).unwrap();
        assert_eq!(xdg_data, root.join(".local/share"));

        let lock_desktop =
            fs::read_to_string(xdg_data.join("applications/xfce4-lock-screen.desktop")).unwrap();
        assert!(lock_desktop.contains("Exec=/bin/true\n"));
        assert!(lock_desktop.contains("Hidden=true\n"));
        assert!(lock_desktop.contains("NoDisplay=true\n"));

        for svc in [
            "org.xfce.ScreenSaver",
            "org.freedesktop.ScreenSaver",
            "org.mate.ScreenSaver",
            "org.gnome.ScreenSaver",
        ] {
            let txt = fs::read_to_string(
                xdg_data
                    .join("dbus-1/services")
                    .join(format!("{svc}.service")),
            )
            .unwrap();
            assert!(txt.contains(&format!("Name={svc}\n")));
            assert!(txt.contains("Exec=/bin/true\n"));
        }

        for autostart in [
            "xiccd.desktop",
            "update-notifier.desktop",
            "spice-vdagent.desktop",
        ] {
            assert!(REAL_HOME_BLOCKED_AUTOSTARTS.contains(&autostart));
        }

        fs::create_dir_all(root.join(".run")).unwrap();
        fs::create_dir_all(root.join(".config")).unwrap();
        fs::create_dir_all(root.join(".cache")).unwrap();
        let auth = root.join(".run/Xauthority");
        fs::write(&auth, b"").unwrap();
        let user = RealUser {
            user: "edauser".into(),
            home: root.clone(),
            shell: PathBuf::from("/bin/sh"),
            lang: "C.UTF-8".into(),
        };
        let target = LaunchTarget::Xsession(make_builtin_spec(
            "Xfce Session",
            "xfce",
            "XFCE",
            "/usr/bin/xfce4-session",
        ));
        build_real_user_session_scripts(&root, &user, 77, &auth, &target, false).unwrap();
        let xs_text = fs::read_to_string(root.join(".run/xbridge-xsession.sh")).unwrap();
        assert!(xs_text.contains(
            "xfconf-query -c xfce4-session -p /general/LockCommand -n -t string -s /bin/true"
        ));
        assert!(xs_text.contains(".local/share"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sweep_orphan_profiles_removes_dead_ephemeral_and_preserves_live_and_persistent() {
        let root = temp_test_dir("orphan-sweep");
        let profiles = root.join("profiles");
        DirBuilder::new().mode(0o700).create(&profiles).unwrap();

        // 1) Leftover xb-rh-* with dead PID -> removed
        let dead_rh = profiles.join("xb-rh-dead1234");
        fs::create_dir_all(dead_rh.join(".run")).unwrap();
        fs::write(dead_rh.join(".run/status"), "999 2147483600 2147483601\n").unwrap();

        // 2) Crashed <32-hex> with leftover .run/status & dead PID -> removed
        let crashed_hex = profiles.join("0123456789abcdef0123456789abcdef");
        fs::create_dir_all(crashed_hex.join(".run")).unwrap();
        fs::write(
            crashed_hex.join(".run/status"),
            "998 2147483602 2147483603\n",
        )
        .unwrap();

        // 3) Leftover --real-home <32-hex> (.xbridge-ephemeral, no status) -> removed
        let ephem_hex = profiles.join("fedcba9876543210fedcba9876543210");
        fs::create_dir_all(ephem_hex.join(".run")).unwrap();
        fs::write(ephem_hex.join(".xbridge-ephemeral"), "1\n").unwrap();

        // 4) Live <32-hex> whose Xvfb PID is our own live PID -> preserved!
        let live_hex = profiles.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        fs::create_dir_all(live_hex.join(".run")).unwrap();
        fs::write(
            live_hex.join(".run/status"),
            format!("997 {} {}\n", std::process::id(), std::process::id()),
        )
        .unwrap();

        // 5) Cleanly-exited persistent sandbox <32-hex> (no .run/status, no .xbridge-ephemeral) -> preserved!
        let persistent_hex = profiles.join("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        fs::create_dir_all(persistent_hex.join("Documents")).unwrap();
        fs::write(persistent_hex.join("Documents/retained"), "keep").unwrap();

        // 6) Non-session sibling file (`xstartup`) -> preserved!
        fs::write(profiles.join("xstartup"), "#!/bin/sh\n").unwrap();

        sweep_orphan_profiles(&profiles);

        assert!(!dead_rh.exists());
        assert!(!crashed_hex.exists());
        assert!(!ephem_hex.exists());
        assert!(live_hex.exists());
        assert_eq!(
            fs::read_to_string(persistent_hex.join("Documents/retained")).unwrap(),
            "keep"
        );
        assert!(profiles.join("xstartup").is_file());

        let _ = fs::remove_dir_all(&root);
    }

    struct RawXkbGetStateReply {
        locked_mods: u8,
    }

    impl TryParse for RawXkbGetStateReply {
        fn try_parse(value: &[u8]) -> std::result::Result<(Self, &[u8]), ParseError> {
            if value.len() < 32 || value[0] != 1 {
                return Err(ParseError::InvalidValue);
            }
            Ok((
                Self {
                    locked_mods: value[11],
                },
                &value[32..],
            ))
        }
    }

    fn query_xkb_locked_mods(conn: &RustConnection, major_opcode: u8) -> u8 {
        let len = 2u16.to_ne_bytes();
        let dev = XKB_USE_CORE_KBD.to_ne_bytes();
        let req = [major_opcode, 4, len[0], len[1], dev[0], dev[1], 0, 0];
        conn.send_request_with_reply::<RawXkbGetStateReply>(&[IoSlice::new(&req)], Vec::new())
            .unwrap()
            .reply()
            .unwrap()
            .locked_mods
    }

    #[test]
    fn xvfb_displayfd_xauth_sync_cleanup_and_xkb_synclocks_without_phantom_keys() {
        use x11rb::protocol::xproto::ChangeWindowAttributesAux;
        use x11rb::protocol::xproto::EventMask;

        let xvfb = Path::new("/usr/bin/Xvfb");
        if !is_executable_file(xvfb) {
            return;
        }
        let root = temp_test_dir("synclocks");
        let fake_home = root.join("real-home");
        DirBuilder::new().mode(0o700).create(&fake_home).unwrap();
        let auth = root.join("Xauthority");
        let mut cookie = [0u8; 16];
        getrandom::fill(&mut cookie).unwrap();
        authority_wildcard(&auth, &cookie).unwrap();

        let (read_end, write_end) = std::io::pipe().unwrap();
        let wfd = write_end.as_raw_fd();
        let mut cmd = Command::new(xvfb);
        cmd.args(["-displayfd", &wfd.to_string()])
            .args(["-nolisten", "tcp", "-noreset", "-s", "0", "-dpms", "-auth"])
            .arg(&auth)
            .args(["-screen", "0", "320x240x24", "-nocursor"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        fcntl_setfd(&write_end, FdFlags::empty()).unwrap();
        let mut server = Group::start(&mut cmd).unwrap();
        drop(write_end);

        let disp = read_displayfd(read_end, &server, WAIT).unwrap();
        let socket_cleanup = X11SocketCleanup { display_num: disp };
        authority(&auth, disp, &cookie).unwrap();

        // Verify ~/.Xauthority merge and removal via RealHomeXauthGuard
        if find_in_std_path("xauth").is_some() {
            let guard = RealHomeXauthGuard::sync_add(&fake_home, disp, &cookie)
                .expect("xauth sync_add should succeed");
            assert!(fake_home.join(".Xauthority").is_file());
            drop(guard);
            let listed = Command::new("xauth")
                .args(["-f"])
                .arg(fake_home.join(".Xauthority"))
                .arg("list")
                .output()
                .unwrap();
            let list_txt = String::from_utf8_lossy(&listed.stdout);
            assert!(
                !list_txt.contains(&format!(":{disp} ")),
                "expected :{disp} removed from ~/.Xauthority, got: {list_txt}"
            );
        }

        // Connect two independent X11 clients: one controller, one observer listening for key events
        let conn = connect(&mut server, disp, &cookie).unwrap();
        let observer = connect(&mut server, disp, &cookie).unwrap();
        let root_win = observer.setup().roots[0].root;
        observer
            .change_window_attributes(
                root_win,
                &ChangeWindowAttributesAux::new()
                    .event_mask(EventMask::KEY_PRESS | EventMask::KEY_RELEASE),
            )
            .unwrap()
            .check()
            .unwrap();

        let mut xkb = XkbLockSync::Unprobed;
        apply_xkb_lock_state(&conn, &mut xkb, true, true).unwrap();
        let _ = init_xkb_lock_sync(&observer);
        let XkbLockSync::Ready {
            major_opcode,
            num_mask,
        } = xkb
        else {
            panic!("expected XKB Ready on Xvfb");
        };

        for (caps, num) in [(true, true), (false, true), (true, false), (false, false)] {
            apply_xkb_lock_state(&conn, &mut xkb, caps, num).unwrap();
            conn.flush().unwrap();
            let expected =
                (if caps { XKB_CAPS_LOCK_MASK } else { 0 }) | (if num { num_mask } else { 0 });
            let locked = query_xkb_locked_mods(&observer, major_opcode);
            assert_eq!(
                locked & (XKB_CAPS_LOCK_MASK | num_mask),
                expected,
                "mismatch for caps={caps}, num={num}"
            );
            let ptr = observer.query_pointer(root_win).unwrap().reply().unwrap();
            assert_eq!(
                (u16::from(ptr.mask) as u8) & (XKB_CAPS_LOCK_MASK | num_mask),
                expected
            );
            // Verify ZERO phantom KeyPress / KeyRelease events were injected!
            while let Some(ev) = observer.poll_for_event().unwrap() {
                assert!(
                    !matches!(ev, Event::KeyPress(_) | Event::KeyRelease(_)),
                    "SyncLocks injected phantom key event: {ev:?}"
                );
            }
        }

        drop(observer);
        drop(conn);
        // Simulate SIGKILL bypassing Xorg's own socket unlink, and verify X11SocketCleanup unlinks it!
        let pid = Pid::from_child(&server.0);
        let _ = kill_process_group(pid, Signal::KILL);
        let _ = server.0.wait();
        drop(server);
        drop(socket_cleanup);
        assert!(
            !Path::new(&format!("/tmp/.X11-unix/X{disp}")).exists(),
            "stale /tmp/.X11-unix/X{disp} was not unlinked after SIGKILL"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
