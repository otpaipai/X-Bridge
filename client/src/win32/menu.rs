//! Windows can select a menu font with no CJK glyphs even when the launcher
//! itself has an appropriate font. Keep native command routing and selection.
//! Store numeric indexes only in itemData. One table belongs to each UI owner.
use super::*;
use std::{
    cell::{Cell, RefCell},
    time::{Duration, Instant},
};
use windows_sys::Win32::UI::Controls::{
    DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_CHECKED, ODS_DISABLED, ODS_GRAYED, ODS_HOTLIGHT,
    ODS_SELECTED, ODT_MENU,
};

pub(super) fn check(root: HMENU, id: usize, active: bool) {
    // SAFETY: command IDs are unique across the entire menu tree.
    unsafe {
        CheckMenuItem(
            root,
            id as u32,
            MF_BYCOMMAND | if active { MF_CHECKED } else { MF_UNCHECKED },
        );
    }
}

struct Caption {
    title: Vec<u16>,
    shortcut: Vec<u16>,
    bar: bool,
    width: i32,
    key_width: i32,
}
pub(super) struct Labels {
    font: HFONT,
    dpi: i32,
    data: RefCell<Vec<Caption>>,
}

fn supports(font: HFONT, text: &str) -> bool {
    if font.is_null() {
        return false;
    }
    // SAFETY: only a local DC is used. The sample and output lengths agree.
    unsafe {
        let dc = GetDC(null_mut());
        if dc.is_null() {
            return false;
        }
        let old = SelectObject(dc, font);
        let chars = text.encode_utf16().collect::<Vec<_>>();
        let mut glyphs = vec![0; chars.len()];
        let ok = !old.is_null()
            && GetGlyphIndicesW(
                dc,
                chars.as_ptr(),
                chars.len() as i32,
                glyphs.as_mut_ptr(),
                GGI_MARK_NONEXISTING_GLYPHS,
            ) == chars.len() as u32
            && glyphs.iter().all(|&g| g != 0 && g != 0xffff);
        if !old.is_null() {
            SelectObject(dc, old);
        }
        ReleaseDC(null_mut(), dc);
        ok
    }
}

pub(super) fn system_cjk(menu: bool) -> bool {
    // SAFETY: request a copy of the current logical fonts, without changing
    // any global settings. The probe creates and releases its own font.
    unsafe {
        let mut metrics: NONCLIENTMETRICSW = std::mem::zeroed();
        metrics.cbSize = std::mem::size_of_val(&metrics) as u32;
        if SystemParametersInfoW(
            SPI_GETNONCLIENTMETRICS,
            metrics.cbSize,
            (&mut metrics as *mut NONCLIENTMETRICSW).cast(),
            0,
        ) == 0
        {
            return false;
        }
        let font = CreateFontIndirectW(if menu {
            &metrics.lfMenuFont
        } else {
            &metrics.lfMessageFont
        });
        let result = supports(font, "桌面连接会话");
        if !font.is_null() {
            DeleteObject(font);
        }
        result
    }
}

