//! Small native launcher. Session IDs and ownership always come from the
//! authenticated service. Persist connection preferences, never bearer data.
use super::*;
use anyhow::{Context, bail};
use std::{
    cell::{Cell, RefCell},
    fs,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    thread,
};
use windows_sys::Win32::{
    Globalization::GetUserDefaultUILanguage,
    UI::{
        Controls::{DRAWITEMSTRUCT, EM_LIMITTEXT, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED},
        Input::KeyboardAndMouse::{EnableWindow, GetFocus, SetFocus, VK_RETURN},
    },
};
use xb_client::profiles::{History, MAX_BYTES, Profile};
use xb_protocol::control::{Control, Info};

const W: i32 = 944;
const H: i32 = 606;
const TLS: i32 = 101;
const SSH: i32 = 102;
const HOST: i32 = 103;
const CONFIG: i32 = 104;
const JUMP: i32 = 105;
const REFRESH: i32 = 106;
const LIST: i32 = 107;
const ATTACH: i32 = 108;
const TERMINATE: i32 = 109;
const NAME: i32 = 110;
const CREATE: i32 = 111;
const BROWSE: i32 = 112;
const RECENT: i32 = 113;
const PACE: i32 = 114;
const RATE: i32 = 115;
const FINISHED: u32 = WM_APP + 20;
const STYLE: u32 = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
const NAVY: u32 = 0x122337;
const INK: u32 = 0x16273d;
const MUTED: u32 = 0x50637b;
const LINE: u32 = 0xd9e2eb;
const PANEL: u32 = 0xf3f6fa;
const WHITE: u32 = 0xffffff;
const TEAL: u32 = 0x006f69;
const ACTIVE: u32 = 0xe1f3f0;
const AQUA: u32 = 0x57ddc7;
const RED: u32 = 0xb23e39;

pub(super) fn zh() -> bool {
    static ZH: OnceLock<bool> = OnceLock::new();
    *ZH.get_or_init(|| {
        (match std::env::var("XBRIDGE_LANG").as_deref() {
            Ok("zh") => true,
            Ok("en") => false,
            // SAFETY: no parameters or memory access across the API.
            _ => unsafe { GetUserDefaultUILanguage() & 0x3ff == 4 },
        }) && chinese_face().is_some()
    })
}
pub(super) fn tr<'a>(en: &'a str, cn: &'a str) -> &'a str {
    if zh() { cn } else { en }
}
fn color(rgb: u32) -> COLORREF {
    (rgb & 0xff) << 16 | rgb & 0xff00 | rgb >> 16
}
fn profile() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(|p| PathBuf::from(p).join("X-Bridge").join("connection.json"))
}
fn default_dir() -> String {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".xbridge")
        .to_string_lossy()
        .into_owned()
}
fn load(dir: &str) -> History {
    use std::io::Read;
    let mut bytes = Vec::new();
    if let Some(file) = profile().and_then(|p| fs::File::open(p).ok())
        && file
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .is_ok()
    {
        return History::decode(&bytes, dir);
    }
    History::default()
}
fn save(history: &History) -> Result<()> {
    use std::io::Write;
    let path = profile().context("LOCALAPPDATA")?;
    fs::create_dir_all(path.parent().unwrap())?;
    let stage = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut file = fs::File::create_new(&stage)?;
    let publish = (|| {
        file.write_all(&history.encode()?)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&stage, &path)?;
        Ok(())
    })();
    if publish.is_err() {
        let _ = fs::remove_file(stage);
    }
    publish
}

enum Action {
    List,
    Create(String),
    Open(Id),
    Terminate(Id, u64),
}
struct Reply {
    sessions: Vec<Info>,
    selected: Option<Id>,
}
type ResultSlot = Arc<Mutex<Option<std::result::Result<Reply, String>>>>;

fn work(endpoint: ClientEndpoint, action: Action, depth: u8) -> Result<Reply> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut selected = None;
    let open = match action {
        Action::Open(id) => Some(id),
        Action::Create(name) => Some(rt.block_on(async {
            let mut wire = endpoint.connect().await?;
            let Control::Details(s) = wire.request(Control::Create(name)).await? else {
                bail!("missing session details")
            };
            wire.finish().await?;
            Ok::<_, anyhow::Error>(s.id)
        })?),
        Action::Terminate(id, epoch) => {
            rt.block_on(async {
                let mut wire = endpoint.connect().await?;
                ensure!(
                    wire.request(Control::Terminate(id, epoch)).await? == Control::Terminated(id)
                );
                wire.finish().await
            })?;
            None
        }
        Action::List => None,
    };
    if let Some(id) = open {
        viewer::open(endpoint.clone(), id, None, Some(depth))?;
        selected = Some(id);
    }
    rt.block_on(async {
        let mut wire = endpoint.connect().await?;
        let Control::Sessions(sessions) = wire.request(Control::List).await? else {
            bail!("invalid session listing")
        };
        wire.finish().await?;
        Ok(Reply { sessions, selected })
    })
}

