//! Local layout is independent of the remote desktop's pixel dimensions.
use super::*;
use std::cell::{Cell, RefCell};
use windows_sys::Win32::UI::Controls::{SetScrollInfo, ShowScrollBar};
use xb_client::interaction::{
    MonitorInfo, MonitorRect, Viewport, resolve_monitor_selection, sort_monitors,
    toggle_monitor_selection,
};
use xb_protocol::Size;

#[derive(Clone, Copy, PartialEq, Eq)]
enum FullscreenMode {
    Single,
    Span,
    Selected,
}

#[derive(Clone, Copy)]
struct Restore {
    placement: WINDOWPLACEMENT,
    menu: HMENU,
    style: isize,
    mode: FullscreenMode,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Scale {
    #[default]
    Fit,
    Percent(u16),
    Follow,
}

#[derive(Default)]
pub struct Layout {
    scale: Cell<Scale>,
    updating: Cell<bool>,
    restore: Cell<Option<Restore>>,
    selected_monitors: RefCell<Vec<String>>,
    anchor_rect: Cell<Option<RECT>>,
    has_region: Cell<bool>,
}

/// Enumerate physical monitors in deterministic spatial order (left-to-right, top-to-bottom).
pub(super) fn enumerate_monitors() -> Vec<MonitorInfo> {
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        // SAFETY: `data` points to a Vec<MonitorInfo> alive for the synchronous EnumDisplayMonitors call.
        unsafe {
            let list = &mut *(data as *mut Vec<MonitorInfo>);
            let mut info: MONITORINFOEXW = std::mem::zeroed();
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(monitor, (&mut info as *mut MONITORINFOEXW).cast()) != 0 {
                let r = info.monitorInfo.rcMonitor;
                let len = info
                    .szDevice
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(info.szDevice.len());
                let key = String::from_utf16_lossy(&info.szDevice[..len]);
                list.push(MonitorInfo {
                    key,
                    rect: MonitorRect {
                        left: r.left,
                        top: r.top,
                        right: r.right,
                        bottom: r.bottom,
                    },
                    primary: (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
                });
            }
        }
        1
    }
    let mut monitors = Vec::new();
    // SAFETY: EnumDisplayMonitors invokes `collect` synchronously on this thread.
    let ok = unsafe {
        EnumDisplayMonitors(
            null_mut(),
            null(),
            Some(collect),
            (&mut monitors as *mut Vec<MonitorInfo>) as LPARAM,
        )
    };
    if ok == 0 {
        return Vec::new();
    }
    sort_monitors(monitors)
}

fn current_monitor_key(hwnd: HWND, monitors: &[MonitorInfo]) -> Option<String> {
    // SAFETY: queries the monitor currently containing most of `hwnd`.
    let handle = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if unsafe { GetMonitorInfoW(handle, (&mut info as *mut MONITORINFOEXW).cast()) } == 0 {
        return None;
    }
    let len = info
        .szDevice
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.szDevice.len());
    let key = String::from_utf16_lossy(&info.szDevice[..len]);
    let r = info.monitorInfo.rcMonitor;
    monitors
        .iter()
        .find(|m| !key.is_empty() && m.key == key)
        .or_else(|| {
            monitors.iter().find(|m| {
                m.rect.left == r.left
                    && m.rect.top == r.top
                    && m.rect.right == r.right
                    && m.rect.bottom == r.bottom
            })
        })
        .map(|m| m.key.clone())
}

fn clear_window_region(hwnd: HWND, has_region: &Cell<bool>) -> bool {
    if !has_region.get() {
        return true;
    }
    // SAFETY: passing NULL clears any custom region and restores the full window rectangle.
    let ok = unsafe { SetWindowRgn(hwnd, null_mut(), 1) } != 0;
    if ok {
        has_region.set(false);
    }
    ok
}

fn apply_window_region(
    hwnd: HWND,
    local_rects: Option<&[MonitorRect]>,
    has_region: &Cell<bool>,
) -> bool {
    let Some(rects) = local_rects else {
        return clear_window_region(hwnd, has_region);
    };
    if rects.is_empty() {
        return false;
    }
    // SAFETY: SetWindowRgn takes ownership of `combined` only when it returns non-zero.
    // Any creation or CombineRgn failure aborts before touching the window region.
    unsafe {
        let combined = CreateRectRgn(0, 0, 0, 0);
        if combined.is_null() {
            return false;
        }
        for r in rects {
            let part = CreateRectRgn(r.left, r.top, r.right, r.bottom);
            if part.is_null() {
                DeleteObject(combined);
                return false;
            }
            let rc = CombineRgn(combined, combined, part, RGN_OR);
            DeleteObject(part);
            if rc == 0 {
                DeleteObject(combined);
                return false;
            }
        }
        if SetWindowRgn(hwnd, combined, 1) == 0 {
            DeleteObject(combined);
            return false;
        }
        has_region.set(true);
        true
    }
}