impl Labels {
    pub(super) fn new() -> Self {
        // SAFETY: GDI copies the font name. We own this handle for the window lifetime.
        let dpi = unsafe { GetDpiForSystem() as i32 }.max(96);
        let font = if let Some(face) = launcher::chinese_face().filter(|_| !system_cjk(true)) {
            unsafe {
                CreateFontW(
                    -(15 * dpi / 96),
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
                    wide(face).as_ptr(),
                )
            }
        } else {
            null_mut()
        };
        Self {
            font,
            dpi,
            data: RefCell::default(),
        }
    }
    fn px(&self, n: i32) -> i32 {
        (self.dpi * n + 48) / 96
    }
    pub(super) fn len(&self) -> usize {
        self.data.borrow().len()
    }
    pub(super) fn truncate(&self, length: usize) {
        self.data.borrow_mut().truncate(length);
    }
    pub(super) fn style(&self, h: HMENU, name: &str, bar: bool) -> Result<()> {
        if self.font.is_null() || (!launcher::zh() && !name.chars().any(|ch| ch as u32 >= 0x3000)) {
            return Ok(());
        }
        let (title, shortcut) = name.split_once('\t').unwrap_or((name, ""));
        let title = wide(&title.replace("&&", "&"));
        let shortcut = wide(shortcut);
        // SAFETY: SelectObject is balanced before releasing the DC. The item
        // already exists as a string, and no string pointer is put in dwItemData.
        unsafe {
            let dc = GetDC(null_mut());
            ensure!(!dc.is_null(), "missing menu DC");
            let old = SelectObject(dc, self.font);
            let measure = |s: &[u16]| {
                let mut extent = SIZE { cx: 0, cy: 0 };
                GetTextExtentPoint32W(dc, s.as_ptr(), (s.len() - 1) as i32, &mut extent);
                extent.cx
            };
            let key_width = measure(&shortcut);
            let width = measure(&title)
                + key_width
                + self.px(if bar {
                    14
                } else if key_width == 0 {
                    46
                } else {
                    82
                });
            SelectObject(dc, old);
            ReleaseDC(null_mut(), dc);
            self.data.borrow_mut().push(Caption {
                title,
                shortcut,
                bar,
                width,
                key_width,
            });
            let mut info: MENUITEMINFOW = std::mem::zeroed();
            info.cbSize = std::mem::size_of_val(&info) as u32;
            info.fMask = MIIM_FTYPE | MIIM_DATA;
            info.fType = MFT_OWNERDRAW;
            info.dwItemData = self.len();
            let count = GetMenuItemCount(h);
            ensure!(
                count > 0 && SetMenuItemInfoW(h, (count - 1) as u32, 1, &info) != 0,
                "cannot assign fallback menu font"
            );
        }
        Ok(())
    }
    /// Caller forwards the original, synchronous Win32 window message.
    pub(super) unsafe fn handle(&self, msg: u32, lp: LPARAM) -> bool {
        if self.font.is_null() || lp == 0 || !matches!(msg, WM_MEASUREITEM | WM_DRAWITEM) {
            return false;
        }
        // SAFETY: Win32 supplies a writable measure record or a drawing
        // record for the lifetime of this message, with CtlType first.
        unsafe {
            if *(lp as *const u32) != ODT_MENU {
                return false;
            }
            let labels = self.data.borrow();
            if msg == WM_MEASUREITEM {
                let m = &mut *(lp as *mut MEASUREITEMSTRUCT);
                let Some(entry) = labels.get(m.itemData.wrapping_sub(1)) else {
                    return false;
                };
                m.itemWidth = entry
                    .width
                    .min((GetSystemMetrics(SM_CXSCREEN) - self.px(80)).max(100))
                    as u32;
                m.itemHeight = if entry.bar {
                    GetSystemMetrics(SM_CYMENU).max(self.px(18))
                } else {
                    self.px(30)
                } as u32;
                return true;
            }
            let d = &*(lp as *const DRAWITEMSTRUCT);
            let Some(entry) = labels.get(d.itemData.wrapping_sub(1)) else {
                return false;
            };
            let dc = d.hDC;
            let selected = d.itemState & (ODS_SELECTED | ODS_HOTLIGHT) != 0;
            let disabled = d.itemState & (ODS_DISABLED | ODS_GRAYED) != 0;
            let background = if selected {
                COLOR_HIGHLIGHT
            } else if entry.bar {
                COLOR_MENUBAR
            } else {
                COLOR_MENU
            };
            let ink = if disabled {
                COLOR_GRAYTEXT
            } else if selected {
                COLOR_HIGHLIGHTTEXT
            } else {
                COLOR_MENUTEXT
            };
            let saved = SaveDC(dc);
            if saved == 0 {
                return false;
            }
            FillRect(dc, &d.rcItem, GetSysColorBrush(background));
            SetTextColor(dc, GetSysColor(ink));
            SetBkMode(dc, TRANSPARENT as i32);
            SelectObject(dc, self.font);
            let flags = DT_NOPREFIX | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS;
            let mut r = d.rcItem;
            if !entry.bar {
                if d.itemState & ODS_CHECKED != 0 {
                    // Draw a check even if the CJK fallback lacks the glyph.
                    let pen = CreatePen(PS_SOLID, self.px(2), GetSysColor(ink));
                    if !pen.is_null() {
                        let old = SelectObject(dc, pen);
                        let middle = (r.top + r.bottom) / 2;
                        let points = [(7, 0), (11, 4), (19, -4)].map(|(x, y)| POINT {
                            x: r.left + self.px(x),
                            y: middle + self.px(y),
                        });
                        Polyline(dc, points.as_ptr(), points.len() as i32);
                        SelectObject(dc, old);
                        DeleteObject(pen);
                    }
                }
                r.left += self.px(27);
                r.right -= self.px(14);
                if entry.key_width > 0 {
                    let mut right = r;
                    DrawTextW(
                        dc,
                        entry.shortcut.as_ptr(),
                        -1,
                        &mut right,
                        flags | DT_RIGHT,
                    );
                    r.right -= entry.key_width + self.px(18);
                }
            }
            DrawTextW(
                dc,
                entry.title.as_ptr(),
                -1,
                &mut r,
                flags | if entry.bar { DT_CENTER } else { DT_LEFT },
            );
            RestoreDC(dc, saved);
        }
        true
    }
}
impl Drop for Labels {
    fn drop(&mut self) {
        if !self.font.is_null() {
            // SAFETY: every menu draw restores its DC before returning.
            unsafe {
                DeleteObject(self.font);
            }
        }
    }
}

// Fullscreen uses the same three popup menus as the detached menu bar. This
// owned, nonactivating window never draws into the remote desktop's DIB.
const SLIDE: usize = 1;
const LEAVE: usize = 2;
const WIDTH: i32 = 480;
const STRIP_HEIGHT: i32 = 7;
const COLLAPSE_AFTER: Duration = Duration::from_secs(4);
const TRANSIENT_AFTER: Duration = Duration::from_secs(6);
const EXIT: usize = 3;
const CANCEL: usize = 4;

struct CachedSurface {
    dib: HBITMAP,
    w: i32,
    h: i32,
}

impl Drop for CachedSurface {
    fn drop(&mut self) {
        if !self.dib.is_null() {
            // SAFETY: owns the HBITMAP returned by CreateDIBSection.
            unsafe {
                DeleteObject(self.dib);
            }
            self.dib = null_mut();
        }
    }
}

#[derive(Default)]
pub(super) struct Capsule {
    transport: Cell<&'static str>,
    window: Cell<HWND>,
    menu: Cell<HMENU>,
    dpi: Cell<i32>,
    hover: Cell<Option<usize>>,
    pressed: Cell<Option<usize>>,
    tracking: Cell<bool>,
    dragging: Cell<bool>,
    drag_anchor_dx: Cell<i32>,
    custom_x: Cell<Option<i32>>,
    collapsed: Cell<bool>,
    away_since: Cell<Option<Instant>>,
    percent: Cell<Option<u8>>,
    notice: RefCell<String>,
    persistent_notice: RefCell<String>,
    transient_since: Cell<Option<Instant>>,
    offset: Cell<i32>,
    surface: RefCell<Option<CachedSurface>>,
}

impl Capsule {
    /// The viewer must keep this object at a stable address through destruction
    /// of its owned popup, including nested menu and file-dialog loops.
    pub(super) unsafe fn install(&self, owner: HWND) -> Result<()> {
        let class = wide("XBridge.Fullscreen");
        register(&class, Some(capsule_proc))?;
        // SAFETY: the boxed viewer owns this field and outlives both HWNDs.
        unsafe {
            self.menu.set(GetMenu(owner));
            let h = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                class.as_ptr(),
                wide("X-Bridge").as_ptr(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                owner,
                null_mut(),
                instance(),
                (self as *const Self).cast(),
            );
            ensure!(!h.is_null(), "cannot create full screen controls");
            self.window.set(h);
        }
        Ok(())
    }