#[derive(Clone, Copy)]
struct Scale(i32);
impl Scale {
    fn px(self, n: i32) -> i32 {
        (n * self.0 + 48) / 96
    }
    fn rect(self, x: i32, y: i32, w: i32, h: i32) -> RECT {
        RECT {
            left: self.px(x),
            top: self.px(y),
            right: self.px(x + w),
            bottom: self.px(y + h),
        }
    }
}
struct Fonts {
    brand: HFONT,
    title: HFONT,
    normal: HFONT,
    strong: HFONT,
    small: HFONT,
}
// GDI silently substitutes unavailable faces. Check actual glyphs before
// choosing a translation, including on systems without the Chinese pack.
pub(super) fn chinese_face() -> Option<&'static str> {
    static FACE: OnceLock<Option<&'static str>> = OnceLock::new();
    *FACE.get_or_init(|| {
        let sample: Vec<_> = "桌面连接会话".encode_utf16().collect();
        let mut glyphs = vec![0u16; sample.len()];
        // SAFETY: our DC and the selected object are both local to this thread.
        // The input and output sizes of GetGlyphIndicesW match the UTF-16 count.
        unsafe {
            let dc = GetDC(null_mut());
            if dc.is_null() {
                return None;
            }
            let result = [
                "Microsoft YaHei UI",
                "Microsoft YaHei",
                "Noto Sans CJK SC",
                "WenQuanYi Micro Hei",
                "SimSun",
                "Noto Sans CJK JP",
            ]
            .into_iter()
            .find(|family| {
                let font = CreateFontW(
                    -16,
                    0,
                    0,
                    0,
                    400,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET.into(),
                    0,
                    0,
                    CLEARTYPE_QUALITY.into(),
                    0,
                    wide(family).as_ptr(),
                );
                if font.is_null() {
                    return false;
                }
                let old = SelectObject(dc, font);
                let ok = !old.is_null()
                    && GetGlyphIndicesW(
                        dc,
                        sample.as_ptr(),
                        sample.len() as i32,
                        glyphs.as_mut_ptr(),
                        GGI_MARK_NONEXISTING_GLYPHS,
                    ) == sample.len() as u32
                    && glyphs.iter().all(|&g| g != 0xffff && g != 0);
                if !old.is_null() {
                    SelectObject(dc, old);
                }
                DeleteObject(font);
                ok
            });
            ReleaseDC(null_mut(), dc);
            result
        }
    })
}
impl Fonts {
    fn new(s: Scale) -> Self {
        let face = wide(if zh() {
            chinese_face().unwrap_or("Segoe UI")
        } else {
            "Segoe UI"
        });
        let font = |size, weight| {
            // SAFETY: GDI copies the face name. Fonts belong to this UI thread.
            unsafe {
                CreateFontW(
                    -s.px(size),
                    0,
                    0,
                    0,
                    weight,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET.into(),
                    0,
                    0,
                    CLEARTYPE_QUALITY.into(),
                    0,
                    face.as_ptr(),
                )
            }
        };
        Self {
            brand: font(26, 700),
            title: font(21, 650),
            normal: font(16, 400),
            strong: font(16, 600),
            small: font(14, 400),
        }
    }
}
impl Drop for Fonts {
    fn drop(&mut self) {
        for f in [self.brand, self.title, self.normal, self.strong, self.small] {
            // SAFETY: all controls using these fonts have been destroyed.
            unsafe {
                DeleteObject(f);
            }
        }
    }
}
struct Brush(HBRUSH);
impl Brush {
    fn new(c: u32) -> Self {
        // SAFETY: creates an owned GDI resource from a COLORREF.
        Self(unsafe { CreateSolidBrush(color(c)) })
    }
}
impl Drop for Brush {
    fn drop(&mut self) {
        // SAFETY: callers restore the original brush before dropping it.
        unsafe {
            DeleteObject(self.0);
        }
    }
}

struct Canvas {
    dc: HDC,
    s: Scale,
}
impl Canvas {
    fn fill(&self, r: RECT, c: u32) {
        let brush = Brush::new(c);
        // SAFETY: borrowed paint DC, initialized RECT and owned brush.
        unsafe {
            FillRect(self.dc, &r, brush.0);
        }
    }
    fn block(&self, r: RECT, bg: u32, edge: u32) {
        let brush = Brush::new(bg);
        // SAFETY: restore the old objects before deleting the pen or brush.
        unsafe {
            let pen = CreatePen(PS_SOLID, 1, color(edge));
            let old_pen = SelectObject(self.dc, pen);
            let old_brush = SelectObject(self.dc, brush.0);
            RoundRect(
                self.dc,
                r.left,
                r.top,
                r.right,
                r.bottom,
                self.s.px(10),
                self.s.px(10),
            );
            SelectObject(self.dc, old_brush);
            SelectObject(self.dc, old_pen);
            DeleteObject(pen);
        }
    }
    fn text(&self, mut r: RECT, f: HFONT, c: u32, t: &str, align: u32) {
        let value = wide(t);
        // SAFETY: text is terminated and remains valid for the call. The
        // selected font is restored before returning to the control.
        unsafe {
            let prev = SelectObject(self.dc, f);
            SetBkMode(self.dc, TRANSPARENT as i32);
            SetTextColor(self.dc, color(c));
            DrawTextW(
                self.dc,
                value.as_ptr(),
                -1,
                &mut r,
                DT_NOPREFIX | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | align,
            );
            SelectObject(self.dc, prev);
        }
    }
    fn label(&self, pos: (i32, i32, i32, i32), font: HFONT, c: u32, t: &str) {
        self.text(self.s.rect(pos.0, pos.1, pos.2, pos.3), font, c, t, DT_LEFT);
    }
    fn logo(&self) {
        // SAFETY: pen handles are restored, then released. Coordinates are
        // in our own paint rectangle.
        unsafe {
            for (x1, x2, c) in [(30, 55, 0xf7fafb), (55, 30, AQUA)] {
                let pen = CreatePen(PS_SOLID, self.s.px(7), color(c));
                let old = SelectObject(self.dc, pen);
                MoveToEx(self.dc, self.s.px(x1), self.s.px(24), null_mut());
                LineTo(self.dc, self.s.px(x2), self.s.px(49));
                SelectObject(self.dc, old);
                DeleteObject(pen);
            }
        }
    }
}

struct Launcher {
    labels: menu::Labels,
    s: Scale,
    fonts: Fonts,
    field: Brush,
    ssh: Cell<bool>,
    switching: Cell<bool>,
    pending: Cell<bool>,
    linked: Cell<bool>,
    history: RefCell<History>,
    drafts: RefCell<[Profile; 2]>,
    depth: Cell<u8>,
    file_mbps: Cell<Option<u16>>,
    forced: Option<u8>,
    sessions: RefCell<Vec<Info>>,
    result: ResultSlot,
    status: RefCell<String>,
}