fn scroll_info(mask: u32) -> SCROLLINFO {
    SCROLLINFO {
        cbSize: std::mem::size_of::<SCROLLINFO>() as u32,
        fMask: mask,
        nMin: 0,
        nMax: 0,
        nPage: 0,
        nPos: 0,
        nTrackPos: 0,
    }
}
fn position(hwnd: HWND, bar: i32) -> i32 {
    let mut si = scroll_info(SIF_POS);
    // SAFETY: initialized SCROLLINFO and a standard non-client scroll bar.
    unsafe {
        GetScrollInfo(hwnd, bar, &mut si);
    }
    si.nPos
}
impl Layout {
    pub fn fullscreen(&self) -> bool {
        self.restore.get().is_some()
    }
    pub fn anchor_rect(&self) -> Option<RECT> {
        self.anchor_rect.get()
    }
    pub fn top_edge(&self, hwnd: HWND, lp: LPARAM) -> Option<POINT> {
        let mut p = POINT {
            x: lp as i16 as i32,
            y: (lp >> 16) as i16 as i32,
        };
        // A spanned or selected multi-monitor desktop can have monitor tops at different heights.
        let mode = self.window_mode();
        if !self.fullscreen()
            || (p.y > 3 && mode != exchange::SPAN && mode != exchange::MONITORS_MODE)
        {
            return None;
        }
        // SAFETY: this is a client-coordinate mouse move from the viewer.
        (unsafe { ClientToScreen(hwnd, &mut p) } != 0).then_some(p)
    }
    pub fn menu(&self, hwnd: HWND) -> HMENU {
        // SAFETY: The detached menu stays alive until restore or Layout::drop.
        self.restore
            .get()
            .map_or_else(|| unsafe { GetMenu(hwnd) }, |s| s.menu)
    }
    pub fn window_mode(&self) -> usize {
        match self.restore.get() {
            None => exchange::WINDOWED,
            Some(saved) => match saved.mode {
                FullscreenMode::Single => exchange::FULLSCREEN,
                FullscreenMode::Span => exchange::SPAN,
                FullscreenMode::Selected => exchange::MONITORS_MODE,
            },
        }
    }
    pub fn selected_monitor_indices(&self) -> Vec<usize> {
        let selected = self.selected_monitors.borrow();
        if self.window_mode() != exchange::MONITORS_MODE || selected.is_empty() {
            return Vec::new();
        }
        enumerate_monitors()
            .into_iter()
            .enumerate()
            .filter(|(_, m)| selected.iter().any(|k| k == &m.key))
            .map(|(i, _)| i + 1)
            .collect()
    }
    pub fn active_monitor_keys(&self, hwnd: HWND, monitors: &[MonitorInfo]) -> Vec<String> {
        match self.restore.get().map(|s| s.mode) {
            Some(FullscreenMode::Span) => monitors.iter().map(|m| m.key.clone()).collect(),
            Some(FullscreenMode::Single) => {
                current_monitor_key(hwnd, monitors).into_iter().collect()
            }
            Some(FullscreenMode::Selected) => self.selected_monitors.borrow().clone(),
            None => Vec::new(),
        }
    }
    pub fn update_menu(&self, hwnd: HWND, root: HMENU) {
        let mode = self.window_mode();
        for id in [exchange::WINDOWED, exchange::FULLSCREEN, exchange::SPAN] {
            menu::check(root, id, mode == id);
        }
        let monitors = enumerate_monitors();
        let active = self.active_monitor_keys(hwnd, &monitors);
        for i in 0..xb_client::interaction::MAX_MONITORS {
            let checked = monitors
                .get(i)
                .is_some_and(|m| active.iter().any(|k| k == &m.key));
            menu::check(root, exchange::MONITOR_FIRST + i, checked);
        }
        let scale = self.scale.get();
        menu::check(root, exchange::FIT, scale == Scale::Fit);
        menu::check(root, exchange::NATIVE, scale == Scale::Percent(100));
        menu::check(root, exchange::FOLLOW, scale == Scale::Follow);
        for (i, percent) in exchange::ZOOMS.into_iter().enumerate() {
            menu::check(
                root,
                exchange::ZOOM_FIRST + i,
                scale == Scale::Percent(percent),
            );
        }
    }
    pub fn scale(&self) -> Scale {
        self.scale.get()
    }
    pub fn set_scale(&self, hwnd: HWND, size: Size, scale: Scale) {
        if self.scale.replace(scale) != scale {
            self.update(hwnd, size);
        }
    }
    pub fn viewport(&self, hwnd: HWND, size: Size) -> Option<Viewport> {
        // SAFETY: hwnd belongs to the current UI thread.
        let mut r: RECT = unsafe { std::mem::zeroed() };
        unsafe {
            GetClientRect(hwnd, &mut r);
        }
        if let Scale::Percent(percent) = self.scale.get() {
            Viewport::scaled(
                r.right,
                r.bottom,
                size,
                percent,
                position(hwnd, SB_HORZ),
                position(hwnd, SB_VERT),
            )
        } else {
            Viewport::fit(r.right, r.bottom, size)
        }
    }

