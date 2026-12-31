use super::{layout::Scale, *};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, ReleaseCapture, SetCapture, SetFocus, VK_CAPITAL, VK_CONTROL,
    VK_ESCAPE, VK_F4, VK_F8, VK_LWIN, VK_NUMLOCK, VK_PAUSE, VK_RWIN, VK_TAB,
};
use xb_client::{
    connection::Connection,
    damage::{Damage, LayerDirty, source_clip, unscaled},
    drag::{Anchor, MAX_AGE},
    interaction::{InputQueue, Viewport, keycode, side_buttons, wheel_button, x11_key},
    live::{AdvanceEvent, View},
    reconnect::{
        BACKOFF_MS as RECONNECT_BACKOFF_MS, ErrorClass, classify_error, should_yield_to_takeover,
    },
    scaler::ScaledSurface,
};
use xb_protocol::{
    Handle, MAX_LAYERS, Rect, Size,
    control::{ClipboardPolicy, ClusterInfo, Control, DlpPolicy, Id, ShadowAccess, Ticket},
    live::{AssistNotice, CursorShape, Input, InputStream},
    window::Window as UpdateWindowConfig,
};
use xb_raster::Desktop;
use xb_transport::{Wire, Writer};

const FRAME_READY: u32 = WM_APP + 1;
const LINK_ENDED: u32 = WM_APP + 2;
const CURSOR_READY: u32 = WM_APP + 3;
const SIZE_READY: u32 = WM_APP + 5;
const ASSIST_READY: u32 = WM_APP + 6;
const OPEN_F8_MENU: u32 = WM_APP + 7;
const BASELINE_READY: u32 = WM_APP + 8;
const RECONNECT_STATUS: u32 = WM_APP + 9;
const HOOK_KEY: u32 = WM_APP + 10;
const SIZE_SETTLED: usize = 62;
const RETRY_PAINT: usize = 63;
const MOVE_EXPIRES: usize = 64;
const MOVE_REPAINT: usize = 65;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PaintState {
    First,
    Confirm,
    Occluded,
    Retry(u8),
    Repainting(u8),
    Exhausted,
    Visible,
}

impl PaintState {
    fn after_present(self, visible: bool) -> Self {
        if !visible {
            Self::Occluded
        } else if matches!(self, Self::First | Self::Confirm) {
            Self::Confirm
        } else if matches!(self, Self::Retry(_)) {
            self
        } else {
            Self::Visible
        }
    }

    fn after_gdi_failure(self) -> Self {
        match self {
            Self::Repainting(3..) | Self::Exhausted => Self::Exhausted,
            Self::Repainting(n) => Self::Retry(n + 1),
            Self::Retry(_) => self,
            _ => Self::Retry(1),
        }
    }

    fn timer_fired(self) -> Option<Self> {
        match self {
            Self::Retry(n) => Some(Self::Repainting(n)),
            Self::Occluded | Self::Confirm => Some(Self::Visible),
            _ => None,
        }
    }
}

const GRAB_TAB: u8 = 1 << 0;
const GRAB_ESC: u8 = 1 << 1;
const GRAB_F4: u8 = 1 << 2;
const GRAB_LWIN: u8 = 1 << 3;
const GRAB_RWIN: u8 = 1 << 4;

#[derive(Clone, Copy)]
struct HookState {
    hwnd: HWND,
    grabbed: u8,
    f8_down: bool,
}

thread_local! {
    static KEY_HOOK: Cell<HookState> = const {
        Cell::new(HookState {
            hwnd: null_mut(),
            grabbed: 0,
            f8_down: false,
        })
    };
}

fn grabbed_mapping(vk: u16) -> Option<(u8, u8)> {
    Some(match vk {
        x if x == VK_TAB => (GRAB_TAB, x11_key::TAB),
        x if x == VK_ESCAPE => (GRAB_ESC, x11_key::ESC),
        x if x == VK_F4 => (GRAB_F4, x11_key::F4),
        x if x == VK_LWIN => (GRAB_LWIN, x11_key::LWIN),
        x if x == VK_RWIN => (GRAB_RWIN, x11_key::RWIN),
        _ => return None,
    })
}