fn item(h: HWND, id: i32) -> HWND {
    // SAFETY: h is the parent of this launcher control.
    unsafe { GetDlgItem(h, id) }
}
fn text_of(h: HWND, id: i32) -> String {
    let mut v = [0; 2049];
    // SAFETY: writable buffer size matches the maximum number of UTF-16 units.
    let len = unsafe { GetWindowTextW(item(h, id), v.as_mut_ptr(), v.len() as i32) };
    String::from_utf16_lossy(&v[..len as usize])
        .trim()
        .to_string()
}
fn set(h: HWND, id: i32, s: &str) {
    // SAFETY: the edit copies the temporary text synchronously.
    unsafe {
        SetWindowTextW(item(h, id), wide(s).as_ptr());
    }
}
fn repaint(h: HWND) {
    // SAFETY: no borrowed data is posted.
    unsafe {
        InvalidateRect(h, null(), 0);
    }
}

impl Launcher {
    fn init(&self, h: HWND) -> Result<()> {
        let s = self.s;
        let add = |id: i32,
                   class: &str,
                   style: u32,
                   x: i32,
                   y: i32,
                   w: i32,
                   height: i32|
         -> Result<HWND> {
            let r = s.rect(x, y, w, height);
            // SAFETY: these are built-in controls with integral child IDs,
            // all children are owned by the top-level window.
            unsafe {
                let child = CreateWindowExW(
                    0,
                    wide(class).as_ptr(),
                    null(),
                    WS_CHILD | WS_VISIBLE | WS_TABSTOP | style,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    h,
                    id as usize as HMENU,
                    instance(),
                    null(),
                );
                ensure!(!child.is_null(), "could not create launcher control {id}");
                SendMessageW(child, WM_SETFONT, self.fonts.normal as usize, 1);
                Ok(child)
            }
        };
        let button = |id, x, y, w, height| add(id, "BUTTON", BS_OWNERDRAW as u32, x, y, w, height);
        button(RECENT, 206, 98, 122, 34)?;
        button(TLS, 30, 148, 144, 38)?;
        button(SSH, 184, 148, 144, 38)?;
        let edit = |id, x, y, w| -> Result<()> {
            let box_ = add(id, "EDIT", ES_AUTOHSCROLL as u32, x, y, w, 24)?;
            // SAFETY: edit messages have numeric parameters only.
            unsafe {
                SendMessageW(box_, EM_LIMITTEXT, if id == NAME { 64 } else { 1024 }, 0);
            }
            Ok(())
        };
        edit(HOST, 41, 239, 276)?;
        edit(CONFIG, 41, 324, 226)?;
        button(BROWSE, 286, 315, 42, 42)?;
        edit(JUMP, 41, 409, 276)?;
        button(RATE, 30, 451, 155, 31)?;
        button(PACE, 194, 451, 134, 31)?;
        button(REFRESH, 30, 490, 298, 45)?;
        let list = add(
            LIST,
            "LISTBOX",
            WS_VSCROLL
                | (LBS_NOTIFY | LBS_HASSTRINGS | LBS_OWNERDRAWFIXED | LBS_NOINTEGRALHEIGHT) as u32,
            391,
            151,
            522,
            256,
        )?;
        // SAFETY: constant item height expressed in device pixels.
        unsafe {
            SendMessageW(list, LB_SETITEMHEIGHT, 0, s.px(64) as isize);
        }
        button(TERMINATE, 390, 425, 142, 43)?;
        button(ATTACH, 744, 425, 170, 43)?;
        edit(NAME, 401, 539, 313)?;
        button(CREATE, 744, 528, 170, 44)?;
        self.switch(h, self.ssh.get());
        set(h, NAME, tr("My desktop", "我的桌面"));
        self.update(h);
        Ok(())
    }

    fn settings(&self, h: HWND) -> Profile {
        let ssh = self.ssh.get();
        let mut site = Profile {
            ssh,
            host: text_of(h, HOST),
            config: text_of(h, CONFIG),
            jump: if ssh { text_of(h, JUMP) } else { String::new() },
            window: self.depth.get(),
            file_mbps: self.file_mbps.get(),
            last: self.selected(h).map(|s| s.id),
        };
        if site.last.is_none() {
            site.last = self
                .history
                .borrow()
                .entries()
                .iter()
                .find(|e| e.matches(&site))
                .and_then(|e| e.last);
        }
        site
    }

    fn switch(&self, h: HWND, ssh: bool) {
        self.switching.set(true);
        self.ssh.set(ssh);
        let site = self.drafts.borrow()[usize::from(ssh)].clone();
        self.depth.set(site.window);
        self.file_mbps.set(site.file_mbps);
        set(h, HOST, &site.host);
        set(h, CONFIG, &site.config);
        set(h, JUMP, &site.jump);
        // SAFETY: owner thread updates its own controls.
        unsafe {
            ShowWindow(item(h, JUMP), if ssh { SW_SHOW } else { SW_HIDE });
            SetFocus(item(h, HOST));
        }
        self.switching.set(false);
        self.clear(h);
    }

    fn endpoint(&self, h: HWND) -> Result<ClientEndpoint> {
        let mut host = text_of(h, HOST);
        ensure!(
            !host.is_empty(),
            "{}",
            tr("Enter a server address.", "请输入服务器地址。")
        );
        let config = text_of(h, CONFIG);
        if self.ssh.get() {
            let jump = text_of(h, JUMP);
            let portable = config.to_ascii_lowercase().ends_with(".json");
            Ok(ClientEndpoint {
                file_mbps: self.file_mbps.get(),
                tls: None,
                ca: None,
                cert: None,
                key: None,
                ssh: Some(host),
                ssh_config: (!portable && !config.is_empty()).then(|| PathBuf::from(&config)),
                ssh_profile: portable.then(|| config.into()),
                jump: (!jump.is_empty()).then_some(jump),
            })
        } else {
            if !host.contains(':') || host.ends_with(']') {
                host.push_str(":14500");
            }
            let folder = PathBuf::from(config);
            let (ca, cert, key) = (
                folder.join("ca.pem"),
                folder.join("client.pem"),
                folder.join("client.key"),
            );
            ensure!(
                ca.is_file() && cert.is_file() && key.is_file(),
                "{}",
                tr(
                    "Select a folder containing ca.pem, client.pem and client.key.",
                    "请检查证书目录中的 ca.pem、client.pem 和 client.key。"
                )
            );
            Ok(ClientEndpoint {
                file_mbps: self.file_mbps.get(),
                tls: Some(host),
                ca: Some(ca),
                cert: Some(cert),
                key: Some(key),
                ssh: None,
                ssh_config: None,
                ssh_profile: None,
                jump: None,
            })
        }
    }