    pub fn update(&self, hwnd: HWND, size: Size) {
        if self.updating.replace(true) {
            return;
        }
        // SAFETY: SetScrollInfo may issue a nested WM_SIZE. The guard above
        // bounds recursion. A new scrollbar can require the other one.
        unsafe {
            if let Scale::Percent(percent) = self.scale.get()
                && let Some((width, height)) = Viewport::scaled_size(size, percent)
            {
                // With both bars present each can keep the other visible
                // even when the new image fits the original client area.
                let bars = WS_HSCROLL | WS_VSCROLL;
                if GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & bars == bars {
                    let mut r = std::mem::zeroed();
                    let dpi = GetDpiForWindow(hwnd);
                    if GetClientRect(hwnd, &mut r) != 0
                        && width <= r.right + GetSystemMetricsForDpi(SM_CXVSCROLL, dpi)
                        && height <= r.bottom + GetSystemMetricsForDpi(SM_CYHSCROLL, dpi)
                    {
                        ShowScrollBar(hwnd, SB_BOTH, 0);
                    }
                }
                for _ in 0..2 {
                    for (bar, len) in [(SB_HORZ, width), (SB_VERT, height)] {
                        let mut r = std::mem::zeroed();
                        GetClientRect(hwnd, &mut r);
                        let page = if bar == SB_HORZ { r.right } else { r.bottom };
                        let mut si = scroll_info(SIF_RANGE | SIF_PAGE | SIF_POS);
                        si.nMax = len - 1;
                        si.nPage = page.max(1) as u32;
                        si.nPos = position(hwnd, bar);
                        SetScrollInfo(hwnd, bar, &si, 1);
                    }
                }
            } else {
                ShowScrollBar(hwnd, SB_BOTH, 0);
            }
            InvalidateRect(hwnd, null(), 0);
        }
        self.updating.set(false);
    }
    pub fn scroll(&self, hwnd: HWND, horizontal: bool, wp: WPARAM) {
        if !matches!(self.scale.get(), Scale::Percent(_)) {
            return;
        }
        let bar = if horizontal { SB_HORZ } else { SB_VERT };
        let mut si = scroll_info(SIF_ALL);
        // SAFETY: all scroll positions are clamped by the standard control.
        unsafe {
            if GetScrollInfo(hwnd, bar, &mut si) == 0 {
                return;
            }
            si.nPos = match (wp & 65535) as i32 {
                SB_LINEUP => si.nPos - 24,
                SB_LINEDOWN => si.nPos + 24,
                SB_PAGEUP => si.nPos - si.nPage as i32,
                SB_PAGEDOWN => si.nPos + si.nPage as i32,
                SB_TOP => 0,
                SB_BOTTOM => si.nMax,
                SB_THUMBTRACK | SB_THUMBPOSITION => si.nTrackPos,
                _ => return,
            };
            si.fMask = SIF_POS;
            SetScrollInfo(hwnd, bar, &si, 1);
            InvalidateRect(hwnd, null(), 0);
        }
    }

