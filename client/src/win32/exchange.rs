//! Explicit operations for a connected desktop. Only the UI thread touches
//! clipboard handles and common dialogs. File and clipboard tasks use their
//! own authenticated byte streams and do not block the display loop.
use super::{launcher::tr, *};
use anyhow::Context;
use std::{
    cell::{Cell, RefCell},
    ffi::OsString,
    os::windows::ffi::OsStringExt,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};
use tokio::{
    runtime::Handle,
    sync::{oneshot, watch},
};
use windows_sys::Win32::UI::Controls::Dialogs::*;
use xb_client::profiles::{COMMON, PORTRAIT, ULTRAWIDE, resolution_presets};
use xb_client::{connection::Connection, dlp::DlpGate, files};
use xb_protocol::{
    Size,
    control::{ClipboardPolicy, Denial, DlpPolicy, ShadowAccess, Ticket},
    exchange::{Clipboard, check_name},
};

pub const READY: u32 = WM_APP + 4;
// Windows has one clipboard, not one per window. Only the last activated
// viewer may auto-sync, including when the user copies in a local app.
static CLIPBOARD_WINDOW: AtomicUsize = AtomicUsize::new(0);
pub const PROGRESS: usize = 61;
pub const DISCONNECT: usize = 300;
pub const REMOTE_F4: usize = 301;
pub const PINYIN: usize = 302;
pub const FULLSCREEN: usize = 303;
pub const SPAN: usize = 304;
pub const NATIVE: usize = 305;
pub const FOLLOW: usize = 306;
pub const RESIZE: usize = 307;
pub const DIRTY: usize = 308;
pub const WINDOWED: usize = 309;
const COPY: usize = 310;
const SEND: usize = 311;
const UPLOAD: usize = 312;
const DOWNLOAD: usize = 313;
const SEND_FOLDER: usize = 320;
const GET_MANY: usize = 321;
pub const CANCEL: usize = 314;
pub const FIT: usize = 315;
pub const READ_ONLY: usize = 316;
pub const SHARE_INPUT: usize = 317;
pub const AUTO_CLIPBOARD: usize = 318;
pub const CONN_INFO: usize = 319;
pub const SIZE_FIRST: usize = 400;
pub const SIZE_LAST: usize = SIZE_FIRST + COMMON.len() + ULTRAWIDE.len() + PORTRAIT.len() - 1;
pub const ZOOMS: [u16; 5] = [50, 75, 125, 150, 200];
pub const ZOOM_FIRST: usize = 324;
pub const ZOOM_LAST: usize = ZOOM_FIRST + ZOOMS.len() - 1;
const RATE: usize = 330;
const RATES: [u16; 8] = [1, 2, 4, 6, 10, 20, 50, 100];
pub const SEND_F8: usize = 360;
pub const SEND_ALT_TAB: usize = 361;
pub const SEND_SUPER: usize = 362;
pub const SEND_CAD: usize = 363;
pub const SEND_PRINT: usize = 364;
pub const RENDER_AUTO: usize = 365;
pub const RENDER_D3D11: usize = 366;
pub const RENDER_GDI: usize = 367;
pub const PREDICTIVE_MOVE: usize = 368;
// Display monitor-subset command IDs stay isolated at >= 5000 (no overlap with file transfer IDs).
pub const MONITOR_FIRST: usize = 5000;
pub const MONITOR_LAST: usize = MONITOR_FIRST + xb_client::interaction::MAX_MONITORS - 1;
pub const MONITORS_MODE: usize = 5020;
// File limits may include a custom command-line value after the presets.
const _: () = assert!(
    ZOOM_LAST < RATE
        && RATE + 16 < SEND_F8
        && SEND_PRINT < RENDER_AUTO
        && RENDER_GDI < PREDICTIVE_MOVE
        && PREDICTIVE_MOVE < SIZE_FIRST
        && MONITOR_LAST < MONITORS_MODE
);

pub(super) struct Menu<'a>(HMENU, &'a menu::Labels, usize);
impl<'a> Menu<'a> {
    pub(super) fn popup(labels: &'a menu::Labels) -> Result<Self> {
        // SAFETY: the returned handle is owned until transferred or dropped.
        let h = unsafe { CreatePopupMenu() };
        ensure!(!h.is_null(), "cannot create menu");
        Ok(Self(h, labels, labels.len()))
    }
    pub(super) fn item(&self, id: usize, name: &str) -> Result<()> {
        // SAFETY: AppendMenu copies the label synchronously.
        ensure!(
            unsafe { AppendMenuW(self.0, MF_STRING, id, wide(name).as_ptr()) } != 0,
            "cannot add item"
        );
        self.1.style(self.0, name, false)
    }
    pub(super) fn separator(&self) -> Result<()> {
        // SAFETY: separators take no data.
        ensure!(
            unsafe { AppendMenuW(self.0, MF_SEPARATOR, 0, null()) } != 0,
            "cannot add separator"
        );
        Ok(())
    }
    pub(super) fn below(&self, owner: HWND, anchor: HWND, current: Option<u32>) -> Result<usize> {
        self.below_checked(owner, anchor, current.as_slice())
    }
    pub(super) fn below_checked(
        &self,
        owner: HWND,
        anchor: HWND,
        checked: &[u32],
    ) -> Result<usize> {
        // SAFETY: owner and anchor are live on the menu's UI thread. The menu
        // returns an integer command synchronously and owns no caller data.
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            ensure!(GetWindowRect(anchor, &mut r) != 0, "missing menu anchor");
            for &id in checked {
                CheckMenuItem(self.0, id, MF_BYCOMMAND | MF_CHECKED);
            }
            Ok(TrackPopupMenu(
                self.0,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN,
                r.left,
                r.bottom,
                0,
                owner,
                null(),
            ) as usize)
        }
    }
    pub(super) fn raw(&self) -> HMENU {
        self.0
    }
    pub(super) fn submenu(&self, name: &str, child: Self) -> Result<()> {
        self.append(name, child, false)
    }
    fn append(&self, name: &str, child: Self, bar: bool) -> Result<()> {
        ensure!(std::ptr::eq(self.1, child.1), "different menu owners");
        // SAFETY: the parent takes ownership of the complete child menu.
        ensure!(
            unsafe { AppendMenuW(self.0, MF_POPUP, child.0 as usize, wide(name).as_ptr()) } != 0,
            "cannot add menu"
        );
        std::mem::forget(child);
        self.1.style(self.0, name, bar)
    }
}
impl Drop for Menu<'_> {
    fn drop(&mut self) {
        // SAFETY: only unattached menus retain an owning Menu.
        unsafe {
            DestroyMenu(self.0);
        }
        self.1.truncate(self.2);
    }
}

pub fn tabs() -> [&'static str; 3] {
    [
        tr("Session", "会话"),
        tr("Transfer", "传输"),
        tr("Display", "显示"),
    ]
}

fn rate_label(rate: Option<u16>) -> String {
    let label = |n| match n {
        0 => tr("No limit", "不限速").to_owned(),
        _ => format!("{n} Mbps"),
    };
    if let Some(n) = rate {
        return label(n);
    }
    let value = match files::inherited_rate() {
        Ok(rate) => label(rate.unwrap_or(0)),
        Err(_) => tr("Invalid setting", "设置无效").into(),
    };
    format!("{} · {value}", tr("Default", "默认"))
}

