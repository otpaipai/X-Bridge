//! Small native launcher. Session IDs and ownership always come from the
//! authenticated service. Persist connection preferences, never bearer data.
use super::*;
use anyhow::Context;
use std::{
    cell::{Cell, RefCell},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    thread,
};
use windows_sys::Win32::{
    Globalization::GetUserDefaultUILanguage,
    UI::{
        Controls::{
            DRAWITEMSTRUCT, EM_LIMITTEXT, EM_SETSEL, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED,
            WM_MOUSELEAVE,
        },
        Input::KeyboardAndMouse::{
            EnableWindow, GetFocus, GetKeyState, SetFocus, TME_LEAVE, TRACKMOUSEEVENT,
            TrackMouseEvent, VK_CONTROL, VK_MENU, VK_RETURN,
        },
    },
};
use xb_client::{
    connection::{self, Connection, MfaChallenge, MfaPrompter, NativeMode},
    pairing::Pairing,
    profiles::{DEFAULT_WINDOW, History, MAX_BYTES, Profile, session_label, suggested_name},
    site::{self, Login, certs_ready},
};
use xb_protocol::{
    Size,
    control::{ClusterInfo, Control, DesktopProfile, LaunchCatalog, desktop_size},
};
use xb_transport::{UntrustedServerCert, portable::UntrustedSshHostKey};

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
const ADVANCED: i32 = 114;
const PRESET: i32 = 115;
const NEW_SIZE: i32 = 116;
const USER: i32 = 117;
const PASSWORD: i32 = 118;
const REMEMBER: i32 = 119;
const SWITCH: i32 = 120;
const PAIR: i32 = 121;
const NEW_PROFILE: i32 = 122;
const NATIVE: i32 = 123;
const TRANSPORT: usize = 400;
const MODES: [NativeMode; 3] = [NativeMode::Auto, NativeMode::Tcp, NativeMode::Quic];
const FINISHED: u32 = WM_APP + 20;
const MFA_REQUEST: u32 = WM_APP + 22;
const STYLE: u32 = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;

const NAVY: u32 = 0x122337;
const NAVY_EDGE: u32 = 0x194952;
const INK: u32 = 0x16273d;
const MUTED: u32 = 0x50637b;
const LINE: u32 = 0xd9e2eb;
const FIELD_EDGE: u32 = 0xbfcddc;
const PANEL: u32 = 0xf3f6fa;
const SUBTLE_CARD: u32 = 0xf9fbfd;
const WHITE: u32 = 0xffffff;
const TEAL: u32 = 0x006f69;
const TEAL_HOVER: u32 = 0x00847d;
const TEAL_DARK: u32 = 0x074946;
const FOCUS_HALO: u32 = 0xb9e3dd;
const ACTIVE: u32 = 0xe1f3f0;
const ACTIVE_HOVER: u32 = 0xd2ece7;
const HOVER_BG: u32 = 0xeef4fa;
const HOVER_EDGE: u32 = 0x9cb3c9;
const AQUA: u32 = 0x57ddc7;
const RED: u32 = 0xb23e39;
const RED_HOVER_BG: u32 = 0xfdf1f0;
const RED_HOVER_EDGE: u32 = 0xd9908c;
const AMBER: u32 = 0x9c5700;

