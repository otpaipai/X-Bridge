//! Orphan profile GC, desktop config seeding, XFCE XML patching, lock-screen
//! D-Bus masking, and login-shell/`Xsession` script rendering from `server/assets/scripts/`.
use super::{
    catalog::{LaunchTarget, RealUser},
    supervisor::{is_pid_alive_for_uid, unlink_stale_x11_endpoints},
};
use anyhow::Result;
use rustix::process::getuid;
use std::{
    collections::BTreeSet,
    fs::{self, DirBuilder, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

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

const XRDB_MERGE_TEMPLATE: &str = include_str!("../../assets/scripts/xrdb-merge.sh");
const XSESSION_TEMPLATE: &str = include_str!("../../assets/scripts/xbridge-xsession.sh");
const XSESSION_TAIL_TEMPLATE: &str = include_str!("../../assets/scripts/xbridge-xsession-tail.sh");
const LOGIN_TEMPLATE: &str = include_str!("../../assets/scripts/xbridge-login.sh");
const EXEC_TEMPLATE: &str = include_str!("../../assets/scripts/xbridge-exec.sh");

pub(super) fn private_directory(path: &Path) -> Result<()> {
    DirBuilder::new().mode(0o700).create(path)?;
    Ok(())
}

pub(super) fn ensure_private_directory(path: &Path) -> Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    Ok(())
}

pub(super) fn write_lock_screen_guards(session_dir: &Path) -> Result<PathBuf> {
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

pub(super) fn sweep_orphan_profiles_once(profiles_root: &Path) {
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

fn copy_tree_bounded(src: &Path, dst: &Path, budget: &mut usize) -> Result<()> {
    copy_tree_bounded_inner(src, dst, budget, 0)
}

fn ensure_owner_writable_file(path: &Path, base_mode: u32) {
    let mode = (base_mode & 0o777) | 0o600;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

// xfdesktop ties positions to the monitor identifiers of the original
// desktop. Importing them into a fresh Xvfb ("screen") opens its monitor
// chooser. Older .rc layouts can also be migrated into the new YAML file.
fn is_xfdesktop_layout(path: &Path) -> bool {
    if !path.parent().is_some_and(|p| p.ends_with("xfce4/desktop")) {
        return false;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name == "icons.screen.latest.rc"
        || name.strip_prefix("icons.screen").is_some_and(|suffix| {
            suffix.starts_with(|c: char| c.is_ascii_digit())
                && (suffix.ends_with(".yaml") || suffix.ends_with(".rc"))
        })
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
        if is_xfdesktop_layout(&from) {
            continue;
        }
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
        fs::write(&path, include_str!("../../config/xfce4-desktop.xml"))?;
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
        fs::write(&path, include_str!("../../config/xfwm4.xml"))?;
    }
    Ok(())
}

pub(super) fn seed_real_user_config(session_dir: &Path, real_home: &Path) -> Result<()> {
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

pub(super) fn seed_autostarts(home: &Path, is_real_home: bool) -> Result<()> {
    if !is_real_home {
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
    // In real-home desktop mode, keep normal XFCE desktop autostarts so the
    // session matches native VNC/X11 XFCE, masking only screen lockers,
    // power managers, and heavy background indexers inappropriate for Xvfb.
    for blocked in REAL_HOME_BLOCKED_AUTOSTARTS {
        fs::write(
            home.join(".config/autostart").join(blocked),
            "[Desktop Entry]\nType=Application\nName=Disabled\nHidden=true\n",
        )?;
    }
    Ok(())
}

pub(super) fn seed_xfce_settings(home: &Path, is_real_home: bool) -> Result<()> {
    let settings = home.join(".config/xfce4/xfconf/xfce-perchannel-xml");
    fs::create_dir_all(&settings)?;
    if is_real_home {
        fs::write(
            settings.join("xfce4-session.xml"),
            include_str!("../../config/xfce4-session-user.xml"),
        )?;
        ensure_xfwm4_compositing_disabled(&settings)?;
        ensure_valid_xfce_desktop_xml(&settings)?;
    } else {
        fs::write(
            settings.join("xfce4-session.xml"),
            include_str!("../../config/xfce4-session.xml"),
        )?;
        fs::write(
            settings.join("xfwm4.xml"),
            include_str!("../../config/xfwm4.xml"),
        )?;
        fs::write(
            settings.join("xfce4-panel.xml"),
            include_str!("../../config/xfce4-panel.xml"),
        )?;
        fs::write(
            settings.join("xfce4-desktop.xml"),
            include_str!("../../config/xfce4-desktop.xml"),
        )?;
    }
    Ok(())
}

pub(super) fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub(super) fn write_executable_script(path: &Path, body: &str) -> Result<()> {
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

pub(super) fn is_plasma_desktop(desktop_session: &str, xdg_current: &str) -> bool {
    let ds = desktop_session.to_ascii_lowercase();
    ds.starts_with("plasma")
        || xdg_current
            .split(':')
            .any(|part| part.eq_ignore_ascii_case("KDE"))
}

/// Single-pass `@TOKEN@` template renderer so substituted values are never re-scanned.
fn render_template(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len() + 128);
    let mut rest = template;
    while let Some(start) = rest.find('@') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('@') {
            let key = &after[..end];
            if let Some((_, val)) = vars.iter().find(|(k, _)| *k == key) {
                out.push_str(val);
                rest = &after[end + 1..];
                continue;
            }
        }
        out.push('@');
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Generate the ETX-style cross-distro login-shell + native `Xsession` wrapper
/// scripts inside `<session_dir>/.run/` from `server/assets/scripts/*.sh`:
/// 1. `xbridge-login.sh` preserves the isolated `dbus-run-session` bus address and
///    invokes the user's real login shell (`bash`/`zsh`/`sh`/`ksh`/`fish` `-l` via
///    positional parameters, or `tcsh`/`csh` `-l` via single-quoted heredoc) so
///    `/etc/profile.d/*` and user dotfiles load without path expansion.
/// 2. `xbridge-xsession.sh` closes stdin (`exec </dev/null`), isolates `ERRFILE`,
///    `ICEAUTHORITY`, and `session.log`, runs mandatory root-owned hooks in
///    `/etc/xbridge/pre-session.d/*.sh`, re-pins session environment variables,
///    applies Xresources/XKB/compositor hooks, and execs `Xsession` or `xstartup`.
pub(super) fn build_real_user_session_scripts(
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
    let xrdb_merge = XRDB_MERGE_TEMPLATE.trim_end();

    let (desktop_label, desktop_session, xdg_current, launch_tail) = match target {
        LaunchTarget::Script {
            label,
            desktop_session,
            path,
        } => (
            label.clone(),
            desktop_session.clone(),
            label.clone(),
            format!("{xrdb_merge}\nexec {}", sh_quote(&path.to_string_lossy())),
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
                let exec_body =
                    render_template(EXEC_TEMPLATE, &[("QUOTED_TOKENS", &quoted_tokens)]);
                write_executable_script(&helper, &exec_body)?;
                sh_quote(&helper.to_string_lossy())
            } else {
                sh_quote(&spec.exec_cmd)
            };
            let ds_q = sh_quote(&spec.desktop_session);
            let tail = render_template(
                XSESSION_TAIL_TEMPLATE.trim_end(),
                &[
                    ("DS_Q", &ds_q),
                    ("QUOTED_DEBIAN_EXEC", &quoted_debian_exec),
                    ("QUOTED_TOKENS", &quoted_tokens),
                    ("XRDB_MERGE", xrdb_merge),
                ],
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
         export SDL_IM_MODULE='fcitx'"
    } else {
        ""
    };
    let kwin_block = if is_plasma_desktop(&desktop_session, &xdg_current) {
        "export KWIN_COMPOSE='N'"
    } else {
        ""
    };

    let home_q = sh_quote(&real.home.to_string_lossy());
    let user_q = sh_quote(&real.user);
    let shell_q = sh_quote(&real.shell.to_string_lossy());
    let lang_q = sh_quote(&real.lang);
    let disp_s = display.to_string();
    let auth_q = sh_quote(&auth.to_string_lossy());
    let run_q = sh_quote(&run_dir.to_string_lossy());
    let cfg_q = sh_quote(&cfg_dir.to_string_lossy());
    let cache_q = sh_quote(&cache_dir.to_string_lossy());
    let xdg_data_q = sh_quote(&xdg_data_dir.to_string_lossy());
    let ds_q = sh_quote(&desktop_session);
    let xdg_cur_q = sh_quote(&xdg_current);

    let xsession_body = render_template(
        XSESSION_TEMPLATE,
        &[
            ("HOME", &home_q),
            ("USER", &user_q),
            ("SHELL", &shell_q),
            ("LANG", &lang_q),
            ("DISPLAY", &disp_s),
            ("AUTH", &auth_q),
            ("RUN_DIR", &run_q),
            ("CFG_DIR", &cfg_q),
            ("CACHE_DIR", &cache_q),
            ("XDG_DATA", &xdg_data_q),
            ("DESKTOP_SESSION", &ds_q),
            ("XDG_CURRENT_DESKTOP", &xdg_cur_q),
            ("PINYIN_BLOCK", pinyin_block),
            ("KWIN_BLOCK", kwin_block),
            ("LAUNCH_TAIL", &launch_tail),
        ],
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
    let login_body = render_template(LOGIN_TEMPLATE, &[("INVOKE_BLOCK", &invoke_block)]);
    write_executable_script(&login_script, &login_body)?;
    Ok((desktop_label, login_script))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::catalog::{XsessionSpec, make_builtin_spec, temp_test_dir};
    use std::process::Command;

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
    fn fresh_xvfb_does_not_import_foreign_monitor_layouts() {
        let root = temp_test_dir("desktop-layout");
        let home = root.join("home");
        let session = root.join("session");
        let desktop = ".config/xfce4/desktop";
        let src = home.join(desktop);
        let dst = session.join(desktop);
        fs::create_dir_all(&src).unwrap();
        let layouts = [
            "icons.screen0.yaml",
            "icons.screen12.yaml",
            "icons.screen0.rc",
            "icons.screen0-1920x1080.rc",
            "icons.screen.latest.rc",
        ];
        for name in layouts {
            fs::write(src.join(name), "VNC-0").unwrap();
        }
        fs::write(src.join("accels.scm"), "custom shortcuts").unwrap();
        seed_real_user_config(&session, &home).unwrap();
        for name in layouts {
            assert!(!dst.join(name).exists());
            assert_eq!(fs::read_to_string(src.join(name)).unwrap(), "VNC-0");
        }
        assert_eq!(
            fs::read_to_string(dst.join("accels.scm")).unwrap(),
            "custom shortcuts"
        );
        fs::write(dst.join("icons.screen0.yaml"), "screen").unwrap();
        seed_real_user_config(&session, &home).unwrap();
        assert_eq!(
            fs::read_to_string(dst.join("icons.screen0.yaml")).unwrap(),
            "screen"
        );
        assert!(!is_xfdesktop_layout(Path::new(
            "other/desktop/icons.screen0.yaml"
        )));
        fs::remove_dir_all(root).unwrap();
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

    #[test]
    fn real_user_session_scripts_chain_cleanly_with_opengl_wrappers() {
        use crate::display::catalog::{OpenGlLaunch, apply_opengl_to_target};

        let root = temp_test_dir("vgl-seed");
        let run_dir = root.join(".run");
        fs::create_dir_all(&run_dir).unwrap();
        fs::create_dir_all(root.join(".config")).unwrap();
        fs::create_dir_all(root.join(".cache")).unwrap();
        let auth = run_dir.join("Xauthority");
        fs::write(&auth, b"").unwrap();
        let user = RealUser {
            user: "edauser".into(),
            home: root.clone(),
            shell: PathBuf::from("/bin/sh"),
            lang: "C.UTF-8".into(),
        };

        let base_spec = make_builtin_spec("Xfce Session", "xfce", "XFCE", "/usr/bin/xfce4-session");
        let vgl_launch = OpenGlLaunch::VirtualGl {
            vglrun: PathBuf::from("/opt/VirtualGL/bin/vglrun"),
            render_node: PathBuf::from("/dev/dri/renderD128"),
        };
        let vgl_target =
            apply_opengl_to_target(LaunchTarget::Xsession(base_spec), &vgl_launch, &run_dir)
                .unwrap();
        let (_, login_sh) =
            build_real_user_session_scripts(&root, &user, 78, &auth, &vgl_target, false).unwrap();
        let xs_text = fs::read_to_string(run_dir.join("xbridge-xsession.sh")).unwrap();
        let vgl_wrapper = run_dir.join("xbridge-vgl.sh");
        let vgl_text = fs::read_to_string(&vgl_wrapper).unwrap();
        assert!(xs_text.contains(&vgl_wrapper.to_string_lossy().into_owned()));
        assert!(vgl_text.contains("unset LIBGL_ALWAYS_SOFTWARE GALLIUM_DRIVER"));
        assert!(vgl_text.contains(
            "exec '/opt/VirtualGL/bin/vglrun' '-d' '/dev/dri/renderD128' '/usr/bin/xfce4-session'"
        ));
        for script in [
            &login_sh,
            &run_dir.join("xbridge-xsession.sh"),
            &vgl_wrapper,
        ] {
            assert!(
                Command::new("/bin/sh")
                    .arg("-n")
                    .arg(script)
                    .status()
                    .unwrap()
                    .success(),
                "sh -n failed for {}",
                script.display()
            );
        }

        let sw_target = apply_opengl_to_target(
            LaunchTarget::Script {
                label: "X-Bridge".into(),
                desktop_session: "xbridge".into(),
                path: PathBuf::from("/bin/true"),
            },
            &OpenGlLaunch::Software,
            &run_dir,
        )
        .unwrap();
        build_real_user_session_scripts(&root, &user, 78, &auth, &sw_target, false).unwrap();
        let sw_text = fs::read_to_string(&vgl_wrapper).unwrap();
        assert!(sw_text.contains("export LIBGL_ALWAYS_SOFTWARE='1'"));
        assert!(!sw_text.contains("vglrun"));
        assert!(
            Command::new("/bin/sh")
                .arg("-n")
                .arg(&vgl_wrapper)
                .status()
                .unwrap()
                .success()
        );

        let _ = fs::remove_dir_all(&root);
    }
}