fn build_send_keys<'a>(labels: &'a menu::Labels) -> Result<Menu<'a>> {
    let keys = Menu::popup(labels)?;
    keys.item(SEND_F8, tr("Send F8", "发送 F8"))?;
    keys.item(SEND_ALT_TAB, "Alt + Tab")?;
    keys.item(REMOTE_F4, "Alt + F4")?;
    keys.item(SEND_SUPER, tr("Super / Windows key", "Super / Windows 键"))?;
    keys.item(SEND_CAD, "Ctrl + Alt + Del")?;
    keys.item(SEND_PRINT, "PrintScreen")?;
    keys.separator()?;
    keys.item(PINYIN, tr("Switch remote input method", "切换远端输入法"))?;
    Ok(keys)
}

fn populate_transfer_items(menu: &Menu<'_>, actions: &Actions) -> Result<()> {
    menu.item(AUTO_CLIPBOARD, tr("Auto-sync clipboard", "自动同步剪贴板"))?;
    menu.separator()?;
    menu.item(
        COPY,
        tr("Copy remote text to this PC", "取回远端剪贴板文本"),
    )?;
    menu.item(
        SEND,
        tr("Send local text to remote clipboard", "发送本机剪贴板文本"),
    )?;
    menu.separator()?;
    menu.item(
        UPLOAD,
        tr("Send files to Inbox…", "发送文件到远端 Inbox（可多选）…"),
    )?;
    menu.item(DOWNLOAD, tr("Save from Outbox…", "从远端 Outbox 保存…"))?;
    menu.item(
        SEND_FOLDER,
        tr("Send folder to Inbox…", "发送整个文件夹到 Inbox…"),
    )?;
    menu.item(
        GET_MANY,
        tr("Browse, save or manage files…", "浏览、批量保存与管理文件…"),
    )?;
    menu.item(CANCEL, tr("Cancel transfer", "取消传输"))?;
    menu.separator()?;
    let limits = Menu::popup(menu.1)?;
    for (i, &rate) in actions.rates.iter().enumerate() {
        limits.item(RATE + i, &rate_label(rate))?;
        if i == 0 {
            limits.separator()?;
        }
    }
    menu.submenu(tr("File transfer limit", "文件传输限速"), limits)?;
    Ok(())
}

pub(super) fn preset(id: usize) -> Option<Size> {
    resolution_presets().nth(id.checked_sub(SIZE_FIRST)?)
}

pub(super) fn check_size(root: HMENU, active: Size) {
    for (index, size) in resolution_presets().enumerate() {
        menu::check(root, SIZE_FIRST + index, size == active);
    }
}

/// Keep command IDs stable when some sizes exceed the remote canvas.
pub(super) fn add_resolutions(
    menu: &Menu<'_>,
    label: impl Fn(Size, String) -> Option<String>,
) -> Result<()> {
    let mut id = SIZE_FIRST;
    for (group, items) in [
        ("", COMMON),
        (tr("Ultrawide", "超宽屏"), ULTRAWIDE),
        (tr("Portrait", "竖屏"), PORTRAIT),
    ] {
        let child = if group.is_empty() {
            None
        } else {
            Some(Menu::popup(menu.1)?)
        };
        let target = child.as_ref().unwrap_or(menu);
        let mut any = false;
        for &(w, h) in items {
            let suffix = match (w, h) {
                (1920, 1080) => "   (1080p)",
                (2560, 1440) => "   (2K)",
                (3840, 2160) => "   (4K)",
                _ => "",
            };
            if let Some(text) = label(Size { w, h }, format!("{w} × {h}{suffix}")) {
                target.item(id, &text)?;
                any = true;
            }
            id += 1;
        }
        if any && let Some(child) = child {
            menu.submenu(group, child)?;
        }
    }
    Ok(())
}

fn populate_monitors_submenu(sub: HMENU, labels: &menu::Labels) -> Result<()> {
    let monitors = layout::enumerate_monitors();
    if monitors.is_empty() {
        let text = tr("No displays detected", "未检测到显示器");
        // Keep MONITOR_FIRST present so later WM_DISPLAYCHANGE refreshes can locate this submenu.
        // SAFETY: AppendMenuW copies the label synchronously.
        ensure!(
            unsafe {
                AppendMenuW(
                    sub,
                    MF_STRING | MF_GRAYED,
                    MONITOR_FIRST,
                    wide(text).as_ptr(),
                )
            } != 0,
            "cannot add monitor placeholder"
        );
        return labels.style(sub, text, false);
    }
    for (i, m) in monitors
        .iter()
        .take(xb_client::interaction::MAX_MONITORS)
        .enumerate()
    {
        let text = xb_client::interaction::format_monitor_label(i + 1, m, launcher::zh());
        // SAFETY: AppendMenuW copies the label synchronously.
        ensure!(
            unsafe { AppendMenuW(sub, MF_STRING, MONITOR_FIRST + i, wide(&text).as_ptr()) } != 0,
            "cannot add monitor item"
        );
        labels.style(sub, &text, false)?;
    }
    Ok(())
}

fn find_monitors_submenu(menu: HMENU) -> HMENU {
    // SAFETY: walks a live menu tree owned by the viewer UI thread.
    unsafe {
        let count = GetMenuItemCount(menu);
        for i in 0..count {
            let sub = GetSubMenu(menu, i);
            if !sub.is_null() {
                let found = find_monitors_submenu(sub);
                if !found.is_null() {
                    return found;
                }
            } else {
                let id = GetMenuItemID(menu, i);
                if id != u32::MAX && (MONITOR_FIRST..=MONITOR_LAST).contains(&(id as usize)) {
                    return menu;
                }
            }
        }
    }
    null_mut()
}

pub(super) fn refresh_monitors_menu(root: HMENU, actions: &Actions) {
    let sub = find_monitors_submenu(root);
    if sub.is_null() {
        return;
    }
    // SAFETY: clears and repopulates the existing Selected monitors submenu in place on the UI thread.
    unsafe {
        while GetMenuItemCount(sub) > 0 {
            if DeleteMenu(sub, 0, MF_BYPOSITION) == 0 {
                break;
            }
        }
    }
    let _ = populate_monitors_submenu(sub, &actions.labels);
}

fn build_monitors_menu<'a>(labels: &'a menu::Labels) -> Result<Menu<'a>> {
    let sub = Menu::popup(labels)?;
    populate_monitors_submenu(sub.raw(), labels)?;
    Ok(sub)
}

