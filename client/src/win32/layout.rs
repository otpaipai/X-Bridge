//! Local layout is independent of the remote desktop's pixel dimensions.
use super::*;
use std::cell::Cell;
use windows_sys::Win32::UI::Controls::{SetScrollInfo, ShowScrollBar};
use xb_client::interaction::Viewport;
use xb_protocol::Size;

#[derive(Clone, Copy)]
struct Restore {
    placement: WINDOWPLACEMENT,
    menu: HMENU,
    style: isize,
    span: bool,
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
    pub fn top_edge(&self, hwnd: HWND, lp: LPARAM) -> Option<POINT> {
        let mut p = POINT {
            x: lp as i16 as i32,
            y: (lp >> 16) as i16 as i32,
        };
        // A spanned desktop can have monitor tops at different heights.
        if !self.fullscreen() || (p.y > 3 && self.window_mode() != exchange::SPAN) {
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
            Some(saved) if saved.span => exchange::SPAN,
            Some(_) => exchange::FULLSCREEN,
        }
    }
    pub fn update_menu(&self, root: HMENU) {
        for id in [exchange::WINDOWED, exchange::FULLSCREEN, exchange::SPAN] {
            menu::check(root, id, self.window_mode() == id);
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

    pub fn set_window_mode(&self, hwnd: HWND, id: usize) {
        if id == self.window_mode() {
            return;
        }
        // SAFETY: preserve placement and the detached menu across fullscreen
        // modes. Scrollbars belong to the current scale, not the saved one.
        unsafe {
            if id == exchange::WINDOWED {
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
                return;
            }
            let span = id == exchange::SPAN;
            if let Some(saved) = self.restore.get() {
                self.restore.set(Some(Restore { span, ..saved }));
            } else {
                let mut placement: WINDOWPLACEMENT = std::mem::zeroed();
                placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
                if GetWindowPlacement(hwnd, &mut placement) == 0 {
                    return;
                }
                let menu = GetMenu(hwnd);
                if menu.is_null() || SetMenu(hwnd, null_mut()) == 0 {
                    return;
                }
                if IsZoomed(hwnd) != 0 {
                    ShowWindow(hwnd, SW_RESTORE);
                }
                let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
                self.restore.set(Some(Restore {
                    placement,
                    menu,
                    style,
                    span,
                }));
                SetWindowLongPtrW(hwnd, GWL_STYLE, style & !(WS_OVERLAPPEDWINDOW as isize));
            }
            self.reframe(hwnd);
        }
    }

    pub fn reframe(&self, hwnd: HWND) -> bool {
        let Some(saved) = self.restore.get() else {
            return false;
        };
        // SAFETY: use physical coordinates, including negative virtual origins.
        unsafe {
            let (x, y, w, h) = if saved.span {
                (
                    GetSystemMetrics(SM_XVIRTUALSCREEN),
                    GetSystemMetrics(SM_YVIRTUALSCREEN),
                    GetSystemMetrics(SM_CXVIRTUALSCREEN),
                    GetSystemMetrics(SM_CYVIRTUALSCREEN),
                )
            } else {
                let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                let mut info: MONITORINFO = std::mem::zeroed();
                info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
                if GetMonitorInfoW(monitor, &mut info) == 0 {
                    return false;
                }
                let r = info.rcMonitor;
                (r.left, r.top, r.right - r.left, r.bottom - r.top)
            };
            SetWindowPos(
                hwnd,
                null_mut(),
                x,
                y,
                w,
                h,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
        true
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