unsafe extern "system" fn ll_keyboard_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    ffi::callback_guard(None, || {
        // SAFETY: WH_KEYBOARD_LL runs on the installing UI thread with a valid KBDLLHOOKSTRUCT
        // whenever code == HC_ACTION. All non-matching events chain via CallNextHookEx.
        unsafe {
            if code == HC_ACTION as i32 && lp != 0 {
                let mut state = KEY_HOOK.with(Cell::get);
                if !state.hwnd.is_null() && GetForegroundWindow() == state.hwnd {
                    let ptr = GetWindowLongPtrW(state.hwnd, GWLP_USERDATA) as *const Window;
                    if !ptr.is_null() {
                        let w = &*ptr;
                        if w.layout.fullscreen() && !w.is_modal_open() {
                            let kb = &*(lp as *const KBDLLHOOKSTRUCT);
                            let msg = wp as u32;
                            let down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
                            let up = matches!(msg, WM_KEYUP | WM_SYSKEYUP);
                            if down || up {
                                let vk = kb.vkCode as u16;
                                if vk == VK_F8 {
                                    if down && !state.f8_down {
                                        state.f8_down = true;
                                        KEY_HOOK.with(|slot| slot.set(state));
                                        PostMessageW(state.hwnd, OPEN_F8_MENU, 0, 0);
                                    } else if up && state.f8_down {
                                        state.f8_down = false;
                                        KEY_HOOK.with(|slot| slot.set(state));
                                    }
                                    return Some(1);
                                }
                                if let Some((bit, x11_code)) = grabbed_mapping(vk) {
                                    let alt_down = (kb.flags & LLKHF_ALTDOWN) != 0;
                                    let ctrl_down = GetAsyncKeyState(i32::from(VK_CONTROL)) < 0;
                                    let should_intercept = match vk {
                                        x if x == VK_LWIN || x == VK_RWIN => true,
                                        x if x == VK_TAB || x == VK_F4 => alt_down,
                                        x if x == VK_ESCAPE => alt_down || ctrl_down,
                                        _ => false,
                                    };
                                    if down && should_intercept {
                                        if state.grabbed & bit == 0 {
                                            state.grabbed |= bit;
                                            KEY_HOOK.with(|slot| slot.set(state));
                                            PostMessageW(
                                                state.hwnd,
                                                HOOK_KEY,
                                                usize::from(x11_code),
                                                1,
                                            );
                                        }
                                        return Some(1);
                                    } else if up && (state.grabbed & bit != 0) {
                                        state.grabbed &= !bit;
                                        KEY_HOOK.with(|slot| slot.set(state));
                                        PostMessageW(
                                            state.hwnd,
                                            HOOK_KEY,
                                            usize::from(x11_code),
                                            0,
                                        );
                                        return Some(1);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Some(CallNextHookEx(null_mut(), code, wp, lp))
        }
    })
    .unwrap_or_else(|| unsafe { CallNextHookEx(null_mut(), code, wp, lp) })
}

#[derive(Default)]
struct Stats {
    frames: AtomicU64,
    bytes: AtomicU64,
    lz4_frames: AtomicU64,
    zstd_frames: AtomicU64,
    delta_frames: AtomicU64,
    last_flags: AtomicU32,
    estimated_bps: AtomicU64,
    epoch: AtomicU64,
}

struct Shared {
    quic: AtomicBool,
    session_id: Id,
    session_name: String,
    depth: u8,
    connected_at: Instant,
    active_desktop: Mutex<Arc<RwLock<Desktop>>>,
    log: Option<timing::Log>,
    damage: Arc<Mutex<Damage>>,
    updates: Option<UpdateWindowConfig>,
    inputs: Mutex<InputQueue>,
    input_ready: tokio::sync::Notify,
    input_sent: tokio::sync::Notify,
    stop_notify: tokio::sync::Notify,
    resize: Mutex<Option<Size>>,
    result: Mutex<Option<(Size, bool)>>,
    cursor: Mutex<Option<CursorShape>>,
    notice: Mutex<AssistNotice>,
    change_access: Mutex<Option<ShadowAccess>>,
    confirmed: Mutex<Option<(ShadowAccess, bool)>>,
    live_access: Mutex<Option<ShadowAccess>>,
    reconnect_banner: Mutex<String>,
    reconnected_ticket: Mutex<Option<Option<Ticket>>>,
    reconnected_dlp: Mutex<Option<DlpPolicy>>,
    stats: Stats,
    stopped: AtomicBool,
    wake_pending: AtomicBool,
    minimized: AtomicBool,
}

type LayerDirtyMap = BTreeMap<u32, (u32, Option<Vec<Rect>>)>;

struct Window {
    size: Cell<Size>,
    resizing: Cell<bool>,
    pending: Cell<Option<Size>>,
    shared: Arc<Shared>,
    held: Cell<u16>,
    predictive_move: Cell<bool>,
    anchor: Cell<Option<Anchor>>,
    pointer: Cell<(u16, u16)>,
    projecting: Cell<bool>,
    move_bounds: Cell<Option<RECT>>,
    move_repaint_pending: Cell<bool>,
    wheel: Cell<i32>,
    hwheel: Cell<i32>,
    cursor: cursor::Pointer,
    actions: exchange::Actions,
    layout: layout::Layout,
    bar: menu::Capsule,
    dirty: Cell<bool>,
    scaled: RefCell<ScaledSurface>,
    scaled_dirty: RefCell<Option<Vec<Rect>>>,
    d3d_dirty: RefCell<Option<Vec<Rect>>>,
    d3d_root_dirty: RefCell<Option<Vec<Rect>>>,
    d3d_layer_dirty: RefCell<Option<LayerDirtyMap>>,
    d3d_preview_active: Cell<bool>,
    d3d_wait_retry: Cell<bool>,
    renderer: RefCell<d3d11::Renderer>,
    paint_state: Cell<PaintState>,
    gdi_status: Cell<gdi::Status>,
    paint_buf: RefCell<Vec<u8>>,
    key_hook: RefCell<Option<ffi::KeyboardHookGuard>>,
    access: Cell<Option<ShadowAccess>>,
    dlp: Cell<DlpPolicy>,
    switching: Cell<bool>,
    modal_depth: Cell<u32>,
    clipboard_listening: Cell<bool>,
    destroying: Cell<bool>,
}

impl Window {
    fn read_only(&self) -> bool {
        self.switching.get() || self.access.get() == Some(ShadowAccess::ViewOnly)
    }

    fn is_modal_open(&self) -> bool {
        self.modal_depth.get() > 0 || self.actions.is_modal_open() || self.bar.is_tracking()
    }

    fn with_modal<T>(&self, hwnd: HWND, f: impl FnOnce() -> T) -> T {
        self.modal_depth.set(self.modal_depth.get() + 1);
        self.sync_keyboard_hook(hwnd);
        let out = f();
        self.modal_depth
            .set(self.modal_depth.get().saturating_sub(1));
        self.sync_keyboard_hook(hwnd);
        out
    }

    fn sync_keyboard_hook(&self, hwnd: HWND) {
        let should_grab = !self.destroying.get()
            && !self.is_modal_open()
            && self.layout.fullscreen()
            && !self.shared.minimized.load(Ordering::Acquire)
            && unsafe { GetForegroundWindow() == hwnd };
        let mut state = KEY_HOOK.with(Cell::get);
        let has_hook = self.key_hook.borrow().is_some();
        if should_grab {
            if !has_hook {
                // SAFETY: installs a low-level keyboard hook serviced by this UI thread's message loop.
                let h = unsafe {
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), instance(), 0)
                };
                if let Some(guard) = ffi::KeyboardHookGuard::new(h) {
                    self.key_hook.replace(Some(guard));
                    state.hwnd = hwnd;
                    state.grabbed = 0;
                    state.f8_down = false;
                    KEY_HOOK.with(|slot| slot.set(state));
                }
            } else {
                state.hwnd = hwnd;
                KEY_HOOK.with(|slot| slot.set(state));
            }
        } else if has_hook {
            let grabbed = state.grabbed;
            KEY_HOOK.with(|slot| {
                slot.set(HookState {
                    hwnd: null_mut(),
                    grabbed: 0,
                    f8_down: false,
                });
            });
            // Dropping KeyboardHookGuard calls UnhookWindowsHookEx deterministically.
            self.key_hook.replace(None);
            for (bit, code) in [
                (GRAB_TAB, x11_key::TAB),
                (GRAB_ESC, x11_key::ESC),
                (GRAB_F4, x11_key::F4),
                (GRAB_LWIN, x11_key::LWIN),
                (GRAB_RWIN, x11_key::RWIN),
            ] {
                if grabbed & bit != 0 {
                    self.event(Input::Key { code, down: false });
                }
            }
        }
    }

    fn sync_locks(&self) {
        if self.read_only() {
            return;
        }
        // SAFETY: queries thread toggle state (bit 0) for CapsLock and NumLock.
        let (caps, num) = unsafe {
            (
                (GetKeyState(i32::from(VK_CAPITAL)) & 1) != 0,
                (GetKeyState(i32::from(VK_NUMLOCK)) & 1) != 0,
            )
        };
        self.event(Input::SyncLocks { caps, num });
    }

    fn send_chord(&self, modifiers: &[u8], key: u8) {
        for &m in modifiers {
            self.event(Input::Key {
                code: m,
                down: true,
            });
        }
        self.event(Input::Key {
            code: key,
            down: true,
        });
        self.event(Input::Key {
            code: key,
            down: false,
        });
        for &m in modifiers.iter().rev() {
            self.event(Input::Key {
                code: m,
                down: false,
            });
        }
    }

    fn open_f8_menu(&self, hwnd: HWND) {
        self.release(hwnd);
        // SAFETY: releases mouse capture on the active UI thread before opening a popup menu.
        unsafe {
            ReleaseCapture();
        }
        let cmd = self.with_modal(hwnd, || -> usize {
            let Ok(popup) = exchange::build_f8_menu(&self.actions, self.layout.fullscreen()) else {
                return 0;
            };
            self.layout.update_menu(hwnd, popup.raw());
            exchange::check_size(popup.raw(), self.size.get());
            self.check_display_menu(popup.raw());
            self.actions
                .update_menu(popup.raw(), self.switching.get(), false);

            // SAFETY: queries cursor, window, and monitor bounds on the UI thread.
            unsafe {
                let mut pt = POINT { x: 0, y: 0 };
                let has_cursor = GetCursorPos(&mut pt) != 0;
                let mut wr: RECT = std::mem::zeroed();
                let _ = GetWindowRect(hwnd, &mut wr);
                let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                let mut mi: MONITORINFO = std::mem::zeroed();
                mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
                let bounds = if GetMonitorInfoW(monitor, &mut mi) != 0 {
                    if self.layout.fullscreen() {
                        mi.rcMonitor
                    } else {
                        mi.rcWork
                    }
                } else {
                    wr
                };
                let inside = has_cursor && PtInRect(&wr, pt) != 0;
                let (x, y, align) = if inside {
                    (
                        pt.x.clamp(bounds.left + 4, (bounds.right - 4).max(bounds.left + 4)),
                        pt.y.clamp(bounds.top + 4, (bounds.bottom - 4).max(bounds.top + 4)),
                        TPM_LEFTALIGN,
                    )
                } else if self.layout.fullscreen()
                    && let Some(cr) = self.bar.anchor_rect()
                {
                    (
                        (cr.left + cr.right) / 2,
                        (cr.bottom + 4)
                            .clamp(bounds.top + 4, (bounds.bottom - 4).max(bounds.top + 4)),
                        TPM_CENTERALIGN,
                    )
                } else {
                    (
                        ((wr.left + wr.right) / 2)
                            .clamp(bounds.left + 4, (bounds.right - 4).max(bounds.left + 4)),
                        (wr.top + 36)
                            .clamp(bounds.top + 4, (bounds.bottom - 4).max(bounds.top + 4)),
                        TPM_CENTERALIGN,
                    )
                };
                TrackPopupMenu(
                    popup.raw(),
                    TPM_RETURNCMD | TPM_NONOTIFY | align,
                    x,
                    y,
                    0,
                    hwnd,
                    null(),
                ) as usize
            }
        });
        if cmd != 0 {
            self.command(hwnd, cmd);
        }
    }

    fn show_connection_info(&self, hwnd: HWND) {
        let size = self.size.get();
        let epoch = self.shared.stats.epoch.load(Ordering::Relaxed);
        let frames = self.shared.stats.frames.load(Ordering::Relaxed);
        let bytes = self.shared.stats.bytes.load(Ordering::Relaxed);
        let lz4 = self.shared.stats.lz4_frames.load(Ordering::Relaxed);
        let zstd = self.shared.stats.zstd_frames.load(Ordering::Relaxed);
        let delta = self.shared.stats.delta_frames.load(Ordering::Relaxed);
        let last_flags = self.shared.stats.last_flags.load(Ordering::Relaxed);
        let est_bps = self.shared.stats.estimated_bps.load(Ordering::Relaxed);
        let elapsed = self.shared.connected_at.elapsed().as_secs_f64().max(0.001);
        let mbps = if est_bps > 0 {
            (est_bps as f64) * 8.0 / 1_000_000.0
        } else {
            (bytes as f64) * 8.0 / (elapsed * 1_000_000.0)
        };
        let mib = (bytes as f64) / 1_048_576.0;

        let scale_desc = match self.layout.scale() {
            Scale::Fit => launcher::tr("Fit to window", "自动缩放（适应窗口）").to_owned(),
            Scale::Percent(100) => launcher::tr("Actual size (100%)", "原始尺寸 (100%)").to_owned(),
            Scale::Percent(p) => format!("{p}%"),
            Scale::Follow => launcher::tr("Follow window size", "远端尺寸跟随窗口").to_owned(),
        };
        let mode_desc = match self.layout.window_mode() {
            exchange::FULLSCREEN => launcher::tr("Full screen", "单屏全屏").to_owned(),
            exchange::SPAN => launcher::tr("All monitors", "跨所有显示器").to_owned(),
            exchange::MONITORS_MODE => {
                let ids = self
                    .layout
                    .selected_monitor_indices()
                    .into_iter()
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                if launcher::zh() {
                    format!("指定显示器（{ids}）")
                } else {
                    format!("Selected monitors ({ids})")
                }
            }
            _ => launcher::tr("Windowed", "窗口模式").to_owned(),
        };
        let role_desc = match self.access.get() {
            None => launcher::tr("Primary controller", "主控会话"),
            Some(ShadowAccess::ViewOnly) => launcher::tr("Shadow (view-only)", "协助（只读）"),
            Some(ShadowAccess::SharedInput) => {
                launcher::tr("Shadow (shared input)", "协助（协同键鼠）")
            }
        };

        let ep = self.actions.endpoint();
        let (transport_desc, pin_desc) = if let Some(ssh) = &ep.endpoint.ssh {
            let route = match &ep.endpoint.jump {
                Some(j) if !j.is_empty() => format!("SSH · {ssh} (jump {j})"),
                _ => format!("SSH · {ssh}"),
            };
            let fp = ep.ssh_host_fp.clone().unwrap_or_else(|| {
                launcher::tr("Verified by OpenSSH / SSH profile", "由 OpenSSH / 配置校验")
                    .to_owned()
            });
            (route, fp)
        } else {
            let host = ep.endpoint.native_address().unwrap_or("TLS");
            let carrier = if self.shared.quic.load(Ordering::Relaxed) {
                "QUIC · TLS 1.3"
            } else if ep.endpoint.uses_auto() {
                launcher::tr("TCP · TLS 1.3 (fallback)", "TCP · TLS 1.3（自动回退）")
            } else {
                "TCP · TLS 1.3"
            };
            let fp = ep.endpoint.server_fingerprint.clone().unwrap_or_else(|| {
                launcher::tr("Verified by CA certificate", "由 CA 证书校验").to_owned()
            });
            (format!("{carrier} · {host}"), fp)
        };

        let active_codec = match (last_flags & 0b11, last_flags & 4 != 0) {
            (2, true) => "Zstd + Row-Delta + XEDA",
            (2, false) => "Zstd + XEDA",
            (1, _) => "LZ4 + XEDA",
            _ if zstd > 0 => "Zstd + XEDA",
            _ => "LZ4 / XEDA (lossless)",
        };
        let codec_detail = format!("{active_codec}  (LZ4: {lz4}, Zstd: {zstd}, Δ: {delta})");

        let dlp = self.dlp.get();
        let dlp_desc = xb_client::dlp::summary(dlp, launcher::zh());
        let clip_desc = if self.access.get().is_some() {
            launcher::tr("Unavailable in shadow mode", "协助模式下禁用")
        } else if dlp.clipboard == ClipboardPolicy::Disabled {
            launcher::tr("Disabled by server policy", "已被服务器策略禁用")
        } else if self.actions.auto_clipboard_enabled() {
            launcher::tr("Auto-sync enabled", "自动同步已开启")
        } else {
            launcher::tr("Manual only (paused)", "仅手动（已暂停）")
        };
        let file_cap = self.actions.file_rate_summary();

        let id_str = self.shared.session_id.to_string();
        let location = self
            .actions
            .desktop_info
            .as_ref()
            .map(|d| {
                format!(
                    "\n{}  ·  DISPLAY=:{}  ·  {} {} × {}\nXAUTHORITY={}\n{}/Inbox\n{}/Outbox",
                    d.node,
                    d.display,
                    launcher::tr("Maximum", "上限"),
                    d.capacity.w,
                    d.capacity.h,
                    d.authority,
                    d.exchange,
                    d.exchange,
                )
            })
            .unwrap_or_default();
        let renderer_desc = {
            let mut r = self.renderer.borrow_mut();
            let _ = r.ensure_ready();
            let mut desc = r.summary();
            if !r.is_ready() {
                desc.push('\n');
                desc.push_str(&self.gdi_status.get().summary(launcher::zh()));
            }
            desc
        };
        let body = if launcher::zh() {
            format!(
                "会话名称：{}  (epoch {epoch})\n会话 ID：{id_str}\n接入角色：{role_desc}{location}\n\n远端分辨率：{} × {}\n显示与缩放：{mode_desc}  ·  {scale_desc}\n画面流水：{} 帧窗口  ·  {}\n图形呈现：{renderer_desc}\n传输通道：{transport_desc}\n图像编码：{codec_detail}\n累计接收：{frames} 帧  ·  {mib:.2} MiB ({bytes} B)\n估计带宽：{mbps:.1} Mbps\n剪贴板：{clip_desc}  ·  文件限速：{file_cap}\n安全策略 (DLP)：{dlp_desc}\n\n服务器指纹：\n{pin_desc}",
                self.shared.session_name,
                size.w,
                size.h,
                self.shared.depth,
                if self.dirty.get() {
                    "局部脏区重绘"
                } else {
                    "整屏重绘"
                },
            )
        } else {
            format!(
                "Session: {}  (epoch {epoch})\nSession ID: {id_str}\nRole: {role_desc}{location}\n\nResolution: {} × {}\nDisplay & scale: {mode_desc}  ·  {scale_desc}\nPipeline: {} frame window  ·  {}\nRenderer: {renderer_desc}\nTransport: {transport_desc}\nCompression: {codec_detail}\nReceived: {frames} frames  ·  {mib:.2} MiB ({bytes} B)\nEstimated link rate: {mbps:.1} Mbps\nClipboard: {clip_desc}  ·  File cap: {file_cap}\nDLP policy: {dlp_desc}\n\nPinned fingerprint:\n{pin_desc}",
                self.shared.session_name,
                size.w,
                size.h,
                self.shared.depth,
                if self.dirty.get() {
                    "dirty-region repaint"
                } else {
                    "full repaint"
                },
            )
        };
        let title = launcher::tr("Connection info", "连接状态");
        self.with_modal(hwnd, || dialog::info(hwnd, title, &body));
    }

    fn assistance(&self, hwnd: HWND) {
        let changed = ffi::lock_unpoison(&self.shared.confirmed).take();
        if let Some((access, allowed)) = changed {
            if allowed {
                self.access.set(Some(access));
                *ffi::lock_unpoison(&self.shared.live_access) = Some(access);
                self.actions.status(hwnd, "");
            } else {
                self.actions.status(
                    hwnd,
                    launcher::tr("Access change denied", "无权切换协助权限"),
                );
            }
            self.switching.set(false);
        }
        let notice = ffi::lock_unpoison(&self.shared.notice).clone();
        let mut viewers = notice.viewers.iter().collect::<Vec<_>>();
        viewers.sort_by_key(|entry| entry.access == ShadowAccess::ViewOnly);
        let mut banner = String::new();
        for entry in viewers {
            if !banner.is_empty() {
                banner.push_str("  ·  ");
            }
            let action = match entry.access {
                ShadowAccess::SharedInput => launcher::tr("Sharing control", "正在协同控制"),
                ShadowAccess::ViewOnly => launcher::tr("Viewing", "正在查看"),
            };
            let role = if entry.is_admin {
                launcher::tr("Admin ", "管理员 ")
            } else {
                ""
            };
            let name = if entry.is_admin {
                entry.name.strip_suffix(" (管理员)").unwrap_or(&entry.name)
            } else {
                entry.name.strip_suffix(" (协同)").unwrap_or(&entry.name)
            };
            banner.push_str(&format!("{action}  {role}{name}"));
        }
        self.actions.assistance(hwnd, self.access.get(), banner);
        self.update_controls(hwnd);
    }

    fn show_cursor_here(&self, hwnd: HWND) -> bool {
        // SAFETY: point is a local initialized value. Only change the
        // cursor over this viewer's visible remote content.
        unsafe {
            let mut point = POINT { x: 0, y: 0 };
            if GetCursorPos(&mut point) != 0
                && WindowFromPoint(point) == hwnd
                && ScreenToClient(hwnd, &mut point) != 0
                && self
                    .viewport(hwnd)
                    .and_then(|v| v.point(point.x, point.y, false))
                    .is_some()
            {
                self.cursor.show();
                return true;
            }
        }
        false
    }
    fn event(&self, e: Input) {
        if self.read_only() || (self.resizing.get() && e != Input::ReleaseAll) {
            return;
        }
        if let Ok(mut q) = self.shared.inputs.lock() {
            q.push(e);
            self.shared.input_ready.notify_one();
        }
    }
    fn end_move(&self, hwnd: HWND) {
        self.anchor.set(None);
        if self.projecting.get() {
            // SAFETY: UI-thread invalidation of the current window.
            unsafe {
                InvalidateRect(hwnd, null(), 0);
            }
        }
    }
    fn release(&self, hwnd: HWND) {
        self.end_move(hwnd);
        self.held.set(0);
        self.wheel.set(0);
        self.hwheel.set(0);
        self.event(Input::ReleaseAll);
    }
    fn button(&self, hwnd: HWND, button: u8, down: bool) {
        if self.read_only() || self.resizing.get() {
            return;
        }
        let old = self.held.get();
        let bit = 1 << button;
        if down == (old & bit != 0) {
            return;
        }
        if down {
            // SAFETY: only called by the window's input handler on its UI thread.
            unsafe {
                SetFocus(hwnd);
                if old == 0 {
                    SetCapture(hwnd);
                }
            }
            self.held.set(old | bit);
        } else {
            self.held.set(old & !bit);
        }
        if button == 1 && down && old == 0 {
            let d = ffi::lock_unpoison(&self.shared.active_desktop).clone();
            self.anchor.set(
                d.try_read()
                    .ok()
                    .and_then(|desktop| Anchor::press(&desktop, self.pointer.get())),
            );
        } else {
            self.end_move(hwnd);
        }
        self.event(Input::Button { button, down });
        if !down && self.held.get() == 0 {
            // SAFETY: the last button has been released on the capture owner.
            unsafe {
                ReleaseCapture();
            }
        }
    }
    fn viewport(&self, hwnd: HWND) -> Option<Viewport> {
        self.layout.viewport(hwnd, self.size.get())
    }
    fn set_scale(&self, hwnd: HWND, scale: Scale) {
        if self.layout.scale() == Scale::Follow && scale != Scale::Follow {
            // Let an in-flight resize finish, but discard any coalesced
            // follow-up request generated by the previous window geometry.
            self.pending.take();
            // SAFETY: this timer belongs to the viewer window.
            unsafe {
                KillTimer(hwnd, SIZE_SETTLED);
            }
        }
        self.layout.set_scale(hwnd, self.size.get(), scale);
        if scale == Scale::Follow {
            self.match_window(hwnd);
        }
    }
    fn match_window(&self, hwnd: HWND) {
        // SAFETY: measure the drawable area, excluding the frame and menu.
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            if IsIconic(hwnd) == 0 && GetClientRect(hwnd, &mut r) != 0 {
                self.resize(
                    hwnd,
                    Size {
                        w: r.right.max(0) as u32,
                        h: r.bottom.max(0) as u32,
                    },
                );
            }
        }
    }
    fn resize(&self, hwnd: HWND, size: Size) {
        if self.access.get().is_some() {
            return;
        }
        if xb_protocol::control::desktop_size(size).is_err() {
            self.actions.status(
                hwnd,
                launcher::tr("Size outside desktop limits", "尺寸超出桌面范围"),
            );
            return;
        }
        if self.resizing.get() {
            self.pending.set(Some(size));
            return;
        }
        if size == self.size.get() {
            return;
        }
        self.release(hwnd);
        // SAFETY: end any old-coordinate drag before changing the viewport.
        unsafe {
            ReleaseCapture();
        }
        self.resizing.set(true);
        if let Ok(mut slot) = self.shared.resize.lock() {
            *slot = Some(size);
        }
    }
    fn resized(&self, hwnd: HWND) {
        let next = self
            .shared
            .result
            .lock()
            .ok()
            .and_then(|mut value| value.take());
        if let Some((size, ok)) = next {
            self.size.set(size);
            self.resizing.set(false);
            self.layout.update(hwnd, size);
            if ok {
                self.actions
                    .status(hwnd, &format!("{} × {}", size.w, size.h));
            } else {
                let hint = if let Some(d) = &self.actions.desktop_info {
                    format!(
                        "{} {} × {}  ·  {} {} × {}",
                        launcher::tr("Unchanged", "保留原尺寸"),
                        size.w,
                        size.h,
                        launcher::tr("Maximum", "上限"),
                        d.capacity.w,
                        d.capacity.h
                    )
                } else {
                    format!(
                        "{} {} × {}",
                        launcher::tr("Resize failed. Unchanged", "调整失败，保留原尺寸"),
                        size.w,
                        size.h
                    )
                };
                self.actions.status(hwnd, &hint);
            }
            if let Some(pending) = self.pending.take() {
                self.resize(hwnd, pending);
            }
        }
    }
    fn show_display_notice(&self, hwnd: HWND, text: &str) {
        self.actions.status(hwnd, text);
        if self.layout.fullscreen() && !self.shared.minimized.load(Ordering::Acquire) {
            let banner = self.actions.combined_banner.borrow();
            let display = if banner.is_empty() {
                text.to_owned()
            } else {
                format!("{banner}  ·  {text}")
            };
            self.bar.flash(
                hwnd,
                self.actions.percent(),
                &banner,
                &display,
                self.layout.anchor_rect(),
            );
        }
    }
    fn update_bar(&self, hwnd: HWND) {
        self.bar
            .set_transport(if self.actions.endpoint().endpoint.ssh.is_some() {
                "SSH"
            } else if self.shared.quic.load(Ordering::Relaxed) {
                "QUIC"
            } else {
                "TCP"
            });
        if self.layout.fullscreen() && !self.shared.minimized.load(Ordering::Acquire) {
            let banner = self.actions.combined_banner.borrow().clone();
            self.bar.progress(
                hwnd,
                self.actions.percent(),
                &banner,
                self.layout.anchor_rect(),
            );
        } else {
            self.bar.hide();
        }
    }
    fn check_display_menu(&self, menu: HMENU) {
        menu::check(menu, exchange::DIRTY, self.dirty.get());
        menu::check(menu, exchange::PREDICTIVE_MOVE, self.predictive_move.get());
        let pref = self.renderer.borrow().preference();
        menu::check(
            menu,
            exchange::RENDER_AUTO,
            pref == d3d11::RenderPreference::Auto || pref == d3d11::RenderPreference::D3d11Warp,
        );
        menu::check(
            menu,
            exchange::RENDER_D3D11,
            pref == d3d11::RenderPreference::D3d11,
        );
        menu::check(
            menu,
            exchange::RENDER_GDI,
            pref == d3d11::RenderPreference::Gdi,
        );
    }

    fn update_controls(&self, hwnd: HWND) {
        let menu = self.layout.menu(hwnd);
        if !menu.is_null() {
            self.layout.update_menu(hwnd, menu);
            exchange::check_size(menu, self.size.get());
            self.check_display_menu(menu);
            self.actions.update_menu(menu, self.switching.get(), true);
        }
        self.update_bar(hwnd);
    }
    fn toggle_predictive_move(&self, hwnd: HWND) {
        let enabled = !self.predictive_move.get();
        self.predictive_move.set(enabled);
        if !enabled {
            let pending = self.move_repaint_pending.replace(false);
            self.move_bounds.set(None);
            // Keep projecting set until paint consumes the transition. The GPU
            // scene and scaled caches must return to the authoritative desktop
            // even when the server has no more damage to send.
            // SAFETY: the UI thread owns both timers and holds no paint borrows.
            unsafe {
                KillTimer(hwnd, MOVE_EXPIRES);
                KillTimer(hwnd, MOVE_REPAINT);
                if self.projecting.get() || pending {
                    self.reset_d3d_dirty();
                    InvalidateRect(hwnd, null(), 0);
                    UpdateWindow(hwnd);
                }
            }
        } else if self.anchor.get().is_some() {
            // SAFETY: repaint the current drag on this viewer's UI thread.
            unsafe {
                InvalidateRect(hwnd, null(), 0);
            }
        }
        self.update_controls(hwnd);
        if launcher::save_predictive_move(enabled).is_err() {
            self.show_display_notice(
                hwnd,
                launcher::tr(
                    "Window move preference applies to this viewer only",
                    "未能保存拖动预测偏好，仅本窗口生效",
                ),
            );
        }
    }

    fn command(&self, hwnd: HWND, id: usize) {
        if id == exchange::PREDICTIVE_MOVE {
            self.toggle_predictive_move(hwnd);
            return;
        }
        self.release(hwnd);
        // SAFETY: commands here always run on the active window's UI thread.
        unsafe {
            ReleaseCapture();
        }
        match id {
            exchange::READ_ONLY | exchange::SHARE_INPUT => {
                let next = if id == exchange::READ_ONLY {
                    ShadowAccess::ViewOnly
                } else {
                    ShadowAccess::SharedInput
                };
                if self.access.get().is_some_and(|old| old != next) && !self.switching.replace(true)
                {
                    *ffi::lock_unpoison(&self.shared.change_access) = Some(next);
                }
            }
            exchange::FOLLOW | exchange::RESIZE | exchange::SIZE_FIRST..=exchange::SIZE_LAST
                if self.access.get().is_some() =>
            {
                return;
            }
            exchange::DISCONNECT => unsafe {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            },
            exchange::CONN_INFO => {
                self.show_connection_info(hwnd);
            }
            exchange::SEND_F8 => self.send_chord(&[], x11_key::F8),
            exchange::SEND_ALT_TAB => self.send_chord(&[x11_key::LALT], x11_key::TAB),
            exchange::REMOTE_F4 => self.send_chord(&[x11_key::LALT], x11_key::F4),
            exchange::SEND_SUPER => self.send_chord(&[], x11_key::LWIN),
            exchange::SEND_CAD => {
                self.send_chord(&[x11_key::LCTRL, x11_key::LALT], x11_key::DELETE)
            }
            exchange::SEND_PRINT => self.send_chord(&[], x11_key::SYSRQ),
            exchange::PINYIN => self.send_chord(&[x11_key::LCTRL], x11_key::SPACE),
            exchange::WINDOWED | exchange::FULLSCREEN | exchange::SPAN => {
                if id != self.layout.window_mode() {
                    self.bar.hide();
                    let notice = self.layout.set_window_mode(hwnd, id);
                    self.sync_keyboard_hook(hwnd);
                    if let Some(text) = notice {
                        self.show_display_notice(hwnd, text);
                    } else {
                        self.update_bar(hwnd);
                    }
                }
            }
            exchange::MONITOR_FIRST..=exchange::MONITOR_LAST => {
                self.bar.hide();
                let (notice, stale) = self
                    .layout
                    .toggle_monitor(hwnd, id - exchange::MONITOR_FIRST);
                self.sync_keyboard_hook(hwnd);
                if stale {
                    let menu = self.layout.menu(hwnd);
                    if !menu.is_null() {
                        exchange::refresh_monitors_menu(menu, &self.actions);
                    }
                }
                if let Some(text) = notice {
                    self.show_display_notice(hwnd, text);
                } else {
                    self.update_bar(hwnd);
                }
            }
            exchange::FIT => self.set_scale(hwnd, Scale::Fit),
            exchange::NATIVE => self.set_scale(hwnd, Scale::Percent(100)),
            exchange::ZOOM_FIRST..=exchange::ZOOM_LAST => {
                let percent = exchange::ZOOMS[id - exchange::ZOOM_FIRST];
                self.set_scale(hwnd, Scale::Percent(percent));
            }
            exchange::FOLLOW => {
                let scale = if self.layout.scale() == Scale::Follow {
                    Scale::Fit
                } else {
                    Scale::Follow
                };
                self.set_scale(hwnd, scale);
            }
            exchange::RESIZE => {
                // Hide any local scrollbars before measuring the client area.
                self.set_scale(hwnd, Scale::Fit);
                self.match_window(hwnd);
            }
            exchange::SIZE_FIRST..=exchange::SIZE_LAST => {
                if self.layout.scale() == Scale::Follow {
                    self.set_scale(hwnd, Scale::Fit);
                }
                if let Some(size) = exchange::preset(id) {
                    self.resize(hwnd, size);
                }
            }
            exchange::DIRTY => {
                self.dirty.set(!self.dirty.get());
                *self.scaled_dirty.borrow_mut() = None;
                self.reset_d3d_dirty();
                // A mode change always starts with a complete exposure. The
                // streaming thread can keep accumulating damage concurrently.
                unsafe {
                    InvalidateRect(hwnd, null(), 0);
                }
                self.actions.status(
                    hwnd,
                    if self.dirty.get() {
                        launcher::tr("Repainting changed regions", "局部脏区重绘")
                    } else {
                        launcher::tr("Full repaint", "整屏重绘")
                    },
                );
            }
            exchange::RENDER_AUTO | exchange::RENDER_D3D11 | exchange::RENDER_GDI => {
                let pref = match id {
                    exchange::RENDER_D3D11 => d3d11::RenderPreference::D3d11,
                    exchange::RENDER_GDI => d3d11::RenderPreference::Gdi,
                    _ => d3d11::RenderPreference::Auto,
                };
                let summary = {
                    let mut r = self.renderer.borrow_mut();
                    r.set_preference(pref);
                    r.summary()
                };
                self.gdi_status.set(gdi::Status::default());
                self.paint_state.set(PaintState::First);
                *self.scaled_dirty.borrow_mut() = None;
                self.reset_d3d_dirty();
                unsafe {
                    InvalidateRect(hwnd, null(), 0);
                }
                let prefix = launcher::tr("Renderer", "图形呈现");
                self.actions.status(hwnd, &format!("{prefix}: {summary}"));
            }
            other => {
                self.sync_keyboard_hook(hwnd);
                self.actions.start(hwnd, other);
                self.sync_keyboard_hook(hwnd);
            }
        }
        self.update_controls(hwnd);
    }
    fn point(&self, hwnd: HWND, lp: LPARAM, screen: bool) -> bool {
        let mut pt = POINT {
            x: lp as i16 as i32,
            y: (lp >> 16) as i16 as i32,
        };
        if screen {
            // SAFETY: pt is initialized; hwnd belongs to this thread.
            unsafe {
                ScreenToClient(hwnd, &mut pt);
            }
        }
        if let Some(m) = self
            .viewport(hwnd)
            .and_then(|v| v.point(pt.x, pt.y, self.held.get() != 0))
        {
            if let Input::Motion { x, y } = m {
                self.pointer.set((x, y));
                if self.predictive_move.get()
                    && self.anchor.get().is_some()
                    && (self.projecting.get()
                        || self.shared.damage.try_lock().is_ok_and(|d| {
                            d.interactive
                                .is_some_and(|(_, _, at)| at.elapsed() < MAX_AGE)
                        }))
                {
                    // SAFETY: InvalidateRect copies the client coordinates.
                    // The paint handler adds the latest confirmed bounds.
                    let previous = self.move_bounds.get();
                    unsafe {
                        InvalidateRect(
                            hwnd,
                            previous.as_ref().map_or(null(), std::ptr::from_ref),
                            0,
                        );
                    }
                }
            }
            self.event(m);
            true
        } else {
            false
        }
    }

    fn reset_d3d_dirty(&self) {
        *self.d3d_dirty.borrow_mut() = None;
        *self.d3d_root_dirty.borrow_mut() = None;
        *self.d3d_layer_dirty.borrow_mut() = None;
    }

    fn merge_d3d_rects(slot: &RefCell<Option<Vec<Rect>>>, incoming: Option<&[Rect]>) {
        let mut guard = slot.borrow_mut();
        match incoming {
            Some(rects) => {
                if let Some(existing) = guard.as_mut() {
                    if existing.len() + rects.len() <= 64 {
                        existing.extend_from_slice(rects);
                    } else {
                        *guard = None;
                    }
                }
            }
            None => *guard = None,
        }
    }

    fn invalidate_updates(&self, hwnd: HWND) {
        // Release the accumulator before calling user32. The next committed
        // frame can immediately start a new batch, even during a repaint.
        let v = self.viewport(hwnd);
        let mapped = if self.dirty.get() && self.actions.reconnect_banner().is_empty() {
            v.and_then(|vp| {
                let mut batch = self.shared.damage.lock().ok()?.take_pending();
                if self.renderer.borrow().is_ready() {
                    Self::merge_d3d_rects(&self.d3d_dirty, batch.source_rects(vp.source));
                    let root_rects = batch.root_source_rects(vp.source);
                    let root_full = root_rects.is_none();
                    Self::merge_d3d_rects(&self.d3d_root_dirty, root_rects);
                    let layer_updates = batch.take_layer_dirty();
                    let mut layer_slot = self.d3d_layer_dirty.borrow_mut();
                    if root_full {
                        *layer_slot = None;
                    } else if let Some(map) = layer_slot.as_mut() {
                        for ld in layer_updates {
                            match map.get_mut(&ld.handle.id) {
                                Some((generation, rects))
                                    if *generation == ld.handle.generation =>
                                {
                                    match (rects.as_mut(), ld.rects) {
                                        (Some(existing), Some(incoming))
                                            if existing.len() + incoming.len() <= 64 =>
                                        {
                                            existing.extend(incoming);
                                        }
                                        _ => *rects = None,
                                    }
                                }
                                _ => {
                                    map.insert(ld.handle.id, (ld.handle.generation, ld.rects));
                                }
                            }
                        }
                        if map.len() > MAX_LAYERS {
                            *layer_slot = None;
                        }
                    }
                } else {
                    self.reset_d3d_dirty();
                }
                batch.take_scaled(vp)
            })
        } else {
            if let Ok(mut d) = self.shared.damage.lock() {
                d.clear_pending();
            }
            self.reset_d3d_dirty();
            None
        };
        let partial = match mapped {
            Some((dst_rects, client_rects)) => {
                let mut slot = self.scaled_dirty.borrow_mut();
                if let Some(existing) = slot.as_mut() {
                    if existing.len() + dst_rects.len() <= 32 {
                        existing.extend(dst_rects);
                    } else {
                        *slot = None;
                    }
                }
                Some(client_rects)
            }
            None => {
                *self.scaled_dirty.borrow_mut() = None;
                None
            }
        };
        // SAFETY: these are client coordinates, copied during InvalidateRect.
        unsafe {
            if let Some(rects) = partial {
                for r in rects {
                    let bounds = RECT {
                        left: r.x,
                        top: r.y,
                        right: r.x + r.size.w as i32,
                        bottom: r.y + r.size.h as i32,
                    };
                    if InvalidateRect(hwnd, &bounds, 0) == 0 {
                        InvalidateRect(hwnd, null(), 0);
                        break;
                    }
                }
            } else {
                InvalidateRect(hwnd, null(), 0);
            }
        }
    }

    fn paint(&self, hwnd: HWND) {
        if self.move_repaint_pending.replace(false) {
            // SAFETY: this window owns the one-shot redraw request.
            unsafe {
                KillTimer(hwnd, MOVE_REPAINT);
            }
        }
        // Drain any frames already committed into `shared.damage` before
        // BeginPaint so `scaled_dirty` and `ps.rcPaint` match `active_desktop`.
        self.invalidate_updates(hwnd);
        // The temporary scene is separate from dirty tracking. Redraw on
        // entry and exit even if no network frame has arrived in between.
        let now = Instant::now();
        let mut hint = self
            .anchor
            .get()
            .filter(|_| self.predictive_move.get())
            .and_then(|a| {
                let h = self.shared.damage.lock().ok()?.interactive?;
                (now.saturating_duration_since(h.2) < MAX_AGE
                    && !self.resizing.get()
                    && !self.read_only()
                    && self.actions.reconnect_banner().is_empty())
                .then_some((a, h))
            });
        // SAFETY: this UI-thread timer only invalidates our own HWND. A lost
        // timer must not strand a projected frame on an otherwise idle screen.
        unsafe {
            if let Some((_, (_, _, at))) = hint {
                let left = (MAX_AGE - now.duration_since(at)).as_millis() as u32 + 1;
                if SetTimer(hwnd, MOVE_EXPIRES, left, None) == 0 {
                    hint = None;
                }
            }
        }
        let active_desktop = ffi::lock_unpoison(&self.shared.active_desktop).clone();
        let was_projecting = self.projecting.replace(hint.is_some());
        let recompose = was_projecting || hint.is_some();
        if recompose {
            self.scaled.borrow_mut().clear();
            *self.scaled_dirty.borrow_mut() = None;
            // Native GDI needs only the old and new motion ranges, plus
            // any unrelated damage already invalidated by the receiver.
            // Scaled caches, GPU transitions and expiry get a full redraw.
            let bounds = hint.and_then(|(a, _)| {
                let v = self.viewport(hwnd)?;
                if !self.dirty.get() || !unscaled(v) || self.renderer.borrow().is_ready() {
                    return None;
                }
                let guard = active_desktop.try_read().ok()?;
                let r = a.redraw_bounds(&guard)?;
                Some(RECT {
                    left: v.left + r.x,
                    top: v.top + r.y,
                    right: v.left + r.x + r.size.w as i32,
                    bottom: v.top + r.y + r.size.h as i32,
                })
            });
            let previous = self.move_bounds.replace(bounds);
            // SAFETY: client coordinates copied synchronously before BeginPaint.
            unsafe {
                if let (Some(old), Some(new)) = (previous, bounds)
                    && InvalidateRect(hwnd, &old, 0) != 0
                    && InvalidateRect(hwnd, &new, 0) != 0
                {
                    // Both positions are covered by the update region.
                } else {
                    InvalidateRect(hwnd, null(), 0);
                }
            }
        }
        // A receiver commit can race BeginPaint. Read its matching hint
        // while holding the same desktop guard used to draw the scene.
        let project = |d: &Desktop| {
            let (a, _) = hint?;
            let h = self.shared.damage.lock().ok()?.interactive?;
            a.project(d, self.pointer.get(), h, Instant::now())
        };
        let begin = self.shared.log.as_ref().map(|_| Instant::now());
        let mut drawn = None;
        let mut presented = None;
        let mut paint_failed = false;
        // SAFETY: BeginPaint and EndPaint are paired on WM_PAINT. We hold the
        // Desktop RwLock read guard only long enough to copy/resample the visible
        // viewport rectangle and drop it before invoking GDI.
        unsafe {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let dc = BeginPaint(hwnd, &mut ps);
            if !dc.is_null() {
                let bg = GetStockObject(BLACK_BRUSH);
                let mut cr: RECT = std::mem::zeroed();
                let has_cr = GetClientRect(hwnd, &mut cr) != 0;
                if let Some(v) = self.viewport(hwnd) {
                    // Centering a one-pixel surplus leaves a zero origin.
                    // Clear the exposed part of each margin independently.
                    let p = ps.rcPaint;
                    let banner_active = !self.actions.reconnect_banner().is_empty();
                    let (vp_x, vp_y, vp_w, vp_h) = if has_cr {
                        let vx0 = (-v.left).clamp(0, v.width);
                        let vy0 = (-v.top).clamp(0, v.height);
                        let vx1 = (cr.right - v.left).clamp(vx0, v.width);
                        let vy1 = (cr.bottom - v.top).clamp(vy0, v.height);
                        (vx0, vy0, vx1 - vx0, vy1 - vy0)
                    } else {
                        (0, 0, v.width.max(0), v.height.max(0))
                    };

                    let mut have_frame = false;
                    let mut frame_no = 0u64;
                    let mut unscaled_rect = None;
                    let mut native_stride = None;
                    let mut scaled_ready = false;
                    let mut d3d_drawn = None;

                    let allow_d3d = !(banner_active && !self.layout.fullscreen());
                    if !allow_d3d {
                        self.renderer.borrow_mut().detach_swapchain();
                    } else if has_cr
                        && cr.right > 0
                        && cr.bottom > 0
                        && self.renderer.borrow_mut().ensure_ready()
                    {
                        let mut d3d_err = None;
                        let mut d3d_uploaded = 0u32;
                        let has_preview = active_desktop
                            .read()
                            .ok()
                            .is_some_and(|g| g.has_preview_overlay());
                        let preview_transition = has_preview != self.d3d_preview_active.get();
                        let (scene_dirty, root_dirty, layer_dirty) = if self.dirty.get() {
                            let scene_dirty = self.d3d_dirty.borrow_mut().replace(Vec::new());
                            let root_dirty = self.d3d_root_dirty.borrow_mut().replace(Vec::new());
                            let layer_map =
                                self.d3d_layer_dirty.borrow_mut().replace(BTreeMap::new());
                            let layer_dirty = layer_map.map(|map| {
                                map.into_iter()
                                    .map(|(id, (generation, rects))| LayerDirty {
                                        handle: Handle { id, generation },
                                        rects,
                                    })
                                    .collect::<Vec<_>>()
                            });
                            (scene_dirty, root_dirty, layer_dirty)
                        } else {
                            self.reset_d3d_dirty();
                            (None, None, None)
                        };
                        if has_preview {
                            if let Ok(mut guard) = active_desktop.write() {
                                let stamp = guard.stamp();
                                let rev = guard.visible_revision();
                                if let Some((size, pixels)) = guard.composited_bgra()
                                    && size == v.source
                                {
                                    have_frame = true;
                                    frame_no = stamp.frame;
                                    {
                                        let mut pb = self.paint_buf.borrow_mut();
                                        pb.clear();
                                        pb.shrink_to_fit();
                                    }
                                    self.scaled.borrow_mut().clear();
                                    *self.scaled_dirty.borrow_mut() = None;
                                    let mut renderer = self.renderer.borrow_mut();
                                    renderer.clear_active_scene();
                                    if preview_transition {
                                        renderer.invalidate_full_stamp();
                                        self.d3d_preview_active.set(true);
                                    }
                                    let up_root = if preview_transition {
                                        None
                                    } else {
                                        scene_dirty.as_deref()
                                    };
                                    let up_scene = if preview_transition {
                                        None
                                    } else {
                                        scene_dirty.as_deref()
                                    };
                                    match renderer.upload_desktop(
                                        size,
                                        pixels,
                                        (stamp.epoch, rev),
                                        up_root,
                                        up_scene,
                                    ) {
                                        Ok(n) => d3d_uploaded = n,
                                        Err(err) => d3d_err = Some(err),
                                    }
                                }
                                drop(guard);
                            }
                        } else if let Ok(guard) = active_desktop.read() {
                            if let Some((size, pixels)) = guard.image()
                                && size == v.source
                            {
                                have_frame = true;
                                frame_no = guard.stamp().frame;
                                {
                                    let mut pb = self.paint_buf.borrow_mut();
                                    pb.clear();
                                    pb.shrink_to_fit();
                                }
                                self.scaled.borrow_mut().clear();
                                *self.scaled_dirty.borrow_mut() = None;
                                let stamp = guard.stamp();
                                let rev = guard.visible_revision();
                                let mut renderer = self.renderer.borrow_mut();
                                if preview_transition {
                                    renderer.invalidate_full_stamp();
                                    self.d3d_preview_active.set(false);
                                }
                                let up_root = if preview_transition {
                                    None
                                } else {
                                    root_dirty.as_deref()
                                };
                                let up_scene = if preview_transition {
                                    None
                                } else {
                                    scene_dirty.as_deref()
                                };
                                let up_layers = if preview_transition {
                                    None
                                } else {
                                    layer_dirty.as_deref()
                                };
                                match renderer.upload_desktop(
                                    size,
                                    pixels,
                                    (stamp.epoch, rev),
                                    up_root,
                                    up_scene,
                                ) {
                                    Ok(n) => {
                                        d3d_uploaded = n;
                                        match renderer.sync_layers(stamp.epoch, &guard, up_layers) {
                                            Ok(ln) => {
                                                d3d_uploaded = d3d_uploaded.saturating_add(ln);
                                                if recompose {
                                                    renderer.present_move(project(&guard));
                                                }
                                            }
                                            Err(err) => d3d_err = Some(err),
                                        }
                                    }
                                    Err(err) => d3d_err = Some(err),
                                }
                            }
                            drop(guard);
                        }
                        if d3d_err.is_none() && have_frame {
                            let paint_rect =
                                (p.right > p.left && p.bottom > p.top).then_some(Rect {
                                    x: p.left,
                                    y: p.top,
                                    size: Size {
                                        w: (p.right - p.left) as u32,
                                        h: (p.bottom - p.top) as u32,
                                    },
                                });
                            match self.renderer.borrow_mut().present(
                                hwnd,
                                cr.right as u32,
                                cr.bottom as u32,
                                v,
                                vp_x,
                                vp_y,
                                vp_w,
                                vp_h,
                                paint_rect,
                            ) {
                                Err(err) => d3d_err = Some(err),
                                Ok(d3d11::PresentStatus::WaitTimeout) => {
                                    self.d3d_wait_retry.set(true);
                                    SetTimer(hwnd, RETRY_PAINT, 16, None);
                                    d3d_drawn =
                                        Some((frame_no, false, 0, timing::Presenter::D3d11));
                                }
                                Ok(d3d11::PresentStatus::Presented(visible)) => {
                                    if self.d3d_wait_retry.replace(false) {
                                        KillTimer(hwnd, RETRY_PAINT);
                                    }
                                    presented = Some(visible);
                                    let sampled = if !self.dirty.get() {
                                        v.source.w.saturating_mul(v.source.h)
                                    } else if d3d_uploaded > 0 {
                                        d3d_uploaded
                                    } else {
                                        source_clip(v, p.left, p.top, p.right, p.bottom)
                                            .map_or(1, |r| r.size.w.saturating_mul(r.size.h))
                                    };
                                    d3d_drawn = Some((
                                        frame_no,
                                        visible,
                                        sampled,
                                        timing::Presenter::D3d11,
                                    ));
                                }
                            }
                        }
                        if let Some(err) = d3d_err {
                            self.d3d_wait_retry.set(false);
                            self.d3d_preview_active.set(false);
                            self.renderer.borrow_mut().handle_runtime_error(err);
                            self.reset_d3d_dirty();
                            *self.scaled_dirty.borrow_mut() = None;
                            have_frame = false;
                        }
                    }

                    if let Some(ok) = d3d_drawn {
                        drawn = Some(ok);
                    } else {
                        let has_scene = active_desktop
                            .read()
                            .ok()
                            .is_some_and(|g| !g.scene().is_empty() || g.has_preview_overlay());
                        let mut handle_gdi_frame =
                            |size: Size, pixels: &[u8], stamp: xb_protocol::Stamp, rev: u64| {
                                if size != v.source {
                                    return;
                                }
                                have_frame = true;
                                frame_no = stamp.frame;
                                if unscaled(v) {
                                    self.scaled.borrow_mut().clear();
                                    *self.scaled_dirty.borrow_mut() = None;
                                    let partial = self.dirty.get() && !banner_active;
                                    let clip = if partial {
                                        source_clip(v, p.left, p.top, p.right, p.bottom)
                                    } else {
                                        None
                                    };
                                    let rect = clip.unwrap_or(Rect {
                                        x: vp_x,
                                        y: vp_y,
                                        size: Size {
                                            w: vp_w as u32,
                                            h: vp_h as u32,
                                        },
                                    });
                                    let rx = rect.x.max(0) as usize;
                                    let ry = rect.y.max(0) as usize;
                                    let rw = (rect.size.w as usize).min(size.w as usize - rx);
                                    let rh = (rect.size.h as usize).min(size.h as usize - ry);
                                    if rw > 0 && rh > 0 {
                                        let src_stride = size.w as usize * 4;
                                        let dst_stride = rw * 4;
                                        let mut buf = self.paint_buf.borrow_mut();
                                        buf.resize(dst_stride * rh, 0);
                                        for row in 0..rh {
                                            let s = (ry + row) * src_stride + rx * 4;
                                            let d = row * dst_stride;
                                            buf[d..d + dst_stride]
                                                .copy_from_slice(&pixels[s..s + dst_stride]);
                                        }
                                        unscaled_rect = Some(Rect {
                                            x: rx as i32,
                                            y: ry as i32,
                                            size: Size {
                                                w: rw as u32,
                                                h: rh as u32,
                                            },
                                        });
                                    }
                                } else if vp_w > 0 && vp_h > 0 {
                                    {
                                        let mut pb = self.paint_buf.borrow_mut();
                                        pb.clear();
                                        pb.shrink_to_fit();
                                    }
                                    let dirty_rects =
                                        self.scaled_dirty.borrow_mut().replace(Vec::new());
                                    let mut scaler = self.scaled.borrow_mut();
                                    let scaled_buf = scaler.resample_viewport(
                                        size,
                                        pixels,
                                        (stamp.epoch, rev),
                                        v.width as u32,
                                        v.height as u32,
                                        vp_x as u32,
                                        vp_y as u32,
                                        vp_w as u32,
                                        vp_h as u32,
                                        dirty_rects.as_deref(),
                                    );
                                    scaled_ready = !scaled_buf.is_empty();
                                }
                            };
                        if !has_scene {
                            // Zero-copy fast path when no compositing layers are active.
                            if let Ok(guard) = active_desktop.read() {
                                if let Some((size, pixels)) = guard.image() {
                                    handle_gdi_frame(
                                        size,
                                        pixels,
                                        guard.stamp(),
                                        guard.visible_revision(),
                                    );
                                }
                                // Explicitly release Desktop RwLock read guard before any GDI call.
                                drop(guard);
                            }
                        } else if let Ok(mut guard) = active_desktop.write() {
                            let stamp = guard.stamp();
                            let rev = guard.visible_revision();
                            if let Some(scene) = project(&guard) {
                                // Compose directly into the reusable DIB. Its scanlines
                                // span the desktop, even when GDI only needs a subrange.
                                if unscaled(v)
                                    && vp_w == v.width
                                    && vp_h == v.height
                                    && guard.image().is_some_and(|(size, _)| size == v.source)
                                {
                                    let mut buf = self.paint_buf.borrow_mut();
                                    if let Some(size) = guard.present_scene_into(&scene, &mut buf) {
                                        have_frame = true;
                                        frame_no = stamp.frame;
                                        unscaled_rect = Some(
                                            source_clip(v, p.left, p.top, p.right, p.bottom)
                                                .unwrap_or(size.full()),
                                        );
                                        native_stride = Some(size.w);
                                    }
                                } else if let Some((size, pixels)) = guard.present_scene(&scene) {
                                    handle_gdi_frame(size, &pixels, stamp, rev);
                                }
                            } else if let Some((size, pixels)) = guard.composited_bgra() {
                                handle_gdi_frame(size, pixels, stamp, rev);
                            }
                            // Explicitly release Desktop RwLock write guard before any GDI call.
                            drop(guard);
                        }
                    }

                    if drawn.is_some() {
                        // D3D11 already presented the complete backbuffer.
                    } else if have_frame {
                        for band in [
                            RECT {
                                right: p.right.min(v.left),
                                ..p
                            },
                            RECT {
                                left: p.left.max(v.left + v.width),
                                ..p
                            },
                            RECT {
                                bottom: p.bottom.min(v.top),
                                ..p
                            },
                            RECT {
                                top: p.top.max(v.top + v.height),
                                ..p
                            },
                        ] {
                            if band.left < band.right && band.top < band.bottom {
                                FillRect(dc, &band, bg);
                            }
                        }
                        let mut status = self.gdi_status.get();
                        let mut draw = |dib: gdi::Dib<'_>| {
                            let ok = dib.draw(dc, &mut status);
                            drawn = Some((
                                frame_no,
                                ok,
                                dib.dst.size.w * dib.dst.size.h,
                                timing::Presenter::Gdi,
                            ));
                            if ok {
                                presented = Some(true);
                            } else {
                                paint_failed = true;
                            }
                        };
                        if let Some(rect) = unscaled_rect {
                            let (stride, start, src_x) = match native_stride {
                                Some(w) => (w, rect.y as usize * w as usize * 4, rect.x),
                                None => (rect.size.w, 0, 0),
                            };
                            let end = start + rect.size.h as usize * stride as usize * 4;
                            draw(gdi::Dib {
                                pixels: &self.paint_buf.borrow()[start..end],
                                stride_px: stride as i32,
                                src_x,
                                dst: Rect {
                                    x: v.left + rect.x,
                                    y: v.top + rect.y,
                                    size: rect.size,
                                },
                            });
                        } else if scaled_ready && vp_w > 0 && vp_h > 0 {
                            let scaler = self.scaled.borrow();
                            let dst_x = v.left + vp_x;
                            let dst_y = v.top + vp_y;
                            let (x0, y0, x1, y1) = if self.dirty.get() && !banner_active {
                                (
                                    (p.left - dst_x).clamp(0, vp_w),
                                    (p.top - dst_y).clamp(0, vp_h),
                                    (p.right - dst_x).clamp(0, vp_w),
                                    (p.bottom - dst_y).clamp(0, vp_h),
                                )
                            } else {
                                (0, 0, vp_w, vp_h)
                            };
                            if x1 > x0 && y1 > y0 {
                                let stride = vp_w as usize * 4;
                                draw(gdi::Dib {
                                    pixels: &scaler.output()
                                        [y0 as usize * stride..y1 as usize * stride],
                                    stride_px: vp_w,
                                    src_x: x0,
                                    dst: Rect {
                                        x: dst_x + x0,
                                        y: dst_y + y0,
                                        size: Size {
                                            w: (x1 - x0) as u32,
                                            h: (y1 - y0) as u32,
                                        },
                                    },
                                });
                            }
                        }
                        self.gdi_status.set(status);
                    } else {
                        FillRect(dc, &ps.rcPaint, bg);
                    }
                } else {
                    FillRect(dc, &ps.rcPaint, bg);
                }

                // In windowed mode, render an unobtrusive top reconnect banner over
                // the preserved desktop frame (fullscreen uses the layered Capsule).
                let rec = self.actions.reconnect_banner();
                if !rec.is_empty() && !self.layout.fullscreen() {
                    let mut cr: RECT = std::mem::zeroed();
                    if GetClientRect(hwnd, &mut cr) != 0 && cr.right > 80 {
                        let dpi = (GetDpiForWindow(hwnd) as i32).max(96);
                        let px = |n: i32| (n * dpi + 48) / 96;
                        let pill_w = px(420).min(cr.right - px(24)).max(px(160));
                        let pill_h = px(34);
                        let left = (cr.right - pill_w) / 2;
                        let top = px(10);
                        let brush = CreateSolidBrush(0x0018478b);
                        let pen = CreatePen(PS_SOLID, 1, 0x00c7dd57);
                        let face = if launcher::zh() {
                            launcher::chinese_face().unwrap_or("Segoe UI")
                        } else {
                            "Segoe UI"
                        };
                        let font = CreateFontW(
                            -px(14),
                            0,
                            0,
                            0,
                            600,
                            0,
                            0,
                            0,
                            DEFAULT_CHARSET.into(),
                            0,
                            0,
                            CLEARTYPE_QUALITY.into(),
                            0,
                            wide(face).as_ptr(),
                        );
                        let old_brush = SelectObject(dc, brush);
                        let old_pen = SelectObject(dc, pen);
                        let old_font = SelectObject(dc, font);
                        RoundRect(dc, left, top, left + pill_w, top + pill_h, px(14), px(14));
                        SetBkMode(dc, TRANSPARENT as i32);
                        SetTextColor(dc, 0x00ffffff);
                        let mut tr_rect = RECT {
                            left: left + px(12),
                            top,
                            right: left + pill_w - px(12),
                            bottom: top + pill_h,
                        };
                        DrawTextW(
                            dc,
                            wide(&rec).as_ptr(),
                            -1,
                            &mut tr_rect,
                            DT_NOPREFIX | DT_SINGLELINE | DT_CENTER | DT_VCENTER | DT_END_ELLIPSIS,
                        );
                        SelectObject(dc, old_font);
                        SelectObject(dc, old_pen);
                        SelectObject(dc, old_brush);
                        if !font.is_null() {
                            DeleteObject(font);
                        }
                        if !pen.is_null() {
                            DeleteObject(pen);
                        }
                        if !brush.is_null() {
                            DeleteObject(brush);
                        }
                    }
                }
            } else {
                paint_failed = true;
            }
            EndPaint(hwnd, &ps);
        }
        // A partial update cannot confirm (or repair) a whole desktop. Keep
        // the confirmation timer armed even if other dirty rectangles arrive.
        let before = self.paint_state.get();
        let after = if paint_failed {
            before.after_gdi_failure()
        } else if let Some(visible) = presented {
            before.after_present(visible)
        } else {
            before
        };
        if after != before {
            self.paint_state.set(after);
            // SAFETY: timer owned and dispatched by this HWND's UI thread.
            unsafe {
                match after {
                    PaintState::Visible | PaintState::Exhausted => {
                        KillTimer(hwnd, RETRY_PAINT);
                    }
                    _ => {
                        SetTimer(hwnd, RETRY_PAINT, 200, None);
                    }
                }
            }
        }
        if let (Some(log), Some(begin), Some((frame, success, sampled, presenter))) =
            (&self.shared.log, begin, drawn)
        {
            log.draw(frame, begin, success, sampled, presenter);
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    ffi::callback_guard(0, || {
        // SAFETY: the owner holds Box<Window> until after WM_NCDESTROY. Only
        // shared references and interior mutability are used across re-entry.
        unsafe {
            if msg == WM_NCCREATE {
                let cs = &*(lp as *const CREATESTRUCTW);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            }
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Window;
            if ptr.is_null() {
                return DefWindowProcW(hwnd, msg, wp, lp);
            }
            let w = &*ptr;
            if w.actions.labels.handle(msg, lp) {
                return 1;
            }
            match msg {
                WM_COMMAND if lp == 0 => {
                    w.command(hwnd, wp & 0xffff);
                    0
                }
                OPEN_F8_MENU => {
                    w.open_f8_menu(hwnd);
                    0
                }
                HOOK_KEY => {
                    if let Ok(code) = u8::try_from(wp) {
                        w.event(Input::Key {
                            code,
                            down: lp != 0,
                        });
                    }
                    0
                }
                BASELINE_READY => {
                    KillTimer(hwnd, RETRY_PAINT);
                    w.d3d_wait_retry.set(false);
                    w.d3d_preview_active.set(false);
                    w.paint_state.set(PaintState::First);
                    w.gdi_status.set(gdi::Status::default());
                    if let Some(dlp) = ffi::lock_unpoison(&w.shared.reconnected_dlp).take() {
                        w.dlp.set(dlp);
                        w.actions.set_dlp(hwnd, dlp);
                    }
                    if let Some(ticket) = ffi::lock_unpoison(&w.shared.reconnected_ticket).take() {
                        w.actions.set_ticket(hwnd, ticket);
                    }
                    let access = *ffi::lock_unpoison(&w.shared.live_access);
                    w.access.set(access);
                    w.switching.set(false);
                    w.resizing.set(false);
                    w.pending.set(None);
                    w.actions.set_reconnect_banner(hwnd, String::new());
                    *w.scaled_dirty.borrow_mut() = None;
                    w.reset_d3d_dirty();
                    w.sync_locks();
                    w.update_controls(hwnd);
                    InvalidateRect(hwnd, null(), 0);
                    0
                }
                RECONNECT_STATUS => {
                    // The old attachment is gone. Stop the subscription
                    // before it retries an obsolete ticket every second
                    // while the new baseline is crossing a slow link.
                    w.actions.set_ticket(hwnd, None);
                    w.release(hwnd);
                    ReleaseCapture();
                    let text = ffi::lock_unpoison(&w.shared.reconnect_banner).clone();
                    w.actions.set_reconnect_banner(hwnd, text);
                    w.update_controls(hwnd);
                    InvalidateRect(hwnd, null(), 0);
                    0
                }
                WM_CLIPBOARDUPDATE => {
                    w.actions.on_clipboard_update(hwnd);
                    0
                }
                exchange::READY => {
                    w.sync_keyboard_hook(hwnd);
                    w.actions.finish(hwnd);
                    w.sync_keyboard_hook(hwnd);
                    w.update_controls(hwnd);
                    0
                }
                WM_TIMER if wp == exchange::PROGRESS => {
                    w.actions.progress(hwnd);
                    w.update_bar(hwnd);
                    0
                }
                ASSIST_READY => {
                    w.assistance(hwnd);
                    0
                }
                SIZE_READY => {
                    w.resized(hwnd);
                    0
                }
                WM_TIMER if wp == SIZE_SETTLED => {
                    KillTimer(hwnd, SIZE_SETTLED);
                    if w.layout.scale() == Scale::Follow {
                        w.match_window(hwnd);
                    }
                    0
                }
                WM_TIMER if wp == MOVE_EXPIRES => {
                    KillTimer(hwnd, MOVE_EXPIRES);
                    if w.projecting.get() {
                        InvalidateRect(hwnd, null(), 0);
                    }
                    0
                }
                WM_TIMER if wp == RETRY_PAINT => {
                    if w.d3d_wait_retry.replace(false) {
                        KillTimer(hwnd, RETRY_PAINT);
                        InvalidateRect(hwnd, null(), 0);
                        return 0;
                    }
                    let state = w.paint_state.get();
                    if state == PaintState::Occluded
                        && !w.shared.minimized.load(Ordering::Acquire)
                        && !w.renderer.borrow_mut().resume_after_occlusion()
                    {
                        return 0;
                    }
                    KillTimer(hwnd, RETRY_PAINT);
                    if let Some(next) = state.timer_fired() {
                        w.paint_state.set(next);
                        *w.scaled_dirty.borrow_mut() = None;
                        w.reset_d3d_dirty();
                        InvalidateRect(hwnd, null(), 0);
                    }
                    0
                }
                WM_HSCROLL | WM_VSCROLL if lp == 0 => {
                    w.layout.scroll(hwnd, msg == WM_HSCROLL, wp);
                    0
                }
                WM_DISPLAYCHANGE => {
                    w.bar.hide();
                    let notice = w.layout.reframe_with_notice(hwnd);
                    let menu = w.layout.menu(hwnd);
                    if !menu.is_null() {
                        exchange::refresh_monitors_menu(menu, &w.actions);
                    }
                    w.update_controls(hwnd);
                    if let Some(text) = notice {
                        w.show_display_notice(hwnd, text);
                    } else {
                        w.update_bar(hwnd);
                    }
                    0
                }
                WM_PAINT => {
                    w.paint(hwnd);
                    0
                }
                WM_ERASEBKGND => 1,
                WM_SETCURSOR if (lp as u32 & 0xffff) == HTCLIENT && w.show_cursor_here(hwnd) => 1,
                CURSOR_READY => {
                    let next = ffi::lock_unpoison(&w.shared.cursor).take();
                    if let Some(next) = next {
                        w.cursor.update(&next);
                        w.show_cursor_here(hwnd);
                    }
                    0
                }
                WM_TIMER if wp == MOVE_REPAINT => {
                    KillTimer(hwnd, MOVE_REPAINT);
                    if w.move_repaint_pending.replace(false) {
                        w.invalidate_updates(hwnd);
                    }
                    0
                }
                FRAME_READY => {
                    w.shared.wake_pending.store(false, Ordering::Release);
                    // While projecting in native GDI, a pointer paint already
                    // drains the latest desktop damage. Coalesce the matching
                    // network redraw with it. Arm once so the first stationary
                    // update still paints even if no more mouse events arrive.
                    if w.predictive_move.get()
                        && w.move_bounds.get().is_some()
                        && w.anchor.get().is_some()
                        && w.shared.damage.try_lock().is_ok_and(|d| {
                            d.interactive
                                .is_some_and(|(_, _, at)| at.elapsed() < MAX_AGE)
                        })
                        && (w.move_repaint_pending.get()
                            || SetTimer(hwnd, MOVE_REPAINT, 10, None) != 0)
                    {
                        w.move_repaint_pending.set(true);
                    } else {
                        w.invalidate_updates(hwnd);
                    }
                    0
                }
                WM_SIZE => {
                    if wp == SIZE_MINIMIZED as usize {
                        w.bar.hide();
                        w.release(hwnd);
                        ReleaseCapture();
                    } else {
                        w.layout.update(hwnd, w.size.get());
                        if w.layout.scale() == Scale::Follow {
                            SetTimer(hwnd, SIZE_SETTLED, 350, None);
                        }
                    }
                    w.shared
                        .minimized
                        .store(wp == SIZE_MINIMIZED as usize, Ordering::Release);
                    w.sync_keyboard_hook(hwnd);
                    w.update_bar(hwnd);
                    InvalidateRect(hwnd, null(), 0);
                    0
                }
                WM_DPICHANGED => {
                    w.bar.hide();
                    if w.layout.reframe(hwnd) {
                        w.update_bar(hwnd);
                        return 0;
                    }
                    let r = &*(lp as *const RECT);
                    SetWindowPos(
                        hwnd,
                        null_mut(),
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                    0
                }
                WM_MOUSEMOVE => {
                    if w.held.get() == 0
                        && let Some(p) = w.layout.top_edge(hwnd, lp)
                    {
                        w.bar.reveal(hwnd, Some(p));
                    }
                    w.point(hwnd, lp, false);
                    0
                }
                WM_LBUTTONDOWN | WM_LBUTTONUP | WM_LBUTTONDBLCLK | WM_MBUTTONDOWN
                | WM_MBUTTONUP | WM_MBUTTONDBLCLK | WM_RBUTTONDOWN | WM_RBUTTONUP
                | WM_RBUTTONDBLCLK | WM_XBUTTONDOWN | WM_XBUTTONUP | WM_XBUTTONDBLCLK => {
                    let down = !matches!(
                        msg,
                        WM_LBUTTONUP | WM_MBUTTONUP | WM_RBUTTONUP | WM_XBUTTONUP
                    );
                    if !w.point(hwnd, lp, false) && down {
                        return 0;
                    }
                    match msg {
                        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_LBUTTONDBLCLK => w.button(hwnd, 1, down),
                        WM_MBUTTONDOWN | WM_MBUTTONUP | WM_MBUTTONDBLCLK => w.button(hwnd, 2, down),
                        WM_RBUTTONDOWN | WM_RBUTTONUP | WM_RBUTTONDBLCLK => w.button(hwnd, 3, down),
                        _ => {
                            for button in side_buttons((wp >> 16) as u16) {
                                w.button(hwnd, button, down);
                            }
                            // A handled WM_XBUTTON* must return TRUE to suppress
                            // local navigation, including for double-clicks.
                            return 1;
                        }
                    }
                    0
                }
                WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                    if !w.point(hwnd, lp, true) {
                        return 0;
                    }
                    let horizontal = msg == WM_MOUSEHWHEEL;
                    let partial = if horizontal { &w.hwheel } else { &w.wheel };
                    let value = partial.get() + (wp >> 16) as i16 as i32;
                    partial.set(value % 120);
                    let button = wheel_button(horizontal, value > 0);
                    for _ in 0..(value.abs() / 120).min(16) {
                        for down in [true, false] {
                            w.event(Input::Button { button, down });
                        }
                    }
                    0
                }
                WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
                    let down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
                    if wp == usize::from(VK_F8) {
                        if down && lp & (1 << 30) == 0 {
                            w.open_f8_menu(hwnd);
                        }
                        return 0;
                    }
                    // Preserve normal Alt+F4 window close ONLY in windowed mode.
                    if msg == WM_SYSKEYDOWN && wp == usize::from(VK_F4) && !w.layout.fullscreen() {
                        return DefWindowProcW(hwnd, msg, wp, lp);
                    }
                    let scan = ((lp >> 16) & 0xff) as u8;
                    let extended = if wp == usize::from(VK_NUMLOCK) {
                        true
                    } else if wp == usize::from(VK_PAUSE) {
                        false
                    } else {
                        lp & (1 << 24) != 0
                    };
                    if let Some(code) = keycode(scan, extended)
                        && (!down || lp & (1 << 30) == 0)
                    {
                        w.event(Input::Key { code, down });
                    }
                    0
                }
                WM_SYSCHAR | WM_CHAR => 0,
                WM_SETFOCUS => {
                    w.sync_keyboard_hook(hwnd);
                    w.sync_locks();
                    0
                }
                WM_ACTIVATE => {
                    if (wp & 0xffff) != WA_INACTIVE as usize {
                        w.actions.activate_clipboard(hwnd);
                    }
                    w.sync_keyboard_hook(hwnd);
                    DefWindowProcW(hwnd, msg, wp, lp)
                }
                WM_KILLFOCUS | WM_CANCELMODE => {
                    w.sync_keyboard_hook(hwnd);
                    w.release(hwnd);
                    ReleaseCapture();
                    0
                }
                WM_CAPTURECHANGED => {
                    if w.held.get() != 0 {
                        w.release(hwnd);
                    }
                    0
                }
                WM_CLOSE | LINK_ENDED => {
                    DestroyWindow(hwnd);
                    0
                }
                WM_DESTROY => {
                    KillTimer(hwnd, RETRY_PAINT);
                    w.actions.release_clipboard(hwnd);
                    w.destroying.set(true);
                    w.renderer.borrow_mut().shutdown();
                    w.sync_keyboard_hook(hwnd);
                    if w.clipboard_listening.replace(false) {
                        clipboard::stop_listener(hwnd);
                    }
                    w.actions.cancel_transfer();
                    w.actions.stop_clipboard_watch();
                    w.shared.stopped.store(true, Ordering::Release);
                    w.shared.stop_notify.notify_waiters();
                    w.shared.input_ready.notify_waiters();
                    PostQuitMessage(0);
                    0
                }
                WM_NCDESTROY => {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    DefWindowProcW(hwnd, msg, wp, lp)
                }
                _ => DefWindowProcW(hwnd, msg, wp, lp),
            }
        }
    })
}

type Lane = tokio::sync::Mutex<InputStream>;

fn sync_view_stats(
    shared: &Shared,
    view: &View,
    base_frames: u64,
    base_bytes: u64,
    base_lz4: u64,
    base_zstd: u64,
    base_delta: u64,
) {
    shared
        .stats
        .epoch
        .store(view.session.epoch, Ordering::Relaxed);
    shared
        .stats
        .frames
        .store(base_frames + view.frames, Ordering::Relaxed);
    shared
        .stats
        .bytes
        .store(base_bytes + view.bytes as u64, Ordering::Relaxed);
    shared
        .stats
        .lz4_frames
        .store(base_lz4 + view.lz4_frames, Ordering::Relaxed);
    shared
        .stats
        .zstd_frames
        .store(base_zstd + view.zstd_frames, Ordering::Relaxed);
    shared
        .stats
        .delta_frames
        .store(base_delta + view.delta_frames, Ordering::Relaxed);
    if view.last_flags != 0 {
        shared
            .stats
            .last_flags
            .store(view.last_flags, Ordering::Relaxed);
    }
    if let Some(bps) = view.rate.estimated_bytes_per_sec() {
        shared.stats.estimated_bps.store(bps, Ordering::Relaxed);
    }
}

async fn send_input(
    shared: &Shared,
    lane: &Lane,
    writer: Writer,
    conn_stop: &AtomicBool,
) -> Result<()> {
    // The first point is immediate. Coalesce a burst in the existing queue
    // without holding the ordering lane or delaying a subsequent button.
    let mut next_motion = tokio::time::Instant::now();
    loop {
        shared.input_ready.notified().await;
        loop {
            if shared.stopped.load(Ordering::Acquire) || conn_stop.load(Ordering::Acquire) {
                return Ok(());
            }
            if tokio::time::Instant::now() < next_motion
                && ffi::lock_unpoison(&shared.inputs).motion_only()
            {
                tokio::select! {
                    _ = tokio::time::sleep_until(next_motion) => {},
                    _ = shared.input_ready.notified() => continue,
                }
            }
            let mut input = lane.lock().await;
            if shared.stopped.load(Ordering::Acquire) || conn_stop.load(Ordering::Acquire) {
                return Ok(());
            }
            let batch = ffi::lock_unpoison(&shared.inputs).take();
            if batch.is_empty() {
                break;
            }
            next_motion = tokio::time::Instant::now() + Duration::from_millis(2);
            writer.send(&input.encode(&batch)?).await?;
            if shared.updates.is_none() && batch.iter().any(|e| !matches!(e, Input::Motion { .. }))
            {
                // Wake a single-frame poll only after its input is ordered
                // on the wire. A continuous pointer stream cannot spin it.
                shared.input_sent.notify_one();
            }
        }
    }
}

async fn drain(wire: &mut Wire, view: &mut View, shared: &Shared) -> Result<()> {
    while view.pending() > 0 || view.poll_inflight() {
        view.advance(wire, None, u64::MAX).await?;
        if view.completed() {
            return Ok(());
        }
        if let Some(log) = &shared.log {
            log.frame(view);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn frames(
    wire: &mut Wire,
    view: &mut View,
    shared: &Shared,
    window: usize,
    lane: Option<&Lane>,
    base_frames: u64,
    base_bytes: u64,
    base_lz4: u64,
    base_zstd: u64,
    base_delta: u64,
) -> Result<()> {
    view.refresh_phase = Some(super::vsync::phase);
    // Wait for the very first baseline before permitting asynchronous input.
    let mut first = if view.frames == 0 {
        match lane {
            Some(lane) => Some(lane.lock().await),
            None => None,
        }
    } else {
        None
    };
    let mut baseline_announced = view.frames > 0;
    while !shared.stopped.load(Ordering::Acquire) {
        // Shadows use inline polls so input, release and access changes
        // share one ordered stream. Stop accepting events until the reply.
        let in_slices = view.in_slice_sequence();
        let access = if in_slices {
            None
        } else {
            ffi::lock_unpoison(&shared.change_access).take()
        };
        let previous_size = view.session.size;
        let resize = if in_slices {
            None
        } else {
            ffi::lock_unpoison(&shared.resize).take()
        };
        let input = if lane.is_none() && view.frames > 0 {
            ffi::lock_unpoison(&shared.inputs).take()
        } else {
            Vec::new()
        };
        let minimized = shared.minimized.load(Ordering::Acquire);
        let (mut changed, is_preview) = if lane.is_none() {
            (view.step(wire, &input).await?, false)
        } else {
            let config = if minimized || resize.is_some() {
                None
            } else {
                shared.updates
            };
            match view.advance_or_preview(wire, config, u64::MAX).await? {
                AdvanceEvent::Idle => (false, false),
                AdvanceEvent::Frame => (true, false),
                AdvanceEvent::Preview => (true, true),
            }
        };
        if view.completed() {
            return Ok(());
        }
        if !is_preview && let Some(log) = &shared.log {
            log.frame(view);
        }
        sync_view_stats(
            shared,
            view,
            base_frames,
            base_bytes,
            base_lz4,
            base_zstd,
            base_delta,
        );
        if view.frames > 0 {
            first.take();
        }
        if !baseline_announced && (view.frames > 0 || (is_preview && view.has_image())) {
            baseline_announced = true;
            // SAFETY: wake-up signal only; no pointer is passed.
            unsafe {
                PostMessageW(window as HWND, BASELINE_READY, 0, 0);
            }
        }
        if let Some(size) = resize {
            // Stop the sender across both resize and the new baseline ACK.
            // The UI already cleared old coordinates and queued ReleaseAll.
            let mut guard = match lane {
                Some(lane) => Some(lane.lock().await),
                None => None,
            };
            let previous = view.session.size;
            drain(wire, view, shared).await?;
            if view.completed() {
                return Ok(());
            }
            let ok = view.resize(wire, size).await?;
            if view.completed() {
                return Ok(());
            }
            if let Some(log) = &shared.log {
                log.frame(view);
            }
            sync_view_stats(
                shared,
                view,
                base_frames,
                base_bytes,
                base_lz4,
                base_zstd,
                base_delta,
            );
            if view.session.size != previous
                && let Some(ref mut input) = guard
            {
                input.resized()?;
            }
            *ffi::lock_unpoison(&shared.result) = Some((view.session.size, ok));
            // SAFETY: no pointer or geometry is carried by this wake-up.
            unsafe {
                PostMessageW(window as HWND, SIZE_READY, 0, 0);
            }
            changed = true;
        }
        if view.shadow_access.is_some() && previous_size != view.session.size {
            *ffi::lock_unpoison(&shared.result) = Some((view.session.size, true));
            *ffi::lock_unpoison(&shared.inputs) = InputQueue::default();
            // SAFETY: the geometry lives in the shared result slot.
            unsafe {
                PostMessageW(window as HWND, SIZE_READY, 0, 0);
            }
        }
        if let Some(next) = access {
            let allowed = view.set_shadow_access(wire, next).await?;
            *ffi::lock_unpoison(&shared.confirmed) = Some((next, allowed));
        }
        let notice_changed = {
            let mut current = ffi::lock_unpoison(&shared.notice);
            let updated = *current != view.assist;
            if updated {
                current.clone_from(&view.assist);
            }
            updated
        };
        if notice_changed || access.is_some() {
            // SAFETY: the receiver reads owned data, including on idle frames.
            unsafe {
                PostMessageW(window as HWND, ASSIST_READY, 0, 0);
            }
        }
        if let Some(next) = view.cursor.take()
            && ffi::lock_unpoison(&shared.cursor).replace(next).is_none()
            && !shared.stopped.load(Ordering::Acquire)
        {
            // SAFETY: the message is a wake-up only, with no resource handle.
            unsafe {
                PostMessageW(window as HWND, CURSOR_READY, 0, 0);
            }
        }
        if changed
            && !shared.wake_pending.swap(true, Ordering::AcqRel)
            && !shared.stopped.load(Ordering::Acquire)
        {
            // SAFETY: no borrowed data is sent to the UI. A late message
            // to a closed window can fail and carries no resource ownership.
            unsafe {
                if PostMessageW(window as HWND, FRAME_READY, 0, 0) == 0 {
                    shared.wake_pending.store(false, Ordering::Release);
                    // A quiet desktop might never produce another wake-up.
                    // WM_PAINT also drains the committed damage.
                    InvalidateRect(window as HWND, null(), 0);
                }
            }
        }
        if view.pending() > 0 || view.in_slice_sequence() {
            // The server owns pacing during an open window or active slice sequence.
            continue;
        } else if shared.minimized.load(Ordering::Acquire) {
            tokio::select! {
                _ = shared.stop_notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        } else if !changed {
            let idle = Duration::from_millis(10);
            if lane.is_some() {
                // One coalesced permit can also arrive during the prior
                // response. Never cancel a partially read frame to consume it.
                tokio::select! {
                    _ = shared.stop_notify.notified() => {}
                    _ = tokio::time::timeout(idle, shared.input_sent.notified()) => {}
                }
            } else {
                tokio::select! {
                    _ = shared.stop_notify.notified() => {}
                    _ = tokio::time::sleep(idle) => {}
                }
            }
        }
    }
    drain(wire, view, shared).await
}

#[allow(clippy::too_many_arguments)]
async fn stream_connection(
    wire: &mut Wire,
    view: &mut View,
    shared: &Shared,
    window: usize,
    inline: bool,
    base_frames: u64,
    base_bytes: u64,
    base_lz4: u64,
    base_zstd: u64,
    base_delta: u64,
) -> Result<()> {
    if view.shadow_access.is_some() || inline {
        frames(
            wire,
            view,
            shared,
            window,
            None,
            base_frames,
            base_bytes,
            base_lz4,
            base_zstd,
            base_delta,
        )
        .await
    } else {
        let lane = Lane::new(InputStream::new(view.session.epoch));
        let writer = wire.writer();
        let conn_stop = AtomicBool::new(false);
        // On a normal close, finish any input packet and drain outstanding
        // frames before Detach reuses this wire. An error discards the wire.
        let receive = async {
            frames(
                wire,
                view,
                shared,
                window,
                Some(&lane),
                base_frames,
                base_bytes,
                base_lz4,
                base_zstd,
                base_delta,
            )
            .await?;
            conn_stop.store(true, Ordering::Release);
            shared.input_ready.notify_one();
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(biased; receive, send_input(shared, &lane, writer, &conn_stop))?;
        Ok(())
    }
}

#[derive(Clone)]
struct SessionRoute {
    gateway: Connection,
    item: ClusterInfo,
    user: String,
    peer: Option<Connection>,
}

#[derive(Clone)]
enum ReconnectRoute {
    Direct(Box<Connection>),
    Session(Box<SessionRoute>),
}

impl ReconnectRoute {
    async fn connect(&self) -> Result<Wire> {
        match self {
            Self::Direct(ep) => (**ep).clone().login(None).await,
            Self::Session(s) => Ok(s
                .gateway
                .for_session(&s.item, &s.user, s.peer.as_ref())
                .await?
                .1),
        }
    }
}

enum ReconnectAttempt {
    Connected(Box<(Wire, View, Option<Ticket>)>),
    SessionEnded,
    Fatal(anyhow::Error),
    Retry(anyhow::Error),
}

async fn try_reconnect_once(
    route: &ReconnectRoute,
    id: Id,
    last_epoch: u64,
    access: Option<ShadowAccess>,
    shared: &Shared,
) -> ReconnectAttempt {
    let attempt = async {
        let mut wire = route.connect().await?;
        let details = match wire.request(Control::Get(id)).await {
            Ok(Control::Details(info)) if info.id == id => info,
            Ok(_) => anyhow::bail!("unexpected session details reply"),
            Err(e) => return Err(e),
        };
        if !details.live {
            return Ok(None);
        }
        // If another primary viewer connected while we were disconnected, its
        // attach incremented `epoch` and currently holds `busy`. Do not fight it.
        if should_yield_to_takeover(access.is_none(), details.busy, details.epoch, last_epoch) {
            return Ok(None);
        }
        let (view, ticket) = if let Some(desired) = access {
            let v = match View::attach_shadow(&mut wire, id, desired).await {
                Ok(v) => v,
                Err(e)
                    if desired == ShadowAccess::SharedInput
                        && xb_transport::as_denial(&e)
                            == Some(xb_protocol::control::Denial::Forbidden) =>
                {
                    View::attach_shadow(&mut wire, id, ShadowAccess::ViewOnly).await?
                }
                Err(e) => return Err(e),
            };
            (v, None)
        } else {
            let v = View::attach_after_get(&mut wire, &details).await?;
            let t = v.authorize(&mut wire).await?;
            (v, Some(t))
        };
        Ok(Some((wire, view, ticket)))
    };

    // The 12 s setup deadline covers control messages only. A large
    // baseline can take longer while its 48 KiB fragments keep arriving.
    let Ok(setup) = tokio::time::timeout(Duration::from_secs(12), attempt).await else {
        return ReconnectAttempt::Retry(anyhow::anyhow!("reconnect handshake timed out"));
    };
    let baseline = async {
        let Some((mut wire, mut view, ticket)) = setup? else {
            return Ok(None);
        };
        view.measure = shared.log.is_some();
        view.damage = Some(Arc::clone(&shared.damage));
        view.step(&mut wire, &[]).await?;
        if view.completed() {
            let _ = wire.finish().await;
            return Ok(None);
        }
        Ok(Some((wire, view, ticket)))
    };

    let stop = shared.stop_notify.notified();
    if shared.stopped.load(Ordering::Acquire) {
        return ReconnectAttempt::SessionEnded;
    }
    let result = tokio::select! {
        _ = stop => return ReconnectAttempt::SessionEnded,
        result = baseline => result,
    };
    match result {
        Ok(None) => ReconnectAttempt::SessionEnded,
        Ok(Some(triple)) => ReconnectAttempt::Connected(Box::new(triple)),
        Err(err) => match classify_error(&err) {
            ErrorClass::SessionEnded => ReconnectAttempt::SessionEnded,
            ErrorClass::Terminal => ReconnectAttempt::Fatal(err),
            ErrorClass::Retry => ReconnectAttempt::Retry(err),
        },
    }
}

async fn sleep_interruptible(shared: &Shared, total_ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(total_ms);
    while !shared.stopped.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        let slice = (deadline - now).min(Duration::from_millis(100));
        tokio::select! {
            biased;
            _ = shared.stop_notify.notified() => {
                if shared.stopped.load(Ordering::Acquire) {
                    return false;
                }
            }
            _ = tokio::time::sleep(slice) => {}
        }
    }
    false
}

async fn stream_with_reconnect(
    mut wire: Wire,
    mut view: View,
    route: ReconnectRoute,
    shared: Arc<Shared>,
    window: usize,
    inline: bool,
) -> Result<()> {
    let mut base_frames = 0u64;
    let mut base_bytes = 0u64;
    let mut base_lz4 = 0u64;
    let mut base_zstd = 0u64;
    let mut base_delta = 0u64;
    sync_view_stats(&shared, &view, 0, 0, 0, 0, 0);

    loop {
        let run = stream_connection(
            &mut wire,
            &mut view,
            &shared,
            window,
            inline,
            base_frames,
            base_bytes,
            base_lz4,
            base_zstd,
            base_delta,
        )
        .await;

        if shared.stopped.load(Ordering::Acquire) {
            if run.is_ok() && !view.completed() {
                let _ = tokio::time::timeout(Duration::from_millis(900), async {
                    view.detach(&mut wire).await?;
                    wire.finish().await
                })
                .await;
            }
            return Ok(());
        }

        if view.completed() {
            let _ = tokio::time::timeout(Duration::from_millis(500), wire.finish()).await;
            return Ok(());
        }

        let mut last_err = match run {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };

        base_frames += view.frames;
        base_bytes += view.bytes as u64;
        base_lz4 += view.lz4_frames;
        base_zstd += view.zstd_frames;
        base_delta += view.delta_frames;
        let last_epoch = view.session.epoch;
        let access = *ffi::lock_unpoison(&shared.live_access);
        let previous_size = view.session.size;

        *ffi::lock_unpoison(&shared.inputs) = InputQueue::default();
        *ffi::lock_unpoison(&shared.resize) = None;
        *ffi::lock_unpoison(&shared.change_access) = None;

        let mut reconnected = false;
        for (idx, &delay_ms) in RECONNECT_BACKOFF_MS.iter().enumerate() {
            if shared.stopped.load(Ordering::Acquire) {
                return Ok(());
            }
            let attempt = idx + 1;
            let total = RECONNECT_BACKOFF_MS.len();
            let banner = if launcher::zh() {
                format!("连接中断 — 正在自动重连（第 {attempt}/{total} 次）…")
            } else {
                format!("Connection lost — Reconnecting (attempt {attempt}/{total})…")
            };
            *ffi::lock_unpoison(&shared.reconnect_banner) = banner;
            // SAFETY: signal only; UI thread reads the owned mutex string.
            unsafe {
                PostMessageW(window as HWND, RECONNECT_STATUS, 0, 0);
            }

            if !sleep_interruptible(&shared, delay_ms).await {
                return Ok(());
            }

            match try_reconnect_once(&route, shared.session_id, last_epoch, access, &shared).await {
                ReconnectAttempt::Connected(boxed) => {
                    let (next_wire, next_view, next_ticket) = *boxed;
                    let new_size = next_view.session.size;
                    let new_access = next_view.shadow_access;
                    let new_dlp = next_view.dlp;
                    *ffi::lock_unpoison(&shared.active_desktop) = next_view.desktop.clone();
                    *ffi::lock_unpoison(&shared.live_access) = new_access;
                    *ffi::lock_unpoison(&shared.reconnected_dlp) = Some(new_dlp);
                    *ffi::lock_unpoison(&shared.reconnected_ticket) = Some(next_ticket);
                    ffi::lock_unpoison(&shared.reconnect_banner).clear();
                    if new_size != previous_size {
                        *ffi::lock_unpoison(&shared.result) = Some((new_size, true));
                        unsafe {
                            PostMessageW(window as HWND, SIZE_READY, 0, 0);
                        }
                    }
                    sync_view_stats(
                        &shared,
                        &next_view,
                        base_frames,
                        base_bytes,
                        base_lz4,
                        base_zstd,
                        base_delta,
                    );
                    shared.quic.store(next_wire.is_quic(), Ordering::Relaxed);
                    unsafe {
                        PostMessageW(window as HWND, BASELINE_READY, 0, 0);
                        PostMessageW(window as HWND, FRAME_READY, 0, 0);
                    }
                    wire = next_wire;
                    view = next_view;
                    reconnected = true;
                    break;
                }
                ReconnectAttempt::SessionEnded => return Ok(()),
                ReconnectAttempt::Fatal(err) => return Err(err),
                ReconnectAttempt::Retry(err) => {
                    last_err = err;
                }
            }
        }

        if !reconnected {
            if shared.stopped.load(Ordering::Acquire) {
                return Ok(());
            }
            return Err(last_err);
        }
    }
}

pub enum Target<'a> {
    Direct(Id, Option<ShadowAccess>),
    Session(&'a ClusterInfo, &'a str, Option<&'a Connection>),
}

pub fn open(
    mut endpoint: Connection,
    target: Target<'_>,
    log_path: Option<std::path::PathBuf>,
    depth: Option<u8>,
    paint_full: bool,
    opened: impl FnOnce(xb_protocol::control::Info),
) -> Result<()> {
    let inline = std::env::var("XBRIDGE_INPUT").as_deref() == Ok("inline");
    let depth = match depth {
        Some(n) => n,
        None => std::env::var("XBRIDGE_WINDOW").map_or(
            Ok(if inline {
                1
            } else {
                xb_client::profiles::DEFAULT_WINDOW
            }),
            |value| value.parse::<u8>(),
        )?,
    };
    ensure!((1..=8).contains(&depth), "invalid update window");
    ensure!(
        depth == 1 || !inline,
        "windowed updates require independent input"
    );
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let (mut wire, id, access, reconnect_route) = match target {
        Target::Direct(id, access) => {
            let wire = runtime.block_on(endpoint.login(None))?;
            let route = ReconnectRoute::Direct(Box::new(endpoint.clone()));
            (wire, id, access, route)
        }
        Target::Session(item, user, peer) => {
            let gateway = endpoint.clone();
            let (route_conn, wire) = runtime.block_on(endpoint.for_session(item, user, peer))?;
            endpoint = route_conn;
            let shadow = item.info.busy || !item.owner.is_empty() && item.owner != user;
            let route = ReconnectRoute::Session(Box::new(SessionRoute {
                gateway,
                item: item.clone(),
                user: user.to_owned(),
                peer: peer.cloned(),
            }));
            (
                wire,
                item.info.id,
                shadow.then_some(ShadowAccess::ViewOnly),
                route,
            )
        }
    };
    let desktop_info = if access.is_none() {
        runtime.block_on(xb_client::connection::desktop_info(&mut wire, id))?
    } else {
        None
    };
    let (mut view, ticket) = if let Some(access) = access {
        (
            runtime.block_on(View::attach_shadow(&mut wire, id, access))?,
            None,
        )
    } else {
        let view = runtime.block_on(View::attach(&mut wire, id))?;
        let ticket = runtime.block_on(view.authorize(&mut wire))?;
        (view, Some(ticket))
    };
    let size = view.session.size;
    let session_name = view.session.name.clone();
    let dlp = view.dlp;
    let class = wide("XBridge.Desktop");
    register(&class, Some(wndproc))?;
    let caption = format!("{session_name}  ·  X-Bridge");
    let title = wide(&caption);
    let log = log_path.map(timing::Log::create).transpose()?;
    view.measure = log.is_some();
    let dirty_paint = match std::env::var("XBRIDGE_PAINT").as_deref() {
        Ok("full") => false,
        Ok("dirty") => true,
        _ => !paint_full,
    };
    // Keep the same bounded accumulator across live mode changes. In full
    // mode it saturates at a full repaint until the next dirty-mode drain.
    let damage = Arc::default();
    view.damage = Some(Arc::clone(&damage));
    let stats = Stats::default();
    stats.epoch.store(view.session.epoch, Ordering::Relaxed);
    let w = Box::new(Window {
        size: Cell::new(size),
        resizing: Cell::new(false),
        pending: Cell::new(None),
        shared: Arc::new(Shared {
            quic: AtomicBool::new(wire.is_quic()),
            session_id: id,
            session_name,
            depth,
            connected_at: Instant::now(),
            active_desktop: Mutex::new(view.desktop.clone()),
            log,
            damage,
            updates: (depth > 1 && access.is_none()).then_some(UpdateWindowConfig {
                depth,
                period_ms: 16,
            }),
            inputs: Mutex::default(),
            input_ready: tokio::sync::Notify::new(),
            input_sent: tokio::sync::Notify::new(),
            stop_notify: tokio::sync::Notify::new(),
            resize: Mutex::default(),
            result: Mutex::default(),
            cursor: Mutex::default(),
            notice: Mutex::default(),
            change_access: Mutex::default(),
            confirmed: Mutex::default(),
            live_access: Mutex::new(access),
            reconnect_banner: Mutex::default(),
            reconnected_ticket: Mutex::default(),
            reconnected_dlp: Mutex::default(),
            stats,
            stopped: AtomicBool::new(false),
            wake_pending: AtomicBool::new(false),
            minimized: AtomicBool::new(false),
        }),
        held: Cell::new(0),
        predictive_move: Cell::new(launcher::predictive_move()),
        anchor: Cell::new(None),
        pointer: Cell::new((0, 0)),
        projecting: Cell::new(false),
        move_bounds: Cell::new(None),
        move_repaint_pending: Cell::new(false),
        wheel: Cell::new(0),
        hwheel: Cell::new(0),
        cursor: cursor::Pointer::default(),
        actions: exchange::Actions::new(
            runtime.handle().clone(),
            endpoint,
            ticket,
            dlp,
            caption,
            desktop_info,
        ),
        layout: layout::Layout::default(),
        bar: menu::Capsule::default(),
        dirty: Cell::new(dirty_paint),
        scaled: RefCell::new(ScaledSurface::default()),
        scaled_dirty: RefCell::new(None),
        d3d_dirty: RefCell::new(None),
        d3d_root_dirty: RefCell::new(None),
        d3d_layer_dirty: RefCell::new(None),
        d3d_preview_active: Cell::new(false),
        d3d_wait_retry: Cell::new(false),
        renderer: RefCell::new(d3d11::Renderer::default()),
        paint_state: Cell::new(PaintState::First),
        gdi_status: Cell::default(),
        paint_buf: RefCell::new(Vec::new()),
        key_hook: RefCell::new(None),
        access: Cell::new(access),
        dlp: Cell::new(dlp),
        switching: Cell::new(false),
        modal_depth: Cell::new(0),
        clipboard_listening: Cell::new(false),
        destroying: Cell::new(false),
    });
    // SAFETY: all arguments remain valid until CreateWindowExW returns.
    // The window's context stays allocated through destruction.
    let hwnd = unsafe {
        let mut frame = RECT {
            left: 0,
            top: 0,
            right: size.w as i32,
            bottom: size.h as i32,
        };
        AdjustWindowRectEx(&mut frame, WS_OVERLAPPEDWINDOW, 1, 0);
        let width = (frame.right - frame.left).min(GetSystemMetrics(SM_CXSCREEN) - 32);
        let height = (frame.bottom - frame.top).min(GetSystemMetrics(SM_CYSCREEN) - 80);
        let h = CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            width,
            height,
            null_mut(),
            null_mut(),
            instance(),
            (&*w as *const Window).cast(),
        );
        ensure!(!h.is_null(), "viewer window could not be created");
        if let Err(e) = exchange::install(h, &w.actions).and_then(|_| w.bar.install(h)) {
            DestroyWindow(h);
            return Err(e);
        }
        if access.is_none() {
            w.clipboard_listening.set(clipboard::start_listener(h));
            w.actions.start_clipboard_watch(h);
        }
        w.assistance(h);
        // Physical key forwarding uses the remote input method. Do not
        // simultaneously compose a second string in the local IME.
        windows_sys::Win32::UI::Input::Ime::ImmAssociateContextEx(h, null_mut(), 0);
        ShowWindow(h, SW_SHOWNORMAL);
        SetForegroundWindow(h);
        SetFocus(h);
        UpdateWindow(h);
        h
    };
    opened(view.session.clone());
    let window = hwnd as usize;
    let shared = w.shared.clone();
    let worker = runtime.spawn(async move {
        let result =
            stream_with_reconnect(wire, view, reconnect_route, shared.clone(), window, inline)
                .await;
        if !shared.stopped.load(Ordering::Acquire) {
            // SAFETY: signal only. No pointer is passed in the message.
            unsafe {
                PostMessageW(window as HWND, LINK_ENDED, 0, 0);
            }
        }
        result
    });
    let ui = event_loop();
    w.shared.stopped.store(true, Ordering::Release);
    w.shared.stop_notify.notify_waiters();
    w.shared.input_ready.notify_waiters();
    // SAFETY: in case the message loop itself failed, detach the context
    // from any remaining window before its Box goes out of scope.
    unsafe {
        if IsWindow(hwnd) != 0 {
            DestroyWindow(hwnd);
        }
    }
    let result =
        runtime.block_on(async { tokio::time::timeout(Duration::from_secs(3), worker).await?? });
    if let Some(log) = &w.shared.log {
        log.finish()?;
    }
    result?;
    ui
}

#[cfg(test)]
mod tests {
    use super::PaintState::*;

    #[test]
    fn first_paint_recovers_without_another_network_frame() {
        // Other dirty frames cannot cancel a full confirmation.
        assert_eq!(First.after_present(true), Confirm);
        assert_eq!(Confirm.after_present(true), Confirm);
        assert_eq!(Visible.after_present(true), Visible);
        for before in [First, Confirm, Visible, Occluded] {
            assert_eq!(before.after_present(false), Occluded);
        }
        assert_eq!(Occluded.after_present(true), Visible);
        assert_eq!(First.after_gdi_failure(), Retry(1));
        assert_eq!(Visible.after_gdi_failure(), Retry(1));
        assert_eq!(Retry(1).after_present(true), Retry(1));
        assert_eq!(Retry(1).after_gdi_failure(), Retry(1));
        assert_eq!(
            Retry(1).timer_fired().unwrap().after_gdi_failure(),
            Retry(2)
        );
        assert_eq!(
            Retry(2).timer_fired().unwrap().after_gdi_failure(),
            Retry(3)
        );
        assert_eq!(
            Retry(3).timer_fired().unwrap().after_gdi_failure(),
            Exhausted
        );
        assert_eq!(Retry(3).timer_fired().unwrap().after_present(true), Visible);
        assert_eq!(Confirm.timer_fired(), Some(Visible));
        assert_eq!(Exhausted.timer_fired(), None);
        assert_eq!(Exhausted.after_gdi_failure(), Exhausted);
        assert_eq!(Exhausted.after_present(true), Visible);
    }
}
