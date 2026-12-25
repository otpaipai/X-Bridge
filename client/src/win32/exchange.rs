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
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
};
use tokio::{runtime::Handle, sync::oneshot};
use windows_sys::Win32::UI::{Controls::Dialogs::*, Input::KeyboardAndMouse::*};
use xb_client::{connection::Connection, files};
use xb_protocol::{
    control::{ShadowAccess, Ticket},
    exchange::{Clipboard, check_name},
};

pub const READY: u32 = WM_APP + 4;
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
pub const CANCEL: usize = 314;
pub const FIT: usize = 315;
pub const READ_ONLY: usize = 316;
pub const SHARE_INPUT: usize = 317;
pub const HD: usize = 320;
pub const FHD: usize = 321;
pub const QHD: usize = 322;
pub const UHD: usize = 323;
pub const ZOOMS: [u16; 5] = [50, 75, 125, 150, 200];
pub const ZOOM_FIRST: usize = UHD + 1;
pub const ZOOM_LAST: usize = ZOOM_FIRST + ZOOMS.len() - 1;
const RATE: usize = 330;
const RATES: [u16; 8] = [1, 2, 4, 6, 10, 20, 50, 100];
// File limits may include a custom command-line value after the presets.
const _: () = assert!(ZOOM_LAST < RATE);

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

pub fn install(hwnd: HWND, actions: &Actions) -> Result<()> {
    let labels = &actions.labels;
    let [session, transfer, display] = tabs();
    // SAFETY: the owner installs one standard non-client menu.
    let root = Menu(unsafe { CreateMenu() }, labels, labels.len());
    ensure!(!root.0.is_null(), "cannot create menu bar");

    let menu = Menu::popup(labels)?;
    if actions.ticket.is_none() {
        menu.item(READ_ONLY, tr("View only (read-only)", "仅查看（只读）"))?;
        menu.item(SHARE_INPUT, tr("Share keyboard and mouse", "协同键鼠控制"))?;
        menu.separator()?;
    }
    menu.item(
        PINYIN,
        tr(
            "Switch remote input method\tCtrl+Alt+I",
            "切换远端输入法\tCtrl+Alt+I",
        ),
    )?;
    menu.item(
        DISCONNECT,
        tr(
            "Disconnect and keep desktop\tAlt+F4",
            "断开并保留桌面\tAlt+F4",
        ),
    )?;
    menu.separator()?;
    let advanced = Menu::popup(labels)?;
    advanced.item(REMOTE_F4, tr("Send Alt+F4", "发送 Alt+F4"))?;
    menu.submenu(tr("Advanced actions", "高级操作"), advanced)?;
    root.append(session, menu, true)?;

    let menu = Menu::popup(labels)?;
    menu.item(
        COPY,
        tr(
            "Copy remote text to this PC\tCtrl+Alt+C",
            "取回远端剪贴板文本\tCtrl+Alt+C",
        ),
    )?;
    menu.item(
        SEND,
        tr(
            "Send local text to remote clipboard\tCtrl+Alt+V",
            "发送本机剪贴板文本\tCtrl+Alt+V",
        ),
    )?;
    menu.separator()?;
    menu.item(
        UPLOAD,
        tr(
            "Send to Inbox…\tCtrl+Alt+U",
            "发送到远端 Inbox…\tCtrl+Alt+U",
        ),
    )?;
    menu.item(
        DOWNLOAD,
        tr(
            "Save from Outbox…\tCtrl+Alt+D",
            "从远端 Outbox 保存…\tCtrl+Alt+D",
        ),
    )?;
    menu.item(
        CANCEL,
        tr("Cancel transfer\tCtrl+Alt+X", "取消传输\tCtrl+Alt+X"),
    )?;
    menu.separator()?;
    let limits = Menu::popup(labels)?;
    for (i, &rate) in actions.rates.iter().enumerate() {
        limits.item(RATE + i, &rate_label(rate))?;
        if i == 0 {
            limits.separator()?;
        }
    }
    menu.submenu(tr("File transfer limit", "文件传输限速"), limits)?;
    root.append(transfer, menu, true)?;

    let menu = Menu::popup(labels)?;
    menu.item(WINDOWED, tr("Windowed", "窗口模式"))?;
    menu.item(
        FULLSCREEN,
        tr("Full screen\tCtrl+Alt+F", "全屏显示\tCtrl+Alt+F"),
    )?;
    menu.item(
        SPAN,
        tr("All monitors\tCtrl+Alt+M", "跨所有显示器\tCtrl+Alt+M"),
    )?;
    menu.separator()?;
    menu.item(FIT, tr("Fit to window", "自动缩放（适应窗口）"))?;
    menu.item(
        NATIVE,
        tr(
            "Actual size (100%)\tCtrl+Alt+1",
            "不缩放（100% 原始像素）\tCtrl+Alt+1",
        ),
    )?;
    let zoom = Menu::popup(labels)?;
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
        tr(
            "Resize remote desktop with window\tCtrl+Alt+A",
            "远端尺寸自动跟随窗口\tCtrl+Alt+A",
        ),
    )?;
    menu.separator()?;
    let sizes = Menu::popup(labels)?;
    sizes.item(
        RESIZE,
        tr(
            "Match current window\tCtrl+Alt+R",
            "匹配当前窗口\tCtrl+Alt+R",
        ),
    )?;
    sizes.separator()?;
    for (id, label) in [
        (HD, "1280 × 800"),
        (FHD, "1920 × 1080   (1080p)"),
        (QHD, "2560 × 1440   (2K)"),
        (UHD, "3840 × 2160   (4K)"),
    ] {
        sizes.item(id, label)?;
    }
    menu.submenu(tr("Remote resolution", "更改远端分辨率"), sizes)?;
    let advanced = Menu::popup(labels)?;
    advanced.item(DIRTY, tr("Repaint changed regions", "局部脏区重绘"))?;
    menu.submenu(tr("Advanced display options", "高级显示选项"), advanced)?;
    root.append(display, menu, true)?;

    // SAFETY: SetMenu transfers ownership only on success.
    ensure!(
        unsafe { SetMenu(hwnd, root.0) } != 0,
        "cannot set viewer menu"
    );
    std::mem::forget(root);
    Ok(())
}