    fn selected(&self, h: HWND) -> Option<Info> {
        // SAFETY: LB_GETCURSEL returns -1 on no selection.
        let index = unsafe { SendMessageW(item(h, LIST), LB_GETCURSEL, 0, 0) };
        self.sessions.borrow().get(index as usize).cloned()
    }

    fn clear(&self, h: HWND) {
        self.linked.set(false);
        self.sessions.borrow_mut().clear();
        self.status.replace(tr("Not connected", "未连接").into());
        // SAFETY: the list stores copies of its strings.
        unsafe {
            SendMessageW(item(h, LIST), LB_RESETCONTENT, 0, 0);
        }
        self.update(h);
    }

    fn update(&self, h: HWND) {
        let ready = !self.pending.get();
        let selected = self.selected(h);
        let idle = ready && selected.as_ref().is_some_and(|s| !s.busy);
        let linked = ready && self.linked.get();
        // SAFETY: all HWNDs below are direct children.
        unsafe {
            for id in [TLS, SSH, HOST, CONFIG, JUMP, REFRESH, BROWSE] {
                EnableWindow(item(h, id), i32::from(ready));
            }
            for (id, state) in [
                (RECENT, ready && !self.history.borrow().entries().is_empty()),
                (PACE, ready && self.forced.is_none()),
                (RATE, ready),
                (LIST, linked),
                (ATTACH, idle && selected.is_some_and(|s| s.live)),
                (TERMINATE, idle),
                (NAME, linked),
                (CREATE, linked && !text_of(h, NAME).is_empty()),
            ] {
                EnableWindow(item(h, id), i32::from(state));
            }
            ShowWindow(
                item(h, LIST),
                if self.sessions.borrow().is_empty() {
                    SW_HIDE
                } else {
                    SW_SHOW
                },
            );
        }
        for id in [
            TLS, SSH, REFRESH, LIST, ATTACH, TERMINATE, CREATE, RECENT, PACE, RATE,
        ] {
            repaint(item(h, id));
        }
        repaint(h);
    }
}

impl Launcher {
    fn recent(&self, h: HWND) -> Result<()> {
        const CLEAR: usize = 100;
        let entries = self.history.borrow().entries().to_vec();
        if entries.is_empty() {
            return Ok(());
        }
        let selected = self.settings(h);
        let menu = exchange::Menu::popup(&self.labels)?;
        let mut current = None;
        for (i, site) in entries.iter().enumerate() {
            let protocol = if site.ssh { "SSH" } else { "TLS" };
            let jump = if site.jump.is_empty() {
                String::new()
            } else {
                format!("  ·  {} {}", tr("via", "经跳板"), site.jump)
            };
            let mut caption = format!("{protocol}   {}{jump}", site.host);
            if entries.iter().any(|p| {
                p.ssh == site.ssh
                    && p.host == site.host
                    && p.jump == site.jump
                    && p.config != site.config
            }) {
                let config = if site.config.is_empty() {
                    tr("Default", "默认配置")
                } else {
                    &site.config
                };
                caption.push_str(&format!("   ·   {config}"));
            }
            menu.item(i + 1, &caption.replace('&', "&&"))?;
            if site.matches(&selected) {
                current = Some(i as u32 + 1);
            }
        }
        menu.separator()?;
        menu.item(CLEAR, tr("Clear recent connections…", "清空最近连接…"))?;
        match menu.below(h, item(h, RECENT), current)? {
            CLEAR => {
                let warning = tr(
                    "Forget saved servers, settings and session selections on this computer? Remote sessions and credential files will stay in place.",
                    "将清空这台电脑上的服务器记录、连接偏好和会话选择。\r\n远端会话和凭据文件会保留。",
                );
                if dialog::confirm(
                    h,
                    tr("Clear recent connections", "清空最近连接"),
                    warning,
                    "清空记录",
                ) {
                    let empty = History::default();
                    save(&empty)?;
                    self.drafts.replace(empty.drafts(&default_dir()));
                    self.history.replace(empty);
                    self.switch(h, false);
                }
            }
            id if (1..=entries.len()).contains(&id) => {
                let site = &entries[id - 1];
                self.drafts.borrow_mut()[usize::from(self.ssh.get())] = selected;
                self.drafts.borrow_mut()[usize::from(site.ssh)] = site.clone();
                self.switch(h, site.ssh);
            }
            _ => {}
        }
        Ok(())
    }

    fn save_preference(&self, h: HWND, id: i32) -> Result<()> {
        repaint(item(h, id));
        if self.linked.get() {
            let site = self.settings(h);
            self.history.borrow_mut().remember(site);
            save(&self.history.borrow())?;
        }
        Ok(())
    }

    fn file_label(rate: Option<u16>) -> String {
        let files = tr("Files", "文件");
        let limit = match rate {
            Some(value) => value,
            None => match xb_client::files::inherited_rate() {
                Ok(rate) => rate.unwrap_or(0),
                Err(_) => return tr("Files · invalid", "文件 · 设置无效").into(),
            },
        };
        if limit == 0 {
            tr("Files · No limit", "文件 · 不限速").into()
        } else {
            format!("{files} · {limit} Mbps")
        }
    }