fn populate_display_scale_items(menu: &Menu<'_>, actions: &Actions) -> Result<()> {
    menu.item(FIT, tr("Fit to window", "自动缩放（适应窗口）"))?;
    menu.item(NATIVE, tr("Actual size (100%)", "不缩放（100% 原始像素）"))?;
    let zoom = Menu::popup(menu.1)?;
    for (index, percent) in ZOOMS.into_iter().enumerate() {
        let label = if percent == 200 {
            tr("200% (pixel doubling)", "200%（像素倍增）").to_owned()
        } else {
            format!("{percent}%")
        };
        zoom.item(ZOOM_FIRST + index, &label)?;
    }
    menu.submenu(tr("Zoom level", "指定缩放比例"), zoom)?;
    menu.item(
        FOLLOW,
        tr("Resize remote desktop with window", "远端尺寸自动跟随窗口"),
    )?;
    menu.separator()?;
    let sizes = Menu::popup(menu.1)?;
    sizes.item(RESIZE, tr("Match current window", "匹配当前窗口"))?;
    sizes.separator()?;
    add_resolutions(&sizes, |size, text| {
        actions
            .desktop_info
            .as_ref()
            .is_none_or(|d| size.w <= d.capacity.w && size.h <= d.capacity.h)
            .then_some(text)
    })?;
    menu.submenu(tr("Remote resolution", "更改远端分辨率"), sizes)?;
    menu.item(
        PREDICTIVE_MOVE,
        tr("Predictive window move", "窗口拖动预测"),
    )?;
    let advanced = Menu::popup(menu.1)?;
    advanced.item(DIRTY, tr("Repaint changed regions", "局部脏区重绘"))?;
    advanced.separator()?;
    advanced.item(
        RENDER_AUTO,
        tr("Renderer: Auto (prefer GPU)", "图形呈现：自动（优先 GPU）"),
    )?;
    advanced.item(
        RENDER_D3D11,
        tr(
            "Renderer: GPU (Direct3D 11)",
            "图形呈现：GPU（Direct3D 11）",
        ),
    )?;
    advanced.item(
        RENDER_GDI,
        tr("Renderer: CPU (GDI)", "图形呈现：CPU（GDI）"),
    )?;
    menu.submenu(tr("Advanced display options", "高级显示选项"), advanced)?;
    Ok(())
}

pub fn install(hwnd: HWND, actions: &Actions) -> Result<()> {
    let labels = &actions.labels;
    let [session, transfer, display] = tabs();
    // SAFETY: the owner installs one standard non-client menu.
    let root = Menu(unsafe { CreateMenu() }, labels, labels.len());
    ensure!(!root.0.is_null(), "cannot create menu bar");

    let menu = Menu::popup(labels)?;
    if actions.ticket.borrow().is_none() {
        menu.item(READ_ONLY, tr("View only (read-only)", "仅查看（只读）"))?;
        menu.item(SHARE_INPUT, tr("Share keyboard and mouse", "协同键鼠控制"))?;
        menu.separator()?;
    }
    menu.submenu(tr("Send Keys", "发送按键"), build_send_keys(labels)?)?;
    menu.item(CONN_INFO, tr("Connection info…", "连接状态…"))?;
    menu.separator()?;
    menu.item(
        DISCONNECT,
        tr("Disconnect and keep desktop", "断开并保留桌面"),
    )?;
    root.append(session, menu, true)?;

    let menu = Menu::popup(labels)?;
    populate_transfer_items(&menu, actions)?;
    root.append(transfer, menu, true)?;

    let menu = Menu::popup(labels)?;
    menu.item(WINDOWED, tr("Windowed", "窗口模式"))?;
    menu.item(
        FULLSCREEN,
        tr("Full screen (F8 opens the menu)", "全屏显示（F8 打开菜单）"),
    )?;
    menu.item(SPAN, tr("All monitors", "跨所有显示器"))?;
    menu.submenu(
        tr("Selected monitors", "指定显示器组合"),
        build_monitors_menu(labels)?,
    )?;
    menu.separator()?;
    populate_display_scale_items(&menu, actions)?;
    root.append(display, menu, true)?;

    // SAFETY: SetMenu transfers ownership only on success.
    ensure!(
        unsafe { SetMenu(hwnd, root.0) } != 0,
        "cannot set viewer menu"
    );
    std::mem::forget(root);
    Ok(())
}

pub(super) fn build_f8_menu<'a>(actions: &'a Actions, is_fullscreen: bool) -> Result<Menu<'a>> {
    let labels = &actions.labels;
    let popup = Menu::popup(labels)?;
    if actions.ticket.borrow().is_none() {
        popup.item(READ_ONLY, tr("View only (read-only)", "仅查看（只读）"))?;
        popup.item(SHARE_INPUT, tr("Share keyboard and mouse", "协同键鼠控制"))?;
        popup.separator()?;
    }
    if is_fullscreen {
        popup.item(WINDOWED, tr("Exit full screen", "退出全屏"))?;
    }
    popup.item(FULLSCREEN, tr("Full screen", "全屏显示"))?;
    popup.item(SPAN, tr("All monitors", "跨所有显示器"))?;
    popup.submenu(
        tr("Selected monitors", "指定显示器组合"),
        build_monitors_menu(labels)?,
    )?;
    popup.separator()?;

    popup.submenu(tr("Send Keys", "发送按键"), build_send_keys(labels)?)?;

    let display = Menu::popup(labels)?;
    populate_display_scale_items(&display, actions)?;
    popup.submenu(tr("Display", "显示"), display)?;

    let transfer = Menu::popup(labels)?;
    populate_transfer_items(&transfer, actions)?;
    popup.submenu(tr("Transfer & Clipboard", "传输与剪贴板"), transfer)?;

    popup.separator()?;
    popup.item(CONN_INFO, tr("Connection info…", "连接状态…"))?;
    popup.item(
        DISCONNECT,
        tr("Disconnect and keep desktop", "断开并保留桌面"),
    )?;
    Ok(popup)
}

fn dialog(hwnd: HWND, suggested: Option<&str>) -> Result<Option<Vec<PathBuf>>> {
    let mut file = vec![0u16; 65535];
    let save = suggested.is_some();
    let title = wide(if let Some(name) = suggested {
        check_name(name)?;
        let initial = wide(name);
        file[..initial.len()].copy_from_slice(&initial);
        tr(
            "Save Outbox file under a new name",
            "另存远端文件，请使用新文件名",
        )
    } else {
        tr(
            "Send files to X-Bridge / Inbox",
            "选择要发送到 X-Bridge / Inbox 的文件（可多选）",
        )
    });
    let filter = wide(tr("All files\0*.*\0", "所有文件\0*.*\0"));
    // SAFETY: owned backing storage remains live for the modal call.
    unsafe {
        let mut req: OPENFILENAMEW = std::mem::zeroed();
        req.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        req.hwndOwner = hwnd;
        req.lpstrTitle = title.as_ptr();
        req.lpstrFilter = filter.as_ptr();
        req.lpstrFile = file.as_mut_ptr();
        req.nMaxFile = file.len() as u32;
        req.Flags = OFN_NOCHANGEDIR
            | OFN_DONTADDTORECENT
            | OFN_NODEREFERENCELINKS
            | OFN_PATHMUSTEXIST
            | OFN_EXPLORER
            | OFN_HIDEREADONLY
            | if save {
                OFN_NOTESTFILECREATE
            } else {
                OFN_FILEMUSTEXIST | OFN_ALLOWMULTISELECT
            };
        let ok = if save {
            GetSaveFileNameW(&mut req)
        } else {
            GetOpenFileNameW(&mut req)
        };
        if ok == 0 {
            ensure!(CommDlgExtendedError() == 0, "file dialog failed");
            return Ok(None);
        }
    }
    let n = file
        .iter()
        .position(|&c| c == 0)
        .context("invalid file name")?;
    let path = PathBuf::from(OsString::from_wide(&file[..n]));
    if save {
        check_name(
            path.file_name()
                .and_then(|s| s.to_str())
                .context("invalid destination")?,
        )?;
        ensure!(!path.try_exists()?, "destination already exists");
    }
    if save || file.get(n + 1).copied().unwrap_or(0) == 0 {
        return Ok(Some(vec![path]));
    }
    let mut sources = Vec::new();
    for raw in file[n + 1..]
        .split(|&c| c == 0)
        .take_while(|s| !s.is_empty())
    {
        let name = String::from_utf16(raw)?;
        check_name(&name)?;
        sources.push(path.join(name));
    }
    ensure!(!sources.is_empty(), "empty file selection");
    Ok(Some(sources))
}