pub(super) fn zh() -> bool {
    // SAFETY: no parameters or memory access across the API.
    xb_client::i18n::init(
        unsafe { GetUserDefaultUILanguage() & 0x3ff == 4 },
        chinese_face().is_some(),
    )
}
pub(super) fn tr<'a>(en: &'a str, cn: &'a str) -> &'a str {
    xb_client::i18n::pick(zh(), en, cn)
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
fn devices() -> Option<PathBuf> {
    Some(profile()?.parent()?.join("devices"))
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
// Viewer preferences also apply to direct CLI launches. Keep them separate
// from the launcher's in-memory history so concurrent saves cannot undo them.
pub(super) fn predictive_move() -> bool {
    use std::io::Read;
    profile()
        .and_then(|p| fs::File::open(p.with_file_name("viewer.json")).ok())
        .and_then(|file| serde_json::from_reader::<_, serde_json::Value>(file.take(4096)).ok())
        .and_then(|v| v.get("predictive_move")?.as_bool())
        .unwrap_or(true)
}

pub(super) fn save_predictive_move(enabled: bool) -> Result<()> {
    let path = profile()
        .context("LOCALAPPDATA")?
        .with_file_name("viewer.json");
    let prefs = serde_json::json!({ "predictive_move": enabled });
    save_config(path, &serde_json::to_vec(&prefs)?)
}

fn save(history: &History) -> Result<()> {
    save_config(profile().context("LOCALAPPDATA")?, &history.encode()?)
}

fn save_config(path: PathBuf, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    fs::create_dir_all(path.parent().unwrap())?;
    let stage = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut file = fs::File::create_new(&stage)?;
    let publish = (|| {
        file.write_all(bytes)?;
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
    AfterClose(Vec<Id>),
    Pair,
    Create {
        name: String,
        size: Option<Size>,
        profile: Option<String>,
        node: Option<String>,
    },
    Open(ClusterInfo),
    Terminate(ClusterInfo),
}

struct Job {
    connection: Connection,
    peer: Option<Connection>,
    site: Profile,
    mode: Login,
    action: Action,
    depth: u8,
    fresh: bool,
}

struct Reply {
    quic: bool,
    sessions: Vec<ClusterInfo>,
    catalog: LaunchCatalog,
    canvas: Option<xb_protocol::control::CanvasLimits>,
    paired: Option<Profile>,
}

// The control request is finished when a viewer opens. Its thread keeps
// pumping its own window until close, independent of subsequent requests.
enum Event {
    Finished(Box<(Job, Result<Reply>)>),
    Opened(ClusterInfo),
    Closed {
        generation: u64,
        primary: Option<Id>,
        error: Option<anyhow::Error>,
    },
}
type Mailbox = Arc<Mutex<std::collections::VecDeque<Event>>>;
type MfaSlot = Arc<Mutex<Option<(MfaChallenge, std::sync::mpsc::SyncSender<Option<String>>)>>>;

impl Job {
    fn view(&self, ready: impl FnOnce(ClusterInfo)) -> Result<()> {
        match &self.action {
            Action::Open(row) => viewer::open(
                self.connection.clone(),
                viewer::Target::Session(row, &self.site.user, self.peer.as_ref()),
                None,
                Some(self.depth),
                self.site.paint_full,
                |info| {
                    ready(ClusterInfo {
                        info,
                        ..row.clone()
                    })
                },
            ),
            Action::Create {
                name,
                size,
                profile,
                node,
            } => {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                let (create_conn, id) = rt.block_on(async {
                    if let Some(target_node) = node {
                        if let Some(mut direct) = self.peer.clone() {
                            direct.endpoint.file_mbps = self.connection.endpoint.file_mbps;
                            let try_direct = async {
                                let mut wire = direct.login(None).await?;
                                if let Some(identity) = connection::whoami(&mut wire).await? {
                                    ensure!(
                                        identity.authenticated
                                            && (self.site.user.is_empty()
                                                || identity.user == self.site.user),
                                        "different node account"
                                    );
                                }
                                Ok::<_, anyhow::Error>(wire)
                            };
                            if let Ok(Ok(mut wire)) =
                                tokio::time::timeout(std::time::Duration::from_secs(4), try_direct)
                                    .await
                            {
                                let s = connection::create_desktop(
                                    &mut wire,
                                    name.clone(),
                                    *size,
                                    profile.clone(),
                                )
                                .await?;
                                wire.finish().await?;
                                return Ok::<_, anyhow::Error>((direct, s.id));
                            }
                        }
                        let mut routed = self.connection.clone();
                        routed.route(target_node.clone(), None);
                        let mut wire = routed.login(None).await?;
                        let s = connection::create_desktop(
                            &mut wire,
                            name.clone(),
                            *size,
                            profile.clone(),
                        )
                        .await?;
                        wire.finish().await?;
                        Ok::<_, anyhow::Error>((routed, s.id))
                    } else {
                        let mut create_conn = self.connection.clone();
                        let mut wire = create_conn.login(None).await?;
                        let s = connection::create_desktop(
                            &mut wire,
                            name.clone(),
                            *size,
                            profile.clone(),
                        )
                        .await?;
                        wire.finish().await?;
                        Ok::<_, anyhow::Error>((create_conn, s.id))
                    }
                })?;
                drop(rt);
                viewer::open(
                    create_conn,
                    viewer::Target::Direct(id, None),
                    None,
                    Some(self.depth),
                    self.site.paint_full,
                    |info| {
                        ready(ClusterInfo {
                            info,
                            node: node.clone().unwrap_or_default(),
                            owner: self.site.user.clone(),
                            endpoint: String::new(),
                            viewers: 0,
                        })
                    },
                )
            }
            _ => unreachable!("expected a viewer action"),
        }
    }

    fn work(&mut self) -> Result<Reply> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        match &self.action {
            Action::Terminate(row) => {
                ensure!(
                    row.owner.is_empty() || row.owner == self.site.user,
                    "cannot end another user's desktop"
                );
                rt.block_on(async {
                    let (_, mut wire) = self
                        .connection
                        .for_session(row, &self.site.user, self.peer.as_ref())
                        .await?;
                    let first = wire
                        .request(Control::Terminate(row.info.id, row.info.epoch))
                        .await;
                    match first {
                        Ok(Control::Terminated(id)) if id == row.info.id => {}
                        Err(e) if row.info.busy && xb_client::reconnect::is_stale_epoch(&e) => {
                            if let Control::Details(fresh) =
                                wire.request(Control::Get(row.info.id)).await?
                            {
                                ensure!(
                                    wire.request(Control::Terminate(row.info.id, fresh.epoch))
                                        .await?
                                        == Control::Terminated(row.info.id)
                                );
                            } else {
                                return Err(e);
                            }
                        }
                        Ok(_) => anyhow::bail!("unexpected terminate response"),
                        Err(e) => return Err(e),
                    }
                    wire.finish().await
                })?;
            }
            Action::List | Action::AfterClose(_) | Action::Pair => {}
            Action::Open(_) | Action::Create { .. } => {
                unreachable!("viewer has its own event loop")
            }
        }
        rt.block_on(async {
            let device = if self.fresh && self.mode == Login::Password && self.site.remember_device
            {
                Some(Pairing::new(
                    "X-Bridge Windows",
                    &devices().context("LOCALAPPDATA")?,
                    true,
                )?)
            } else {
                None
            };
            let mut wire = self.connection.login(device.as_ref()).await?;
            self.fresh = false;
            self.site
                .ssh_host_fp
                .clone_from(&self.connection.ssh_host_fp);
            if let Some(fp) = &self.connection.endpoint.server_fingerprint {
                self.site.server_fp = Some(fp.clone());
            }
            if let Some(device) = device {
                self.site.device_id = Some(device.id().into());
            }
            let mut admin = false;
            if let Some(identity) = connection::whoami(&mut wire).await? {
                ensure!(
                    identity.authenticated,
                    "{}",
                    tr("Please sign in again.", "请重新登录。")
                );
                if self.mode == Login::Device && !self.site.user.is_empty() {
                    ensure!(self.site.user == identity.user, "device account changed");
                }
                self.site.user = identity.user;
                admin = identity.is_admin;
            }
            let (sessions, catalog, paired) = if matches!(self.action, Action::Pair) {
                let device = Pairing::new(
                    "X-Bridge Windows",
                    &devices().context("LOCALAPPDATA")?,
                    true,
                )?;
                let boot = device.pair(&mut wire).await?;
                let profile = site::paired_profile(
                    &self.site,
                    boot.tls_port,
                    boot.fingerprint,
                    device.id(),
                    &default_dir(),
                )?;
                (
                    vec![],
                    LaunchCatalog {
                        profiles: vec![],
                        nodes: vec![],
                    },
                    Some(profile),
                )
            } else {
                let mut sessions = connection::cluster(&mut wire, admin).await?;
                // Closing a large viewer can leave frames in flight. A list that
                // races the primary lease drop would offer read-only on resume.
                // Recheck only our own just-closed primary, never override busy.
                if let Action::AfterClose(ids) = &self.action {
                    for ms in [60, 120, 240, 480] {
                        if !sessions
                            .iter()
                            .any(|r| r.info.busy && ids.contains(&r.info.id))
                        {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                        sessions = connection::cluster(&mut wire, admin).await?;
                    }
                }
                let catalog = connection::catalog(&mut wire)
                    .await
                    .unwrap_or(LaunchCatalog {
                        profiles: vec![],
                        nodes: vec![],
                    });
                (sessions, catalog, None)
            };
            let canvas = if paired.is_none() {
                connection::canvas_limits(&mut wire).await?
            } else {
                None
            };
            let quic = wire.is_quic();
            wire.finish().await?;
            Ok(Reply {
                quic,
                canvas,
                sessions,
                catalog,
                paired,
            })
        })
    }

    /// Prompt only on a first contact. Pinned key changes are errors, never
    /// a second chance to enter a password against a different server.
    fn confirm_trust(&mut self, h: HWND, error: &anyhow::Error) -> Option<bool> {
        if !self.fresh {
            return None;
        }
        let (kind, host, fp) = if let Some(e) = error.downcast_ref::<UntrustedServerCert>() {
            if e.mismatch_expected.is_some()
                || self.connection.endpoint.server_fingerprint.is_some()
            {
                return None;
            }
            ("TLS", e.endpoint.clone(), e.fingerprint.clone())
        } else {
            let e = error.downcast_ref::<UntrustedSshHostKey>()?;
            if e.mismatch_expected.is_some() || self.connection.ssh_host_fp.is_some() {
                return None;
            }
            (
                "SSH",
                connection::address(&e.host, e.port),
                e.fingerprint.clone(),
            )
        };
        let body = format!(
            "{kind}  {host}\r\n\r\n{fp}\r\n\r\n{}",
            tr(
                "Verify the fingerprint with the administrator before trusting this host.",
                "请与管理员核对完整指纹。确认一致后再信任此服务器。"
            )
        );
        if !dialog::confirm(
            h,
            tr("Trust this server?", "信任此服务器？"),
            &body,
            "信任并连接",
        ) {
            return Some(false);
        }
        if self.site.ssh {
            self.connection.ssh_host_fp = Some(fp);
        } else {
            self.connection.endpoint.server_fingerprint = Some(fp);
        }
        Some(true)
    }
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
    small_strong: HFONT,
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
            small: font(13, 400),
            small_strong: font(13, 600),
        }
    }
}
impl Drop for Fonts {
    fn drop(&mut self) {
        for f in [
            self.brand,
            self.title,
            self.normal,
            self.strong,
            self.small,
            self.small_strong,
        ] {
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
                self.s.px(8),
                self.s.px(8),
            );
            SelectObject(self.dc, old_brush);
            SelectObject(self.dc, old_pen);
            DeleteObject(pen);
        }
    }
    fn input_card(&self, r: RECT, focused: bool) {
        if focused {
            let outer = RECT {
                left: r.left - 1,
                top: r.top - 1,
                right: r.right + 1,
                bottom: r.bottom + 1,
            };
            self.block(outer, FOCUS_HALO, FOCUS_HALO);
            self.block(r, WHITE, TEAL);
        } else {
            self.block(r, WHITE, FIELD_EDGE);
        }
    }
    fn dot(&self, cx: i32, cy: i32, radius: i32, c: u32) {
        let brush = Brush::new(c);
        // SAFETY: local pen/brush handles are restored and deleted immediately.
        unsafe {
            let pen = CreatePen(PS_SOLID, 1, color(c));
            let old_pen = SelectObject(self.dc, pen);
            let old_brush = SelectObject(self.dc, brush.0);
            let (x, y, rad) = (self.s.px(cx), self.s.px(cy), self.s.px(radius));
            Ellipse(self.dc, x - rad, y - rad, x + rad, y + rad);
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
    native_dir: String,
    ssh: Cell<bool>,
    advanced_open: Cell<bool>,
    hover: Cell<i32>,
    focused_edit: Cell<i32>,
    tracking_leave: Cell<bool>,
    switching: Cell<bool>,
    pending: Cell<bool>,
    linked: Cell<bool>,
    history: RefCell<History>,
    drafts: RefCell<[Profile; 2]>,
    depth: Cell<u8>,
    file_mbps: Cell<Option<u16>>,
    paint_full: Cell<bool>,
    new_size: Cell<Option<Size>>,
    suggested: RefCell<String>,
    catalog: RefCell<LaunchCatalog>,
    canvas: Cell<Option<xb_protocol::control::CanvasLimits>>,
    new_profile: RefCell<String>,
    new_node: RefCell<Option<String>>,
    forced: Option<u8>,
    sessions: RefCell<Vec<ClusterInfo>>,
    active: RefCell<Option<Connection>>,
    remember: Cell<bool>,
    force_password: Cell<bool>,
    list_proc: Cell<WNDPROC>,
    active_viewers: Cell<usize>,
    generation: Cell<u64>,
    refresh_after: RefCell<Option<Vec<Id>>>,
    launcher_closed: Cell<bool>,
    mailbox: Mailbox,
    mfa: MfaSlot,
    mfa_serial: Arc<Mutex<()>>,
    status: RefCell<String>,
}

fn item(h: HWND, id: i32) -> HWND {
    // SAFETY: h is the parent of this launcher control.
    unsafe { GetDlgItem(h, id) }
}
fn text_of(h: HWND, id: i32) -> String {
    raw_text(h, id).trim().to_string()
}
fn raw_text(h: HWND, id: i32) -> String {
    let mut v = [0; 2049];
    // SAFETY: writable buffer size matches the maximum number of UTF-16 units.
    let len = unsafe { GetWindowTextW(item(h, id), v.as_mut_ptr(), v.len() as i32) };
    String::from_utf16_lossy(&v[..len as usize])
}
fn set(h: HWND, id: i32, s: &str) {
    // SAFETY: the edit copies the temporary text synchronously.
    unsafe {
        SetWindowTextW(item(h, id), wide(s).as_ptr());
    }
}
fn repaint(h: HWND) {
    if !h.is_null() {
        // SAFETY: no borrowed data is posted.
        unsafe {
            InvalidateRect(h, null(), 0);
        }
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
        let edit = |id, x, y, w, height| -> Result<()> {
            let style = ES_AUTOHSCROLL | if id == PASSWORD { ES_PASSWORD } else { 0 };
            let box_ = add(id, "EDIT", style as u32, x, y, w, height)?;
            // SAFETY: edit messages have numeric parameters only.
            unsafe {
                SendMessageW(box_, EM_LIMITTEXT, if id == NAME { 64 } else { 1024 }, 0);
            }
            Ok(())
        };
        edit(HOST, 41, 234, 276, 24)?;
        edit(USER, 110, 280, 207, 22)?;
        edit(PASSWORD, 110, 322, 207, 22)?;
        button(REMEMBER, 30, 359, 298, 34)?;
        button(SWITCH, 30, 350, 298, 36)?;
        button(PAIR, 30, 443, 298, 36)?;
        button(NATIVE, 30, 443, 298, 36)?;
        button(ADVANCED, 30, 400, 298, 36)?;
        edit(CONFIG, 41, 333, 226, 22)?;
        button(BROWSE, 286, 325, 42, 38)?;
        edit(JUMP, 41, 395, 276, 22)?;
        button(PRESET, 30, 438, 298, 36)?;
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
        // SAFETY: constant item height expressed in device pixels, plus subclass
        // hook for per-card Terminate pill clicks while delegating all other listbox messages.
        unsafe {
            SendMessageW(list, LB_SETITEMHEIGHT, 0, s.px(64) as isize);
            let prev = SetWindowLongPtrW(
                list,
                GWLP_WNDPROC,
                list_subclass_proc as *const () as usize as isize,
            );
            if prev != 0 {
                self.list_proc.set(Some(std::mem::transmute::<
                    isize,
                    unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
                >(prev)));
            }
        }
        button(TERMINATE, 390, 422, 142, 42)?;
        button(ATTACH, 744, 422, 170, 42)?;
        edit(NAME, 410, 535, 166, 24)?;
        button(NEW_PROFILE, 594, 489, 310, 30)?;
        button(NEW_SIZE, 594, 526, 142, 42)?;
        button(CREATE, 744, 525, 160, 44)?;
        self.switch(h, self.ssh.get());
        set(h, NAME, &self.suggested.borrow());
        self.layout_advanced(h);
        self.update(h);
        Ok(())
    }

    fn layout_advanced(&self, h: HWND) {
        let open = self.advanced_open.get();
        let ssh = self.ssh.get();
        let login = self.mode(h);
        let form = !self.linked.get() && matches!(login, Login::Password | Login::Ssh);
        let adv_rect = if open {
            self.s.rect(30, 274, 298, 28)
        } else {
            self.s.rect(30, 400, 298, 36)
        };
        // SAFETY: all child HWNDs belong to this window on the UI thread.
        unsafe {
            SetWindowPos(
                item(h, ADVANCED),
                null_mut(),
                adv_rect.left,
                adv_rect.top,
                adv_rect.right - adv_rect.left,
                adv_rect.bottom - adv_rect.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            for (id, visible) in [
                (USER, form),
                (PASSWORD, form),
                (REMEMBER, form && !ssh),
                (SWITCH, !form),
                (PAIR, ssh),
            ] {
                ShowWindow(
                    item(h, id),
                    if !open && visible { SW_SHOW } else { SW_HIDE },
                );
            }
            let native = self.s.rect(30, if open { 395 } else { 443 }, 298, 36);
            SetWindowPos(
                item(h, NATIVE),
                null_mut(),
                native.left,
                native.top,
                native.right - native.left,
                native.bottom - native.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            ShowWindow(item(h, NATIVE), if ssh { SW_HIDE } else { SW_SHOW });
            let show_adv = if open { SW_SHOW } else { SW_HIDE };
            ShowWindow(item(h, CONFIG), show_adv);
            ShowWindow(item(h, BROWSE), show_adv);
            ShowWindow(item(h, PRESET), show_adv);
            ShowWindow(item(h, JUMP), if open && ssh { SW_SHOW } else { SW_HIDE });
        }
    }

    fn settings(&self, h: HWND) -> Profile {
        let ssh = self.ssh.get();
        let mut site = Profile {
            host: text_of(h, HOST),
            config: text_of(h, CONFIG),
            jump: if ssh { text_of(h, JUMP) } else { String::new() },
            window: self.depth.get(),
            file_mbps: self.file_mbps.get(),
            paint_full: self.paint_full.get(),
            desktop_profile: self.new_profile.borrow().clone(),
            desktop_size: self.new_size.get(),
            user: text_of(h, USER),
            remember_device: self.remember.get(),
            last: self.selected(h).map(|s| s.info.id),
            ..Profile::blank(ssh, &self.native_dir)
        };
        let history = self.history.borrow();
        let same = |e: &&Profile| e.matches(&site) && e.user == site.user;
        if let Some(entry) = history.entries().iter().find(same) {
            site.last = site.last.or(entry.last);
            site.device_id.clone_from(&entry.device_id);
        }
        // Trust follows a server address across users, never a tab or a
        // partially edited address. Only carry the relevant transport's pin.
        for entry in history.entries().iter().filter(|e| e.same_host(&site)) {
            if ssh && entry.ssh_host_fp.is_some() {
                site.ssh_host_fp.clone_from(&entry.ssh_host_fp);
                break;
            }
            if !ssh && entry.server_fp.is_some() {
                site.server_fp.clone_from(&entry.server_fp);
                break;
            }
        }
        site
    }

    fn mode(&self, h: HWND) -> Login {
        site::login_kind(
            &self.settings(h),
            devices().as_deref(),
            self.force_password.get(),
        )
    }

    fn fill_user(&self, h: HWND, known: Option<&Profile>) {
        let switching = self.switching.replace(true);
        set(h, PASSWORD, "");
        set(h, USER, known.map_or("", |entry| entry.user.as_str()));
        self.remember.set(known.is_none_or(|p| p.remember_device));
        self.force_password.set(false);
        self.switching.set(switching);
    }

    fn switch(&self, h: HWND, ssh: bool) {
        self.switching.set(true);
        self.ssh.set(ssh);
        let site = self.drafts.borrow()[usize::from(ssh)].clone();
        self.depth.set(site.window);
        self.file_mbps.set(site.file_mbps);
        self.paint_full.set(site.paint_full);
        self.new_profile.replace(site.desktop_profile.clone());
        self.new_size.set(site.desktop_size);
        self.new_node.replace(None);
        self.fill_user(h, Some(&site));
        set(h, HOST, &site.host);
        set(h, CONFIG, &site.config);
        set(h, JUMP, &site.jump);
        self.layout_advanced(h);
        // SAFETY: owner thread updates its own controls.
        unsafe {
            SetFocus(item(h, HOST));
        }
        self.switching.set(false);
        self.clear(h);
    }

    fn selected(&self, h: HWND) -> Option<ClusterInfo> {
        // SAFETY: LB_GETCURSEL returns -1 on no selection.
        let index = unsafe { SendMessageW(item(h, LIST), LB_GETCURSEL, 0, 0) };
        self.sessions.borrow().get(index as usize).cloned()
    }

    fn clear(&self, h: HWND) {
        // A viewer from a previous sign-in must not replace this account's list.
        self.generation.set(self.generation.get().wrapping_add(1));
        self.refresh_after.take();
        self.linked.set(false);
        self.active.take();
        self.sessions.borrow_mut().clear();
        self.canvas.set(None);
        self.catalog.replace(LaunchCatalog {
            profiles: Vec::new(),
            nodes: Vec::new(),
        });
        self.new_node.replace(None);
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
        let can_terminate = ready
            && selected
                .as_ref()
                .is_some_and(|s| s.owner.is_empty() || s.owner == text_of(h, USER));
        self.layout_advanced(h);
        let linked = ready && self.linked.get();
        // SAFETY: all HWNDs below are direct children.
        unsafe {
            for id in [
                TLS, SSH, HOST, CONFIG, JUMP, REFRESH, BROWSE, ADVANCED, USER, PASSWORD, REMEMBER,
                SWITCH, PAIR, NATIVE,
            ] {
                EnableWindow(item(h, id), i32::from(ready));
            }
            for (id, state) in [
                (RECENT, ready && !self.history.borrow().entries().is_empty()),
                (PRESET, ready),
                (LIST, linked),
                (ATTACH, linked && selected.is_some_and(|s| s.info.live)),
                (TERMINATE, linked && can_terminate),
                (NAME, linked),
                (NEW_PROFILE, linked),
                (NEW_SIZE, linked),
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
            TLS,
            SSH,
            REFRESH,
            LIST,
            ATTACH,
            TERMINATE,
            CREATE,
            RECENT,
            ADVANCED,
            NATIVE,
            PRESET,
            BROWSE,
            NEW_PROFILE,
            NEW_SIZE,
            REMEMBER,
            SWITCH,
            PAIR,
        ] {
            repaint(item(h, id));
        }
        repaint(h);
    }
}

impl Launcher {
    fn preset_summary(&self) -> String {
        let depth = self.forced.unwrap_or_else(|| self.depth.get());
        let rate = self.file_mbps.get();
        let full = self.paint_full.get();
        let inherited_unlimited = matches!(xb_client::files::inherited_rate(), Ok(None | Some(0)));
        if self.forced.is_none() {
            match (depth, rate, full) {
                (DEFAULT_WINDOW, None, false) if inherited_unlimited => {
                    return tr("Preset · Balanced (recommended)", "性能 · 自动均衡（推荐）").into();
                }
                (4, Some(6), false) => {
                    return tr("Preset · WAN / constrained", "性能 · 弱网 / 跨城办公").into();
                }
                (8, Some(0), false) => {
                    return tr("Preset · Fast LAN (8 frames)", "性能 · 局域网高刷（8 帧）").into();
                }
                (8, None, false) if inherited_unlimited => {
                    return tr("Preset · Fast LAN (8 frames)", "性能 · 局域网高刷（8 帧）").into();
                }
                (1, None, true) if inherited_unlimited => {
                    return tr("Preset · Compatibility", "性能 · 保守兼容（单帧）").into();
                }
                _ => {}
            }
        }
        let frames = if depth == 1 {
            tr("1 frame", "单帧").to_owned()
        } else if zh() {
            format!("{depth} 帧")
        } else {
            format!("{depth} frames")
        };
        let files = Self::file_label(rate);
        let paint = if full {
            tr("full paint", "整屏")
        } else {
            tr("dirty paint", "局部")
        };
        format!("{} · {frames} · {files} · {paint}", tr("Custom", "自定义"))
    }

    fn route_summary(&self, h: HWND) -> (u32, String) {
        let config = text_of(h, CONFIG);
        if self.mode(h) == Login::Device {
            return (
                TEAL,
                tr("This device is paired", "已绑定本机设备证书").into(),
            );
        }
        if self.linked.get() && self.mode(h) == Login::Password {
            return (
                TEAL,
                tr("Temporary sign-in", "临时登录 · 未保存密码或证书").into(),
            );
        }
        if self.ssh.get() {
            let jump = text_of(h, JUMP);
            let mut parts = Vec::new();
            if !jump.is_empty() {
                parts.push(format!("{} {jump}", tr("Via jump", "经跳板")));
            }
            if !config.is_empty() {
                let name = Path::new(&config)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&config);
                parts.push(format!("{} {name}", tr("Config", "配置")));
            }
            if parts.is_empty() {
                (TEAL, tr("SSH connected", "SSH 已连接").into())
            } else {
                (TEAL, parts.join("  ·  "))
            }
        } else if certs_ready(&config) {
            if config.eq_ignore_ascii_case(&self.native_dir) {
                (
                    TEAL,
                    tr(
                        "Default certificates ready (.xbridge)",
                        "默认证书已就绪 (.xbridge)",
                    )
                    .into(),
                )
            } else {
                let name = Path::new(&config)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&config);
                (
                    TEAL,
                    format!("{} · {name}", tr("Certificates ready", "证书已就绪")),
                )
            }
        } else {
            (
                AMBER,
                tr(
                    "Certificates not found · open Advanced settings",
                    "未检测到证书 · 请点下方高级设置指定目录",
                )
                .into(),
            )
        }
    }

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
            if !site.user.is_empty() {
                caption.push_str(&format!("   ·   {}", site.user));
            }
            if entries
                .iter()
                .any(|p| p.same_host(site) && p.jump == site.jump && p.config != site.config)
            {
                let config = if site.config.is_empty() {
                    tr("Default", "默认配置")
                } else {
                    &site.config
                };
                caption.push_str(&format!("   ·   {config}"));
            }
            menu.item(i + 1, &caption.replace('&', "&&"))?;
            if site.matches(&selected) && site.user == selected.user {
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
                    self.drafts.replace(empty.drafts(&self.native_dir));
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

    fn save_preference(&self, h: HWND) -> Result<()> {
        repaint(item(h, NATIVE));
        repaint(item(h, PRESET));
        repaint(item(h, ADVANCED));
        repaint(item(h, NEW_PROFILE));
        repaint(h);
        let site = self.settings(h);
        self.drafts.borrow_mut()[usize::from(self.ssh.get())] = site.clone();
        if self.linked.get() {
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
            tr("Unlimited", "不限速").into()
        } else {
            format!("{files} · {limit} Mbps")
        }
    }

    fn native_menu(&self, h: HWND) -> Result<(exchange::Menu<'_>, u32)> {
        let menu = exchange::Menu::popup(&self.labels)?;
        let current = NativeMode::split(&text_of(h, HOST)).0;
        let mut checked = TRANSPORT;
        for (idx, mode) in MODES.into_iter().enumerate() {
            let label = match mode {
                NativeMode::Auto => tr(
                    "Auto · QUIC first, TCP fallback",
                    "自动 · 优先 QUIC，UDP 不通时用 TCP",
                ),
                NativeMode::Tcp => tr("TCP only", "仅 TCP"),
                NativeMode::Quic => tr("QUIC only", "强制 QUIC"),
            };
            menu.item(TRANSPORT + idx, label)?;
            if mode == current {
                checked = TRANSPORT + idx;
            }
        }
        Ok((menu, checked as u32))
    }

    fn select_transport(&self, h: HWND, id: usize) -> Result<()> {
        if self.ssh.get() || !(TRANSPORT..TRANSPORT + MODES.len()).contains(&id) {
            return Ok(());
        }
        let mode = MODES[id - TRANSPORT];
        let address = text_of(h, HOST);
        let (current, host) = NativeMode::split(&address);
        if current == mode {
            return Ok(());
        }
        // Scheme changes retain the selected identity, user and session list.
        self.switching.set(true);
        set(h, HOST, &format!("{}{host}", mode.prefix()));
        self.switching.set(false);
        if let Some(c) = self.active.borrow_mut().as_mut()
            && let Some(addr) = c.endpoint.native_address().map(str::to_owned)
        {
            mode.select(&mut c.endpoint, addr);
        }
        self.save_preference(h)
    }

    fn preset_menu(&self, h: HWND) -> Result<()> {
        const PRESET_BALANCED: usize = 10;
        const PRESET_WAN: usize = 11;
        const PRESET_LAN: usize = 12;
        const PRESET_COMPAT: usize = 13;
        const PACE_BASE: usize = 100;
        const RATE_BASE: usize = 200;
        const PAINT_DIRTY: usize = 300;
        const PAINT_FULL: usize = 301;

        let menu = exchange::Menu::popup(&self.labels)?;
        let mut checked = Vec::new();
        let depth = self.forced.unwrap_or_else(|| self.depth.get());
        let active_rate = self.file_mbps.get();
        let full = self.paint_full.get();

        if self.forced.is_none() {
            menu.item(
                PRESET_BALANCED,
                tr(
                    "Balanced (recommended) · 6 frames + dirty paint",
                    "自动均衡（推荐） · 6 帧流水 + 局部重绘",
                ),
            )?;
            menu.item(
                PRESET_WAN,
                tr(
                    "WAN / constrained link · 4 frames + 6 Mbps file cap",
                    "弱网 / 跨城办公 · 4 帧流水 + 文件限速 6 Mbps",
                ),
            )?;
            menu.item(
                PRESET_LAN,
                tr(
                    "Fast LAN · 8 frames + unlimited files",
                    "局域网高刷 · 8 帧流水 + 文件不限速",
                ),
            )?;
            menu.item(
                PRESET_COMPAT,
                tr(
                    "Compatibility · single frame + full repaint",
                    "保守兼容 · 单帧确认 + 整屏重绘",
                ),
            )?;
            let inherited_unlimited =
                matches!(xb_client::files::inherited_rate(), Ok(None | Some(0)));
            match (depth, active_rate, full) {
                (DEFAULT_WINDOW, None, false) if inherited_unlimited => {
                    checked.push(PRESET_BALANCED as u32);
                }
                (4, Some(6), false) => checked.push(PRESET_WAN as u32),
                (8, Some(0), false) => checked.push(PRESET_LAN as u32),
                (8, None, false) if inherited_unlimited => checked.push(PRESET_LAN as u32),
                (1, None, true) if inherited_unlimited => checked.push(PRESET_COMPAT as u32),
                _ => {}
            }
            menu.separator()?;

            let pace_sub = exchange::Menu::popup(&self.labels)?;
            pace_sub.item(
                PACE_BASE + 1,
                tr("Single frame · one at a time", "单帧 · 每次确认一帧"),
            )?;
            pace_sub.separator()?;
            pace_sub.item(PACE_BASE + 2, tr("2 frames · short delay", "2 帧 · 短延迟"))?;
            pace_sub.item(
                PACE_BASE + 4,
                tr("4 frames · medium delay", "4 帧 · 中等延迟"),
            )?;
            pace_sub.item(
                PACE_BASE + 6,
                tr(
                    "6 frames · recommended default",
                    "6 帧 · 推荐默认（兼顾高延迟）",
                ),
            )?;
            pace_sub.item(
                PACE_BASE + 8,
                tr("8 frames · longest queue", "8 帧 · 高吞吐长队列"),
            )?;
            checked.push((PACE_BASE + usize::from(depth)) as u32);
            menu.submenu(tr("Custom frame pipeline", "自定义画面流水"), pace_sub)?;
        }

        let rate_sub = exchange::Menu::popup(&self.labels)?;
        let mut rates = vec![None];
        if !matches!(xb_client::files::inherited_rate(), Ok(None | Some(0)))
            || active_rate == Some(0)
        {
            rates.push(Some(0));
        }
        rates.extend([1, 2, 4, 6, 10, 20, 50, 100].into_iter().map(Some));
        if !rates.contains(&active_rate) {
            rates.push(active_rate);
        }
        for (i, &rate) in rates.iter().enumerate() {
            let id = RATE_BASE + i;
            let label = Self::file_label(rate);
            if i == 0 {
                rate_sub.item(id, &format!("{label}   ({})", tr("Default", "默认")))?;
                rate_sub.separator()?;
            } else {
                rate_sub.item(id, &label)?;
            }
            if rate == active_rate {
                checked.push(id as u32);
            }
        }
        menu.submenu(
            tr("Custom file transfer limit", "自定义文件传输限速"),
            rate_sub,
        )?;

        let paint_sub = exchange::Menu::popup(&self.labels)?;
        paint_sub.item(
            PAINT_DIRTY,
            tr(
                "Dirty-region repaint (recommended · low CPU)",
                "局部脏区重绘（推荐 · 低 CPU 占用）",
            ),
        )?;
        paint_sub.item(
            PAINT_FULL,
            tr(
                "Full-frame repaint (compatibility fallback)",
                "整屏完整重绘（显卡兼容排障）",
            ),
        )?;
        checked.push(if full { PAINT_FULL } else { PAINT_DIRTY } as u32);
        menu.submenu(tr("Local rendering mode", "本地渲染方式"), paint_sub)?;

        if !self.ssh.get() {
            let (native, current) = self.native_menu(h)?;
            checked.push(current);
            menu.submenu(tr("Native transport", "原生传输协议"), native)?;
        }
        let choice = menu.below_checked(h, item(h, PRESET), &checked)?;
        match choice {
            id if !self.ssh.get() && (TRANSPORT..TRANSPORT + MODES.len()).contains(&id) => {
                self.select_transport(h, id)?;
            }
            PRESET_BALANCED if self.forced.is_none() => {
                self.depth.set(DEFAULT_WINDOW);
                self.file_mbps.set(None);
                self.paint_full.set(false);
                self.save_preference(h)?;
            }
            PRESET_WAN if self.forced.is_none() => {
                self.depth.set(4);
                self.file_mbps.set(Some(6));
                self.paint_full.set(false);
                self.save_preference(h)?;
            }
            PRESET_LAN if self.forced.is_none() => {
                self.depth.set(8);
                self.file_mbps.set(None);
                self.paint_full.set(false);
                self.save_preference(h)?;
            }
            PRESET_COMPAT if self.forced.is_none() => {
                self.depth.set(1);
                self.file_mbps.set(None);
                self.paint_full.set(true);
                self.save_preference(h)?;
            }
            id if self.forced.is_none()
                && matches!(id.checked_sub(PACE_BASE), Some(1 | 2 | 4 | 6 | 8)) =>
            {
                self.depth.set((id - PACE_BASE) as u8);
                self.save_preference(h)?;
            }
            id if id >= RATE_BASE && id < RATE_BASE + rates.len() => {
                self.file_mbps.set(rates[id - RATE_BASE]);
                self.save_preference(h)?;
            }
            PAINT_DIRTY => {
                self.paint_full.set(false);
                self.save_preference(h)?;
            }
            PAINT_FULL => {
                self.paint_full.set(true);
                self.save_preference(h)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn display_profile_name(id: &str, label: &str) -> String {
        if id == "auto"
            && (label.is_empty() || label == "Default Desktop" || label == "Default Desktop (Auto)")
        {
            tr("Default (Auto)", "默认 (Auto)").into()
        } else {
            label.to_owned()
        }
    }

    fn profile_label(&self) -> String {
        let cat = self.catalog.borrow();
        let sel = self.new_profile.borrow();
        let prof_name = if sel.is_empty() || *sel == "auto" {
            cat.profiles
                .iter()
                .find(|p| p.id == "auto")
                .map(|p| Self::display_profile_name(&p.id, &p.label))
                .unwrap_or_else(|| tr("Default (Auto)", "默认 (Auto)").into())
        } else if let Some(p) = cat.profiles.iter().find(|p| p.id == *sel) {
            Self::display_profile_name(&p.id, &p.label)
        } else if !self.linked.get() {
            sel.clone()
        } else {
            tr("Default (Auto)", "默认 (Auto)").into()
        };
        let base = format!("{} · {prof_name}", tr("Desktop", "桌面"));
        if cat.nodes.len() > 1 {
            let node = self
                .new_node
                .borrow()
                .clone()
                .filter(|n| cat.nodes.contains(n))
                .or_else(|| cat.nodes.first().cloned())
                .unwrap_or_default();
            if node.is_empty() {
                base
            } else {
                format!("{base}  ·  {} {node}", tr("Node", "节点"))
            }
        } else {
            base
        }
    }

    fn profile_menu(&self, h: HWND) -> Result<()> {
        const PROFILE_BASE: usize = 100;
        const NODE_BASE: usize = 200;

        let cat = self.catalog.borrow().clone();
        let mut list = Vec::new();
        if cat.profiles.is_empty() || !cat.profiles.iter().any(|p| p.id == "auto") {
            list.push(DesktopProfile {
                id: "auto".into(),
                label: String::new(),
            });
        }
        list.extend(cat.profiles.iter().cloned());

        let menu = exchange::Menu::popup(&self.labels)?;
        let mut checked = Vec::new();
        let active_prof = self.new_profile.borrow().clone();
        let is_auto = active_prof.is_empty() || active_prof == "auto";
        for (i, p) in list.iter().enumerate() {
            let cmd = PROFILE_BASE + i;
            let name = Self::display_profile_name(&p.id, &p.label);
            let caption = format!("{} · {}", tr("Desktop", "桌面"), name.replace('&', "&&"));
            menu.item(cmd, &caption)?;
            if (p.id == "auto" && is_auto) || (!is_auto && p.id == active_prof) {
                checked.push(cmd as u32);
            }
        }
        if cat.nodes.len() > 1 {
            menu.separator()?;
            let active_node = self
                .new_node
                .borrow()
                .clone()
                .filter(|n| cat.nodes.contains(n));
            for (j, node) in cat.nodes.iter().enumerate() {
                let cmd = NODE_BASE + j;
                let caption = if j == 0 {
                    format!(
                        "{} · {}   ({})",
                        tr("Node", "目标节点"),
                        node.replace('&', "&&"),
                        tr("Default", "默认")
                    )
                } else {
                    format!("{} · {}", tr("Node", "目标节点"), node.replace('&', "&&"))
                };
                menu.item(cmd, &caption)?;
                if match &active_node {
                    None => j == 0,
                    Some(sel) => sel == node,
                } {
                    checked.push(cmd as u32);
                }
            }
        }
        let choice = menu.below_checked(h, item(h, NEW_PROFILE), &checked)?;
        if choice >= PROFILE_BASE && choice < PROFILE_BASE + list.len() {
            let chosen = &list[choice - PROFILE_BASE].id;
            self.new_profile.replace(if chosen == "auto" {
                String::new()
            } else {
                chosen.clone()
            });
            self.save_preference(h)?;
        } else if cat.nodes.len() > 1 && choice >= NODE_BASE && choice < NODE_BASE + cat.nodes.len()
        {
            let idx = choice - NODE_BASE;
            self.new_node.replace(if idx == 0 {
                None
            } else {
                Some(cat.nodes[idx].clone())
            });
            repaint(item(h, NEW_PROFILE));
            repaint(h);
        }
        Ok(())
    }

    fn size_label(&self) -> String {
        match self.new_size.get() {
            None => tr("Server size", "默认分辨率").into(),
            Some(sz) => format!("{} × {}", sz.w, sz.h),
        }
    }

    fn local_monitor_size() -> Option<Size> {
        // SAFETY: queries primary monitor dimensions without mutating state.
        let (cx, cy) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        let w = u32::try_from(cx).ok()?;
        let h = u32::try_from(cy).ok()?;
        desktop_size(Size { w, h }).ok()
    }

    fn size_menu(&self, h: HWND) -> Result<()> {
        let menu = exchange::Menu::popup(&self.labels)?;
        const DEFAULT: usize = 1;
        const LOCAL: usize = 2;
        let limits = self
            .canvas
            .get()
            .filter(|_| self.new_node.borrow().is_none());
        let label = |size: Size, text: String| -> Option<String> {
            if let Some(canvas) = limits {
                let cap = canvas.for_size(size).ok()?;
                Some(format!(
                    "{text}    ·    {} {} × {}",
                    tr("Maximum", "上限"),
                    cap.w,
                    cap.h
                ))
            } else {
                Some(text)
            }
        };
        let default = tr("Server default resolution", "默认分辨率（使用服务端设定）");
        let title = limits
            .and_then(|c| label(c.initial, default.into()))
            .unwrap_or_else(|| default.into());
        menu.item(DEFAULT, &title)?;
        let local = Self::local_monitor_size();
        if let Some(size) = local
            && let Some(text) = label(
                size,
                format!(
                    "{} ({} × {})",
                    tr("Match local monitor", "匹配本机屏幕"),
                    size.w,
                    size.h
                ),
            )
        {
            menu.item(LOCAL, &text)?;
        }
        menu.separator()?;
        exchange::add_resolutions(&menu, label)?;
        let current = match self.new_size.get() {
            None => Some(DEFAULT as u32),
            Some(sz) if Some(sz) == local => Some(LOCAL as u32),
            Some(sz) => {
                exchange::check_size(menu.raw(), sz);
                None
            }
        };
        let choice = menu.below(h, item(h, NEW_SIZE), current)?;
        let size = match choice {
            DEFAULT => None,
            LOCAL => local,
            other => {
                let Some(size) = exchange::preset(other) else {
                    return Ok(());
                };
                Some(size)
            }
        };
        self.new_size.set(size);
        repaint(item(h, NEW_SIZE));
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
            ADVANCED => {
                self.advanced_open.set(!self.advanced_open.get());
                self.layout_advanced(h);
                self.update(h);
                return Ok(());
            }
            RECENT => return self.recent(h),
            NATIVE if !self.ssh.get() => {
                let (menu, checked) = self.native_menu(h)?;
                let choice = menu.below_checked(h, item(h, NATIVE), &[checked])?;
                return self.select_transport(h, choice);
            }
            PRESET => return self.preset_menu(h),
            NEW_PROFILE => return self.profile_menu(h),
            NEW_SIZE => return self.size_menu(h),
            BROWSE => {
                self.browse(h);
                return Ok(());
            }
            SWITCH => {
                self.force_password.set(true);
                self.remember.set(false);
                set(h, PASSWORD, "");
                self.clear(h);
                // SAFETY: focus is moved to a visible edit on our own thread.
                unsafe {
                    SetFocus(item(h, USER));
                }
                return Ok(());
            }
            REMEMBER => {
                self.remember.set(!self.remember.get());
                repaint(item(h, REMEMBER));
                repaint(h);
                return Ok(());
            }
            PAIR if self.ssh.get() => Action::Pair,
            REFRESH => self
                .refresh_after
                .take()
                .map_or(Action::List, Action::AfterClose),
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
                let cat = self.catalog.borrow();
                let prof = self.new_profile.borrow().clone();
                let profile = (!prof.is_empty()
                    && prof != "auto"
                    && !cat.profiles.is_empty()
                    && cat.profiles.iter().any(|p| p.id == prof))
                .then_some(prof);
                let node = self.new_node.borrow().clone().filter(|n| {
                    cat.nodes.len() > 1 && cat.nodes.first() != Some(n) && cat.nodes.contains(n)
                });
                if node.is_none()
                    && let Some(limits) = self.canvas.get()
                {
                    ensure!(
                        limits
                            .for_size(self.new_size.get().unwrap_or(limits.initial))
                            .is_ok(),
                        "{} {} × {}",
                        tr(
                            "Choose a smaller resolution. Maximum",
                            "请选择较小的尺寸，服务器上限为"
                        ),
                        limits.capacity.w,
                        limits.capacity.h
                    );
                }
                Action::Create {
                    name,
                    size: self.new_size.get(),
                    profile,
                    node,
                }
            }
            ATTACH | TERMINATE if self.linked.get() => {
                let Some(s) = self.selected(h) else {
                    return Ok(());
                };
                if id == ATTACH {
                    if !s.info.live {
                        return Ok(());
                    }
                    Action::Open(s)
                } else {
                    if !s.owner.is_empty() && s.owner != text_of(h, USER) {
                        return Ok(());
                    }
                    let warning = if s.info.busy {
                        if zh() {
                            format!(
                                "会话 “{}” 当前处于使用中状态。\r\n结束会话会断开所有查看器并关闭全部应用，未保存的内容可能丢失。",
                                s.info.name
                            )
                        } else {
                            format!(
                                "“{}” is currently in use.\r\nEnd this session, disconnect active viewers, and close all of its applications? Unsaved work may be lost.",
                                s.info.name
                            )
                        }
                    } else if zh() {
                        format!(
                            "会话 “{}”\r\n结束会话会关闭所有应用，未保存的内容可能丢失。若要保留桌面，请仅断开连接。",
                            s.info.name
                        )
                    } else {
                        format!(
                            "End “{}” and close all of its applications? Unsaved work may be lost.",
                            s.info.name
                        )
                    };
                    let warning =
                        format!("{}\r\nID {}\r\n\r\n{warning}", session_label(&s), s.info.id);
                    if !dialog::confirm(h, tr("End session", "结束会话"), &warning, "结束会话")
                    {
                        return Ok(());
                    }
                    Action::Terminate(s)
                }
            }
            _ => return Ok(()),
        };
        let site = self.settings(h);
        ensure!(
            !site.host.is_empty(),
            "{}",
            tr("Enter a server address.", "请输入服务器地址。")
        );
        let mode = self.mode(h);
        let active = self.active.borrow().clone();
        let fresh = active.is_none();
        let mut connection = if let Some(active) = active {
            active
        } else {
            let password = raw_text(h, PASSWORD);
            if mode == Login::Password || (site.ssh && !password.is_empty()) {
                ensure!(
                    !site.user.is_empty() && !password.is_empty(),
                    "{}",
                    tr("Enter a username and password.", "请输入用户名和密码。")
                );
            }
            site::connection(&site, mode, devices().as_deref(), password)?
        };
        connection.endpoint.file_mbps = site.file_mbps;
        connection.set_mfa_prompter(self.mfa_prompter(h));
        let peer = match &action {
            Action::Open(row) | Action::Terminate(row) => site::known_peer(
                &self.history.borrow(),
                &row.endpoint,
                &site.user,
                devices().as_deref(),
            ),
            Action::Create {
                node: Some(target_node),
                ..
            } => {
                let advertised = self
                    .sessions
                    .borrow()
                    .iter()
                    .find(|s| s.node == *target_node && !s.endpoint.is_empty())
                    .map(|s| s.endpoint.clone());
                let ep = advertised.as_deref().unwrap_or(target_node.as_str());
                site::known_peer(&self.history.borrow(), ep, &site.user, devices().as_deref())
            }
            _ => None,
        };
        let depth = self.forced.unwrap_or(site.window);
        self.drafts.borrow_mut()[usize::from(self.ssh.get())] = site.clone();
        self.dispatch(
            h,
            Job {
                peer,
                site,
                connection,
                mode,
                action,
                depth,
                fresh,
            },
        );
        Ok(())
    }

    fn mfa_prompter(&self, h: HWND) -> MfaPrompter {
        let slot = self.mfa.clone();
        let serial = self.mfa_serial.clone();
        let window = h as usize;
        Arc::new(move |challenge: &MfaChallenge| {
            // Only worker threads wait on this mutex. A viewer reconnect and
            // a simultaneous launcher request must not cancel each other's OTP.
            let _turn = ffi::lock_unpoison(&serial);
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            *ffi::lock_unpoison(&slot) = Some((challenge.clone(), tx));
            // SAFETY: wake-up signal only; challenge and reply channel stay in `slot`.
            let posted = unsafe { PostMessageW(window as HWND, MFA_REQUEST, 0, 0) };
            if posted == 0 {
                let _ = ffi::lock_unpoison(&slot).take();
                return Ok(None);
            }
            Ok(rx.recv().unwrap_or(None))
        })
    }

    fn dispatch(&self, h: HWND, mut job: Job) {
        self.pending.set(true);
        self.status.replace(tr("Working…", "处理中…").into());
        self.update(h);
        let mailbox = self.mailbox.clone();
        let window = h as usize;
        let viewing = matches!(job.action, Action::Open(_) | Action::Create { .. });
        if viewing {
            self.active_viewers.set(self.active_viewers.get() + 1);
        }
        let generation = self.generation.get();
        thread::spawn(move || {
            let post = |event| {
                ffi::lock_unpoison(&mailbox).push_back(event);
                // SAFETY: notification only, the mailbox owns all payloads.
                unsafe {
                    PostMessageW(window as HWND, FINISHED, 0, 0);
                }
            };
            if viewing {
                let mut opened = false;
                let mut primary = None;
                let result = job.view(|row| {
                    opened = true;
                    let shadow = matches!(&job.action, Action::Open(item) if
                        item.info.busy || (!item.owner.is_empty() && item.owner != job.site.user));
                    primary = (!shadow).then_some(row.info.id);
                    post(Event::Opened(row));
                });
                if opened {
                    post(Event::Closed {
                        generation,
                        primary,
                        error: result.err(),
                    });
                } else {
                    post(Event::Finished(Box::new((
                        job,
                        Err(result
                            .err()
                            .unwrap_or_else(|| anyhow::anyhow!("viewer did not open"))),
                    ))));
                }
            } else {
                let result = job.work();
                post(Event::Finished(Box::new((job, result))));
            }
        });
    }

    fn queue_refresh(&self, primary: Option<Id>) {
        let mut next = self.refresh_after.borrow_mut();
        let ids = next.get_or_insert_with(Vec::new);
        if let Some(id) = primary
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }

    fn handle_event(&self, h: HWND) {
        let event = ffi::lock_unpoison(&self.mailbox).pop_front();
        match event {
            Some(Event::Opened(row)) => {
                self.pending.set(false);
                let mut site = self.settings(h);
                let mut rows = self.sessions.take();
                site.last = Some(row.info.id);
                if let Some(entry) = rows.iter_mut().find(|r| r.info.id == row.info.id) {
                    *entry = row;
                } else {
                    rows.push(row);
                }
                self.set_rows(h, rows, site.last);
                self.drafts.borrow_mut()[usize::from(site.ssh)] = site.clone();
                self.history.borrow_mut().remember(site);
                self.status.replace(
                    if save(&self.history.borrow()).is_ok() {
                        tr("Session connected", "会话已连接")
                    } else {
                        tr("Connected · preferences not saved", "已连接 · 未保存偏好")
                    }
                    .into(),
                );
                self.update(h);
            }
            Some(Event::Closed {
                generation,
                primary,
                error,
            }) => {
                self.active_viewers.set(self.active_viewers.get() - 1);
                if !self.launcher_closed.get() && generation == self.generation.get() {
                    self.queue_refresh(primary);
                    if let Some(e) = error {
                        show_anyhow_error(&e);
                    }
                }
            }
            Some(Event::Finished(done)) => {
                let (job, result) = *done;
                if matches!(job.action, Action::Open(_) | Action::Create { .. }) {
                    self.active_viewers.set(self.active_viewers.get() - 1);
                    // A desktop may have been created before its attachment failed.
                    if matches!(job.action, Action::Create { .. }) {
                        self.queue_refresh(None);
                    }
                }
                self.complete(h, job, result);
            }
            None => return,
        }
        if self.launcher_closed.get() {
            if self.active_viewers.get() == 0 {
                // SAFETY: last viewer exited and this is the owner thread.
                unsafe {
                    DestroyWindow(h);
                }
            }
        } else if !self.pending.get()
            && self.linked.get()
            && self.refresh_after.borrow().is_some()
            && let Err(e) = self.start(h, REFRESH)
        {
            show_anyhow_error(&e);
        }
    }

    fn complete(&self, h: HWND, mut job: Job, result: Result<Reply>) {
        self.pending.set(false);
        match result {
            Err(e) => {
                if let Some(accepted) = job.confirm_trust(h, &e) {
                    if accepted {
                        self.dispatch(h, job);
                    } else if self.active.borrow().is_none() {
                        self.clear(h);
                    } else {
                        self.update(h);
                    }
                    return;
                }
                let has_active = self.active.borrow().is_some();
                if !has_active {
                    if job.mode == Login::Device && matches!(job.action, Action::List) {
                        self.force_password.set(true);
                        self.remember.set(false);
                    }
                    self.advanced_open.set(false);
                    self.clear(h);
                    self.status.replace(tr("Request failed", "请求失败").into());
                } else {
                    // Never wipe `self.active` or the existing session list when an
                    // already-signed-in viewer disconnects or a refresh fails offline.
                    self.status.replace(
                        tr(
                            "Connection interrupted · click Refresh when ready",
                            "连接中断 · 网络恢复后可点击刷新会话",
                        )
                        .into(),
                    );
                    self.update(h);
                }
                repaint(h);
                if e.is::<xb_client::pairing::PairingUnavailable>() && zh() {
                    show_error(
                        "设备配对暂不可用。请取消勾选“记住并配对此电脑”后临时登录，或继续使用 SSH。请管理员检查网关公开证书及设备目录。",
                    );
                } else if matches!(job.action, Action::Create { .. })
                    && zh()
                    && xb_transport::as_denial(&e)
                        == Some(xb_protocol::control::Denial::Unavailable)
                {
                    show_error(
                        "桌面未能启动。请检查所选 X11 桌面是否已安装。自定义 xstartup 应以前台命令结尾（如 exec xterm）。查看服务日志可用 journalctl --user -u xbridge 或 journalctl -u xbridge-session@$(id -u)。",
                    );
                } else if xb_client::reconnect::is_timeout(&e) {
                    let raw = format!("{e:#}");
                    let message = if zh() {
                        format!(
                            "连接服务器超时（请检查服务器地址、端口，以及服务端防火墙是否已放行对应端口，例如 sudo ufw allow 14500/tcp）。\r\n\r\n详细信息：{raw}"
                        )
                    } else {
                        format!(
                            "Connection timed out (check the server address, port, and server firewall rules, e.g. port 14500/tcp).\r\n\r\nDetails: {raw}"
                        )
                    };
                    show_error(&message);
                } else {
                    show_anyhow_error(&e);
                }
            }
            Ok(reply) => {
                set(h, PASSWORD, "");
                let mut site = job.site;
                if let Some(mut direct) = reply.paired {
                    direct.desktop_profile.clone_from(&site.desktop_profile);
                    self.history.borrow_mut().remember(site.clone());
                    self.history.borrow_mut().remember(direct.clone());
                    self.drafts.replace([direct, site]);
                    self.advanced_open.set(false);
                    self.switch(h, false);
                    self.status.replace(
                        if save(&self.history.borrow()).is_ok() {
                            tr(
                                "Device paired · load TLS sessions",
                                "已绑定本机设备证书 · 请加载会话",
                            )
                        } else {
                            tr(
                                "Device paired · preferences not saved",
                                "已配对 · 未保存偏好",
                            )
                        }
                        .into(),
                    );
                    repaint(h);
                    return;
                }
                self.switching.set(true);
                set(h, USER, &site.user);
                self.switching.set(false);
                self.active.replace(Some(job.connection));
                self.force_password
                    .set(job.mode == Login::Password && !site.remember_device);
                self.set_rows(h, reply.sessions, site.last);
                let invalid_profile = !reply.catalog.profiles.is_empty()
                    && !self.new_profile.borrow().is_empty()
                    && !reply
                        .catalog
                        .profiles
                        .iter()
                        .any(|p| p.id == *self.new_profile.borrow());
                if invalid_profile {
                    self.new_profile.replace(String::new());
                    site.desktop_profile.clear();
                }
                let invalid_node = self.new_node.borrow().as_ref().is_some_and(|n| {
                    reply.catalog.nodes.len() <= 1
                        || reply.catalog.nodes.first() == Some(n)
                        || !reply.catalog.nodes.contains(n)
                });
                if invalid_node {
                    self.new_node.replace(None);
                }
                self.canvas.set(reply.canvas);
                self.catalog.replace(reply.catalog);
                self.linked.set(true);
                site.last = self.selected(h).map(|s| s.info.id);
                self.drafts.borrow_mut()[usize::from(site.ssh)] = site.clone();
                self.history.borrow_mut().remember(site);
                self.status.replace(
                    if save(&self.history.borrow()).is_err() {
                        tr("Loaded · preferences not saved", "已加载 · 未保存偏好")
                    } else if self.ssh.get() {
                        tr("Sessions loaded · SSH", "已获取会话 · SSH")
                    } else if reply.quic {
                        tr("Sessions loaded · QUIC", "已获取会话 · QUIC")
                    } else {
                        tr("Sessions loaded · TCP/TLS", "已获取会话 · TCP/TLS")
                    }
                    .into(),
                );
                self.update(h);
                if !self.launcher_closed.get() && !matches!(job.action, Action::AfterClose(_)) {
                    // SAFETY: never steal focus from a viewer during a background refresh.
                    unsafe {
                        SetForegroundWindow(h);
                        SetFocus(item(
                            h,
                            if self.sessions.borrow().is_empty() {
                                NAME
                            } else {
                                LIST
                            },
                        ));
                    }
                }
            }
        }
    }

    fn set_rows(&self, h: HWND, sessions: Vec<ClusterInfo>, selected: Option<Id>) {
        let list = item(h, LIST);
        let index = sessions
            .iter()
            .position(|s| Some(s.info.id) == selected)
            .unwrap_or(0);
        // SAFETY: reset before replacing the backing catalog. LB_ADDSTRING
        // copies each label; no pointers are retained after the call.
        unsafe {
            SendMessageW(list, LB_RESETCONTENT, 0, 0);
        }
        let labels: Vec<_> = sessions.iter().map(|s| wide(&s.info.name)).collect();
        if text_of(h, NAME) == *self.suggested.borrow() {
            let next = suggested_name(tr("My desktop", "我的桌面"), &sessions);
            set(h, NAME, &next);
            self.suggested.replace(next);
        }
        self.sessions.replace(sessions);
        unsafe {
            for label in &labels {
                SendMessageW(list, LB_ADDSTRING, 0, label.as_ptr() as isize);
            }
            if !labels.is_empty() {
                SendMessageW(list, LB_SETCURSEL, index, 0);
            }
        }
    }

    fn draw(&self, h: HWND, target_dc: HDC) {
        let s = self.s;
        let full = s.rect(0, 0, W, H);
        let (pw, ph) = (full.right, full.bottom);
        // Offscreen double-buffer so collapsible drawer transitions and focus
        // rings never flicker.
        // SAFETY: compatible memory DC/bitmap are paired and restored before return.
        let (mem_dc, bmp, old_bmp) = unsafe {
            let mdc = CreateCompatibleDC(target_dc);
            if mdc.is_null() {
                (null_mut(), null_mut(), null_mut())
            } else {
                let bm = CreateCompatibleBitmap(target_dc, pw, ph);
                if bm.is_null() {
                    DeleteDC(mdc);
                    (null_mut(), null_mut(), null_mut())
                } else {
                    let prev = SelectObject(mdc, bm);
                    (mdc, bm, prev)
                }
            }
        };
        let dc = if mem_dc.is_null() { target_dc } else { mem_dc };

        let f = &self.fonts;
        let g = Canvas { dc, s };
        let focused = self.focused_edit.get();
        g.fill(full, WHITE);
        g.fill(s.rect(0, 0, W, 74), NAVY);
        g.fill(s.rect(0, 74, W, 2), NAVY_EDGE);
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

        let status_text = self.status.borrow().clone();
        let dot_color = if self.pending.get() {
            0xf0c674
        } else if self.linked.get() {
            AQUA
        } else {
            0x6e849c
        };
        let status_rect = s.rect(560, 20, 354, 36);
        // Place the status indicator dot snugly to the left of the right-aligned text.
        // SAFETY: local extent query on our memory DC restores the previous font.
        let text_px = unsafe {
            let prev = SelectObject(dc, f.small_strong);
            let wtext = wide(&status_text);
            let mut ext = SIZE { cx: 0, cy: 0 };
            GetTextExtentPoint32W(
                dc,
                wtext.as_ptr(),
                (wtext.len().saturating_sub(1)) as i32,
                &mut ext,
            );
            SelectObject(dc, prev);
            ext.cx
        };
        let dot_cx = (status_rect.right - text_px) * 96 / s.0.max(96) - 12;
        g.dot(dot_cx.max(548), 38, 4, dot_color);
        g.text(
            status_rect,
            f.small_strong,
            if self.linked.get() { AQUA } else { 0xd1dde7 },
            &status_text,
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
            (30, 198, 300, 24),
            f.small,
            MUTED,
            if ssh {
                tr("SSH host or alias", "SSH 主机或别名")
            } else {
                tr("Server · default port 14500", "服务器地址 · 默认端口 14500")
            },
        );
        g.input_card(s.rect(30, 225, 298, 42), focused == HOST);

        if self.advanced_open.get() {
            g.label(
                (30, 304, 300, 20),
                f.small,
                MUTED,
                if ssh {
                    tr("SSH config file (optional)", "SSH 配置文件（可选）")
                } else {
                    tr("Certificate folder", "证书目录")
                },
            );
            g.input_card(s.rect(30, 325, 248, 38), focused == CONFIG);
            if ssh {
                g.label(
                    (30, 366, 300, 20),
                    f.small,
                    MUTED,
                    tr("Jump host (optional)", "跳板主机（可选）"),
                );
                g.input_card(s.rect(30, 387, 298, 38), focused == JUMP);
            } else {
                let cfg = text_of(h, CONFIG);
                let ok = certs_ready(&cfg);
                g.dot(38, 383, 4, if ok { TEAL } else { AMBER });
                g.label(
                    (48, 372, 280, 22),
                    f.small_strong,
                    if ok { TEAL } else { AMBER },
                    if ok {
                        tr(
                            "ca.pem, client.pem and client.key verified",
                            "已检测到 ca.pem / client.pem / client.key",
                        )
                    } else {
                        tr(
                            "Missing ca.pem, client.pem or client.key",
                            "缺少 ca.pem、client.pem 或 client.key",
                        )
                    },
                );
            }
        } else {
            let form = !self.linked.get() && matches!(self.mode(h), Login::Password | Login::Ssh);
            if form {
                for (id, y, label) in [
                    (USER, 273, tr("User", "用户名")),
                    (PASSWORD, 315, tr("Password", "密码")),
                ] {
                    g.label((30, y, 69, 36), f.small_strong, INK, label);
                    g.input_card(s.rect(100, y, 228, 36), focused == id);
                }
                if ssh {
                    g.label(
                        (30, 355, 298, 36),
                        f.small,
                        MUTED,
                        tr(
                            "Leave both blank for SSH config / OpenSSH",
                            "账号密码留空则使用 SSH 配置或 OpenSSH",
                        ),
                    );
                }
            } else {
                g.block(s.rect(30, 277, 298, 66), SUBTLE_CARD, LINE);
                let (badge_color, route_line) = self.route_summary(h);
                g.dot(45, 296, 4, badge_color);
                g.label((57, 285, 258, 22), f.small_strong, INK, &route_line);
                let user = text_of(h, USER);
                let detail = if user.is_empty() {
                    self.preset_summary()
                } else {
                    user
                };
                g.label((57, 311, 258, 22), f.small, MUTED, &detail);
            }
        }

        g.label(
            (30, 549, 300, 27),
            f.small,
            MUTED,
            if ssh {
                tr(
                    "Pair over SSH to use TLS next time",
                    "可通过 SSH 为本机配对原生直连证书",
                )
            } else if self.mode(h) == Login::Password {
                if self.remember.get() {
                    tr(
                        "Uncheck to sign in without saving a key",
                        "取消勾选即可临时登录，不留证书或密钥",
                    )
                } else {
                    tr(
                        "Temporary sign-in · no key saved",
                        "临时登录 · 不保存证书或密钥",
                    )
                }
            } else {
                tr("TLS 1.3 · device certificate", "TLS 1.3 · 设备证书")
            },
        );
        g.label(
            (390, 95, 316, 38),
            f.title,
            INK,
            tr("Remote desktops", "远程桌面会话"),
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
        let hint = if let Some(sel) = self.selected(h) {
            if !sel.info.live {
                tr("Offline recording trace", "当前选中为离线录制轨迹")
            } else if sel.info.busy || (!sel.owner.is_empty() && sel.owner != text_of(h, USER)) {
                tr("Starts in view-only mode", "协助接入 · 默认只读")
            } else {
                tr("Double-click to connect", "双击可直接接入 · 关窗保留后台")
            }
        } else if self.linked.get() {
            tr("Disconnect keeps apps open", "断开后应用仍在后台运行")
        } else {
            ""
        };
        if !hint.is_empty() {
            g.text(s.rect(538, 422, 200, 42), f.small, MUTED, hint, DT_CENTER);
        }

        // Dedicated "New Remote Desktop" workstation card with explicit desktop
        // environment / cluster node selector and initial resolution picker.
        g.block(s.rect(390, 482, 524, 98), SUBTLE_CARD, LINE);
        g.label(
            (404, 492, 182, 24),
            f.small_strong,
            INK,
            tr("New remote desktop", "新建远程桌面"),
        );
        g.input_card(s.rect(402, 526, 184, 42), focused == NAME);

        if !mem_dc.is_null() {
            // SAFETY: copy completed backbuffer to paint DC and release owned GDI objects.
            unsafe {
                BitBlt(target_dc, 0, 0, pw, ph, mem_dc, 0, 0, SRCCOPY);
                SelectObject(mem_dc, old_bmp);
                DeleteObject(bmp);
                DeleteDC(mem_dc);
            }
        }
    }

    fn draw_control(&self, h: HWND, d: &DRAWITEMSTRUCT) {
        let s = self.s;
        let f = &self.fonts;
        let g = Canvas { dc: d.hDC, s };
        let r = d.rcItem;
        let id = d.CtlID as i32;
        let selected = d.itemState & ODS_SELECTED != 0;
        let hovered = self.hover.get() == id;
        if id == LIST {
            let Some(row) = self.sessions.borrow().get(d.itemID as usize).cloned() else {
                return;
            };
            let subtitle = session_label(&row);
            let own_row = row.owner.is_empty() || row.owner == text_of(h, USER);
            let row = &row.info;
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
                right: r.right - s.px(126),
                top: r.top + s.px(y),
                bottom: r.top + s.px(y + height),
            };
            g.text(line(5, 27), f.strong, INK, title, DT_LEFT);
            g.text(line(32, 23), f.small, MUTED, &subtitle, DT_LEFT);
            let state = if !row.live {
                tr("Recording", "录制轨迹")
            } else if row.busy {
                tr("In use", "使用中")
            } else {
                tr("Available", "可接入")
            };
            if own_row {
                g.text(
                    RECT {
                        left: r.right - s.px(122),
                        right: r.right - s.px(18),
                        top: r.top + s.px(6),
                        bottom: r.top + s.px(29),
                    },
                    f.small_strong,
                    if row.busy { MUTED } else { TEAL },
                    state,
                    DT_RIGHT,
                );
                let pill = RECT {
                    left: r.right - s.px(74),
                    right: r.right - s.px(16),
                    top: r.top + s.px(32),
                    bottom: r.top + s.px(56),
                };
                g.block(pill, RED_HOVER_BG, RED_HOVER_EDGE);
                g.text(pill, f.small_strong, RED, tr("End", "结束"), DT_CENTER);
            } else {
                g.text(
                    RECT {
                        left: r.right - s.px(119),
                        right: r.right - s.px(18),
                        ..r
                    },
                    f.small_strong,
                    if row.busy { MUTED } else { TEAL },
                    state,
                    DT_RIGHT,
                );
            }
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
        let has_focus = !disabled && (d.itemState & ODS_FOCUS != 0);
        let accent = matches!(id, REFRESH | ATTACH | CREATE);
        let (fill, mut edge, ink) = if disabled {
            (0xe8edf2, 0xe2e8f0, 0x7a899b)
        } else if selected {
            (TEAL_DARK, TEAL_DARK, WHITE)
        } else if active {
            if hovered {
                (ACTIVE_HOVER, TEAL, TEAL)
            } else {
                (ACTIVE, TEAL, TEAL)
            }
        } else if accent {
            if hovered {
                (TEAL_HOVER, TEAL_HOVER, WHITE)
            } else {
                (TEAL, TEAL, WHITE)
            }
        } else if id == TERMINATE {
            if hovered {
                (RED_HOVER_BG, RED_HOVER_EDGE, RED)
            } else {
                (WHITE, LINE, RED)
            }
        } else if id == ADVANCED && !self.advanced_open.get() {
            if hovered {
                (HOVER_BG, HOVER_EDGE, INK)
            } else {
                (SUBTLE_CARD, LINE, INK)
            }
        } else if hovered {
            (HOVER_BG, HOVER_EDGE, INK)
        } else {
            (WHITE, LINE, INK)
        };
        if has_focus && !accent && id != TERMINATE {
            edge = TEAL;
        }
        g.fill(
            r,
            if id <= REFRESH
                || matches!(
                    id,
                    BROWSE | RECENT | ADVANCED | NATIVE | PRESET | PAIR | SWITCH | REMEMBER
                )
            {
                PANEL
            } else if matches!(id, NEW_PROFILE | NEW_SIZE | CREATE) {
                SUBTLE_CARD
            } else {
                WHITE
            },
        );
        if has_focus && accent {
            let halo = RECT {
                left: r.left - 1,
                top: r.top - 1,
                right: r.right + 1,
                bottom: r.bottom + 1,
            };
            g.block(halo, FOCUS_HALO, FOCUS_HALO);
        }
        g.block(r, fill, edge);
        if id == REMEMBER {
            let checked = self.remember.get();
            let c = if checked { TEAL } else { FIELD_EDGE };
            g.block(s.rect(11, 8, 18, 18), if checked { c } else { WHITE }, c);
            if checked {
                // SAFETY: local drawing context; restore before deleting the pen.
                unsafe {
                    let pen = CreatePen(PS_SOLID, s.px(2), color(WHITE));
                    let old = SelectObject(g.dc, pen);
                    MoveToEx(g.dc, s.px(15), s.px(17), null_mut());
                    LineTo(g.dc, s.px(19), s.px(21));
                    LineTo(g.dc, s.px(25), s.px(13));
                    SelectObject(g.dc, old);
                    DeleteObject(pen);
                }
            }
            g.label(
                (39, 0, 251, 34),
                f.small_strong,
                ink,
                tr("Remember and pair this PC", "记住并配对此电脑"),
            );
            return;
        }

        let customized = self.settings(h).has_custom_advanced(&self.native_dir);
        let adv_label = if self.advanced_open.get() {
            tr("Hide advanced settings", "收起高级设置")
        } else if customized {
            tr("Advanced settings (customized)", "高级设置（已自定义）")
        } else {
            tr("Advanced settings", "高级设置")
        };
        let preset_label;
        let profile_label;
        let size_label;
        let label = match id {
            RECENT => tr("Recent", "最近连接"),
            ADVANCED => adv_label,
            NATIVE => match NativeMode::split(&text_of(h, HOST)).0 {
                NativeMode::Auto => tr(
                    "Transport   Auto · QUIC first",
                    "传输协议   自动 · 优先 QUIC",
                ),
                NativeMode::Tcp => tr("Transport   TCP only", "传输协议   仅 TCP"),
                NativeMode::Quic => tr("Transport   QUIC only", "传输协议   强制 QUIC"),
            },
            PRESET => {
                preset_label = self.preset_summary();
                &preset_label
            }
            NEW_PROFILE => {
                profile_label = self.profile_label();
                &profile_label
            }
            NEW_SIZE => {
                size_label = self.size_label();
                &size_label
            }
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
            SWITCH => {
                if self.ssh.get() {
                    tr("Switch SSH account", "切换 SSH 账号")
                } else {
                    tr("Switch account / temporary login", "切换账号 / 临时登录")
                }
            }
            PAIR => tr("Pair TLS with this PC", "一键配对 TLS"),
            ATTACH
                if self.selected(h).is_some_and(|s| {
                    s.info.busy || !s.owner.is_empty() && s.owner != text_of(h, USER)
                }) =>
            {
                tr("Join as viewer", "只读协助")
            }
            ATTACH => tr("Connect", "连接"),
            TERMINATE => tr("End session", "结束会话"),
            CREATE => tr("Create & open", "新建并连接"),
            _ => "",
        };

        if matches!(
            id,
            RECENT | ADVANCED | NATIVE | PRESET | NEW_PROFILE | NEW_SIZE
        ) {
            if id == ADVANCED && customized && !self.advanced_open.get() {
                let cx = 18;
                let cy = (r.bottom - r.top) * 96 / (2 * s.0.max(96));
                g.dot(cx, cy, 3, TEAL);
            }
            g.text(
                RECT {
                    left: r.left
                        + s.px(if matches!(id, PRESET | NATIVE) {
                            14
                        } else if id == NEW_PROFILE {
                            12
                        } else {
                            8
                        }),
                    right: r.right - s.px(26),
                    ..r
                },
                if matches!(id, PRESET | NATIVE) {
                    f.small_strong
                } else {
                    f.small
                },
                ink,
                label,
                if matches!(id, PRESET | NEW_PROFILE | NATIVE) {
                    DT_LEFT
                } else {
                    DT_CENTER
                },
            );
            let right = r.right - s.px(16);
            let upward = id == ADVANCED && self.advanced_open.get();
            let mid = (r.top + r.bottom) / 2;
            for i in 0..4 {
                let half = s.px(if upward { i + 1 } else { 4 - i });
                let y = mid + s.px(i - 2);
                g.fill(
                    RECT {
                        left: right - half,
                        right: right + half,
                        top: y,
                        bottom: y + s.px(1).max(1),
                    },
                    ink,
                );
            }
        } else {
            g.text(
                r,
                if id == SWITCH {
                    f.small_strong
                } else {
                    f.strong
                },
                ink,
                label,
                DT_CENTER,
            );
        }
    }
}

unsafe extern "system" fn list_subclass_proc(
    list: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    ffi::callback_guard(0, || {
        // SAFETY: list is a direct child of the Launcher window on the same UI thread.
        unsafe {
            let parent = GetParent(list);
            if !parent.is_null() {
                let ptr = GetWindowLongPtrW(parent, GWLP_USERDATA) as *const Launcher;
                if !ptr.is_null() {
                    let ui = &*ptr;
                    if matches!(msg, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK) && !ui.pending.get() {
                        let x = lp as i16 as i32;
                        let y = (lp >> 16) as i16 as i32;
                        let mut cr: RECT = std::mem::zeroed();
                        if GetClientRect(list, &mut cr) != 0
                            && x >= cr.right - ui.s.px(74)
                            && x <= cr.right - ui.s.px(16)
                        {
                            let hit = SendMessageW(
                                list,
                                LB_ITEMFROMPOINT,
                                0,
                                ((y as u16 as usize) << 16 | (x as u16 as usize)) as isize,
                            );
                            let outside = (hit >> 16) & 0xffff != 0;
                            let idx = (hit & 0xffff) as usize;
                            let item_h = ui.s.px(64).max(1);
                            let top_index =
                                SendMessageW(list, LB_GETTOPINDEX, 0, 0).max(0) as usize;
                            let rel_y = y - ((idx.saturating_sub(top_index)) as i32 * item_h);
                            let owner = ui.sessions.borrow().get(idx).map(|s| s.owner.clone());
                            let own = owner
                                .as_deref()
                                .is_some_and(|o| o.is_empty() || o == text_of(parent, USER));
                            if !outside && own && rel_y >= ui.s.px(32) && rel_y <= ui.s.px(56) {
                                if msg == WM_LBUTTONDOWN {
                                    SendMessageW(list, LB_SETCURSEL, idx, 0);
                                    ui.update(parent);
                                    PostMessageW(
                                        parent,
                                        WM_COMMAND,
                                        (TERMINATE as usize) | ((BN_CLICKED as usize) << 16),
                                        item(parent, TERMINATE) as isize,
                                    );
                                }
                                return 0;
                            }
                        }
                    }
                    if let Some(orig) = ui.list_proc.get() {
                        return CallWindowProcW(Some(orig), list, msg, wp, lp);
                    }
                }
            }
            DefWindowProcW(list, msg, wp, lp)
        }
    })
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    ffi::callback_guard(0, || {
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
                WM_SETCURSOR => {
                    let child = wp as HWND;
                    let hovered = if child.is_null() || child == h {
                        0
                    } else {
                        GetDlgCtrlID(child)
                    };
                    let old = ui.hover.replace(hovered);
                    if old != hovered {
                        if old != 0 {
                            repaint(item(h, old));
                        }
                        if hovered != 0 {
                            repaint(item(h, hovered));
                        }
                    }
                    if !ui.tracking_leave.replace(true) {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: h,
                            dwHoverTime: 0,
                        };
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    DefWindowProcW(h, msg, wp, lp)
                }
                WM_MOUSELEAVE => {
                    ui.tracking_leave.set(false);
                    let old = ui.hover.replace(0);
                    if old != 0 {
                        repaint(item(h, old));
                    }
                    0
                }
                WM_COMMAND => {
                    let id = (wp & 0xffff) as i32;
                    let event = (wp >> 16) as u32;
                    if matches!(id, HOST | CONFIG | JUMP | NAME | USER | PASSWORD) {
                        if event == EN_SETFOCUS && ui.focused_edit.replace(id) != id {
                            repaint(h);
                        } else if event == EN_KILLFOCUS && ui.focused_edit.get() == id {
                            ui.focused_edit.set(0);
                            repaint(h);
                        }
                    }
                    if ui.switching.get() {
                        return 0;
                    }
                    if id == USER && event == EN_CHANGE && !ui.ssh.get() {
                        // Editing the login form must never silently activate a stored account.
                        ui.force_password.set(true);
                        set(h, PASSWORD, "");
                    } else if matches!(id, HOST | CONFIG | JUMP) && event == EN_CHANGE {
                        let draft = ui.settings(h);
                        let known = ui
                            .history
                            .borrow()
                            .entries()
                            .iter()
                            .find(|e| e.matches(&draft))
                            .cloned();
                        ui.fill_user(h, known.as_ref());
                        let (depth, rate, full, desk_prof) = known.as_ref().map_or(
                            (DEFAULT_WINDOW, None, false, String::new()),
                            |e| {
                                (
                                    e.window,
                                    e.file_mbps,
                                    e.paint_full,
                                    e.desktop_profile.clone(),
                                )
                            },
                        );
                        ui.depth.set(depth);
                        ui.file_mbps.set(rate);
                        ui.paint_full.set(full);
                        ui.new_profile.replace(desk_prof);
                        ui.new_size.set(known.as_ref().and_then(|e| e.desktop_size));
                        repaint(item(h, NEW_SIZE));
                        ui.new_node.replace(None);
                        repaint(item(h, NATIVE));
                        repaint(item(h, PRESET));
                        repaint(item(h, ADVANCED));
                        repaint(item(h, NEW_PROFILE));
                        repaint(h);
                        if ui.linked.get() {
                            ui.clear(h);
                        } else {
                            ui.layout_advanced(h);
                            repaint(item(h, REMEMBER));
                        }
                    } else if (id == NAME && event == EN_CHANGE)
                        || (id == LIST && event == LBN_SELCHANGE)
                    {
                        ui.update(h);
                    } else if event == BN_CLICKED || (id == LIST && event == LBN_DBLCLK) {
                        let target = if id == LIST { ATTACH } else { id };
                        if let Err(e) = ui.start(h, target) {
                            show_anyhow_error(&e);
                        }
                    }
                    0
                }
                FINISHED => {
                    ui.handle_event(h);
                    0
                }
                MFA_REQUEST => {
                    let prompt = ffi::lock_unpoison(&ui.mfa).take();
                    if let Some((challenge, tx)) = prompt {
                        let owner = if IsWindowVisible(h) != 0 {
                            h
                        } else {
                            null_mut()
                        };
                        let answer = dialog::prompt_challenge(owner, &challenge);
                        let _ = tx.try_send(answer);
                    }
                    0
                }
                WM_DRAWITEM => {
                    if lp != 0 {
                        ui.draw_control(h, &*(lp as *const DRAWITEMSTRUCT));
                    }
                    1
                }
                WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC | WM_CTLCOLORLISTBOX => {
                    let dc = wp as HDC;
                    let ctrl = lp as HWND;
                    let enabled = ctrl.is_null()
                        || windows_sys::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled(ctrl)
                            != 0;
                    SetTextColor(dc, color(if enabled { INK } else { MUTED }));
                    SetBkColor(dc, color(WHITE));
                    ui.field.0 as LRESULT
                }
                WM_PAINT => {
                    let mut ps = std::mem::zeroed();
                    let dc = BeginPaint(h, &mut ps);
                    if !dc.is_null() {
                        ui.draw(h, dc);
                    }
                    EndPaint(h, &ps);
                    0
                }
                WM_ERASEBKGND => 1,
                WM_CLOSE => {
                    if ui.active_viewers.get() > 0 {
                        ui.launcher_closed.set(true);
                        ShowWindow(h, SW_HIDE);
                    } else {
                        DestroyWindow(h);
                    }
                    0
                }
                WM_DESTROY => {
                    if let Some((_, tx)) = ffi::lock_unpoison(&ui.mfa).take() {
                        let _ = tx.try_send(None);
                    }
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
    })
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
        native_dir: dir,
        ssh: Cell::new(ssh),
        advanced_open: Cell::new(false),
        hover: Cell::new(0),
        focused_edit: Cell::new(0),
        tracking_leave: Cell::new(false),
        switching: Cell::new(true),
        pending: Cell::new(false),
        linked: Cell::new(false),
        history: RefCell::new(history),
        drafts: RefCell::new(drafts),
        depth: Cell::new(DEFAULT_WINDOW),
        file_mbps: Cell::new(None),
        paint_full: Cell::new(false),
        new_size: Cell::new(None),
        suggested: RefCell::new(tr("My desktop", "我的桌面").into()),
        canvas: Cell::new(None),
        catalog: RefCell::new(LaunchCatalog {
            profiles: Vec::new(),
            nodes: Vec::new(),
        }),
        new_profile: RefCell::new(String::new()),
        new_node: RefCell::new(None),
        forced,
        sessions: RefCell::new(Vec::new()),
        active: RefCell::new(None),
        remember: Cell::new(true),
        force_password: Cell::new(false),
        list_proc: Cell::new(None),
        active_viewers: Cell::new(0),
        generation: Cell::new(0),
        refresh_after: RefCell::new(None),
        launcher_closed: Cell::new(false),
        mailbox: Arc::default(),
        mfa: Arc::new(Mutex::new(None)),
        mfa_serial: Arc::default(),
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
            if msg.message == WM_KEYDOWN
                && msg.wParam == b'A' as usize
                && GetKeyState(VK_CONTROL as i32) < 0
                && GetKeyState(VK_MENU as i32) >= 0
                && matches!(
                    GetDlgCtrlID(msg.hwnd),
                    HOST | CONFIG | JUMP | USER | PASSWORD | NAME
                )
            {
                SendMessageW(msg.hwnd, EM_SETSEL, 0, -1);
                continue;
            }
            if msg.message == WM_KEYDOWN && msg.wParam == VK_RETURN as usize {
                let id = GetDlgCtrlID(GetFocus());
                let target = match id {
                    LIST => ATTACH,
                    NAME => CREATE,
                    HOST | CONFIG | JUMP | USER | PASSWORD => REFRESH,
                    _ => id,
                };
                if let Err(e) = ui.start(h, target) {
                    show_anyhow_error(&e);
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