pub fn shortcut(key: WPARAM) -> Option<usize> {
    // Only left Ctrl+left Alt. Leave AltGr for international keyboards.
    // SAFETY: reads the message queue's current keyboard state.
    if unsafe { GetKeyState(VK_LCONTROL.into()) >= 0 || GetKeyState(VK_LMENU.into()) >= 0 } {
        return None;
    }
    Some(match u8::try_from(key).ok()? {
        b'C' => COPY,
        b'V' => SEND,
        b'U' => UPLOAD,
        b'D' => DOWNLOAD,
        b'X' => CANCEL,
        b'I' => PINYIN,
        b'F' => FULLSCREEN,
        b'M' => SPAN,
        b'R' => RESIZE,
        b'A' => FOLLOW,
        b'1' => NATIVE,
        _ => return None,
    })
}

fn dialog(hwnd: HWND, suggested: Option<&str>) -> Result<Option<PathBuf>> {
    let mut file = vec![0u16; 32768];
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
            "Send one file to X-Bridge / Inbox",
            "选择要发送到 X-Bridge / Inbox 的文件",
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
                OFN_FILEMUSTEXIST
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
    Ok(Some(path))
}

fn choose(hwnd: HWND, names: &[String], labels: &menu::Labels) -> Result<Option<String>> {
    let popup = Menu::popup(labels)?;
    for (i, name) in names.iter().enumerate() {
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
    };
    Ok((id as usize)
        .checked_sub(1)
        .and_then(|i| names.get(i))
        .cloned())
}