fn resume_status(text: &mut String, resumed: u64) {
    if resumed != 0 {
        let label = tr("Reused", "续传已复用");
        text.push_str(&format!("  ·  {label} {resumed} B"));
    }
}

fn choose(hwnd: HWND, listing: &files::Listing, labels: &menu::Labels) -> Result<Option<String>> {
    const ROWS: usize = 16;
    const PREV: usize = ROWS + 1;
    const NEXT: usize = ROWS + 2;
    const SEARCH: usize = ROWS + 3;
    const EXACT: usize = ROWS + 4;
    let mut offset = 0;
    let mut matches: Vec<_> = listing.names.iter().collect();
    loop {
        let popup = Menu::popup(labels)?;
        let end = (offset + ROWS).min(matches.len());
        let partial = listing.complete != Some(true);
        if listing.names.len() > ROWS || partial {
            let first = if matches.is_empty() { 0 } else { offset + 1 };
            let note = match listing.complete {
                Some(true) => "",
                Some(false) => tr(" · Scan limit reached", " · 已达扫描上限"),
                None => tr(
                    " · Older server, possibly incomplete",
                    " · 旧版服务，可能不完整",
                ),
            };
            popup.item(
                SEARCH,
                &format!(
                    "{}…   {first}–{end} / {}{note}",
                    tr("Search", "搜索文件"),
                    matches.len()
                ),
            )?;
            if partial {
                popup.item(EXACT, tr("Enter exact file name…", "直接输入完整文件名…"))?;
            }
            if offset != 0 {
                popup.item(PREV, tr("Previous page", "上一页"))?;
            }
            if end < matches.len() {
                popup.item(NEXT, tr("Next page", "下一页"))?;
            }
            popup.separator()?;
        }
        for (i, name) in matches[offset..end].iter().enumerate() {
            check_name(name)?;
            popup.item(i + 1, &name.replace('&', "&&"))?;
        }
        let mut p = POINT { x: 24, y: 24 };
        // SAFETY: the popup and owner exist throughout the nested menu loop.
        let id = unsafe {
            ClientToScreen(hwnd, &mut p);
            TrackPopupMenu(
                popup.0,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN,
                p.x,
                p.y,
                0,
                hwnd,
                null(),
            )
        } as usize;
        drop(popup);
        match id {
            PREV if offset >= ROWS => offset -= ROWS,
            NEXT if end < matches.len() => offset = end,
            SEARCH => {
                if let Some(query) = dialog::input(
                    hwnd,
                    "Outbox",
                    tr(
                        "File name contains (leave empty to show all)",
                        "文件名包含（留空显示所有文件）",
                    ),
                ) {
                    let filter = query.to_lowercase();
                    matches = listing
                        .names
                        .iter()
                        .filter(|s| filter.is_empty() || s.to_lowercase().contains(&filter))
                        .collect();
                    offset = 0;
                }
            }
            EXACT if partial => {
                if let Some(name) =
                    dialog::input(hwnd, "Outbox", tr("Exact file name", "完整文件名"))
                {
                    check_name(&name)?;
                    return Ok(Some(name));
                }
            }
            1..=ROWS => return Ok(matches[offset..end].get(id - 1).map(|s| (*s).clone())),
            _ => return Ok(None),
        }
    }
}

struct AutoText {
    ticket: Ticket,
    text: String,
}