    fn rate(&self, h: HWND) -> Result<()> {
        // A per-site choice takes precedence over the inherited environment.
        // Suppress the duplicate unlimited entry if the default is unlimited.
        let menu = exchange::Menu::popup(&self.labels)?;
        let mut rates = vec![None];
        let active = self.file_mbps.get();
        if !matches!(xb_client::files::inherited_rate(), Ok(None | Some(0))) || active == Some(0) {
            rates.push(Some(0));
        }
        rates.extend([1, 2, 4, 6, 10, 20, 50, 100].into_iter().map(Some));
        if !rates.contains(&active) {
            rates.push(active);
        }
        let mut selected = None;
        for (i, &rate) in rates.iter().enumerate() {
            let label = Self::file_label(rate);
            if i == 0 {
                menu.item(i + 1, &format!("{}   ({})", label, tr("Default", "默认")))?;
                menu.separator()?;
            } else {
                menu.item(i + 1, &label)?;
            }
            if rate == active {
                selected = Some(i as u32 + 1);
            }
        }
        let choice = menu.below(h, item(h, RATE), selected)?;
        if let Some(&rate) = choice.checked_sub(1).and_then(|n| rates.get(n)) {
            self.file_mbps.set(rate);
            self.save_preference(h, RATE)?;
        }
        Ok(())
    }

    fn pace(&self, h: HWND) -> Result<()> {
        if self.forced.is_some() {
            return Ok(());
        }
        let menu = exchange::Menu::popup(&self.labels)?;
        menu.item(
            1,
            tr("Standard · one frame at a time", "标准 · 每次确认一帧"),
        )?;
        menu.separator()?;
        menu.item(2, tr("2 frames · short delay", "2 帧 · 短延迟"))?;
        menu.item(4, tr("4 frames · medium delay", "4 帧 · 中等延迟"))?;
        menu.item(
            6,
            tr(
                "6 frames · high delay, more bandwidth",
                "6 帧 · 高延迟，需更多带宽",
            ),
        )?;
        menu.item(8, tr("8 frames · longest queue", "8 帧 · 较长队列"))?;
        let choice = menu.below(h, item(h, PACE), Some(self.depth.get().into()))?;
        if matches!(choice, 1 | 2 | 4 | 6 | 8) {
            self.depth.set(choice as u8);
            self.save_preference(h, PACE)?;
        }
        Ok(())
    }

    fn browse(&self, h: HWND) {
        use windows_sys::Win32::UI::Controls::Dialogs::*;
        let ssh = self.ssh.get();
        let title = wide(if ssh {
            tr("Select SSH configuration", "选择 SSH 配置文件")
        } else {
            tr(
                "Select ca.pem in your certificate folder",
                "选择证书目录中的 ca.pem",
            )
        });
        let mut file = vec![0u16; 32768];
        let filter = wide(if ssh {
            "SSH\0*.*\0X-Bridge SSH\0*.json\0"
        } else {
            "CA (ca.pem)\0ca.pem\0"
        });
        // SAFETY: the buffers outlive this synchronous common dialog call.
        unsafe {
            let mut dialog: OPENFILENAMEW = std::mem::zeroed();
            dialog.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
            dialog.hwndOwner = h;
            dialog.lpstrTitle = title.as_ptr();
            dialog.lpstrFilter = filter.as_ptr();
            dialog.lpstrFile = file.as_mut_ptr();
            dialog.nMaxFile = file.len() as u32;
            dialog.Flags =
                OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_DONTADDTORECENT;
            if GetOpenFileNameW(&mut dialog) == 0 {
                return;
            }
        }
        let n = file.iter().position(|&c| c == 0).unwrap_or(file.len());
        let mut path = PathBuf::from(String::from_utf16_lossy(&file[..n]));
        if !ssh {
            path.pop();
        }
        set(h, CONFIG, &path.to_string_lossy());
    }

    fn start(&self, h: HWND, id: i32) -> Result<()> {
        if self.pending.get() {
            return Ok(());
        }
        let action = match id {
            TLS | SSH => {
                self.drafts.borrow_mut()[usize::from(self.ssh.get())] = self.settings(h);
                self.switch(h, id == SSH);
                return Ok(());
            }
            RECENT => return self.recent(h),
            PACE => return self.pace(h),
            RATE => return self.rate(h),
            BROWSE => {
                self.browse(h);
                return Ok(());
            }
            REFRESH => Action::List,
            CREATE if self.linked.get() => {
                let name = text_of(h, NAME);
                ensure!(
                    !name.is_empty() && name.len() <= 64 && !name.chars().any(char::is_control),
                    "{}",
                    tr(
                        "Use a session name of 1–64 UTF-8 bytes.",
                        "会话名需要 1 至 64 个 UTF-8 字节。"
                    )
                );
                Action::Create(name)
            }
            ATTACH | TERMINATE if self.linked.get() => {
                let Some(s) = self.selected(h) else {
                    return Ok(());
                };
                if s.busy {
                    return Ok(());
                }
                if id == ATTACH {
                    if !s.live {
                        return Ok(());
                    }
                    Action::Open(s.id)
                } else {
                    let warning = if zh() {
                        format!(
                            "会话 “{}”\r\n注销会关闭桌面和所有应用，未保存的内容可能丢失。",
                            s.name
                        )
                    } else {
                        format!(
                            "End “{}” and close all of its applications? Unsaved work may be lost.",
                            s.name
                        )
                    };
                    if !dialog::confirm(h, tr("End session", "注销会话"), &warning, "注销会话")
                    {
                        return Ok(());
                    }
                    Action::Terminate(s.id, s.epoch)
                }
            }
            _ => return Ok(()),
        };
        let endpoint = self.endpoint(h)?;
        let site = self.settings(h);
        let depth = self.forced.unwrap_or(site.window);
        self.drafts.borrow_mut()[usize::from(self.ssh.get())] = site;
        self.pending.set(true);
        self.status.replace(tr("Working…", "处理中…").into());
        self.update(h);
        let mailbox = self.result.clone();
        let window = h as usize;
        thread::spawn(move || {
            let result = work(endpoint, action, depth).map_err(|e| format!("{e:#}"));
            if let Ok(mut slot) = mailbox.lock() {
                *slot = Some(result);
            }
            // SAFETY: the window receives a wakeup only. The owned result
            // never crosses an untrusted Win32 message as a raw pointer.
            unsafe {
                PostMessageW(window as HWND, FINISHED, 0, 0);
            }
        });
        Ok(())
    }