    pub(super) fn is_tracking(&self) -> bool {
        self.tracking.get()
    }

    pub(super) fn anchor_rect(&self) -> Option<RECT> {
        let h = self.window.get();
        if h.is_null() || self.dpi.get() == 0 {
            return None;
        }
        // SAFETY: queries screen bounds of our live popup window.
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            (GetWindowRect(h, &mut r) != 0).then_some(r)
        }
    }

    fn px(&self, n: i32) -> i32 {
        (n * self.dpi.get() + 48) / 96
    }
    fn full_height(&self) -> i32 {
        self.px(44
            + 32 * i32::from(self.percent.get().is_some())
            + 32 * i32::from(!self.notice.borrow().is_empty()))
    }
    fn height(&self) -> i32 {
        if self.collapsed.get() {
            self.px(STRIP_HEIGHT).max(6)
        } else {
            self.full_height()
        }
    }
    fn top_y(&self, mon_top: i32) -> i32 {
        if self.collapsed.get() {
            mon_top
        } else {
            mon_top + self.px(6)
        }
    }
    fn clamp_x(&self, mon: RECT, w: i32, desired: i32) -> i32 {
        let margin = self.px(8);
        let min_x = mon.left + margin;
        let max_x = (mon.right - w - margin).max(min_x);
        desired.clamp(min_x, max_x)
    }
    fn rect(&self, x: i32, y: i32, w: i32, h: i32) -> RECT {
        RECT {
            left: self.px(x),
            top: self.px(y),
            right: self.px(x + w),
            bottom: self.px(y + h),
        }
    }
    fn button(&self, index: usize) -> RECT {
        match index {
            EXIT => self.rect(WIDTH - 122, 6, 114, 32),
            CANCEL => self.rect(WIDTH - 100, 42, 84, 28),
            _ => self.rect(8 + index as i32 * 94, 6, 92, 32),
        }
    }
    fn hit(&self, lp: LPARAM) -> Option<usize> {
        if self.collapsed.get() {
            return None;
        }
        let x = lp as i16 as i32;
        let y = (lp >> 16) as i16 as i32 - self.offset.get();
        (0..=if self.percent.get().is_some() {
            CANCEL
        } else {
            EXIT
        })
            .find(|&i| {
                let r = self.button(i);
                x >= r.left && x < r.right && y >= r.top && y < r.bottom
            })
    }
    pub(super) fn hide(&self) {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetCapture, ReleaseCapture};
        let h = self.window.get();
        if h.is_null() || self.dpi.replace(0) == 0 {
            return;
        }
        self.hover.set(None);
        self.pressed.set(None);
        self.dragging.set(false);
        self.collapsed.set(false);
        self.away_since.set(None);
        self.transient_since.set(None);
        self.notice.replace(self.persistent_notice.borrow().clone());
        self.surface.replace(None);
        // SAFETY: no timers or visible pixels are needed while hidden.
        unsafe {
            if GetCapture() == h {
                ReleaseCapture();
            }
            KillTimer(h, SLIDE);
            KillTimer(h, LEAVE);
            ShowWindow(h, SW_HIDE);
        }
    }

    fn set_collapsed(&self, h: HWND, collapse: bool) {
        if self.dpi.get() == 0 || self.collapsed.replace(collapse) == collapse {
            return;
        }
        self.hover.set(None);
        self.offset.set(0);
        if !collapse {
            self.away_since.set(None);
        }
        // SAFETY: resizes and repositions our owned layered popup on its UI thread.
        unsafe {
            KillTimer(h, SLIDE);
            let monitor = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of_val(&info) as u32;
            let mut wr: RECT = std::mem::zeroed();
            if GetMonitorInfoW(monitor, &mut info) != 0 && GetWindowRect(h, &mut wr) != 0 {
                let w = self.px(WIDTH);
                let height = self.height();
                let x = self.clamp_x(info.rcMonitor, w, wr.left);
                let y = self.top_y(info.rcMonitor.top);
                SetWindowPos(h, HWND_TOP, x, y, w, height, SWP_NOACTIVATE | SWP_NOZORDER);
                self.shape(h, w, height);
            }
        }
    }

    /// Reveal an idle bar only at the top four rows (centered or at the user's
    /// dragged horizontal position). Do not jump to the pointer mid-transfer.
    pub(super) fn reveal(&self, owner: HWND, pointer: Option<POINT>) {
        self.reveal_on(owner, pointer, None);
    }

    pub(super) fn reveal_on(&self, owner: HWND, pointer: Option<POINT>, preferred: Option<RECT>) {
        let h = self.window.get();
        if h.is_null() {
            return;
        }
        if self.dpi.get() != 0 {
            if self.collapsed.get() && pointer.is_some() {
                self.set_collapsed(h, false);
            }
            return;
        }
        // SAFETY: monitor rectangles and the pointer are in desktop
        // coordinates, including negative origins on secondary monitors.
        unsafe {
            let r = if let Some(p) = pointer {
                let monitor = MonitorFromPoint(p, MONITOR_DEFAULTTONULL);
                let mut info: MONITORINFO = std::mem::zeroed();
                info.cbSize = std::mem::size_of_val(&info) as u32;
                if GetMonitorInfoW(monitor, &mut info) == 0 {
                    return;
                }
                info.rcMonitor
            } else if let Some(rect) = preferred {
                rect
            } else {
                let monitor = MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST);
                let mut info: MONITORINFO = std::mem::zeroed();
                info.cbSize = std::mem::size_of_val(&info) as u32;
                if GetMonitorInfoW(monitor, &mut info) == 0 {
                    return;
                }
                info.rcMonitor
            };
            let width = r.right - r.left;
            let center = r.left + width / 2;
            let dpi = (GetDpiForWindow(owner) as i32)
                .max(96)
                .min(width * 96 / WIDTH);
            if dpi <= 0 {
                return;
            }
            let w_est = (WIDTH * dpi + 48) / 96;
            let target_x = self
                .custom_x
                .get()
                .map(|cx| cx.clamp(r.left + 8, (r.right - w_est - 8).max(r.left + 8)))
                .unwrap_or(center - w_est / 2);
            if let Some(p) = pointer {
                let over_center = (p.x - center).abs() <= (width / 6).min(128 * dpi / 96);
                let over_bar = p.x >= target_x && p.x <= target_x + w_est;
                if p.y - r.top > 3 || (!over_center && !over_bar) || WindowFromPoint(p) != owner {
                    return;
                }
            }
            self.dpi.set(dpi);
            self.collapsed.set(false);
            self.away_since.set(None);
            let w = self.px(WIDTH);
            let height = self.height();
            let x = self.clamp_x(r, w, target_x);
            if SetTimer(h, LEAVE, 125, None) == 0 {
                self.dpi.set(0);
                return;
            }
            // Timer-driven reveal keeps the input and frame loop responsive.
            self.offset.set(if SetTimer(h, SLIDE, 16, None) == 0 {
                0
            } else {
                -height
            });
            if SetWindowPos(h, HWND_TOP, x, self.top_y(r.top), w, height, SWP_NOACTIVATE) == 0 {
                self.hide();
                return;
            }
            self.shape(h, w, height);
            ShowWindow(h, SW_SHOWNA);
        }
    }

    fn shape(&self, h: HWND, w: i32, height: i32) {
        self.render_layered(h, w, height);
    }

    fn repaint(&self, h: HWND) {
        if self.dpi.get() > 0 {
            self.render_layered(h, self.px(WIDTH), self.height());
        }
    }

    pub(super) fn set_transport(&self, name: &'static str) {
        let h = self.window.get();
        if !h.is_null() && self.transport.replace(name) != name {
            // SAFETY: this popup belongs to the UI thread. Mirror the badge
            // in its title for accessibility even when the bar is collapsed.
            unsafe {
                SetWindowTextW(h, wide(&format!("X-Bridge · {name}")).as_ptr());
            }
            self.repaint(h);
        }
    }

    pub(super) fn progress(
        &self,
        owner: HWND,
        percent: Option<u8>,
        notice: &str,
        preferred: Option<RECT>,
    ) {
        let persistent_changed = self.persistent_notice.borrow().as_str() != notice;
        if persistent_changed {
            self.persistent_notice.replace(notice.into());
        }
        if self.transient_since.get().is_some() {
            if persistent_changed && !notice.is_empty() {
                self.transient_since.set(None);
            } else {
                self.apply_progress(owner, percent, None, preferred);
                return;
            }
        }
        self.apply_progress(owner, percent, Some(notice), preferred);
    }

    pub(super) fn flash(
        &self,
        owner: HWND,
        percent: Option<u8>,
        persistent: &str,
        notice: &str,
        preferred: Option<RECT>,
    ) {
        self.persistent_notice.replace(persistent.into());
        self.transient_since.set(Some(Instant::now()));
        self.away_since.set(None);
        self.apply_progress(owner, percent, Some(notice), preferred);
    }

    fn apply_progress(
        &self,
        owner: HWND,
        percent: Option<u8>,
        next_notice: Option<&str>,
        preferred: Option<RECT>,
    ) {
        let was_empty = self.notice.borrow().is_empty();
        let updated = match next_notice {
            Some(notice) => {
                let changed = self.notice.borrow().as_str() != notice;
                if changed {
                    self.notice.replace(notice.into());
                }
                changed
            }
            None => false,
        };
        let previous = self.percent.replace(percent);
        let h = self.window.get();
        if h.is_null() || self.dpi.get() == 0 {
            if percent.is_some() || !self.notice.borrow().is_empty() {
                self.reveal_on(owner, None, preferred);
            }
            return;
        }
        if previous == percent && !updated {
            return;
        }
        if updated && !self.notice.borrow().is_empty() {
            // Re-expand and reset the timer whenever a fresh notice arrives.
            self.away_since.set(None);
            if self.collapsed.get() {
                self.set_collapsed(h, false);
                return;
            }
        }
        if percent.is_some() && self.collapsed.get() {
            self.set_collapsed(h, false);
            return;
        }
        if percent.is_none() && self.notice.borrow().is_empty() && self.collapsed.get() {
            self.hide();
            return;
        }
        // SAFETY: keep an open menu anchored when progress starts or ends.
        // The leave timer hides the bar only after the user has moved away.
        unsafe {
            if previous.is_some() != percent.is_some()
                || was_empty != self.notice.borrow().is_empty()
            {
                KillTimer(h, SLIDE);
                self.offset.set(0);
                let w = self.px(WIDTH);
                let height = self.height();
                SetWindowPos(
                    h,
                    null_mut(),
                    0,
                    0,
                    w,
                    height,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                self.shape(h, w, height);
            } else {
                self.repaint(h);
            }
        }
    }

    fn tick(&self, h: HWND, id: usize) {
        if self.dpi.get() == 0 {
            return;
        }
        // SAFETY: this timer only runs on the popup's thread.
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            if GetWindowRect(h, &mut r) == 0 {
                return;
            }
            if id == SLIDE {
                let height = self
                    .surface
                    .borrow()
                    .as_ref()
                    .map_or(r.bottom - r.top, |s| s.h);
                self.offset
                    .set((self.offset.get() + (height + 3) / 4).min(0));
                if self.offset.get() == 0 {
                    KillTimer(h, SLIDE);
                }
                self.present_layered(h);
            } else if !self.tracking.get() && self.pressed.get().is_none() && !self.dragging.get() {
                let mut p = POINT { x: 0, y: 0 };
                let mut hit_rect = r;
                hit_rect.top -= self.px(6); // include the gap back to the trigger
                let inside = GetCursorPos(&mut p) != 0 && PtInRect(&hit_rect, p) != 0;
                if inside {
                    self.away_since.set(None);
                    if self.collapsed.get() {
                        self.set_collapsed(h, false);
                    }
                } else if self
                    .transient_since
                    .get()
                    .is_some_and(|t| t.elapsed() >= TRANSIENT_AFTER)
                {
                    let was_empty = self.notice.borrow().is_empty();
                    let persistent = self.persistent_notice.borrow().clone();
                    self.transient_since.set(None);
                    self.notice.replace(persistent);
                    self.away_since.set(None);
                    if self.percent.get().is_none() && self.notice.borrow().is_empty() {
                        self.hide();
                    } else if was_empty != self.notice.borrow().is_empty() {
                        KillTimer(h, SLIDE);
                        self.offset.set(0);
                        let w = self.px(WIDTH);
                        let height = self.height();
                        SetWindowPos(
                            h,
                            null_mut(),
                            0,
                            0,
                            w,
                            height,
                            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                        self.shape(h, w, height);
                    } else {
                        self.repaint(h);
                    }
                } else if self.percent.get().is_none() && self.notice.borrow().is_empty() {
                    self.hide();
                } else {
                    if self.hover.take().is_some() {
                        self.repaint(h);
                    }
                    if self.percent.get().is_none()
                        && !self.notice.borrow().is_empty()
                        && self.transient_since.get().is_none()
                    {
                        let since = self.away_since.get().unwrap_or_else(|| {
                            let now = Instant::now();
                            self.away_since.set(Some(now));
                            now
                        });
                        if !self.collapsed.get() && since.elapsed() >= COLLAPSE_AFTER {
                            self.set_collapsed(h, true);
                        }
                    } else {
                        self.away_since.set(None);
                    }
                }
            }
        }
    }

    fn click(&self, h: HWND, index: usize) {
        // SAFETY: TrackPopupMenu enters a nested loop. Keep the anchor visible
        // during tracking, and dispatch via the owner's ordinary command path.
        unsafe {
            let owner = GetWindow(h, GW_OWNER);
            let command = match index {
                EXIT => exchange::WINDOWED,
                CANCEL => exchange::CANCEL,
                _ => {
                    if GetMenuState(self.menu.get(), index as u32, MF_BYPOSITION)
                        & (MF_GRAYED | MF_DISABLED)
                        != 0
                    {
                        return;
                    }
                    let popup = GetSubMenu(self.menu.get(), index as i32);
                    let mut r = std::mem::zeroed();
                    if popup.is_null() || GetWindowRect(h, &mut r) == 0 {
                        return;
                    }
                    self.tracking.set(true);
                    let id = TrackPopupMenu(
                        popup,
                        TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN,
                        r.left + self.button(index).left,
                        r.bottom,
                        0,
                        owner,
                        null(),
                    );
                    self.tracking.set(false);
                    id as usize
                }
            };
            if command != 0 && IsWindow(owner) != 0 {
                PostMessageW(owner, WM_COMMAND, command, 0);
            }
        }
    }

    fn render_layered(&self, h: HWND, w: i32, height: i32) {
        if w <= 0 || height <= 0 || self.dpi.get() <= 0 {
            return;
        }
        let [session, transfer, display] = exchange::tabs();
        let labels = [
            session,
            transfer,
            display,
            launcher::tr("Exit full screen", "退出全屏"),
            launcher::tr("Cancel", "取消"),
        ];
        let face = if launcher::zh() {
            launcher::chinese_face().unwrap_or("Segoe UI")
        } else {
            "Segoe UI"
        };
        // COLORREF values (0x00BBGGRR) match the launcher's navy and mint palette.
        const NAVY: COLORREF = 0x372312;
        const BORDER: COLORREF = 0x806650;
        const MINT: COLORREF = 0xc7dd57;
        const MINT_HOT: COLORREF = 0xe2f28a;
        const HOT: COLORREF = 0x59432a;
        const WARN: COLORREF = 0x18478b;

        let bgr = |c: COLORREF| -> [f32; 3] {
            [
                ((c >> 16) & 0xff) as f32,
                ((c >> 8) & 0xff) as f32,
                (c & 0xff) as f32,
            ]
        };
        let sdf_rr = |px: f32, py: f32, l: f32, t: f32, r: f32, b: f32, rad: f32| -> f32 {
            let rad = rad.min((r - l) * 0.5).min((b - t) * 0.5).max(0.0);
            let cx = (l + r) * 0.5;
            let cy = (t + b) * 0.5;
            let hx = (r - l) * 0.5 - rad;
            let hy = (b - t) * 0.5 - rad;
            let dx = (px - cx).abs() - hx;
            let dy = (py - cy).abs() - hy;
            dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - rad
        };
        let seg_dist = |px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32| -> f32 {
            let vx = bx - ax;
            let vy = by - ay;
            let len2 = vx * vx + vy * vy;
            let t = if len2 > 1e-6 {
                (((px - ax) * vx + (py - ay) * vy) / len2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            (px - (ax + t * vx)).hypot(py - (ay + t * vy))
        };

        let uw = w as usize;
        let uh = height as usize;
        // Un-premultiplied float [B, G, R, A] canvas for sub-pixel SDF anti-aliasing.
        // Rendered once at offset 0 and cached as a 32-bit HBITMAP across SLIDE ticks.
        let mut canvas = vec![[0.0_f32; 4]; uw * uh];
        let y_off = 0.0_f32;
        if self.collapsed.get() {
            // Slim amber/mint top indicator strip for active assist/reconnect notices.
            let amber = bgr(WARN);
            let mint = bgr(MINT);
            let strip_rad = (height as f32 * 0.5 - 0.5).max(1.5);
            let stroke_w = (self.px(1) as f32).max(1.0);
            for y in 0..uh {
                let py = y as f32 + 0.5;
                for x in 0..uw {
                    let px = x as f32 + 0.5;
                    let d = sdf_rr(
                        px,
                        py,
                        0.5,
                        0.5,
                        w as f32 - 0.5,
                        height as f32 - 0.5,
                        strip_rad,
                    );
                    let alpha = (0.5 - d).clamp(0.0, 1.0);
                    if alpha > 0.0 {
                        let inner_d = d + stroke_w;
                        let edge_mix = (0.5 + inner_d).clamp(0.0, 1.0) * 0.75;
                        let cell = &mut canvas[y * uw + x];
                        cell[0] = amber[0] * (1.0 - edge_mix) + mint[0] * edge_mix;
                        cell[1] = amber[1] * (1.0 - edge_mix) + mint[1] * edge_mix;
                        cell[2] = amber[2] * (1.0 - edge_mix) + mint[2] * edge_mix;
                        cell[3] = alpha * 0.94;
                    }
                }
            }
            unsafe {
                let mut bmi: BITMAPINFO = std::mem::zeroed();
                bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                bmi.bmiHeader.biWidth = w;
                bmi.bmiHeader.biHeight = -height;
                bmi.bmiHeader.biPlanes = 1;
                bmi.bmiHeader.biBitCount = 32;
                bmi.bmiHeader.biCompression = BI_RGB;
                let mut bits: *mut core::ffi::c_void = null_mut();
                let dib =
                    CreateDIBSection(null_mut(), &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
                if !dib.is_null() && !bits.is_null() {
                    let pixels = std::slice::from_raw_parts_mut(bits.cast::<u8>(), uw * uh * 4);
                    for (i, cell) in canvas.iter().enumerate() {
                        let a = (cell[3] * 255.0).round().clamp(0.0, 255.0);
                        let af = a / 255.0;
                        let out = &mut pixels[i * 4..i * 4 + 4];
                        out[0] = (cell[0] * af).round().clamp(0.0, 255.0) as u8;
                        out[1] = (cell[1] * af).round().clamp(0.0, 255.0) as u8;
                        out[2] = (cell[2] * af).round().clamp(0.0, 255.0) as u8;
                        out[3] = a as u8;
                    }
                    self.surface
                        .replace(Some(CachedSurface { dib, w, h: height }));
                } else if !dib.is_null() {
                    DeleteObject(dib);
                }
            }
            self.present_layered(h);
            return;
        }
        let outer_rad = (self.px(20) as f32).min(height as f32 * 0.5 - 0.5);
        let navy = bgr(NAVY);
        let border = bgr(BORDER);
        let stroke_w = (self.px(1) as f32).max(1.1);

        for y in 0..uh {
            let py = y as f32 + 0.5;
            for x in 0..uw {
                let px = x as f32 + 0.5;
                let d = sdf_rr(
                    px,
                    py,
                    0.5,
                    0.5 + y_off,
                    w as f32 - 0.5,
                    height as f32 - 0.5 + y_off,
                    outer_rad,
                );
                let alpha = (0.5 - d).clamp(0.0, 1.0);
                if alpha > 0.0 {
                    let inner_d = d + stroke_w;
                    let border_mix = (0.5 + inner_d).clamp(0.0, 1.0);
                    let cell = &mut canvas[y * uw + x];
                    cell[0] = navy[0] * (1.0 - border_mix) + border[0] * border_mix;
                    cell[1] = navy[1] * (1.0 - border_mix) + border[1] * border_mix;
                    cell[2] = navy[2] * (1.0 - border_mix) + border[2] * border_mix;
                    cell[3] = alpha;
                }
            }
        }

        let fill_pill = |canvas: &mut [[f32; 4]], r: RECT, color: COLORREF, diameter: i32| {
            let col = bgr(color);
            let rad = self.px(diameter) as f32 * 0.5;
            let l = r.left as f32;
            let t = r.top as f32 + y_off;
            let rr = r.right as f32;
            let bb = r.bottom as f32 + y_off;
            let x0 = (l.floor() as i32 - 1).clamp(0, w) as usize;
            let x1 = (rr.ceil() as i32 + 1).clamp(0, w) as usize;
            let y0 = (t.floor() as i32 - 1).clamp(0, height) as usize;
            let y1 = (bb.ceil() as i32 + 1).clamp(0, height) as usize;
            for y in y0..y1 {
                let py = y as f32 + 0.5;
                for x in x0..x1 {
                    let cell = &mut canvas[y * uw + x];
                    if cell[3] <= 0.0 {
                        continue;
                    }
                    let d = sdf_rr(x as f32 + 0.5, py, l, t, rr, bb, rad);
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    if cov > 0.0 {
                        cell[0] = cell[0] * (1.0 - cov) + col[0] * cov;
                        cell[1] = cell[1] * (1.0 - cov) + col[1] * cov;
                        cell[2] = cell[2] * (1.0 - cov) + col[2] * cov;
                    }
                }
            }
        };

        let draw_chevron = |canvas: &mut [[f32; 4]], cx: f32, cy_local: f32, color: COLORREF| {
            let col = bgr(color);
            let cy = cy_local + y_off;
            let hw = self.px(4) as f32;
            let hh = self.px(2) as f32;
            let half_th = (self.px(1) as f32 * 0.72).max(0.72);
            let x0 = ((cx - hw - 3.0).floor() as i32).clamp(0, w) as usize;
            let x1 = ((cx + hw + 3.0).ceil() as i32).clamp(0, w) as usize;
            let y0 = ((cy - hh - 3.0).floor() as i32).clamp(0, height) as usize;
            let y1 = ((cy + hh + 3.0).ceil() as i32).clamp(0, height) as usize;
            for y in y0..y1 {
                let py = y as f32 + 0.5;
                for x in x0..x1 {
                    let cell = &mut canvas[y * uw + x];
                    if cell[3] <= 0.0 {
                        continue;
                    }
                    let px = x as f32 + 0.5;
                    let d1 = seg_dist(px, py, cx - hw, cy - hh * 0.6, cx, cy + hh * 0.9);
                    let d2 = seg_dist(px, py, cx, cy + hh * 0.9, cx + hw, cy - hh * 0.6);
                    let d = d1.min(d2) - half_th;
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    if cov > 0.0 {
                        cell[0] = cell[0] * (1.0 - cov) + col[0] * cov;
                        cell[1] = cell[1] * (1.0 - cov) + col[1] * cov;
                        cell[2] = cell[2] * (1.0 - cov) + col[2] * cov;
                    }
                }
            }
        };

        let mut text_items: Vec<(RECT, String, COLORREF)> = Vec::with_capacity(7);
        let badge = self.rect(294, 10, 58, 24);
        fill_pill(&mut canvas, badge, HOT, 20);
        text_items.push((badge, self.transport.get().to_owned(), MINT));
        for (i, name) in labels.into_iter().enumerate() {
            if i == CANCEL && self.percent.get().is_none() {
                break;
            }
            let mut r = self.button(i);
            let active = self.hover.get() == Some(i);
            if i == EXIT {
                fill_pill(&mut canvas, r, if active { MINT_HOT } else { MINT }, 28);
            } else if active {
                fill_pill(&mut canvas, r, HOT, 28);
            }
            if i < EXIT {
                let cx = (r.right - self.px(13)) as f32;
                let cy = self.px(22) as f32;
                draw_chevron(&mut canvas, cx, cy, MINT);
                r.right -= self.px(12);
            }
            text_items.push((r, name.to_owned(), if i == EXIT { NAVY } else { 0xffffff }));
        }
        let notice = self.notice.borrow().clone();
        if !notice.is_empty() {
            let y = if self.percent.get().is_some() { 74 } else { 42 };
            fill_pill(&mut canvas, self.rect(14, y, WIDTH - 28, 28), WARN, 20);
            text_items.push((self.rect(23, y, WIDTH - 46, 28), notice, 0xffffff));
        }
        if let Some(p) = self.percent.get() {
            text_items.push((
                self.rect(10, 42, 134, 28),
                format!("{}  {p}%", launcher::tr("Transfer", "传输进度")),
                MINT,
            ));
            fill_pill(&mut canvas, self.rect(148, 54, WIDTH - 256, 5), HOT, 5);
            if p > 0 {
                fill_pill(
                    &mut canvas,
                    self.rect(148, 54, ((WIDTH - 256) * i32::from(p) / 100).max(5), 5),
                    MINT,
                    5,
                );
            }
        }

        // SAFETY: create temporary 32-bit DIB sections for antialiased glyph mask
        // extraction and UpdateLayeredWindow upload, freeing all GDI handles before return.
        unsafe {
            let screen_dc = GetDC(null_mut());
            if screen_dc.is_null() {
                return;
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_null() {
                ReleaseDC(null_mut(), screen_dc);
                return;
            }
            let mut bmi: BITMAPINFO = std::mem::zeroed();
            bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = w;
            bmi.bmiHeader.biHeight = -height;
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB;

            let mut bits: *mut core::ffi::c_void = null_mut();
            let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if !dib.is_null() && !bits.is_null() {
                let old_bmp = SelectObject(mem_dc, dib);
                let font = CreateFontW(
                    -self.px(15),
                    0,
                    0,
                    0,
                    500,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET.into(),
                    0,
                    0,
                    ANTIALIASED_QUALITY.into(),
                    0,
                    wide(face).as_ptr(),
                );
                let old_font = SelectObject(mem_dc, font);
                SetBkMode(mem_dc, TRANSPARENT as i32);
                SetTextColor(mem_dc, 0x00ffffff);

                let pixels = std::slice::from_raw_parts_mut(bits.cast::<u8>(), uw * uh * 4);
                pixels.fill(0);

                for (mut r, text, color) in text_items {
                    DrawTextW(
                        mem_dc,
                        wide(&text).as_ptr(),
                        -1,
                        &mut r,
                        DT_NOPREFIX | DT_SINGLELINE | DT_CENTER | DT_VCENTER | DT_END_ELLIPSIS,
                    );
                    GdiFlush();
                    let ink = bgr(color);
                    let x0 = r.left.clamp(0, w) as usize;
                    let x1 = r.right.clamp(0, w) as usize;
                    let y0 = r.top.clamp(0, height) as usize;
                    let y1 = r.bottom.clamp(0, height) as usize;
                    for y in y0..y1 {
                        for x in x0..x1 {
                            let idx = (y * uw + x) * 4;
                            let cov_max = pixels[idx].max(pixels[idx + 1]).max(pixels[idx + 2]);
                            if cov_max > 0 {
                                let cov = f32::from(cov_max) / 255.0;
                                let cell = &mut canvas[y * uw + x];
                                if cell[3] > 0.0 {
                                    cell[0] = cell[0] * (1.0 - cov) + ink[0] * cov;
                                    cell[1] = cell[1] * (1.0 - cov) + ink[1] * cov;
                                    cell[2] = cell[2] * (1.0 - cov) + ink[2] * cov;
                                }
                                pixels[idx..idx + 4].fill(0);
                            }
                        }
                    }
                }

                // Convert float canvas into premultiplied 32-bit BGRA for ULW_ALPHA.
                for (i, cell) in canvas.iter().enumerate() {
                    let a = (cell[3] * 255.0).round().clamp(0.0, 255.0);
                    let af = a / 255.0;
                    let out = &mut pixels[i * 4..i * 4 + 4];
                    out[0] = (cell[0] * af).round().clamp(0.0, 255.0) as u8;
                    out[1] = (cell[1] * af).round().clamp(0.0, 255.0) as u8;
                    out[2] = (cell[2] * af).round().clamp(0.0, 255.0) as u8;
                    out[3] = a as u8;
                }

                SelectObject(mem_dc, old_font);
                if !font.is_null() {
                    DeleteObject(font);
                }
                SelectObject(mem_dc, old_bmp);
                self.surface
                    .replace(Some(CachedSurface { dib, w, h: height }));
            } else if !dib.is_null() {
                DeleteObject(dib);
            }
            DeleteDC(mem_dc);
            ReleaseDC(null_mut(), screen_dc);
        }
        self.present_layered(h);
    }

    fn present_layered(&self, h: HWND) {
        let (dib, w, height) = {
            let guard = self.surface.borrow();
            let Some(surface) = guard.as_ref() else {
                return;
            };
            (surface.dib, surface.w, surface.h)
        };
        let src_y = (-self.offset.get()).clamp(0, (height - 1).max(0));
        let vis_h = (height - src_y).max(1);
        // SAFETY: dib stays owned by self.surface on the UI thread; RefCell borrow
        // is dropped before calling USER32/GDI UpdateLayeredWindow.
        unsafe {
            let screen_dc = GetDC(null_mut());
            if screen_dc.is_null() {
                return;
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if !mem_dc.is_null() {
                let old_bmp = SelectObject(mem_dc, dib);
                let dst_size = SIZE { cx: w, cy: vis_h };
                let src_pt = POINT { x: 0, y: src_y };
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                UpdateLayeredWindow(
                    h,
                    screen_dc,
                    null(),
                    &dst_size,
                    mem_dc,
                    &src_pt,
                    0,
                    &blend,
                    ULW_ALPHA,
                );
                SelectObject(mem_dc, old_bmp);
                DeleteDC(mem_dc);
            }
            ReleaseDC(null_mut(), screen_dc);
        }
    }

    fn paint(&self, h: HWND) {
        // SAFETY: satisfy WM_PAINT if sent; actual pixels live in the ULW_ALPHA surface.
        unsafe {
            let mut ps = std::mem::zeroed();
            let _ = BeginPaint(h, &mut ps);
            EndPaint(h, &ps);
        }
        if self.surface.borrow().is_some() {
            self.present_layered(h);
        } else {
            self.repaint(h);
        }
    }
}

unsafe extern "system" fn capsule_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    ffi::callback_guard(0, || {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
        // SAFETY: install passes a field of the boxed viewer. Windows destroys
        // owned popups before the owning window and the box outlives both.
        unsafe {
            if msg == WM_NCCREATE {
                let cs = &*(lp as *const CREATESTRUCTW);
                SetWindowLongPtrW(h, GWLP_USERDATA, cs.lpCreateParams as isize);
            }
            let ptr = GetWindowLongPtrW(h, GWLP_USERDATA) as *const Capsule;
            if ptr.is_null() {
                return DefWindowProcW(h, msg, wp, lp);
            }
            let bar = &*ptr;
            match msg {
                WM_MOUSEACTIVATE => return MA_NOACTIVATE as isize,
                WM_ERASEBKGND => return 1,
                WM_PAINT => bar.paint(h),
                WM_TIMER => bar.tick(h, wp),
                WM_MOUSEMOVE => {
                    bar.away_since.set(None);
                    if bar.collapsed.get() {
                        bar.set_collapsed(h, false);
                        return 0;
                    }
                    if bar.dragging.get() {
                        let mut pt = POINT { x: 0, y: 0 };
                        let mut wr: RECT = std::mem::zeroed();
                        let monitor = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
                        let mut info: MONITORINFO = std::mem::zeroed();
                        info.cbSize = std::mem::size_of_val(&info) as u32;
                        if GetCursorPos(&mut pt) != 0
                            && GetWindowRect(h, &mut wr) != 0
                            && GetMonitorInfoW(monitor, &mut info) != 0
                        {
                            let w = wr.right - wr.left;
                            let new_x =
                                bar.clamp_x(info.rcMonitor, w, pt.x - bar.drag_anchor_dx.get());
                            bar.custom_x.set(Some(new_x));
                            SetWindowPos(
                                h,
                                HWND_TOP,
                                new_x,
                                bar.top_y(info.rcMonitor.top),
                                0,
                                0,
                                SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                            );
                        }
                        return 0;
                    }
                    let next = bar.hit(lp);
                    if bar.hover.replace(next) != next {
                        bar.repaint(h);
                    }
                }
                WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                    bar.away_since.set(None);
                    if bar.collapsed.get() {
                        bar.set_collapsed(h, false);
                        return 0;
                    }
                    if let Some(i) = bar.hit(lp) {
                        bar.pressed.set(Some(i));
                        SetCapture(h);
                    } else {
                        let mut pt = POINT { x: 0, y: 0 };
                        let mut wr: RECT = std::mem::zeroed();
                        if GetCursorPos(&mut pt) != 0 && GetWindowRect(h, &mut wr) != 0 {
                            bar.dragging.set(true);
                            bar.drag_anchor_dx.set(pt.x - wr.left);
                            SetCapture(h);
                        }
                    }
                }
                WM_LBUTTONUP => {
                    if bar.dragging.replace(false) {
                        ReleaseCapture();
                    } else if let Some(i) = bar.pressed.take() {
                        ReleaseCapture();
                        if bar.hit(lp) == Some(i) {
                            bar.click(h, i);
                        }
                    }
                }
                WM_CAPTURECHANGED => {
                    bar.pressed.set(None);
                    bar.dragging.set(false);
                }
                WM_NCDESTROY => {
                    bar.surface.replace(None);
                    bar.window.set(null_mut());
                    SetWindowLongPtrW(h, GWLP_USERDATA, 0);
                    return DefWindowProcW(h, msg, wp, lp);
                }
                _ => return DefWindowProcW(h, msg, wp, lp),
            }
            0
        }
    })
}