    fn enter_fullscreen(&self, hwnd: HWND, mode: FullscreenMode) -> bool {
        // SAFETY: preserve placement and the detached menu across fullscreen transitions.
        unsafe {
            if let Some(saved) = self.restore.get() {
                self.restore.set(Some(Restore { mode, ..saved }));
                true
            } else {
                let mut placement: WINDOWPLACEMENT = std::mem::zeroed();
                placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
                if GetWindowPlacement(hwnd, &mut placement) == 0 {
                    return false;
                }
                let menu = GetMenu(hwnd);
                if menu.is_null() || SetMenu(hwnd, null_mut()) == 0 {
                    return false;
                }
                if IsZoomed(hwnd) != 0 {
                    ShowWindow(hwnd, SW_RESTORE);
                }
                let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
                self.restore.set(Some(Restore {
                    placement,
                    menu,
                    style,
                    mode,
                }));
                SetWindowLongPtrW(hwnd, GWL_STYLE, style & !(WS_OVERLAPPEDWINDOW as isize));
                true
            }
        }
    }

    pub fn toggle_monitor(&self, hwnd: HWND, index: usize) -> (Option<&'static str>, bool) {
        let monitors = enumerate_monitors();
        let Some(clicked) = monitors.get(index) else {
            return (
                Some(launcher::tr(
                    "Monitor list changed; please reopen the menu",
                    "显示器列表已变化，请重新打开菜单选择",
                )),
                true,
            );
        };
        let current = self.active_monitor_keys(hwnd, &monitors);
        match toggle_monitor_selection(&monitors, &current, &clicked.key) {
            None => (self.set_window_mode(hwnd, exchange::WINDOWED), false),
            Some(next) => {
                self.selected_monitors.replace(next);
                if self.enter_fullscreen(hwnd, FullscreenMode::Selected) {
                    (self.reframe_with_notice(hwnd), false)
                } else {
                    (
                        Some(launcher::tr(
                            "Could not enter full screen mode",
                            "无法进入全屏模式",
                        )),
                        false,
                    )
                }
            }
        }
    }