    fn complete(&self, h: HWND) {
        let Some(result) = self.result.lock().ok().and_then(|mut s| s.take()) else {
            return;
        };
        self.pending.set(false);
        match result {
            Err(e) => {
                self.clear(h);
                self.status.replace(tr("Request failed", "请求失败").into());
                repaint(h);
                show_error(&e);
            }
            Ok(reply) => {
                let list = item(h, LIST);
                let mut site = self.drafts.borrow()[usize::from(self.ssh.get())].clone();
                let selected = reply.selected.or(site.last);
                let index = reply
                    .sessions
                    .iter()
                    .position(|s| Some(s.id) == selected)
                    .unwrap_or(0);
                // SAFETY: reset before replacing the backing catalog. LB_ADDSTRING
                // copies each label; no pointers are retained after the call.
                unsafe {
                    SendMessageW(list, LB_RESETCONTENT, 0, 0);
                }
                let labels: Vec<_> = reply.sessions.iter().map(|s| wide(&s.name)).collect();
                self.sessions.replace(reply.sessions);
                unsafe {
                    for label in &labels {
                        SendMessageW(list, LB_ADDSTRING, 0, label.as_ptr() as isize);
                    }
                    if !labels.is_empty() {
                        SendMessageW(list, LB_SETCURSEL, index, 0);
                    }
                }
                self.linked.set(true);
                site.last = self.selected(h).map(|s| s.id);
                self.history.borrow_mut().remember(site);
                self.status.replace(
                    if save(&self.history.borrow()).is_err() {
                        tr("Loaded · preferences not saved", "已加载 · 未保存偏好")
                    } else {
                        tr("Sessions loaded", "已获取会话")
                    }
                    .into(),
                );
                self.update(h);
                // SAFETY: restore the launcher after closing the desktop.
                unsafe {
                    SetForegroundWindow(h);
                    SetFocus(item(h, if labels.is_empty() { NAME } else { LIST }));
                }
            }
        }
    }

