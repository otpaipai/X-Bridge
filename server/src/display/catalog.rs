//! `.desktop` and `/etc/xbridge/profiles.d/*.conf` parser and catalog resolution.
use super::seed::{sh_quote, write_executable_script};
use anyhow::{Context, Result, ensure};
use rustix::{
    fs::{Access, access},
    process::{getgid, getuid},
};
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
};
use xb_protocol::{
    Size,
    control::{ClipboardPolicy, DlpPolicy, FilePolicy},
};

use super::numa::NumaPolicy;

#[allow(dead_code)]
const MAX_PROFILE_OPTIONS: usize = 32;
const MAX_PROFILE_ID_BYTES: usize = 32;
const MAX_PROFILE_LABEL_BYTES: usize = 64;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpenGlMode {
    #[default]
    Auto,
    Vgl,
    Software,
}

impl std::str::FromStr for OpenGlMode {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "vgl" => Ok(Self::Vgl),
            "software" => Ok(Self::Software),
            other => Err(format!(
                "expected 'auto', 'vgl', or 'software', got '{other}'"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OpenGlLaunch {
    /// Leave default session environment intact (used for `auto` fallback).
    Default,
    /// Wrap session command with `vglrun -d <render_node>` and unset software GLX overrides.
    VirtualGl {
        vglrun: PathBuf,
        render_node: PathBuf,
    },
    /// Force Mesa software rasterization (`LIBGL_ALWAYS_SOFTWARE=1`), never invoke `vglrun`.
    Software,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XsessionSpec {
    pub name: String,
    pub desktop_session: String,
    pub xdg_current_desktop: String,
    pub exec_cmd: String,
    pub exec_args: Vec<String>,
}

impl XsessionSpec {
    pub(super) fn uses_gnome_shell(&self) -> bool {
        // Flashback also advertises GNOME, but uses Metacity instead of Shell.
        matches!(
            self.desktop_session.as_str(),
            "gnome" | "gnome-xorg" | "gnome-classic" | "gnome-classic-xorg"
        ) || self
            .xdg_current_desktop
            .split(':')
            .any(|d| d == "GNOME-Classic")
            || (matches!(self.desktop_session.as_str(), "ubuntu" | "ubuntu-xorg")
                && self.xdg_current_desktop.split(':').any(|d| d == "GNOME"))
    }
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
        opengl: OpenGlMode,
    },
    WithOpenGl {
        session: Box<DesktopSession>,
        opengl: OpenGlMode,
    },
}

pub(super) fn find_in_std_path(prog: &str) -> Option<PathBuf> {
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

pub(super) fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && (m.mode() & 0o111 != 0))
}

fn find_vglrun_in_path(path_env: Option<&OsStr>) -> Option<PathBuf> {
    let path_os = path_env?;
    for dir in std::env::split_paths(path_os) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join("vglrun");
        if is_executable_file(&candidate) && access(&candidate, Access::EXEC_OK).is_ok() {
            return Some(candidate);
        }
    }
    None
}

fn parse_render_node_index(file_name: &str) -> Option<u32> {
    let digits = file_name.strip_prefix("renderD")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u32>().ok()
}

fn find_accessible_render_node(
    dri_dir: &Path,
    access_check: &impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let entries = fs::read_dir(dri_dir).ok()?;
    let mut candidates: Vec<(u32, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if let Some(index) = parse_render_node_index(name_str) {
            candidates.push((index, name_str.to_owned(), entry.path()));
        }
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    candidates
        .into_iter()
        .map(|(_, _, path)| path)
        .find(|path| access_check(path))
}

pub(super) fn is_render_node_accessible(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() || m.file_type().is_char_device())
        && access(path, Access::READ_OK | Access::WRITE_OK).is_ok()
}

pub(super) fn resolve_opengl_launch(
    mode: OpenGlMode,
    path_env: Option<&OsStr>,
    dri_dir: &Path,
    access_check: impl Fn(&Path) -> bool,
) -> Result<OpenGlLaunch> {
    match mode {
        OpenGlMode::Software => Ok(OpenGlLaunch::Software),
        OpenGlMode::Auto => {
            let Some(vglrun) = find_vglrun_in_path(path_env) else {
                return Ok(OpenGlLaunch::Default);
            };
            let Some(render_node) = find_accessible_render_node(dri_dir, &access_check) else {
                return Ok(OpenGlLaunch::Default);
            };
            Ok(OpenGlLaunch::VirtualGl {
                vglrun,
                render_node,
            })
        }
        OpenGlMode::Vgl => {
            let vglrun = find_vglrun_in_path(path_env).ok_or_else(|| {
                anyhow::anyhow!(
                    "opengl=vgl requested, but 'vglrun' was not found as an executable file in PATH"
                )
            })?;
            let render_node = find_accessible_render_node(dri_dir, &access_check).ok_or_else(|| {
                anyhow::anyhow!(
                    "opengl=vgl requested, but no readable/writable render node (renderD*) was found in {}",
                    dri_dir.display()
                )
            })?;
            Ok(OpenGlLaunch::VirtualGl {
                vglrun,
                render_node,
            })
        }
    }
}

pub(super) fn resolve_opengl_launch_default(mode: OpenGlMode) -> Result<OpenGlLaunch> {
    let path_env = std::env::var_os("PATH");
    resolve_opengl_launch(
        mode,
        path_env.as_deref(),
        Path::new("/dev/dri"),
        is_render_node_accessible,
    )
}

pub(super) fn wrap_exec_args_for_opengl(
    launch: &OpenGlLaunch,
    exec_args: &[String],
) -> Vec<String> {
    match launch {
        OpenGlLaunch::VirtualGl {
            vglrun,
            render_node,
        } => {
            let mut out = Vec::with_capacity(exec_args.len() + 3);
            out.push(vglrun.to_string_lossy().into_owned());
            out.push("-d".to_owned());
            out.push(render_node.to_string_lossy().into_owned());
            out.extend(exec_args.iter().cloned());
            out
        }
        OpenGlLaunch::Default | OpenGlLaunch::Software => exec_args.to_vec(),
    }
}

pub(super) fn render_opengl_wrapper_script(
    launch: &OpenGlLaunch,
    exec_args: &[String],
) -> Option<String> {
    if exec_args.is_empty() {
        return None;
    }
    let wrapped = wrap_exec_args_for_opengl(launch, exec_args);
    let quoted = wrapped
        .iter()
        .map(|arg| sh_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    match launch {
        OpenGlLaunch::Default => None,
        OpenGlLaunch::VirtualGl { .. } => Some(format!(
            "#!/bin/sh\nunset LIBGL_ALWAYS_SOFTWARE GALLIUM_DRIVER\nexec {quoted}\n"
        )),
        OpenGlLaunch::Software => Some(format!(
            "#!/bin/sh\nexport LIBGL_ALWAYS_SOFTWARE='1'\nexec {quoted}\n"
        )),
    }
}

pub(super) fn apply_opengl_to_target(
    target: LaunchTarget,
    opengl: &OpenGlLaunch,
    run_dir: &Path,
) -> Result<LaunchTarget> {
    match opengl {
        OpenGlLaunch::Default => Ok(target),
        OpenGlLaunch::VirtualGl { .. } | OpenGlLaunch::Software => match target {
            LaunchTarget::Script {
                label,
                desktop_session,
                path,
            } => {
                let target_arg = vec![path.to_string_lossy().into_owned()];
                let body = render_opengl_wrapper_script(opengl, &target_arg)
                    .context("empty script target for OpenGL wrapper")?;
                let wrapper = run_dir.join("xbridge-vgl.sh");
                write_executable_script(&wrapper, &body)?;
                Ok(LaunchTarget::Script {
                    label,
                    desktop_session,
                    path: wrapper,
                })
            }
            LaunchTarget::Xsession(mut spec) => {
                let body = render_opengl_wrapper_script(opengl, &spec.exec_args)
                    .context("empty desktop command for OpenGL wrapper")?;
                let wrapper = run_dir.join("xbridge-vgl.sh");
                write_executable_script(&wrapper, &body)?;
                let wrapper_s = wrapper.to_string_lossy().into_owned();
                spec.exec_cmd = wrapper_s.clone();
                spec.exec_args = vec![wrapper_s];
                Ok(LaunchTarget::Xsession(spec))
            }
        },
    }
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

pub(super) fn make_builtin_spec(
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
                "no X11 desktop session found. Install an X11 desktop or xterm (sudo apt install xterm / sudo dnf install xterm), or configure an executable xstartup"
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
    dlp: DlpPolicy,
    composite: bool,
    opengl: OpenGlMode,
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
    let mut dlp = DlpPolicy::default();
    let mut composite = true;
    let mut opengl = OpenGlMode::default();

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
        if !matches!(key, "composite" | "opengl") && (val.is_empty() || val.contains('\0')) {
            continue;
        }
        match key {
            "id" => id = Some(val.to_owned()),
            "label" => label = Some(val.to_owned()),
            "exec" => exec_cmd = Some(val.to_owned()),
            "desktop" => desktop_ref = Some(val.to_owned()),
            "clipboard_policy" => dlp.clipboard = val.parse::<ClipboardPolicy>().ok()?,
            "file_policy" => dlp.files = val.parse::<FilePolicy>().ok()?,
            "composite" => {
                composite = match val.to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" | "yes" => true,
                    "off" | "false" | "0" | "no" => false,
                    _ => return None,
                };
            }
            "opengl" => {
                opengl = val.parse::<OpenGlMode>().ok()?;
            }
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
        dlp,
        composite,
        opengl,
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

pub(super) enum LaunchTarget {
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

    pub(crate) fn description(&self) -> Result<String> {
        // resolve() only constructs Auto, Mode or Script. None writes a file.
        match self {
            Self::Auto {
                profiles,
                user_home,
            } => {
                if let Some(path) = find_auto_xstartup(profiles, user_home.as_deref(), false) {
                    return Ok(path.display().to_string());
                }
                Ok(resolve_xsession_spec(DesktopMode::Auto)?.name)
            }
            Self::Mode(mode) => Ok(resolve_xsession_spec(*mode)?.name),
            Self::Script(path) => Ok(path.display().to_string()),
            Self::InlineScript { label, .. } => Ok(label.clone()),
            Self::Xsession(spec) => Ok(spec.name.clone()),
            Self::WithOpenGl { session, .. } => session.description(),
        }
    }

    pub(super) fn resolve_target(
        &self,
        run_dir: &Path,
        sandbox_only: bool,
    ) -> Result<LaunchTarget> {
        let (target, opengl) = self.resolve_raw_target(run_dir, sandbox_only)?;
        let gl_launch = resolve_opengl_launch_default(opengl)?;
        apply_opengl_to_target(target, &gl_launch, run_dir)
    }

    fn resolve_raw_target(
        &self,
        run_dir: &Path,
        sandbox_only: bool,
    ) -> Result<(LaunchTarget, OpenGlMode)> {
        match self {
            Self::WithOpenGl { session, opengl } => {
                let (target, _) = session.resolve_raw_target(run_dir, sandbox_only)?;
                Ok((target, *opengl))
            }
            Self::Script(path) => Ok((
                LaunchTarget::Script {
                    label: "X-Bridge".to_owned(),
                    desktop_session: "xbridge".to_owned(),
                    path: validate_xstartup(path)?,
                },
                OpenGlMode::Auto,
            )),
            Self::InlineScript {
                label,
                desktop_session,
                shell_body,
                opengl,
            } => {
                let script_path = run_dir.join("xbridge-profile.sh");
                write_executable_script(&script_path, &format!("#!/bin/sh\n{shell_body}\n"))?;
                Ok((
                    LaunchTarget::Script {
                        label: label.clone(),
                        desktop_session: desktop_session.clone(),
                        path: script_path,
                    },
                    *opengl,
                ))
            }
            Self::Xsession(spec) => {
                if sandbox_only
                    && spec.desktop_session == "xfce"
                    && is_executable_file(Path::new("/usr/bin/xfce4-session"))
                {
                    return Ok((
                        LaunchTarget::Xsession(make_builtin_spec(
                            &spec.name,
                            "xfce",
                            "XFCE",
                            "/usr/bin/xfce4-session",
                        )),
                        OpenGlMode::Auto,
                    ));
                }
                Ok((LaunchTarget::Xsession(spec.clone()), OpenGlMode::Auto))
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
                    return Ok((
                        LaunchTarget::Script {
                            label: "X-Bridge".to_owned(),
                            desktop_session: "xbridge".to_owned(),
                            path: script,
                        },
                        OpenGlMode::Auto,
                    ));
                }
                if sandbox_only && is_executable_file(Path::new("/usr/bin/xfce4-session")) {
                    return Ok((
                        LaunchTarget::Xsession(make_builtin_spec(
                            "Xfce Session",
                            "xfce",
                            "XFCE",
                            "/usr/bin/xfce4-session",
                        )),
                        OpenGlMode::Auto,
                    ));
                }
                Ok((
                    LaunchTarget::Xsession(resolve_xsession_spec(DesktopMode::Auto)?),
                    OpenGlMode::Auto,
                ))
            }
            Self::Mode(DesktopMode::Xfce) if sandbox_only => {
                ensure!(
                    is_executable_file(Path::new("/usr/bin/xfce4-session")),
                    "--desktop xfce requires /usr/bin/xfce4-session"
                );
                Ok((
                    LaunchTarget::Xsession(make_builtin_spec(
                        "Xfce Session",
                        "xfce",
                        "XFCE",
                        "/usr/bin/xfce4-session",
                    )),
                    OpenGlMode::Auto,
                ))
            }
            Self::Mode(m) => Ok((
                LaunchTarget::Xsession(resolve_xsession_spec(*m)?),
                OpenGlMode::Auto,
            )),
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
    /// True if the administrator supplied an explicit --max-size.
    pub fixed_capacity: bool,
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
    pub dlp_policy: DlpPolicy,
    /// Enable X11 COMPOSITE extension on Xvfb (default `true` for GNOME/GTK CSD).
    pub composite: bool,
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
                let _ = resolve_opengl_launch_default(conf.opengl)?;
                cloned.dlp_policy = self.dlp_policy.stricter(conf.dlp);
                cloned.composite = conf.composite;
                cloned.desktop = match conf.action {
                    AdminProfileAction::Exec(shell_body) => DesktopSession::InlineScript {
                        label: "X-Bridge".to_owned(),
                        desktop_session: conf.id,
                        shell_body,
                        opengl: conf.opengl,
                    },
                    AdminProfileAction::Desktop(desk) => {
                        let inner = resolve_named_xsession_or_mode(xsessions_dir, &desk)?;
                        if conf.opengl == OpenGlMode::Auto {
                            inner
                        } else {
                            DesktopSession::WithOpenGl {
                                session: Box::new(inner),
                                opengl: conf.opengl,
                            }
                        }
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
                    opengl: OpenGlMode::Auto,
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

#[cfg(test)]
pub(super) fn temp_test_dir(tag: &str) -> PathBuf {
    use std::os::unix::fs::DirBuilderExt;
    let mut rnd = [0u8; 8];
    getrandom::fill(&mut rnd).unwrap();
    let hex: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
    let dir = std::env::temp_dir().join(format!("xb-disp-test-{tag}-{hex}"));
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    dir
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::numa::NumaMode;

    #[test]
    fn shell_graphics_check_excludes_flashback_and_unrelated_desktops() {
        for (session, label, expected) in [
            ("gnome-classic", "GNOME-Classic:GNOME", true),
            ("gnome-classic-xorg", "GNOME", true),
            ("gnome-xorg", "GNOME", true),
            ("gnome", "GNOME", true),
            ("ubuntu-xorg", "ubuntu:GNOME", true),
            ("ubuntu", "Unity", false),
            ("gnome-flashback-metacity", "GNOME-Flashback:GNOME", false),
            ("xfce", "XFCE", false),
            ("xterm", "X-Bridge", false),
        ] {
            let spec = make_builtin_spec("Test", session, label, "/bin/sh");
            assert_eq!(spec.uses_gnome_shell(), expected, "{session}");
        }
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
        use crate::display::seed::sh_quote;
        assert_eq!(sh_quote("/home/otao"), "'/home/otao'");
        assert_eq!(sh_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn validate_xstartup_accepts_upg_0775_and_auto_probe_falls_back_on_invalid() {
        use std::os::unix::fs::PermissionsExt;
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
    fn composite_defaults_to_on_and_rejects_an_invalid_explicit_value() {
        for action in ["desktop=xfce", "exec=/usr/bin/xterm"] {
            for (setting, expected) in [
                ("", Some(true)),
                ("composite=on", Some(true)),
                ("composite=off", Some(false)),
                ("composite=", None),
                ("composite=maybe", None),
            ] {
                let text = format!("{action}\n{setting}\n");
                assert_eq!(
                    parse_admin_profile_conf_text("cad", &text).map(|p| p.composite),
                    expected,
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn opengl_defaults_to_auto_parses_modes_and_rejects_invalid_values() {
        assert_eq!(OpenGlMode::default(), OpenGlMode::Auto);
        assert_eq!("auto".parse::<OpenGlMode>(), Ok(OpenGlMode::Auto));
        assert_eq!(" VGL ".parse::<OpenGlMode>(), Ok(OpenGlMode::Vgl));
        assert_eq!("Software".parse::<OpenGlMode>(), Ok(OpenGlMode::Software));
        let err = "bogus".parse::<OpenGlMode>().unwrap_err();
        assert!(
            err.contains("bogus") && err.contains("auto") && err.contains("vgl"),
            "unexpected parse error: {err}"
        );
        assert!("".parse::<OpenGlMode>().is_err());

        for action in ["desktop=xfce", "exec=/usr/bin/xterm"] {
            for (setting, expected) in [
                ("", Some(OpenGlMode::Auto)),
                ("opengl=auto", Some(OpenGlMode::Auto)),
                ("opengl=vgl", Some(OpenGlMode::Vgl)),
                ("opengl=software", Some(OpenGlMode::Software)),
                ("opengl=", None),
                ("opengl=bogus", None),
            ] {
                let text = format!("{action}\n{setting}\n");
                assert_eq!(
                    parse_admin_profile_conf_text("cad", &text).map(|p| p.opengl),
                    expected,
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn resolve_opengl_launch_covers_auto_vgl_software_and_shell_safety() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        let root = temp_test_dir("opengl-probe");
        let bin_exec = root.join("bin with 'quote' $X");
        let bin_noexec = root.join("bin-noexec");
        let bin_empty = root.join("bin-empty");
        let dri_dir = root.join("dri with 'quote' $Y");
        let dri_empty = root.join("dri-empty");
        for d in [&bin_exec, &bin_noexec, &bin_empty, &dri_dir, &dri_empty] {
            fs::create_dir_all(d).unwrap();
        }

        let mock_vglrun = bin_exec.join("vglrun");
        write_executable_script(
            &mock_vglrun,
            "#!/bin/sh\n\
             printf '%s\\n' \"$@\" > \"${XB_TEST_ARGS:?}\"\n\
             printf '%s|%s' \"${LIBGL_ALWAYS_SOFTWARE-UNSET}\" \"${GALLIUM_DRIVER-UNSET}\" > \"${XB_TEST_ENV:?}\"\n",
        )
        .unwrap();

        let non_exec_vglrun = bin_noexec.join("vglrun");
        fs::write(&non_exec_vglrun, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&non_exec_vglrun, fs::Permissions::from_mode(0o644)).unwrap();

        // Populate render nodes out of lexical order to verify natural numeric sort + access filter
        let r128 = dri_dir.join("renderD128");
        let r129 = dri_dir.join("renderD129");
        let r9 = dri_dir.join("renderD9");
        let card0 = dri_dir.join("card0");
        let bad_name = dri_dir.join("renderD.bak");
        for p in [&r128, &r129, &r9, &card0, &bad_name] {
            fs::write(p, b"").unwrap();
        }

        let exec_path = std::env::join_paths([&bin_exec]).unwrap();
        let noexec_path = std::env::join_paths([&bin_noexec]).unwrap();
        let empty_path = std::env::join_paths([&bin_empty]).unwrap();

        // auto + vglrun + accessible renderD128 (with renderD9 inaccessible) -> VirtualGl on renderD128
        let auto_ok = resolve_opengl_launch(OpenGlMode::Auto, Some(&exec_path), &dri_dir, |p| {
            p == r128 || p == r129
        })
        .unwrap();
        assert_eq!(
            auto_ok,
            OpenGlLaunch::VirtualGl {
                vglrun: mock_vglrun.clone(),
                render_node: r128.clone(),
            }
        );

        // auto + missing vglrun -> Default (no error)
        assert_eq!(
            resolve_opengl_launch(OpenGlMode::Auto, Some(&empty_path), &dri_dir, |_| true).unwrap(),
            OpenGlLaunch::Default
        );
        // auto + non-executable vglrun -> Default (no error)
        assert_eq!(
            resolve_opengl_launch(OpenGlMode::Auto, Some(&noexec_path), &dri_dir, |_| true)
                .unwrap(),
            OpenGlLaunch::Default
        );
        // auto + missing PATH -> Default (no error)
        assert_eq!(
            resolve_opengl_launch(OpenGlMode::Auto, None, &dri_dir, |_| true).unwrap(),
            OpenGlLaunch::Default
        );
        // auto + empty dri dir -> Default (no error)
        assert_eq!(
            resolve_opengl_launch(OpenGlMode::Auto, Some(&exec_path), &dri_empty, |_| true)
                .unwrap(),
            OpenGlLaunch::Default
        );
        // auto + inaccessible render nodes -> Default (no error)
        assert_eq!(
            resolve_opengl_launch(OpenGlMode::Auto, Some(&exec_path), &dri_dir, |_| false).unwrap(),
            OpenGlLaunch::Default
        );

        // vgl + vglrun + accessible renderD128 -> VirtualGl
        let vgl_ok =
            resolve_opengl_launch(OpenGlMode::Vgl, Some(&exec_path), &dri_dir, |p| p == r128)
                .unwrap();
        assert_eq!(vgl_ok, auto_ok);

        // vgl + missing/non-exec vglrun -> clear error
        let err_missing_vgl =
            resolve_opengl_launch(OpenGlMode::Vgl, Some(&empty_path), &dri_dir, |_| true)
                .unwrap_err()
                .to_string();
        assert!(err_missing_vgl.contains("vglrun"), "{err_missing_vgl}");

        let err_noexec_vgl =
            resolve_opengl_launch(OpenGlMode::Vgl, Some(&noexec_path), &dri_dir, |_| true)
                .unwrap_err()
                .to_string();
        assert!(err_noexec_vgl.contains("vglrun"), "{err_noexec_vgl}");

        // vgl + missing/inaccessible render nodes -> clear error
        let err_no_dri =
            resolve_opengl_launch(OpenGlMode::Vgl, Some(&exec_path), &dri_empty, |_| true)
                .unwrap_err()
                .to_string();
        assert!(err_no_dri.contains("renderD"), "{err_no_dri}");

        let err_denied_dri =
            resolve_opengl_launch(OpenGlMode::Vgl, Some(&exec_path), &dri_dir, |_| false)
                .unwrap_err()
                .to_string();
        assert!(err_denied_dri.contains("renderD"), "{err_denied_dri}");

        // software even when vglrun + renderD128 exist -> Software (never invokes vglrun)
        assert_eq!(
            resolve_opengl_launch(OpenGlMode::Software, Some(&exec_path), &dri_dir, |_| true)
                .unwrap(),
            OpenGlLaunch::Software
        );

        // Execute generated VirtualGl wrapper script and verify argv/env + shell-quoting safety
        let run_dir = root.join("run");
        fs::create_dir_all(&run_dir).unwrap();
        let args_out = root.join("args.txt");
        let env_out = root.join("env.txt");
        let target_spec = XsessionSpec {
            name: "Test".into(),
            desktop_session: "test".into(),
            xdg_current_desktop: "TEST".into(),
            exec_cmd: "/bin/true".into(),
            exec_args: vec![
                "/bin/app".into(),
                "arg with 'quote' $X".into(),
                "plain".into(),
            ],
        };
        let wrapped =
            apply_opengl_to_target(LaunchTarget::Xsession(target_spec), &vgl_ok, &run_dir).unwrap();
        let LaunchTarget::Xsession(wrapped_spec) = wrapped else {
            panic!("expected Xsession target");
        };
        assert_eq!(wrapped_spec.exec_args.len(), 1);
        let wrapper_path = PathBuf::from(&wrapped_spec.exec_args[0]);
        assert!(
            Command::new(&wrapper_path)
                .env("X", "POISONED")
                .env("Y", "POISONED")
                .env("LIBGL_ALWAYS_SOFTWARE", "1")
                .env("GALLIUM_DRIVER", "llvmpipe")
                .env("XB_TEST_ARGS", &args_out)
                .env("XB_TEST_ENV", &env_out)
                .status()
                .unwrap()
                .success()
        );
        let recorded_args: Vec<String> = fs::read_to_string(&args_out)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            recorded_args,
            vec![
                "-d",
                &r128.to_string_lossy(),
                "/bin/app",
                "arg with 'quote' $X",
                "plain",
            ]
        );
        assert_eq!(fs::read_to_string(&env_out).unwrap(), "UNSET|UNSET");

        // Execute generated Software wrapper script and verify LIBGL_ALWAYS_SOFTWARE=1 and no vglrun
        let probe_script = root.join("probe.sh");
        let sw_env_out = root.join("sw-env.txt");
        write_executable_script(
            &probe_script,
            "#!/bin/sh\nprintf '%s' \"${LIBGL_ALWAYS_SOFTWARE-UNSET}\" > \"${XB_SW_ENV:?}\"\n",
        )
        .unwrap();
        let sw_wrapped = apply_opengl_to_target(
            LaunchTarget::Script {
                label: "X-Bridge".into(),
                desktop_session: "xbridge".into(),
                path: probe_script,
            },
            &OpenGlLaunch::Software,
            &run_dir,
        )
        .unwrap();
        let LaunchTarget::Script {
            path: sw_wrapper, ..
        } = sw_wrapped
        else {
            panic!("expected Script target");
        };
        let sw_text = fs::read_to_string(&sw_wrapper).unwrap();
        assert!(!sw_text.contains("vglrun"), "unexpected vglrun: {sw_text}");
        assert!(
            Command::new(&sw_wrapper)
                .env_remove("LIBGL_ALWAYS_SOFTWARE")
                .env("XB_SW_ENV", &sw_env_out)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(fs::read_to_string(&sw_env_out).unwrap(), "1");

        // Default leaves target untouched
        let untouched = apply_opengl_to_target(
            LaunchTarget::Script {
                label: "X-Bridge".into(),
                desktop_session: "xbridge".into(),
                path: run_dir.join("orig.sh"),
            },
            &OpenGlLaunch::Default,
            &run_dir,
        )
        .unwrap();
        let LaunchTarget::Script { path, .. } = untouched else {
            panic!("expected Script target");
        };
        assert_eq!(path, run_dir.join("orig.sh"));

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
            "id=cad-env\nlabel=轻量 EDA 环境 (xfwm4 + 终端) — 超长标签测试截断安全边界验证文字文字文字文字\nexec=/bin/sh -c true\nclipboard_policy=c2s-only\nfile_policy=upload-only\ncomposite=off\n",
        )
        .unwrap();
        fs::write(
            profiles_d.join("02-bad-dlp.conf"),
            "id=bad-dlp\nlabel=Invalid DLP\nexec=/bin/sh -c true\nclipboard_policy=bogus\n",
        )
        .unwrap();
        fs::write(
            profiles_d.join("03-bad-comp.conf"),
            "id=bad-comp\nlabel=Invalid Composite\nexec=/bin/sh -c true\ncomposite=maybe\n",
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
            fixed_capacity: true,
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
            dlp_policy: DlpPolicy {
                clipboard: ClipboardPolicy::ServerToClientOnly,
                files: FilePolicy::Bidirectional,
            },
            composite: true,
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
        assert!(!catalog.iter().any(|p| p.id == "bad-dlp"));
        assert!(!catalog.iter().any(|p| p.id == "bad-comp"));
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
        let cad_launch = launch
            .with_profile_in(Some("cad-env"), &profiles_d, &xsessions_d, false)
            .unwrap();
        // Global s2c-only + profile c2s-only => Disabled; global bidirectional + profile upload-only => UploadOnly!
        assert_eq!(
            cad_launch.dlp_policy,
            DlpPolicy {
                clipboard: ClipboardPolicy::Disabled,
                files: FilePolicy::UploadOnly,
            }
        );
        assert!(!cad_launch.composite);
        assert!(launch.composite);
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
}
