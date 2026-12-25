//! Windows can select a menu font with no CJK glyphs even when the launcher
//! itself has an appropriate font. Keep native command routing and selection.
//! Store numeric indexes only in itemData. One table belongs to each UI owner.
use super::*;
use std::cell::{Cell, RefCell};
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
const WIDTH: i32 = 416;
const EXIT: usize = 3;
const CANCEL: usize = 4;

#[derive(Default)]
pub(super) struct Capsule {
    window: Cell<HWND>,
    menu: Cell<HMENU>,
    dpi: Cell<i32>,
    hover: Cell<Option<usize>>,
    pressed: Cell<Option<usize>>,
    tracking: Cell<bool>,
    percent: Cell<Option<u8>>,
    notice: RefCell<String>,
    offset: Cell<i32>,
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
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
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

    fn px(&self, n: i32) -> i32 {
        (n * self.dpi.get() + 48) / 96
    }
    fn height(&self) -> i32 {
        self.px(44
            + 32 * i32::from(self.percent.get().is_some())
            + 32 * i32::from(!self.notice.borrow().is_empty()))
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
            EXIT => self.rect(294, 6, 114, 32),
            CANCEL => self.rect(316, 42, 84, 28),
            _ => self.rect(8 + index as i32 * 94, 6, 92, 32),
        }
    }
    fn hit(&self, lp: LPARAM) -> Option<usize> {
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

    /// Reveal an idle bar only in the middle of the top four rows. Do not
    /// follow the pointer mid-transfer.
    pub(super) fn reveal(&self, owner: HWND, pointer: Option<POINT>) {
        let h = self.window.get();
        if h.is_null() || self.dpi.get() != 0 {
            return;
        }
        // SAFETY: monitor rectangles and the pointer are in desktop
        // coordinates, including negative origins on secondary monitors.
        unsafe {
            let monitor = match pointer {
                Some(p) => MonitorFromPoint(p, MONITOR_DEFAULTTONULL),
                None => MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST),
            };
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of_val(&info) as u32;
            if GetMonitorInfoW(monitor, &mut info) == 0 {
                return;
            }
            let r = info.rcMonitor;
            let width = r.right - r.left;
            let center = r.left + width / 2;
            let dpi = (GetDpiForWindow(owner) as i32)
                .max(96)
                .min(width * 96 / WIDTH);
            if dpi <= 0 {
                return;
            }
            if let Some(p) = pointer
                && (p.y - r.top > 3
                    || (p.x - center).abs() > (width / 6).min(128 * dpi / 96)
                    || WindowFromPoint(p) != owner)
            {
                return;
            }
            self.dpi.set(dpi);
            let w = self.px(WIDTH);
            let height = self.height();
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
            self.shape(h, w, height);
            if SetWindowPos(
                h,
                HWND_TOP,
                center - w / 2,
                r.top + self.px(6),
                w,
                height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            ) == 0
            {
                self.hide();
            }
        }
    }

    fn shape(&self, h: HWND, w: i32, height: i32) {
        // SAFETY: a successful SetWindowRgn transfers ownership to USER32.
        unsafe {
            let y = self.offset.get();
            let d = self.px(40);
            let region = CreateRoundRectRgn(0, y, w + 1, y + height + 1, d, d);
            if !region.is_null() && SetWindowRgn(h, region, 1) == 0 {
                DeleteObject(region);
            }
            InvalidateRect(h, null(), 0);
        }
    }

    pub(super) fn progress(&self, owner: HWND, percent: Option<u8>, notice: &str) {
        let was_empty = self.notice.borrow().is_empty();
        let updated = self.notice.borrow().as_str() != notice;
        if updated {
            self.notice.replace(notice.into());
        }
        let previous = self.percent.replace(percent);
        let h = self.window.get();
        if h.is_null() || self.dpi.get() == 0 {
            if percent.is_some() || !notice.is_empty() {
                self.reveal(owner, None);
            }
            return;
        }
        if previous == percent && !updated {
            return;
        }
        // SAFETY: keep an open menu anchored when progress starts or ends.
        // The leave timer hides the bar only after the user has moved away.
        unsafe {
            if previous.is_some() != percent.is_some() || was_empty != notice.is_empty() {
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
                InvalidateRect(h, null(), 0);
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
                let height = r.bottom - r.top;
                self.offset
                    .set((self.offset.get() + (height + 3) / 4).min(0));
                if self.offset.get() == 0 {
                    KillTimer(h, SLIDE);
                }
                self.shape(h, r.right - r.left, height);
            } else if !self.tracking.get() && self.pressed.get().is_none() {
                let mut p = POINT { x: 0, y: 0 };
                r.top -= self.px(6); // include the gap back to the trigger
                if GetCursorPos(&mut p) == 0 || PtInRect(&r, p) == 0 {
                    if self.percent.get().is_none() && self.notice.borrow().is_empty() {
                        self.hide();
                    } else if self.hover.take().is_some() {
                        InvalidateRect(h, null(), 0);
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

    fn paint(&self, h: HWND) {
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
        // COLORREF values (BGR) match the launcher's navy and mint palette.
        const NAVY: COLORREF = 0x372312;
        const MINT: COLORREF = 0xc7dd57;
        const HOT: COLORREF = 0x59432a;
        // SAFETY: paint only in the popup. Restore all selected GDI objects
        // before releasing our font and ending the paint transaction.
        unsafe {
            let mut ps = std::mem::zeroed();
            let dc = BeginPaint(h, &mut ps);
            if !dc.is_null() && self.dpi.get() > 0 {
                let saved = SaveDC(dc);
                if saved != 0 {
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
                        CLEARTYPE_QUALITY.into(),
                        0,
                        wide(face).as_ptr(),
                    );
                    SelectObject(dc, font);
                    SelectObject(dc, GetStockObject(DC_BRUSH));
                    SetBkMode(dc, TRANSPARENT as i32);
                    SetViewportOrgEx(dc, 0, self.offset.get(), null_mut());
                    let fill = |r: RECT, color, corner| {
                        SetDCBrushColor(dc, color);
                        let d = self.px(corner);
                        RoundRect(dc, r.left, r.top, r.right, r.bottom, d, d);
                    };
                    let label = |mut r: RECT, name: &str, color| {
                        SetTextColor(dc, color);
                        DrawTextW(
                            dc,
                            wide(name).as_ptr(),
                            -1,
                            &mut r,
                            DT_NOPREFIX | DT_SINGLELINE | DT_CENTER | DT_VCENTER | DT_END_ELLIPSIS,
                        );
                    };
                    // Keep the silhouette visible over dark remote panels.
                    SelectObject(dc, GetStockObject(DC_PEN));
                    SetDCPenColor(dc, 0x806650);
                    SetDCBrushColor(dc, NAVY);
                    let d = self.px(40);
                    RoundRect(dc, 0, 0, self.px(WIDTH), self.height(), d, d);
                    SelectObject(dc, GetStockObject(NULL_PEN));
                    for (i, name) in labels.into_iter().enumerate() {
                        if i == CANCEL && self.percent.get().is_none() {
                            break;
                        }
                        let mut r = self.button(i);
                        let active = self.hover.get() == Some(i);
                        if i == EXIT {
                            fill(r, if active { 0xe2f28a } else { MINT }, 28);
                        } else if active {
                            fill(r, HOT, 28);
                        }
                        if i < EXIT {
                            let x = r.right - self.px(13);
                            let y = self.px(21);
                            let pts = [
                                POINT {
                                    x: x - self.px(4),
                                    y,
                                },
                                POINT {
                                    x: x + self.px(4),
                                    y,
                                },
                                POINT {
                                    x,
                                    y: y + self.px(4),
                                },
                            ];
                            SetDCBrushColor(dc, MINT);
                            Polygon(dc, pts.as_ptr(), 3);
                            r.right -= self.px(12);
                        }
                        label(r, name, if i == EXIT { NAVY } else { 0xffffff });
                    }
                    if !self.notice.borrow().is_empty() {
                        let y = if self.percent.get().is_some() { 74 } else { 42 };
                        let warning = self.rect(14, y, WIDTH - 28, 28);
                        fill(warning, 0x18478b, 20);
                        label(
                            self.rect(23, y, WIDTH - 46, 28),
                            &self.notice.borrow(),
                            0xffffff,
                        );
                    }
                    if let Some(p) = self.percent.get() {
                        label(
                            self.rect(10, 42, 134, 28),
                            &format!("{}  {p}%", launcher::tr("Transfer", "传输进度")),
                            MINT,
                        );
                        fill(self.rect(148, 54, 160, 5), HOT, 5);
                        if p > 0 {
                            fill(self.rect(148, 54, 160 * i32::from(p) / 100, 5), MINT, 5);
                        }
                    }
                    RestoreDC(dc, saved);
                    if !font.is_null() {
                        DeleteObject(font);
                    }
                }
            }
            EndPaint(h, &ps);
        }
    }
}

unsafe extern "system" fn capsule_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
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
                let next = bar.hit(lp);
                if bar.hover.replace(next) != next {
                    InvalidateRect(h, null(), 0);
                }
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                if let Some(i) = bar.hit(lp) {
                    bar.pressed.set(Some(i));
                    SetCapture(h);
                }
            }
            WM_LBUTTONUP => {
                if let Some(i) = bar.pressed.take() {
                    ReleaseCapture();
                    if bar.hit(lp) == Some(i) {
                        bar.click(h, i);
                    }
                }
            }
            WM_CAPTURECHANGED => bar.pressed.set(None),
            WM_NCDESTROY => {
                bar.window.set(null_mut());
                SetWindowLongPtrW(h, GWLP_USERDATA, 0);
                return DefWindowProcW(h, msg, wp, lp);
            }
            _ => return DefWindowProcW(h, msg, wp, lp),
        }
        0
    }
}