enum Reply {
    Text(Ticket, u32, Result<Clipboard>),
    RemoteWatchText(watch::Receiver<bool>, String),
    File(Ticket, Option<Result<files::Outcome>>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileActivity {
    Idle,
    Listing,
    Managing,
    Uploading,
    Downloading,
}

#[derive(Default)]
struct Progress {
    current: AtomicU64,
    items: AtomicU64,
    done: AtomicU64,
    total: AtomicU64,
}

pub struct Actions {
    pub labels: menu::Labels,
    handle: Handle,
    endpoint: Connection,
    rates: Vec<Option<u16>>,
    rate: Cell<Option<u16>>,
    ticket: RefCell<Option<Ticket>>,
    title: String,
    pub(super) desktop_info: Option<xb_protocol::control::DesktopInfo>,
    assist_banner: RefCell<String>,
    reconnect_banner: RefCell<String>,
    pub combined_banner: RefCell<String>,
    shadow: Cell<Option<ShadowAccess>>,
    dlp: Cell<DlpPolicy>,
    last_status: RefCell<String>,
    sending: Cell<bool>,
    auto_clipboard: Cell<bool>,
    last_clipboard_seq: Cell<u32>,
    last_remote_written: RefCell<Option<String>>,
    last_local_sent: RefCell<Option<String>>,
    pending_auto_send: Arc<Mutex<Option<AutoText>>>,
    auto_send_active: Arc<AtomicBool>,
    watch_stop: RefCell<Option<watch::Sender<bool>>>,
    modal_depth: Cell<u32>,
    activity: Cell<FileActivity>,
    cancel: RefCell<Option<oneshot::Sender<()>>>,
    progress: Arc<Progress>,
    tx: mpsc::Sender<Reply>,
    rx: mpsc::Receiver<Reply>,
}
fn notify(window: usize, tx: mpsc::Sender<Reply>, value: Reply) {
    if tx.send(value).is_ok() {
        // SAFETY: wake-up only, no user data or pointer in the message.
        unsafe {
            PostMessageW(window as HWND, READY, 0, 0);
        }
    }
}
impl Actions {
    pub fn new(
        handle: Handle,
        endpoint: Connection,
        ticket: Option<Ticket>,
        dlp: DlpPolicy,
        title: String,
        desktop_info: Option<xb_protocol::control::DesktopInfo>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        // Keep inheritance distinct from explicitly overriding a process cap.
        let rate = endpoint.endpoint.file_mbps;
        let mut rates = vec![None];
        if !matches!(files::inherited_rate(), Ok(None | Some(0))) || rate == Some(0) {
            rates.push(Some(0));
        }
        rates.extend(RATES.map(Some));
        if !rates.contains(&rate) {
            rates.push(rate);
        }
        Self {
            labels: menu::Labels::new(),
            handle,
            endpoint,
            rates,
            rate: Cell::new(rate),
            ticket: RefCell::new(ticket),
            title,
            desktop_info,
            assist_banner: RefCell::default(),
            reconnect_banner: RefCell::default(),
            combined_banner: RefCell::default(),
            shadow: Cell::new(None),
            dlp: Cell::new(dlp),
            last_status: RefCell::default(),
            sending: Cell::new(false),
            auto_clipboard: Cell::new(true),
            last_clipboard_seq: Cell::new(clipboard::revision()),
            last_remote_written: RefCell::new(None),
            last_local_sent: RefCell::new(None),
            pending_auto_send: Arc::new(Mutex::new(None)),
            auto_send_active: Arc::new(AtomicBool::new(false)),
            watch_stop: RefCell::new(None),
            modal_depth: Cell::new(0),
            activity: Cell::new(FileActivity::Idle),
            cancel: RefCell::new(None),
            progress: Arc::default(),
            tx,
            rx,
        }
    }
    pub fn endpoint(&self) -> &Connection {
        &self.endpoint
    }
    pub fn file_rate_summary(&self) -> String {
        rate_label(self.rate.get())
    }
    pub fn set_dlp(&self, hwnd: HWND, dlp: DlpPolicy) {
        self.dlp.set(dlp);
        if !self.dlp_gate().clipboard_outbound {
            ffi::lock_unpoison(&self.pending_auto_send).take();
        }
        if !self.dlp_gate().clipboard_watch {
            self.stop_clipboard_watch();
        } else if self.watch_stop.borrow().is_none() {
            self.start_clipboard_watch(hwnd);
        }
    }
    fn dlp_gate(&self) -> DlpGate {
        DlpGate::evaluate(
            self.dlp.get(),
            self.shadow.get().is_some() || self.ticket.borrow().is_none(),
            self.activity.get() == FileActivity::Idle,
            self.auto_clipboard.get(),
        )
    }
    pub fn auto_clipboard_enabled(&self) -> bool {
        self.auto_clipboard.get()
            && self.ticket.borrow().is_some()
            && self.dlp.get().clipboard != ClipboardPolicy::Disabled
    }
    pub fn is_modal_open(&self) -> bool {
        self.modal_depth.get() > 0
    }
    fn with_modal<T>(&self, f: impl FnOnce() -> T) -> T {
        self.modal_depth.set(self.modal_depth.get() + 1);
        let out = f();
        self.modal_depth
            .set(self.modal_depth.get().saturating_sub(1));
        out
    }
    pub fn start_clipboard_watch(&self, hwnd: HWND) {
        self.stop_clipboard_watch();
        if !self.dlp_gate().clipboard_watch {
            return;
        }
        let Some(ticket) = self.ticket.borrow().clone() else {
            return;
        };
        self.last_clipboard_seq.set(clipboard::revision());
        let (stop_tx, stop_rx) = watch::channel(false);
        self.watch_stop.replace(Some(stop_tx));
        let ep = self.endpoint.clone();
        let tx = self.tx.clone();
        let window = hwnd as usize;
        self.handle.spawn(async move {
            let subscription = stop_rx.clone();
            xb_client::clipboard::watch(&ep, &ticket, stop_rx, move |value| {
                notify(
                    window,
                    tx.clone(),
                    Reply::RemoteWatchText(subscription.clone(), value),
                );
            })
            .await;
        });
    }
    pub fn stop_clipboard_watch(&self) {
        if let Some(stop) = self.watch_stop.take() {
            let _ = stop.send(true);
        }
    }
    pub fn cancel_transfer(&self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
    }
    pub fn set_ticket(&self, hwnd: HWND, ticket: Option<Ticket>) {
        self.cancel_transfer();
        if *self.ticket.borrow() != ticket {
            self.sending.set(false);
            ffi::lock_unpoison(&self.pending_auto_send).take();
            self.last_remote_written.take();
            self.last_local_sent.take();
            self.last_clipboard_seq.set(clipboard::revision());
        }
        self.ticket.replace(ticket);
        self.start_clipboard_watch(hwnd);
    }
    pub fn toggle_auto_clipboard(&self, hwnd: HWND) {
        if self.ticket.borrow().is_none() {
            return;
        }
        if self.dlp.get().clipboard == ClipboardPolicy::Disabled {
            self.status(
                hwnd,
                tr(
                    "Clipboard disabled by server DLP policy",
                    "服务器安全策略已禁用剪贴板",
                ),
            );
            return;
        }
        let next = !self.auto_clipboard.get();
        self.auto_clipboard.set(next);
        if next {
            self.start_clipboard_watch(hwnd);
            self.status(
                hwnd,
                tr("Auto-sync clipboard enabled", "已开启剪贴板自动同步"),
            );
        } else {
            self.stop_clipboard_watch();
            ffi::lock_unpoison(&self.pending_auto_send).take();
            self.status(
                hwnd,
                tr("Auto-sync clipboard paused", "已暂停剪贴板自动同步"),
            );
        }
    }
    pub fn activate_clipboard(&self, hwnd: HWND) {
        if CLIPBOARD_WINDOW.swap(hwnd as usize, Ordering::AcqRel) != hwnd as usize {
            // Ignore queued changes from before the switch.
            self.last_clipboard_seq.set(clipboard::revision());
        }
    }
    pub fn release_clipboard(&self, hwnd: HWND) {
        let _ = CLIPBOARD_WINDOW.compare_exchange(
            hwnd as usize,
            0,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
    pub fn on_clipboard_update(&self, hwnd: HWND) {
        if CLIPBOARD_WINDOW.load(Ordering::Acquire) != hwnd as usize
            || !self.dlp_gate().clipboard_outbound
        {
            return;
        }
        let Some(ticket) = self.ticket.borrow().clone() else {
            return;
        };
        let seq = clipboard::revision();
        if seq == self.last_clipboard_seq.get() {
            return;
        }
        self.last_clipboard_seq.set(seq);
        // Silently ignore non-text formats (images/files), empty selections, or >1 MiB text.
        let Ok(local_text) = clipboard::read(hwnd) else {
            return;
        };
        if local_text.is_empty() {
            return;
        }
        if self.last_remote_written.borrow().as_deref() == Some(local_text.as_str())
            || self.last_local_sent.borrow().as_deref() == Some(local_text.as_str())
        {
            return;
        }
        *self.last_local_sent.borrow_mut() = Some(local_text.clone());
        *self.last_remote_written.borrow_mut() = None;
        // A worker can outlive the attachment during reconnect. Use the
        // ticket captured with this specific change, never the first one.
        *ffi::lock_unpoison(&self.pending_auto_send) = Some(AutoText {
            ticket,
            text: local_text,
        });
        if !self.auto_send_active.swap(true, Ordering::AcqRel) {
            let slot = self.pending_auto_send.clone();
            let active = self.auto_send_active.clone();
            let ep = self.endpoint.clone();
            self.handle.spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    let next = ffi::lock_unpoison(&slot).take();
                    let Some(AutoText { ticket, text }) = next else {
                        active.store(false, Ordering::Release);
                        if ffi::lock_unpoison(&slot).is_some()
                            && !active.swap(true, Ordering::AcqRel)
                        {
                            continue;
                        }
                        break;
                    };
                    let _ =
                        xb_client::clipboard::exchange(&ep, &ticket, Clipboard::Write(text)).await;
                }
            });
        }
    }
    pub fn update_menu(&self, root: HMENU, switching: bool, is_menubar: bool) {
        if let Some(access) = self.shadow.get() {
            let readonly = access == ShadowAccess::ViewOnly;
            menu::check(root, READ_ONLY, readonly);
            menu::check(root, SHARE_INPUT, !readonly);
            menu::check(root, AUTO_CLIPBOARD, false);
            // SAFETY: this viewer owns the menu, including its detached state.
            unsafe {
                if is_menubar {
                    EnableMenuItem(root, 1, MF_BYPOSITION | MF_GRAYED);
                }
                for id in [
                    FOLLOW,
                    RESIZE,
                    AUTO_CLIPBOARD,
                    COPY,
                    SEND,
                    UPLOAD,
                    DOWNLOAD,
                    SEND_FOLDER,
                    GET_MANY,
                    CANCEL,
                ]
                .into_iter()
                .chain(SIZE_FIRST..=SIZE_LAST)
                {
                    EnableMenuItem(root, id as u32, MF_BYCOMMAND | MF_GRAYED);
                }
                for i in 0..self.rates.len() {
                    EnableMenuItem(root, (RATE + i) as u32, MF_BYCOMMAND | MF_GRAYED);
                }
                for (id, disabled) in [
                    (READ_ONLY, switching),
                    (SHARE_INPUT, switching),
                    (PINYIN, switching || readonly),
                    (REMOTE_F4, switching || readonly),
                    (SEND_F8, switching || readonly),
                    (SEND_ALT_TAB, switching || readonly),
                    (SEND_SUPER, switching || readonly),
                    (SEND_CAD, switching || readonly),
                    (SEND_PRINT, switching || readonly),
                ] {
                    EnableMenuItem(
                        root,
                        id as u32,
                        MF_BYCOMMAND | if disabled { MF_GRAYED } else { MF_ENABLED },
                    );
                }
            }
            return;
        }
        let gate = self.dlp_gate();
        menu::check(
            root,
            AUTO_CLIPBOARD,
            self.auto_clipboard.get() && gate.menu_auto_clipboard,
        );
        for (i, &rate) in self.rates.iter().enumerate() {
            menu::check(root, RATE + i, self.rate.get() == rate);
        }
        let cancellable = self.cancel.borrow().is_some();
        // SAFETY: the menu tree remains owned by the viewer in both modes.
        unsafe {
            for (id, enabled) in [
                (AUTO_CLIPBOARD, gate.menu_auto_clipboard),
                (COPY, gate.menu_copy),
                (SEND, gate.menu_send),
                (CANCEL, cancellable),
                (UPLOAD, gate.menu_upload),
                (SEND_FOLDER, gate.menu_upload),
                (GET_MANY, gate.menu_download),
                (DOWNLOAD, gate.menu_download),
            ] {
                EnableMenuItem(
                    root,
                    id as u32,
                    MF_BYCOMMAND | if enabled { MF_ENABLED } else { MF_GRAYED },
                );
            }
        }
    }
    pub fn status(&self, hwnd: HWND, value: &str) {
        self.last_status.replace(value.into());
        self.refresh_title(hwnd);
    }
    fn rebuild_combined_banner(&self) {
        let rec = self.reconnect_banner.borrow();
        let ast = self.assist_banner.borrow();
        let combined = match (rec.is_empty(), ast.is_empty()) {
            (true, true) => String::new(),
            (false, true) => rec.clone(),
            (true, false) => ast.clone(),
            (false, false) => format!("{rec}  ·  {ast}"),
        };
        self.combined_banner.replace(combined);
    }
    pub fn set_reconnect_banner(&self, hwnd: HWND, notice: String) {
        self.reconnect_banner.replace(notice);
        self.rebuild_combined_banner();
        self.refresh_title(hwnd);
    }
    pub fn reconnect_banner(&self) -> String {
        self.reconnect_banner.borrow().clone()
    }
    pub fn assistance(&self, hwnd: HWND, access: Option<ShadowAccess>, banner: String) {
        self.shadow.set(access);
        self.assist_banner.replace(banner);
        self.rebuild_combined_banner();
        self.refresh_title(hwnd);
    }
    fn refresh_title(&self, hwnd: HWND) {
        let role = match self.shadow.get() {
            Some(ShadowAccess::ViewOnly) => tr("View only", "仅查看（只读）"),
            Some(ShadowAccess::SharedInput) => tr("Shared input", "协同键鼠控制"),
            None => "",
        };
        let title = {
            let banner = self.combined_banner.borrow();
            let last_status = self.last_status.borrow();
            [banner.as_str(), role, last_status.as_str(), &self.title]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("  ·  ")
        };
        // SAFETY: the temporary string lives through SetWindowText.
        unsafe {
            SetWindowTextW(hwnd, wide(&title).as_ptr());
        }
    }
    pub fn percent(&self) -> Option<u8> {
        if !matches!(
            self.activity.get(),
            FileActivity::Uploading | FileActivity::Downloading
        ) {
            return None;
        }
        self.cancel.borrow().as_ref()?;
        let total = self.progress.total.load(Ordering::Relaxed);
        let done = self.progress.done.load(Ordering::Relaxed);
        Some((100 * done / total.max(1)).min(100) as u8)
    }
    pub fn progress(&self, hwnd: HWND) {
        let total = self.progress.total.load(Ordering::Relaxed);
        let done = self.progress.done.load(Ordering::Relaxed);
        let items = self.progress.items.load(Ordering::Relaxed);
        if (total > 0 || items > 1) && self.cancel.borrow().is_some() {
            let index = if items > 1 {
                format!(
                    " {}/{}",
                    self.progress.current.load(Ordering::Relaxed),
                    items
                )
            } else {
                String::new()
            };
            self.status(
                hwnd,
                &format!(
                    "{}{index} {}%   {:.1} / {:.1} MiB",
                    tr("Transferring", "正在传输"),
                    (100 * done / total.max(1)).min(100),
                    done as f64 / 1048576.,
                    total as f64 / 1048576.
                ),
            );
        }
    }
    pub fn start(&self, hwnd: HWND, action: usize) {
        if self.ticket.borrow().is_none() {
            return;
        }
        if self.perform(hwnd, action).is_err() {
            self.status(
                hwnd,
                match action {
                    SEND => tr(
                        "Cannot read local text (1 MiB limit)",
                        "无法读取本机文本，上限为 1 MiB",
                    ),
                    _ => tr(
                        "File not available or name already used",
                        "文件不可用或目标已存在",
                    ),
                },
            );
        }
    }
    fn perform(&self, hwnd: HWND, action: usize) -> Result<()> {
        let dlp = self.dlp.get();
        match action {
            AUTO_CLIPBOARD => self.toggle_auto_clipboard(hwnd),
            COPY | SEND => {
                if action == COPY && !dlp.allows_clipboard_write() {
                    self.status(
                        hwnd,
                        tr(
                            "Remote -> local clipboard disabled by server DLP policy",
                            "服务器安全策略已禁止从远端复制剪贴板",
                        ),
                    );
                    return Ok(());
                }
                if action == SEND && !dlp.allows_clipboard_read() {
                    self.status(
                        hwnd,
                        tr(
                            "Local -> remote clipboard disabled by server DLP policy",
                            "服务器安全策略已禁止发送本机剪贴板到远端",
                        ),
                    );
                    return Ok(());
                }
                if self.sending.get() {
                    return Ok(());
                }
                let rev = clipboard::revision();
                let request = if action == COPY {
                    Clipboard::Read
                } else {
                    let s = clipboard::read(hwnd)?;
                    *self.last_local_sent.borrow_mut() = Some(s.clone());
                    *self.last_remote_written.borrow_mut() = None;
                    Clipboard::Write(s)
                };
                self.sending.set(true);
                let ep = self.endpoint.clone();
                let ticket = self
                    .ticket
                    .borrow()
                    .clone()
                    .context("transfer unavailable")?;
                let tx = self.tx.clone();
                let window = hwnd as usize;
                self.status(
                    hwnd,
                    tr("Exchanging clipboard text…", "正在传输剪贴板文本…"),
                );
                self.handle.spawn(async move {
                    let result = xb_client::clipboard::exchange(&ep, &ticket, request).await;
                    notify(window, tx, Reply::Text(ticket, rev, result));
                });
            }
            UPLOAD | DOWNLOAD | SEND_FOLDER | GET_MANY => {
                if matches!(action, UPLOAD | SEND_FOLDER) && !dlp.allows_file_upload() {
                    self.status(
                        hwnd,
                        tr(
                            "File upload disabled by server DLP policy",
                            "服务器安全策略已禁止上传文件",
                        ),
                    );
                    return Ok(());
                }
                if matches!(action, DOWNLOAD | GET_MANY) && !dlp.allows_file_download() {
                    self.status(
                        hwnd,
                        tr(
                            "File download disabled by server DLP policy",
                            "服务器安全策略已禁止下载文件",
                        ),
                    );
                    return Ok(());
                }
                if self.activity.get() != FileActivity::Idle {
                    self.status(
                        hwnd,
                        tr("Another transfer is in progress", "已有文件正在传输"),
                    );
                } else if action == DOWNLOAD {
                    self.file(hwnd, files::Request::List);
                } else if action == GET_MANY {
                    self.file(hwnd, files::Request::Browse(vec![]));
                } else {
                    let original = self.ticket.borrow().clone();
                    let request = if action == SEND_FOLDER {
                        self.with_modal(|| dialog::transfers::local_folder(hwnd, true))
                            .map(|p| files::Request::SendMany(vec![p]))
                    } else {
                        self.with_modal(|| dialog(hwnd, None))?.map(|mut paths| {
                            if paths.len() == 1 {
                                files::Request::Send(paths.remove(0))
                            } else {
                                files::Request::SendMany(paths)
                            }
                        })
                    };
                    if let Some(req) = request
                        && *self.ticket.borrow() == original
                    {
                        self.file(hwnd, req)
                    }
                }
            }
            CANCEL => {
                self.cancel_transfer();
            }
            RATE.. => {
                if let Some(&rate) = self.rates.get(action - RATE) {
                    self.rate.set(rate);
                    self.status(
                        hwnd,
                        &format!("{} · {}", tr("Next file", "下次文件传输"), rate_label(rate)),
                    );
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn file(&self, hwnd: HWND, req: files::Request) {
        let Some(ticket) = self.ticket.borrow().clone() else {
            return;
        };
        if self.activity.get() != FileActivity::Idle {
            return;
        }
        self.activity.set(match req {
            files::Request::Manage(..) | files::Request::Edit(..) => {
                let gate = self.dlp_gate();
                if !gate.menu_upload || !gate.menu_download {
                    self.status(
                        hwnd,
                        tr(
                            "Bidirectional file access required",
                            "管理文件需要双向文件权限",
                        ),
                    );
                    return;
                }
                FileActivity::Managing
            }
            files::Request::List | files::Request::Browse(_) => FileActivity::Listing,
            files::Request::Send(_) | files::Request::SendMany(_) => FileActivity::Uploading,
            files::Request::Receive { .. } | files::Request::Fetch(_) => FileActivity::Downloading,
        });
        let (cancel, mut stop) = oneshot::channel();
        self.cancel.replace(Some(cancel));
        self.progress.current.store(0, Ordering::Relaxed);
        self.progress.items.store(0, Ordering::Relaxed);
        self.progress.done.store(0, Ordering::Relaxed);
        self.progress.total.store(0, Ordering::Relaxed);
        let progress = self.progress.clone();
        let tx = self.tx.clone();
        // File streams negotiate pacing once. Snapshot the current selection
        // for this request without changing the launcher or other sessions.
        let mut ep = self.endpoint.clone();
        ep.endpoint.file_mbps = self.rate.get();
        let window = hwnd as usize;
        self.status(hwnd, tr("Contacting remote folder…", "正在访问远端文件夹…"));
        // SAFETY: a timer message to this window, no callback.
        unsafe {
            SetTimer(hwnd, PROGRESS, 150, None);
        }
        self.handle.spawn(async move {
            let task = files::run_with_index(&ep, &ticket, req, |current, items, done, total| {
                progress.current.store(current as u64, Ordering::Relaxed);
                progress.items.store(items as u64, Ordering::Relaxed);
                progress.total.store(total, Ordering::Relaxed);
                progress.done.store(done, Ordering::Relaxed);
            });
            let result = tokio::select! {
                biased;
                result=task=>Some(result),
                _=&mut stop=>None,
            };
            notify(window, tx, Reply::File(ticket, result));
        });
    }
    pub fn finish(&self, hwnd: HWND) {
        while let Ok(reply) = self.rx.try_recv() {
            match reply {
                Reply::RemoteWatchText(subscription, s) => {
                    if CLIPBOARD_WINDOW.load(Ordering::Acquire) != hwnd as usize
                        || *subscription.borrow()
                        || !self.dlp_gate().clipboard_watch
                    {
                        continue;
                    }
                    let normalized = s.replace("\r\n", "\n");
                    if let Ok(new_seq) = clipboard::write_auto(hwnd, &normalized) {
                        self.last_clipboard_seq.set(new_seq);
                        *self.last_remote_written.borrow_mut() = Some(normalized);
                        *self.last_local_sent.borrow_mut() = None;
                    }
                }
                Reply::Text(ticket, rev, result) => {
                    if self.ticket.borrow().as_ref() != Some(&ticket) {
                        continue;
                    }
                    self.sending.set(false);
                    self.status(
                        hwnd,
                        match result {
                            Ok(Clipboard::Value(s)) => {
                                let normalized = s.replace("\r\n", "\n");
                                match clipboard::write(hwnd, rev, &normalized) {
                                    Ok(()) => {
                                        self.last_clipboard_seq.set(clipboard::revision());
                                        *self.last_remote_written.borrow_mut() = Some(normalized);
                                        *self.last_local_sent.borrow_mut() = None;
                                        tr("Remote text copied to this PC", "远端文本已复制到本机")
                                    }
                                    Err(_) => tr(
                                        "Local clipboard busy or changed",
                                        "本机剪贴板正忙或内容已变化",
                                    ),
                                }
                            }
                            Ok(Clipboard::Done) => tr(
                                "Text sent. Paste in the remote app",
                                "文本已发送，可在远端应用中粘贴",
                            ),
                            Err(ref err)
                                if xb_transport::as_denial(err) == Some(Denial::Forbidden) =>
                            {
                                tr(
                                    "Clipboard blocked by server DLP policy",
                                    "剪贴板操作被服务器安全策略拦截",
                                )
                            }
                            Err(ref err) if xb_client::clipboard::is_unsupported(err) => tr(
                                "Clipboard blocked by server policy or unavailable",
                                "剪贴板被服务器安全策略拦截或当前不可用",
                            ),
                            _ => tr(
                                "Clipboard unavailable or too large",
                                "剪贴板不可用或内容超限",
                            ),
                        },
                    );
                }
                Reply::File(ticket, result) => {
                    self.cancel.take();
                    let activity = self.activity.replace(FileActivity::Idle);
                    // SAFETY: stop progress messages on our own window.
                    unsafe {
                        KillTimer(hwnd, PROGRESS);
                    }
                    if self.ticket.borrow().as_ref() != Some(&ticket) {
                        continue;
                    }
                    match result {
                        Some(Ok(files::Outcome::Edited(area, folder))) => {
                            self.file(hwnd, files::Request::Manage(area, folder, None));
                        }
                        None | Some(Err(_)) if activity == FileActivity::Managing => {
                            let message = match result {
                                None => tr("Refresh to verify the remote changes.", "操作已中断，请刷新核对远端结果。"),
                                Some(Err(err)) if err.to_string().contains("listing changed") => tr(
                                    "The item changed. Reopen the folder and select it again.",
                                    "项目已变化，请重新打开目录并选择。",
                                ),
                                _ => tr(
                                    "Could not confirm the operation. Check the folder, policy and server version.",
                                    "未能确认操作结果，请核对目录、文件策略和服务端版本。",
                                ),
                            };
                            self.status(hwnd, message);
                        }
                        None => self.status(
                            hwnd,
                            tr(
                                "Cancelled. Check destination, then reselect unfinished files to resume",
                                "已请求取消，请核对目标，再选未完成的文件可续传",
                            ),
                        ),
                        Some(Err(_)) if self.progress.items.load(Ordering::Relaxed) > 1 => {
                            let item = self.progress.current.load(Ordering::Relaxed);
                            let total = self.progress.items.load(Ordering::Relaxed);
                            let message = if launcher::zh() {
                                format!(
                                    "第 {item}/{total} 项未完成。已完成的项目保留，请核对目标并重选未完成项。"
                                )
                            } else {
                                format!(
                                    "Stopped at {item}/{total}. Completed items kept. Check destination and reselect unfinished items."
                                )
                            };
                            self.status(hwnd, &message);
                        }
                        Some(Err(ref err))
                            if err.to_string().contains("batch transfers require") || err.to_string().contains("rejected batch transfers") =>
                        {
                            self.status(
                                hwnd,
                                tr(
                                    "Check the file policy and update the server and gateway to 0.9.5+",
                                    "请检查文件策略，并将网关和桌面服务更新到 0.9.5 或更高版本",
                                ),
                            )
                        }
                        Some(Err(ref err)) if files::is_rejected(err) => self.status(
                            hwnd,
                            tr(
                                "File transfer blocked by server DLP policy or unavailable",
                                "文件传输被服务器安全策略拒绝或目标不可用",
                            ),
                        ),
                        Some(Err(_)) => self.status(
                            hwnd,
                            tr(
                                "Transfer interrupted. Check destination and reselect to resume",
                                "传输中断，请检查目标位置，重新选择同一文件可续传",
                            ),
                        ),
                        Some(Ok(files::Outcome::Batch {
                            files,
                            directories,
                            bytes,
                            resumed,
                        })) => {
                            let mut message = if launcher::zh() {
                                format!(
                                    "已传输 {files} 个文件、{directories} 个文件夹  ·  {bytes} B"
                                )
                            } else {
                                format!(
                                    "Transferred {files} files, {directories} folders  ·  {bytes} B"
                                )
                            };
                            resume_status(&mut message,resumed);
                            self.status(hwnd, &message);
                        }
                        Some(Ok(files::Outcome::Directory(directory))) => {
                            use dialog::transfers::{Choice, choose_many, local_folder};
                            self.status(hwnd, "");
                            let gate=self.dlp_gate();
                            let choice = self.with_modal(|| choose_many(hwnd, &directory,gate.menu_upload && gate.menu_download));
                            let request = match choice {
                                Some(Choice::Remote(request)) => Some(request),
                                Some(Choice::Save(names)) => self
                                    .with_modal(|| local_folder(hwnd, false))
                                    .map(|destination| {
                                        files::Request::Fetch(files::Selection {
                                            folder: directory.folder,
                                            names,
                                            destination,
                                        })
                                    }),
                                None => None,
                            };
                            if let Some(req) = request
                                && self.ticket.borrow().as_ref() == Some(&ticket)
                            {
                                self.file(hwnd, req);
                            }
                        }
                        Some(Ok(files::Outcome::Complete{bytes:n,resumed})) => {
                            let mut text = format!("{}  {n} B", tr("Transferred", "已传输"));
                            resume_status(&mut text,resumed);
                            if activity == FileActivity::Uploading
                                && let Some(d) = &self.desktop_info
                            {
                                text.push_str(&format!("  ·  {}/Inbox", d.exchange));
                            }
                            self.status(hwnd, &text)
                        }
                        Some(Ok(files::Outcome::Names(listing)))
                            if listing.names.is_empty() && listing.complete == Some(true) =>
                        {
                            self.status(
                                hwnd,
                                tr(
                                    "No files in X-Bridge / Outbox",
                                    "X-Bridge / Outbox 中没有可传输文件",
                                ),
                            )
                        }
                        Some(Ok(files::Outcome::Names(listing))) => {
                            self.status(hwnd, "");
                            if self.save(hwnd, &listing).is_err() {
                                self.status(hwnd, tr("Choose a new file name", "请选择新文件名"));
                            }
                        }
                    }
                }
            }
        }
    }
    fn save(&self, hwnd: HWND, listing: &files::Listing) -> Result<()> {
        let original = self.ticket.borrow().clone();
        if let Some(name) = self.with_modal(|| choose(hwnd, listing, &self.labels))?
            && let Some(mut paths) = self.with_modal(|| dialog(hwnd, Some(&name)))?
            && *self.ticket.borrow() == original
        {
            self.file(
                hwnd,
                files::Request::Receive {
                    name,
                    destination: paths.remove(0),
                },
            );
        }
        Ok(())
    }
}