    fn draw(&self, dc: HDC) {
        let s = self.s;
        let f = &self.fonts;
        let g = Canvas { dc, s };
        g.fill(s.rect(0, 0, W, H), WHITE);
        g.fill(s.rect(0, 0, W, 76), NAVY);
        g.fill(s.rect(0, 76, 358, H - 76), PANEL);
        g.fill(s.rect(357, 76, 1, H - 76), LINE);
        g.logo();
        g.label((74, 12, 146, 50), f.brand, WHITE, "X-Bridge");
        g.fill(s.rect(219, 26, 1, 24), 0x41536a);
        g.label(
            (242, 19, 300, 38),
            f.normal,
            0xc6d6e3,
            tr("Remote desktop", "远程桌面"),
        );
        g.text(
            s.rect(560, 20, 354, 36),
            f.small,
            if self.linked.get() { AQUA } else { 0xd1dde7 },
            &self.status.borrow(),
            DT_RIGHT,
        );
        g.label(
            (30, 95, 168, 38),
            f.title,
            INK,
            tr("Connection", "连接服务器"),
        );
        let ssh = self.ssh.get();
        g.label(
            (30, 201, 300, 26),
            f.small,
            MUTED,
            if ssh {
                tr("SSH host or alias", "SSH 主机或别名")
            } else {
                tr("Server · default port 14500", "服务器 · 默认端口 14500")
            },
        );
        g.label(
            (30, 286, 300, 26),
            f.small,
            MUTED,
            if ssh {
                tr("SSH config file (optional)", "SSH 配置文件（可选）")
            } else {
                tr("Certificate folder", "证书目录")
            },
        );
        g.block(s.rect(30, 230, 298, 42), WHITE, 0xbfcddc);
        g.block(s.rect(30, 315, 248, 42), WHITE, 0xbfcddc);
        if ssh {
            g.label(
                (30, 371, 300, 26),
                f.small,
                MUTED,
                tr("Jump host (optional)", "跳板主机（可选）"),
            );
            g.block(s.rect(30, 400, 298, 42), WHITE, 0xbfcddc);
        } else {
            g.label(
                (30, 374, 300, 23),
                f.small,
                MUTED,
                tr("Required in this folder", "该目录需要包含以下三个文件"),
            );
            g.label(
                (30, 399, 300, 23),
                f.small,
                INK,
                "ca.pem   client.pem   client.key",
            );
        }
        g.label(
            (30, 549, 300, 27),
            f.small,
            MUTED,
            if ssh {
                tr(
                    "JSON for built-in SSH, or OpenSSH",
                    "内置 SSH 选 JSON，或用系统 OpenSSH",
                )
            } else {
                tr("TLS 1.3 · mutual authentication", "TLS 1.3 · 双向证书认证")
            },
        );
        g.label(
            (390, 95, 316, 38),
            f.title,
            INK,
            tr("My desktops", "我的桌面"),
        );
        let n = self.sessions.borrow().len();
        if self.linked.get() {
            let count = if zh() {
                format!("共 {n} 个会话")
            } else {
                format!("{n} session{}", if n == 1 { "" } else { "s" })
            };
            g.text(s.rect(718, 102, 196, 28), f.small, MUTED, &count, DT_RIGHT);
        }
        g.block(s.rect(390, 150, 524, 258), WHITE, LINE);
        if n == 0 {
            // A small monitor and stand sit above the empty-state guidance.
            g.block(s.rect(623, 213, 58, 37), PANEL, 0x88a0b8);
            g.fill(s.rect(650, 250, 4, 7), 0x88a0b8);
            g.fill(s.rect(637, 257, 30, 2), 0x88a0b8);
            let (title, detail) = if self.pending.get() {
                (tr("Contacting server…", "正在联系服务器…"), "")
            } else if self.linked.get() {
                (
                    tr("No desktops yet", "还没有桌面"),
                    tr(
                        "Create your first session below.",
                        "在下方新建会话即可开始。",
                    ),
                )
            } else {
                (
                    tr("Choose a server", "请选择服务器"),
                    tr(
                        "Load your sessions to connect or create a desktop.",
                        "加载会话后，可以接回已有桌面或新建桌面。",
                    ),
                )
            };
            g.text(s.rect(402, 277, 500, 31), f.strong, INK, title, DT_CENTER);
            g.text(s.rect(402, 310, 500, 27), f.small, MUTED, detail, DT_CENTER);
        }
        g.fill(s.rect(390, 489, 524, 1), LINE);
        g.label(
            (390, 497, 480, 26),
            f.small,
            MUTED,
            tr("New session name", "新会话名称"),
        );
        g.block(s.rect(390, 529, 335, 42), WHITE, LINE);
    }
    fn draw_control(&self, d: &DRAWITEMSTRUCT) {
        let s = self.s;
        let f = &self.fonts;
        let g = Canvas { dc: d.hDC, s };
        let r = d.rcItem;
        let id = d.CtlID as i32;
        let selected = d.itemState & ODS_SELECTED != 0;
        if id == LIST {
            let rows = self.sessions.borrow();
            let Some(row) = rows.get(d.itemID as usize) else {
                return;
            };
            let title = &row.name;
            let bg = if selected { ACTIVE } else { WHITE };
            g.fill(r, bg);
            if selected {
                g.fill(
                    RECT {
                        right: r.left + s.px(4),
                        ..r
                    },
                    TEAL,
                );
            }
            let line = |y, height| RECT {
                left: r.left + s.px(18),
                right: r.right - s.px(122),
                top: r.top + s.px(y),
                bottom: r.top + s.px(y + height),
            };
            g.text(line(5, 27), f.strong, INK, title, DT_LEFT);
            g.text(
                line(32, 23),
                f.small,
                MUTED,
                &format!(
                    "{} × {}    ·    {}",
                    row.size.w,
                    row.size.h,
                    &row.id.to_string()[..8]
                ),
                DT_LEFT,
            );
            let state = if !row.live {
                tr("Recording", "录制轨迹")
            } else if row.busy {
                tr("In use", "使用中")
            } else {
                tr("Available", "可接入")
            };
            g.text(
                RECT {
                    left: r.right - s.px(119),
                    right: r.right - s.px(18),
                    ..r
                },
                f.small,
                if row.busy { MUTED } else { TEAL },
                state,
                DT_RIGHT,
            );
            g.fill(
                RECT {
                    top: r.bottom - 1,
                    ..r
                },
                LINE,
            );
            return;
        }
        let tab = matches!(id, TLS | SSH);
        let active = tab && ((id == SSH) == self.ssh.get());
        let disabled = d.itemState & ODS_DISABLED != 0;
        let accent = matches!(id, REFRESH | ATTACH | CREATE);
        let (fill, edge, ink) = if disabled {
            (0xe8edf2, 0xe2e8f0, 0x7a899b)
        } else if selected {
            (0x074946, 0x074946, WHITE)
        } else if active {
            (ACTIVE, TEAL, TEAL)
        } else if accent {
            (TEAL, TEAL, WHITE)
        } else if id == TERMINATE {
            (WHITE, LINE, RED)
        } else {
            (WHITE, LINE, INK)
        };
        g.fill(
            r,
            if id <= REFRESH || matches!(id, BROWSE | RECENT | PACE | RATE) {
                PANEL
            } else {
                WHITE
            },
        );
        g.block(r, fill, edge);
        let depth = self.forced.unwrap_or_else(|| self.depth.get());
        let mode = if self.forced.is_some() {
            format!("{} · {depth}", tr("External", "外部设置"))
        } else if depth == 1 {
            tr("Single frame", "画面 · 单帧").to_owned()
        } else if zh() {
            format!("流水 · {depth} 帧")
        } else {
            format!("Pipeline · {depth}")
        };
        let file_label;
        let label = match id {
            RATE => {
                file_label = Self::file_label(self.file_mbps.get());
                &file_label
            }
            RECENT => tr("Recent", "最近连接"),
            PACE => &mode,
            TLS => tr("Direct TLS", "原生直连"),
            SSH => "SSH",
            BROWSE => "…",
            REFRESH => {
                if self.linked.get() {
                    tr("Refresh sessions", "刷新会话")
                } else {
                    tr("Load sessions", "加载会话")
                }
            }
            ATTACH => tr("Connect", "连接"),
            TERMINATE => tr("End session", "注销会话"),
            CREATE => tr("Create & open", "新建并连接"),
            _ => "",
        };
        if matches!(id, RECENT | PACE | RATE) {
            g.text(
                RECT {
                    right: r.right - s.px(14),
                    ..r
                },
                f.small,
                ink,
                label,
                DT_CENTER,
            );
            let right = r.right - s.px(17);
            let top = (r.top + r.bottom) / 2 - s.px(2);
            for i in 0..4 {
                let half = s.px(4 - i);
                g.fill(
                    RECT {
                        left: right - half,
                        right: right + half,
                        top: top + s.px(i),
                        bottom: top + s.px(i + 1),
                    },
                    ink,
                );
            }
        } else {
            g.text(r, f.strong, ink, label, DT_CENTER);
        }
        if d.itemState & ODS_FOCUS != 0 {
            let p = s.px(4);
            // SAFETY: focus rectangle is contained in the owner-draw item.
            unsafe {
                DrawFocusRect(
                    d.hDC,
                    &RECT {
                        left: r.left + p,
                        top: r.top + p,
                        right: r.right - p,
                        bottom: r.bottom - p,
                    },
                );
            }
        }
    }
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: the owner retains the Launcher through WM_NCDESTROY. Window
    // state is only accessed on the owner thread. The worker owns a mailbox.
    unsafe {
        if msg == WM_NCCREATE {
            let cs = &*(lp as *const CREATESTRUCTW);
            SetWindowLongPtrW(h, GWLP_USERDATA, cs.lpCreateParams as isize);
        }
        let ptr = GetWindowLongPtrW(h, GWLP_USERDATA) as *const Launcher;
        if ptr.is_null() {
            return DefWindowProcW(h, msg, wp, lp);
        }
        let ui = &*ptr;
        if ui.labels.handle(msg, lp) {
            return 1;
        }
        match msg {
            WM_COMMAND => {
                let id = (wp & 0xffff) as i32;
                let event = (wp >> 16) as u32;
                if ui.switching.get() {
                    return 0;
                }
                if matches!(id, HOST | CONFIG | JUMP) && event == EN_CHANGE {
                    let draft = ui.settings(h);
                    let known = ui
                        .history
                        .borrow()
                        .entries()
                        .iter()
                        .find(|e| e.matches(&draft))
                        .map(|e| (e.window, e.file_mbps));
                    let (depth, rate) = known.unwrap_or((1, None));
                    ui.depth.set(depth);
                    ui.file_mbps.set(rate);
                    repaint(item(h, PACE));
                    repaint(item(h, RATE));
                    if ui.linked.get() {
                        ui.clear(h);
                    }
                } else if (id == NAME && event == EN_CHANGE)
                    || (id == LIST && event == LBN_SELCHANGE)
                {
                    ui.update(h);
                } else if event == BN_CLICKED || (id == LIST && event == LBN_DBLCLK) {
                    let target = if id == LIST { ATTACH } else { id };
                    if let Err(e) = ui.start(h, target) {
                        show_error(&format!("{e:#}"));
                    }
                }
                0
            }
            FINISHED => {
                ui.complete(h);
                0
            }
            WM_DRAWITEM => {
                if lp != 0 {
                    ui.draw_control(&*(lp as *const DRAWITEMSTRUCT));
                }
                1
            }
            WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
                let dc = wp as HDC;
                SetTextColor(dc, color(INK));
                SetBkColor(dc, color(WHITE));
                ui.field.0 as LRESULT
            }
            WM_PAINT => {
                let mut ps = std::mem::zeroed();
                let dc = BeginPaint(h, &mut ps);
                if !dc.is_null() {
                    ui.draw(dc);
                }
                EndPaint(h, &ps);
                0
            }
            WM_ERASEBKGND => 1,
            WM_CLOSE => {
                DestroyWindow(h);
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(h, GWLP_USERDATA, 0);
                DefWindowProcW(h, msg, wp, lp)
            }
            _ => DefWindowProcW(h, msg, wp, lp),
        }
    }
}