    pub fn set_window_mode(&self, hwnd: HWND, id: usize) -> Option<&'static str> {
        if id == self.window_mode() {
            return None;
        }
        // SAFETY: preserve placement and the detached menu across fullscreen
        // modes. Scrollbars belong to the current scale, not the saved one.
        unsafe {
            if id == exchange::WINDOWED {
                self.anchor_rect.set(None);
                self.selected_monitors.borrow_mut().clear();
                clear_window_region(hwnd, &self.has_region);
                if let Some(original) = self.restore.take() {
                    let bars = (WS_HSCROLL | WS_VSCROLL) as isize;
                    let current = GetWindowLongPtrW(hwnd, GWL_STYLE);
                    SetWindowLongPtrW(hwnd, GWL_STYLE, (original.style & !bars) | (current & bars));
                    SetMenu(hwnd, original.menu);
                    SetWindowPlacement(hwnd, &original.placement);
                    SetWindowPos(
                        hwnd,
                        null_mut(),
                        0,
                        0,
                        0,
                        0,
                        SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE | SWP_NOMOVE,
                    );
                }
                return None;
            }
            let mode = if id == exchange::SPAN {
                FullscreenMode::Span
            } else {
                FullscreenMode::Single
            };
            self.selected_monitors.borrow_mut().clear();
            if self.enter_fullscreen(hwnd, mode) {
                self.reframe_with_notice(hwnd)
            } else {
                Some(launcher::tr(
                    "Could not enter full screen mode",
                    "无法进入全屏模式",
                ))
            }
        }
    }

    pub fn reframe(&self, hwnd: HWND) -> bool {
        let Some(saved) = self.restore.get() else {
            return false;
        };
        self.apply_frame(hwnd, saved.mode).0
    }

    pub fn reframe_with_notice(&self, hwnd: HWND) -> Option<&'static str> {
        let saved = self.restore.get()?;
        self.apply_frame(hwnd, saved.mode).1
    }

    fn apply_frame(&self, hwnd: HWND, mode: FullscreenMode) -> (bool, Option<&'static str>) {
        // SAFETY: use physical coordinates, including negative virtual origins.
        unsafe {
            let (x, y, w, h, region_rects, anchor, notice) = match mode {
                FullscreenMode::Span => {
                    let (vx, vy, vw, vh) = (
                        GetSystemMetrics(SM_XVIRTUALSCREEN),
                        GetSystemMetrics(SM_YVIRTUALSCREEN),
                        GetSystemMetrics(SM_CXVIRTUALSCREEN),
                        GetSystemMetrics(SM_CYVIRTUALSCREEN),
                    );
                    if vw <= 0 || vh <= 0 {
                        self.set_window_mode(hwnd, exchange::WINDOWED);
                        return (
                            false,
                            Some(launcher::tr(
                                "Unable to detect monitors; returned to windowed mode",
                                "无法获取显示器信息，已退回窗口模式",
                            )),
                        );
                    }
                    (vx, vy, vw, vh, None, None, None)
                }
                FullscreenMode::Single => {
                    let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                    let mut info: MONITORINFO = std::mem::zeroed();
                    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
                    if GetMonitorInfoW(monitor, &mut info) == 0 {
                        self.set_window_mode(hwnd, exchange::WINDOWED);
                        return (
                            false,
                            Some(launcher::tr(
                                "Unable to detect monitors; returned to windowed mode",
                                "无法获取显示器信息，已退回窗口模式",
                            )),
                        );
                    }
                    let r = info.rcMonitor;
                    (
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        None,
                        Some(r),
                        None,
                    )
                }
                FullscreenMode::Selected => {
                    let monitors = enumerate_monitors();
                    let fallback = current_monitor_key(hwnd, &monitors);
                    let selected = self.selected_monitors.borrow().clone();
                    let Some(resolved) =
                        resolve_monitor_selection(&monitors, &selected, fallback.as_deref())
                    else {
                        self.set_window_mode(hwnd, exchange::WINDOWED);
                        return (
                            false,
                            Some(launcher::tr(
                                "Unable to detect monitors; returned to windowed mode",
                                "无法获取显示器信息，已退回窗口模式",
                            )),
                        );
                    };
                    self.selected_monitors.replace(resolved.effective_keys);
                    let clipped = resolved.region_rects.is_some();
                    let notice = if resolved.replaced_all {
                        Some(launcher::tr(
                            "Selected monitors disconnected; moved to available display",
                            "所选显示器已断开，已切回可用屏幕",
                        ))
                    } else if resolved.fell_back && clipped {
                        Some(launcher::tr(
                            "Disconnected monitor removed; selection has gaps and hides part of the screen. Press F8 for single monitor",
                            "已断开的显示器已移除；组合有空隙，部分远端画面不可见。F8 可切回单屏",
                        ))
                    } else if resolved.fell_back {
                        Some(launcher::tr(
                            "Disconnected monitor removed from selection",
                            "已断开的显示器已从组合中移除",
                        ))
                    } else if clipped {
                        Some(launcher::tr(
                            "Selection has gaps; part of the remote screen is hidden. Press F8 for single monitor",
                            "组合有空隙，部分远端画面不可见。F8 可切回单屏",
                        ))
                    } else {
                        None
                    };
                    let b = resolved.bounds;
                    let a = resolved.anchor_rect;
                    (
                        b.left,
                        b.top,
                        b.right - b.left,
                        b.bottom - b.top,
                        resolved.region_rects,
                        Some(RECT {
                            left: a.left,
                            top: a.top,
                            right: a.right,
                            bottom: a.bottom,
                        }),
                        notice,
                    )
                }
            };
            self.anchor_rect.set(anchor);
            if SetWindowPos(
                hwnd,
                null_mut(),
                x,
                y,
                w,
                h,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            ) == 0
            {
                self.set_window_mode(hwnd, exchange::WINDOWED);
                return (
                    false,
                    Some(launcher::tr(
                        "Could not position full screen window; returned to windowed mode",
                        "无法调整全屏窗口位置，已退回窗口模式",
                    )),
                );
            }
            if !apply_window_region(hwnd, region_rects.as_deref(), &self.has_region) {
                self.set_window_mode(hwnd, exchange::WINDOWED);
                return (
                    false,
                    Some(launcher::tr(
                        "Could not clip selected monitors; returned to windowed mode",
                        "无法裁剪显示器组合区域，已退回窗口模式",
                    )),
                );
            }
            (true, notice)
        }
    }
}
impl Drop for Layout {
    fn drop(&mut self) {
        if let Some(saved) = self.restore.take() {
            // SAFETY: the unattached menu would otherwise outlive the window.
            unsafe {
                DestroyMenu(saved.menu);
            }
        }
    }
}