enum Reply {
    Text(u32, Result<Clipboard>),
    File(Option<Result<files::Outcome>>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileActivity {
    Idle,
    Listing,
    Transferring,
}

#[derive(Default)]
struct Progress {
    done: AtomicU64,
    total: AtomicU64,
}

pub struct Actions {
    pub labels: menu::Labels,
    handle: Handle,
    endpoint: Connection,
    rates: Vec<Option<u16>>,
    rate: Cell<Option<u16>>,
    ticket: Option<Ticket>,
    title: String,
    pub banner: RefCell<String>,
    shadow: Cell<Option<ShadowAccess>>,
    last_status: RefCell<String>,
    sending: Cell<bool>,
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
        title: String,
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
            ticket,
            title,
            banner: RefCell::default(),
            shadow: Cell::new(None),
            last_status: RefCell::default(),
            sending: Cell::new(false),
            activity: Cell::new(FileActivity::Idle),
            cancel: RefCell::new(None),
            progress: Arc::default(),
            tx,
            rx,
        }
    }
    pub fn update_menu(&self, root: HMENU, switching: bool) {
        if let Some(access) = self.shadow.get() {
            let readonly = access == ShadowAccess::ViewOnly;
            menu::check(root, READ_ONLY, readonly);
            menu::check(root, SHARE_INPUT, !readonly);
            // SAFETY: this viewer owns the menu, including its detached state.
            unsafe {
                EnableMenuItem(root, 1, MF_BYPOSITION | MF_GRAYED);
                for id in [
                    FOLLOW, RESIZE, HD, FHD, QHD, UHD, COPY, SEND, UPLOAD, DOWNLOAD, CANCEL,
                ] {
                    EnableMenuItem(root, id as u32, MF_BYCOMMAND | MF_GRAYED);
                }
                for (id, disabled) in [
                    (READ_ONLY, switching),
                    (SHARE_INPUT, switching),
                    (PINYIN, switching || readonly),
                    (REMOTE_F4, switching || readonly),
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
        for (i, &rate) in self.rates.iter().enumerate() {
            menu::check(root, RATE + i, self.rate.get() == rate);
        }
        let idle = self.activity.get() == FileActivity::Idle;
        let cancellable = self.cancel.borrow().is_some();
        // SAFETY: the menu tree remains owned by the viewer in both modes.
        unsafe {
            for (id, enabled) in [(CANCEL, cancellable), (UPLOAD, idle), (DOWNLOAD, idle)] {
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
    pub fn assistance(&self, hwnd: HWND, access: Option<ShadowAccess>, banner: String) {
        self.shadow.set(access);
        self.banner.replace(banner);
        self.refresh_title(hwnd);
    }
    fn refresh_title(&self, hwnd: HWND) {
        let role = match self.shadow.get() {
            Some(ShadowAccess::ViewOnly) => tr("View only", "仅查看（只读）"),
            Some(ShadowAccess::SharedInput) => tr("Shared input", "协同键鼠控制"),
            None => "",
        };
        let title = [
            self.banner.borrow().as_str(),
            role,
            self.last_status.borrow().as_str(),
            &self.title,
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("  ·  ");
        // SAFETY: the temporary string lives through SetWindowText.
        unsafe {
            SetWindowTextW(hwnd, wide(&title).as_ptr());
        }
    }
    pub fn percent(&self) -> Option<u8> {
        if self.activity.get() != FileActivity::Transferring {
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
        if total > 0 && self.cancel.borrow().is_some() {
            self.status(
                hwnd,
                &format!(
                    "{} {}%   {:.1} / {:.1} MiB",
                    tr("Transferring", "正在传输"),
                    100 * done / total,
                    done as f64 / 1048576.,
                    total as f64 / 1048576.
                ),
            );
        }
    }
    pub fn start(&self, hwnd: HWND, action: usize) {
        if self.ticket.is_none() {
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
        match action {
            COPY | SEND => {
                if self.sending.get() {
                    return Ok(());
                }
                let rev = clipboard::revision();
                let request = if action == COPY {
                    Clipboard::Read
                } else {
                    Clipboard::Write(clipboard::read(hwnd)?)
                };
                self.sending.set(true);
                let ep = self.endpoint.clone();
                let ticket = self.ticket.clone().context("transfer unavailable")?;
                let tx = self.tx.clone();
                let window = hwnd as usize;
                self.status(
                    hwnd,
                    tr("Exchanging clipboard text…", "正在传输剪贴板文本…"),
                );
                self.handle.spawn(async move {
                    let result = xb_client::clipboard::exchange(&ep, &ticket, request).await;
                    notify(window, tx, Reply::Text(rev, result));
                });
            }
            UPLOAD | DOWNLOAD => {
                if self.activity.get() != FileActivity::Idle {
                    self.status(
                        hwnd,
                        tr("Another transfer is in progress", "已有文件正在传输"),
                    );
                } else if action == DOWNLOAD {
                    self.file(hwnd, files::Request::List);
                } else if let Some(source) = dialog(hwnd, None)? {
                    self.file(hwnd, files::Request::Send(source));
                }
            }
            CANCEL => {
                if let Some(cancel) = self.cancel.take() {
                    let _ = cancel.send(());
                }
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
        let Some(ticket) = self.ticket.clone() else {
            return;
        };
        if self.activity.get() != FileActivity::Idle {
            return;
        }
        self.activity.set(match req {
            files::Request::List => FileActivity::Listing,
            _ => FileActivity::Transferring,
        });
        let (cancel, mut stop) = oneshot::channel();
        self.cancel.replace(Some(cancel));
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
            let task = files::run(&ep, &ticket, req, |done, total| {
                progress.total.store(total, Ordering::Relaxed);
                progress.done.store(done, Ordering::Relaxed);
            });
            let result = tokio::select! {
                biased;
                result=task=>Some(result),
                _=&mut stop=>None,
            };
            notify(window, tx, Reply::File(result));
        });
    }
    pub fn finish(&self, hwnd: HWND) {
        while let Ok(reply) = self.rx.try_recv() {
            match reply {
                Reply::Text(rev, result) => {
                    self.sending.set(false);
                    self.status(
                        hwnd,
                        match result {
                            Ok(Clipboard::Value(s)) => match clipboard::write(hwnd, rev, &s) {
                                Ok(()) => {
                                    tr("Remote text copied to this PC", "远端文本已复制到本机")
                                }
                                Err(_) => tr(
                                    "Local clipboard busy or changed",
                                    "本机剪贴板正忙或内容已变化",
                                ),
                            },
                            Ok(Clipboard::Done) => tr(
                                "Text sent. Paste in the remote app",
                                "文本已发送，可在远端应用中粘贴",
                            ),
                            _ => tr(
                                "Clipboard unavailable or too large",
                                "剪贴板不可用或内容超限",
                            ),
                        },
                    );
                }
                Reply::File(result) => {
                    self.cancel.take();
                    self.activity.set(FileActivity::Idle);
                    // SAFETY: stop progress messages on our own window.
                    unsafe {
                        KillTimer(hwnd, PROGRESS);
                    }
                    match result {
                        None => self.status(
                            hwnd,
                            tr(
                                "Cancellation requested. Check destination",
                                "已请求取消，请核对目标文件",
                            ),
                        ),
                        Some(Err(_)) => self.status(
                            hwnd,
                            tr(
                                "Transfer failed. Check name and destination",
                                "传输失败，请检查文件名及目标位置",
                            ),
                        ),
                        Some(Ok(files::Outcome::Complete(n))) => {
                            self.status(hwnd, &format!("{}  {n} B", tr("Transferred", "已传输")))
                        }
                        Some(Ok(files::Outcome::Names(names))) if names.is_empty() => self.status(
                            hwnd,
                            tr(
                                "No files in X-Bridge / Outbox",
                                "X-Bridge / Outbox 中没有可传输文件",
                            ),
                        ),
                        Some(Ok(files::Outcome::Names(names))) => {
                            self.status(hwnd, "");
                            if self.save(hwnd, &names).is_err() {
                                self.status(hwnd, tr("Choose a new file name", "请选择新文件名"));
                            }
                        }
                    }
                }
            }
        }
    }
    fn save(&self, hwnd: HWND, names: &[String]) -> Result<()> {
        if let Some(name) = choose(hwnd, names, &self.labels)?
            && let Some(destination) = dialog(hwnd, Some(&name))?
        {
            self.file(hwnd, files::Request::Receive { name, destination });
        }
        Ok(())
    }
}
