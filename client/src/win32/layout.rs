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
}

#[derive(Default)]
pub struct Layout {
    native: Cell<bool>,
    updating: Cell<bool>,
    restore: Cell<Option<Restore>>,
    span: Cell<bool>,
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
        if !self.fullscreen() || (!self.span.get() && p.y > 3) {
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
    pub fn update_menu(&self, root: HMENU) {
        menu::check(root, exchange::NATIVE, self.native.get());
        menu::check(
            root,
            exchange::FULLSCREEN,
            self.fullscreen() && !self.span.get(),
        );
        menu::check(root, exchange::SPAN, self.fullscreen() && self.span.get());
    }
    pub fn exit_fullscreen(&self, hwnd: HWND) {
        if self.fullscreen() {
            self.toggle(hwnd, self.span.get());
        }
    }
    pub fn fit(&self, hwnd: HWND, size: Size) {
        self.native.set(false);
        self.update(hwnd, size);
    }
    pub fn viewport(&self, hwnd: HWND, size: Size) -> Option<Viewport> {
        // SAFETY: hwnd belongs to the current UI thread.
        let mut r: RECT = unsafe { std::mem::zeroed() };
        unsafe {
            GetClientRect(hwnd, &mut r);
        }
        if self.native.get() {
            Viewport::native(
                r.right,
                r.bottom,
                size,
                position(hwnd, SB_HORZ),
                position(hwnd, SB_VERT),
            )
        } else {
            Viewport::fit(r.right, r.bottom, size)
        }
    }

    pub fn toggle_native(&self, hwnd: HWND, size: Size) {
        self.native.set(!self.native.get());
        self.update(hwnd, size);
    }
    pub fn update(&self, hwnd: HWND, size: Size) {
        if self.updating.replace(true) {
            return;
        }
        // SAFETY: SetScrollInfo may issue a nested WM_SIZE. The guard above
        // bounds recursion. A new scrollbar can require the other one.
        unsafe {
            if !self.native.get() {
                ShowScrollBar(hwnd, SB_BOTH, 0);
            } else {
                for _ in 0..2 {
                    for (bar, len) in [(SB_HORZ, size.w), (SB_VERT, size.h)] {
                        let mut r = std::mem::zeroed();
                        GetClientRect(hwnd, &mut r);
                        let page = if bar == SB_HORZ { r.right } else { r.bottom };
                        let mut si = scroll_info(SIF_RANGE | SIF_PAGE | SIF_POS);
                        si.nMax = len as i32 - 1;
                        si.nPage = page.max(1) as u32;
                        si.nPos = position(hwnd, bar);
                        SetScrollInfo(hwnd, bar, &si, 1);
                    }
                }
            }
            InvalidateRect(hwnd, null(), 0);
        }
        self.updating.set(false);
    }
    pub fn scroll(&self, hwnd: HWND, horizontal: bool, wp: WPARAM) {
        if !self.native.get() {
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

    pub fn toggle(&self, hwnd: HWND, span: bool) {
        // SAFETY: preserve this window's original placement and menu through
        // both fullscreen modes. Do not change the user's display modes.
        unsafe {
            if let Some(original) = self.restore.get() {
                if self.span.get() == span {
                    self.restore.set(None);
                    SetWindowLongPtrW(hwnd, GWL_STYLE, original.style);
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
                    return;
                }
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
                }));
                SetWindowLongPtrW(hwnd, GWL_STYLE, style & !(WS_OVERLAPPEDWINDOW as isize));
            }
            self.span.set(span);
            self.reframe(hwnd);
        }
    }

    pub fn reframe(&self, hwnd: HWND) -> bool {
        if self.restore.get().is_none() {
            return false;
        }
        // SAFETY: use physical coordinates, including negative virtual origins.
        unsafe {
            let (x, y, w, h) = if self.span.get() {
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