pub fn run() -> Result<()> {
    let class = wide("XBridge.Launcher");
    register(&class, Some(wndproc))?;
    // SAFETY: the API returns an integer DPI for the process.
    let s = Scale(unsafe { GetDpiForSystem() as i32 }.max(96));
    let dir = default_dir();
    let history = load(&dir);
    let drafts = history.drafts(&dir);
    let ssh = history.entries().first().is_some_and(|p| p.ssh);
    let inline = std::env::var("XBRIDGE_INPUT").as_deref() == Ok("inline");
    let forced = std::env::var("XBRIDGE_WINDOW")
        .ok()
        .map(|s| s.parse::<u8>())
        .transpose()?
        .or(inline.then_some(1));
    if let Some(n) = forced {
        ensure!(
            (1..=8).contains(&n) && (!inline || n == 1),
            "invalid update window or incompatible input mode"
        );
    }
    let ui = Box::new(Launcher {
        labels: menu::Labels::new(),
        s,
        fonts: Fonts::new(s),
        field: Brush::new(WHITE),
        ssh: Cell::new(ssh),
        switching: Cell::new(true),
        pending: Cell::new(false),
        linked: Cell::new(false),
        history: RefCell::new(history),
        drafts: RefCell::new(drafts),
        depth: Cell::new(1),
        file_mbps: Cell::new(None),
        forced,
        sessions: RefCell::new(Vec::new()),
        result: Arc::new(Mutex::new(None)),
        status: RefCell::new(String::new()),
    });
    // SAFETY: all pointers are valid through creation, and the Box remains
    // stationary until the last message for this window is delivered.
    unsafe {
        let mut r = s.rect(0, 0, W, H);
        AdjustWindowRectExForDpi(&mut r, STYLE, 0, 0, s.0 as u32);
        let (width, height) = (r.right - r.left, r.bottom - r.top);
        let x = ((GetSystemMetrics(SM_CXSCREEN) - width) / 2).max(0);
        let y = ((GetSystemMetrics(SM_CYSCREEN) - height) / 2).max(0);
        let h = CreateWindowExW(
            0,
            class.as_ptr(),
            wide("X-Bridge").as_ptr(),
            STYLE,
            x,
            y,
            width,
            height,
            null_mut(),
            null_mut(),
            instance(),
            (&*ui as *const Launcher).cast(),
        );
        ensure!(!h.is_null(), "launcher creation failed");
        if let Err(e) = ui.init(h) {
            DestroyWindow(h);
            return Err(e);
        }
        ShowWindow(h, SW_SHOWNORMAL);
        SetFocus(item(h, HOST));
        UpdateWindow(h);
        let mut msg: MSG = std::mem::zeroed();
        loop {
            match GetMessageW(&mut msg, null_mut(), 0, 0) {
                -1 => {
                    DestroyWindow(h);
                    return Err(std::io::Error::last_os_error().into());
                }
                0 => break,
                _ => {}
            }
            if msg.message == WM_KEYDOWN && msg.wParam == VK_RETURN as usize {
                let id = GetDlgCtrlID(GetFocus());
                let target = match id {
                    LIST => ATTACH,
                    NAME => CREATE,
                    HOST | CONFIG | JUMP => REFRESH,
                    _ => id,
                };
                if let Err(e) = ui.start(h, target) {
                    show_error(&format!("{e:#}"));
                }
                continue;
            }
            if IsDialogMessageW(h, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    Ok(())
}
