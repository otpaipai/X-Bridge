use super::*;
use std::{
    cell::Cell,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, SetFocus, VK_F4,
};
use xb_client::{
    damage::{Damage, source_clip, unscaled},
    interaction::{InputQueue, Viewport, keycode, side_buttons, wheel_button},
    live::View,
};
use xb_protocol::{
    Size,
    live::{CursorShape, Input, InputStream},
    window::Window as UpdateWindowConfig,
};
use xb_raster::Desktop;
use xb_transport::{Wire, Writer};

const FRAME_READY: u32 = WM_APP + 1;
const LINK_ENDED: u32 = WM_APP + 2;
const CURSOR_READY: u32 = WM_APP + 3;
const SIZE_READY: u32 = WM_APP + 5;
const SIZE_SETTLED: usize = 62;

#[derive(Default)]
struct Shared {
    log: Option<timing::Log>,
    damage: Arc<Mutex<Damage>>,
    updates: Option<UpdateWindowConfig>,
    inputs: Mutex<InputQueue>,
    input_ready: tokio::sync::Notify,
    input_sent: tokio::sync::Notify,
    resize: Mutex<Option<Size>>,
    result: Mutex<Option<(Size, bool)>>,
    cursor: Mutex<Option<CursorShape>>,
    stopped: AtomicBool,
    wake_pending: AtomicBool,
    minimized: AtomicBool,
}
struct Window {
    desktop: Arc<RwLock<Desktop>>,
    size: Cell<Size>,
    resizing: Cell<bool>,
    pending: Cell<Option<Size>>,
    follow: Cell<bool>,
    shared: Arc<Shared>,
    held: Cell<u16>,
    wheel: Cell<i32>,
    hwheel: Cell<i32>,
    cursor: cursor::Pointer,
    actions: exchange::Actions,
    layout: layout::Layout,
    bar: menu::Capsule,
    dirty: Cell<bool>,
    shortcuts: Cell<u128>,
}

impl Window {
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
        if self.resizing.get() && e != Input::ReleaseAll {
            return;
        }
        if let Ok(mut q) = self.shared.inputs.lock() {
            q.push(e);
            self.shared.input_ready.notify_one();
        }
    }
    fn release(&self) {
        self.held.set(0);
        self.wheel.set(0);
        self.hwheel.set(0);
        self.event(Input::ReleaseAll);
    }
    fn button(&self, hwnd: HWND, button: u8, down: bool) {
        if self.resizing.get() {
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
    fn follow(&self, hwnd: HWND, yes: bool) {
        self.follow.set(yes);
        if yes {
            self.layout.fit(hwnd, self.size.get());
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
        self.release();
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
                self.actions.status(
                    hwnd,
                    launcher::tr("Size exceeds server limit", "尺寸超过服务器上限"),
                );
            }
            if let Some(pending) = self.pending.take() {
                self.resize(hwnd, pending);
            }
        }
    }
    fn update_bar(&self, hwnd: HWND) {
        if self.layout.fullscreen() && !self.shared.minimized.load(Ordering::Acquire) {
            self.bar.progress(hwnd, self.actions.percent());
        } else {
            self.bar.hide();
        }
    }
    fn update_controls(&self, hwnd: HWND) {
        let menu = self.layout.menu(hwnd);
        if !menu.is_null() {
            self.layout.update_menu(menu);
            menu::check(menu, exchange::FOLLOW, self.follow.get());
            menu::check(menu, exchange::DIRTY, self.dirty.get());
            self.actions.update_menu(menu);
        }
        self.update_bar(hwnd);
    }
    fn command(&self, hwnd: HWND, id: usize) {
        self.release();
        // SAFETY: commands here always run on the active window's UI thread.
        unsafe {
            ReleaseCapture();
        }
        match id {
            exchange::DISCONNECT => unsafe {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            },
            exchange::PINYIN | exchange::REMOTE_F4 => {
                let (modifier, key) = if id == exchange::PINYIN {
                    (37, 65)
                } else {
                    (64, 70)
                };
                for (code, down) in [
                    (modifier, true),
                    (key, true),
                    (key, false),
                    (modifier, false),
                ] {
                    self.event(Input::Key { code, down });
                }
            }
            exchange::NATIVE => {
                self.follow(hwnd, false);
                self.layout.toggle_native(hwnd, self.size.get());
            }
            exchange::FOLLOW => self.follow(hwnd, !self.follow.get()),
            exchange::RESIZE => {
                self.layout.fit(hwnd, self.size.get());
                self.match_window(hwnd);
            }
            exchange::HD..=exchange::UHD => {
                self.follow(hwnd, false);
                let (w, h) =
                    [(1280, 800), (1920, 1080), (2560, 1440), (3840, 2160)][id - exchange::HD];
                self.resize(hwnd, Size { w, h });
            }
            exchange::DIRTY => {
                self.dirty.set(!self.dirty.get());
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
            exchange::FULLSCREEN | exchange::SPAN => {
                self.bar.hide();
                self.layout.toggle(hwnd, id == exchange::SPAN);
            }
            exchange::EXIT_FULLSCREEN => self.layout.exit_fullscreen(hwnd),
            other => self.actions.start(hwnd, other),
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
            self.event(m);
            true
        } else {
            false
        }
    }

    fn invalidate_updates(&self, hwnd: HWND) {
        // Release the accumulator before calling user32. The next committed
        // frame can immediately start a new batch, even during a repaint.
        let partial = self
            .dirty
            .get()
            .then(|| {
                let batch = std::mem::take(&mut *self.shared.damage.lock().ok()?);
                batch.take(self.viewport(hwnd)?)
            })
            .flatten();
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
        let begin = self.shared.log.as_ref().map(|_| std::time::Instant::now());
        let mut drawn = None;
        // SAFETY: BeginPaint and EndPaint are paired on WM_PAINT. The read
        // guard pins the complete top-down BGRA surface during StretchDIBits.
        unsafe {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let dc = BeginPaint(hwnd, &mut ps);
            if !dc.is_null() {
                let bg = GetStockObject(BLACK_BRUSH);
                if let Some(v) = self.viewport(hwnd)
                    && let Ok(guard) = self.desktop.read()
                    && let Some((size, pixels)) = guard.image()
                    && size == v.source
                {
                    // Centering a one-pixel surplus leaves a zero origin.
                    // Clear the exposed part of each margin independently.
                    let p = ps.rcPaint;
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
                    let mut info: BITMAPINFO = std::mem::zeroed();
                    info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                    info.bmiHeader.biWidth = size.w as i32;
                    info.bmiHeader.biHeight = -(size.h as i32);
                    info.bmiHeader.biPlanes = 1;
                    info.bmiHeader.biBitCount = 32;
                    info.bmiHeader.biCompression = BI_RGB;
                    SetStretchBltMode(dc, COLORONCOLOR);
                    let mut sampled = 0;
                    let mut lines = 0;
                    let partial = self.dirty.get() && unscaled(v);
                    let clip = source_clip(v, p.left, p.top, p.right, p.bottom);
                    if partial && let Some(rect) = clip {
                        // Keep the original stride. Rebase the top-down DIB
                        // at the first affected row and limit its height.
                        let y = rect.y as usize;
                        let stride = size.w as usize * 4;
                        let data = &pixels[y * stride..(y + rect.size.h as usize) * stride];
                        let width = rect.size.w as i32;
                        let height = rect.size.h as i32;
                        info.bmiHeader.biHeight = -height;
                        lines = StretchDIBits(
                            dc,
                            v.left + rect.x,
                            v.top + rect.y,
                            width,
                            height,
                            rect.x,
                            0,
                            width,
                            height,
                            data.as_ptr().cast(),
                            &info,
                            DIB_RGB_COLORS,
                            SRCCOPY,
                        );
                        sampled = rect.size.w * rect.size.h;
                    }
                    if !partial || (clip.is_some() && lines <= 0) {
                        // Scaling needs one common sampling origin. A GDI
                        // failure on a subrectangle also retries the full DIB.
                        info.bmiHeader.biHeight = -(size.h as i32);
                        lines = StretchDIBits(
                            dc,
                            v.left,
                            v.top,
                            v.width,
                            v.height,
                            0,
                            0,
                            size.w as i32,
                            size.h as i32,
                            pixels.as_ptr().cast(),
                            &info,
                            DIB_RGB_COLORS,
                            SRCCOPY,
                        );
                        sampled = size.w * size.h;
                    }
                    drawn = Some((guard.stamp().frame, lines > 0, sampled));
                } else {
                    FillRect(dc, &ps.rcPaint, bg);
                }
            }
            EndPaint(hwnd, &ps);
        }
        if let (Some(log), Some(begin), Some((frame, success, sampled))) =
            (&self.shared.log, begin, drawn)
        {
            log.draw(frame, begin, success, sampled);
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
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
            exchange::READY => {
                w.actions.finish(hwnd);
                w.update_controls(hwnd);
                0
            }
            WM_TIMER if wp == exchange::PROGRESS => {
                w.actions.progress(hwnd);
                w.update_bar(hwnd);
                0
            }
            SIZE_READY => {
                w.resized(hwnd);
                0
            }
            WM_TIMER if wp == SIZE_SETTLED => {
                KillTimer(hwnd, SIZE_SETTLED);
                if w.follow.get() {
                    w.match_window(hwnd);
                }
                0
            }
            WM_HSCROLL | WM_VSCROLL if lp == 0 => {
                w.layout.scroll(hwnd, msg == WM_HSCROLL, wp);
                0
            }
            WM_DISPLAYCHANGE => {
                w.bar.hide();
                w.layout.reframe(hwnd);
                w.update_bar(hwnd);
                0
            }
            WM_PAINT => {
                w.paint(hwnd);
                0
            }
            WM_ERASEBKGND => 1,
            WM_SETCURSOR if (lp as u32 & 0xffff) == HTCLIENT && w.show_cursor_here(hwnd) => 1,
            CURSOR_READY => {
                let next = w
                    .shared
                    .cursor
                    .lock()
                    .ok()
                    .and_then(|mut pending| pending.take());
                if let Some(next) = next {
                    w.cursor.update(&next);
                    w.show_cursor_here(hwnd);
                }
                0
            }
            FRAME_READY => {
                w.shared.wake_pending.store(false, Ordering::Release);
                w.invalidate_updates(hwnd);
                0
            }
            WM_SIZE => {
                if wp == SIZE_MINIMIZED as usize {
                    w.bar.hide();
                    w.release();
                    ReleaseCapture();
                } else {
                    w.layout.update(hwnd, w.size.get());
                    if w.follow.get() {
                        SetTimer(hwnd, SIZE_SETTLED, 350, None);
                    }
                }
                w.shared
                    .minimized
                    .store(wp == SIZE_MINIMIZED as usize, Ordering::Release);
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
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_LBUTTONDBLCLK | WM_MBUTTONDOWN | WM_MBUTTONUP
            | WM_MBUTTONDBLCLK | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_RBUTTONDBLCLK
            | WM_XBUTTONDOWN | WM_XBUTTONUP | WM_XBUTTONDBLCLK => {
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
                if wp < 128 {
                    let mask = 1u128 << wp;
                    if w.shortcuts.get() & mask != 0 {
                        if !down {
                            w.shortcuts.set(w.shortcuts.get() & !mask);
                        }
                        return 0;
                    }
                    if down
                        && lp & (1 << 30) == 0
                        && let Some(id) = exchange::shortcut(wp)
                    {
                        w.shortcuts.set(w.shortcuts.get() | mask);
                        w.command(hwnd, id);
                        return 0;
                    }
                }
                if msg == WM_SYSKEYDOWN && wp == VK_F4 as usize {
                    return DefWindowProcW(hwnd, msg, wp, lp);
                }
                if let Some(code) = keycode((lp >> 16) as u8, lp & (1 << 24) != 0)
                    && (!down || lp & (1 << 30) == 0)
                {
                    w.event(Input::Key { code, down });
                }
                0
            }
            WM_SYSCHAR | WM_CHAR => 0,
            WM_KILLFOCUS | WM_CANCELMODE => {
                w.shortcuts.set(0);
                w.release();
                ReleaseCapture();
                0
            }
            WM_CAPTURECHANGED => {
                if w.held.get() != 0 {
                    w.release();
                }
                0
            }
            WM_CLOSE | LINK_ENDED => {
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                w.shared.stopped.store(true, Ordering::Release);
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
}

type Lane = tokio::sync::Mutex<InputStream>;

async fn send_input(shared: &Shared, lane: &Lane, writer: Writer) -> Result<()> {
    loop {
        shared.input_ready.notified().await;
        loop {
            if shared.stopped.load(Ordering::Acquire) {
                return Ok(());
            }
            let mut input = lane.lock().await;
            let batch = shared.inputs.lock().unwrap().take();
            if batch.is_empty() {
                break;
            }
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
    while view.pending() > 0 {
        view.advance(wire, None, u64::MAX).await?;
        if let Some(log) = &shared.log {
            log.frame(view);
        }
    }
    Ok(())
}

async fn frames(
    wire: &mut Wire,
    view: &mut View,
    shared: &Shared,
    window: usize,
    lane: Option<&Lane>,
) -> Result<()> {
    // Wait for the very first baseline before permitting asynchronous input.
    let mut first = match lane {
        Some(lane) => Some(lane.lock().await),
        None => None,
    };
    while !shared.stopped.load(Ordering::Acquire) {
        let resize = shared.resize.lock().unwrap().take();
        let input = if lane.is_none() {
            shared.inputs.lock().unwrap().take()
        } else {
            Vec::new()
        };
        let minimized = shared.minimized.load(Ordering::Acquire);
        let mut changed = if lane.is_none() {
            view.step(wire, &input).await?
        } else {
            let config = if minimized || resize.is_some() {
                None
            } else {
                shared.updates
            };
            view.advance(wire, config, u64::MAX).await?
        };
        if let Some(log) = &shared.log {
            log.frame(view);
        }
        first.take();
        if let Some(size) = resize {
            // Stop the sender across both resize and the new baseline ACK.
            // The UI already cleared old coordinates and queued ReleaseAll.
            let mut guard = match lane {
                Some(lane) => Some(lane.lock().await),
                None => None,
            };
            let previous = view.session.size;
            drain(wire, view, shared).await?;
            let ok = view.resize(wire, size).await?;
            if let Some(log) = &shared.log {
                log.frame(view);
            }
            if view.session.size != previous
                && let Some(ref mut input) = guard
            {
                input.resized()?;
            }
            *shared.result.lock().unwrap() = Some((view.session.size, ok));
            // SAFETY: no pointer or geometry is carried by this wake-up.
            unsafe {
                PostMessageW(window as HWND, SIZE_READY, 0, 0);
            }
            changed = true;
        }
        if let Some(next) = view.cursor.take()
            && shared.cursor.lock().unwrap().replace(next).is_none()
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
                PostMessageW(window as HWND, FRAME_READY, 0, 0);
            }
        }
        if view.pending() > 0 {
            // The server owns pacing during an open window.
            continue;
        } else if shared.minimized.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(200)).await;
        } else if !changed {
            let idle = Duration::from_millis(10);
            if lane.is_some() {
                // One coalesced permit can also arrive during the prior
                // response. Never cancel a partially read frame to consume it.
                let _ = tokio::time::timeout(idle, shared.input_sent.notified()).await;
            } else {
                tokio::time::sleep(idle).await;
            }
        }
    }
    drain(wire, view, shared).await
}

async fn stream(mut wire: Wire, mut view: View, shared: Arc<Shared>, window: usize) -> Result<()> {
    if std::env::var("XBRIDGE_INPUT").as_deref() == Ok("inline") {
        frames(&mut wire, &mut view, &shared, window, None).await?;
    } else {
        let lane = Lane::new(InputStream::new(view.session.epoch));
        let writer = wire.writer();
        tokio::try_join!(
            biased;
            frames(&mut wire, &mut view, &shared, window, Some(&lane)),
            send_input(&shared, &lane, writer),
        )?;
    }
    view.detach(&mut wire).await?;
    wire.finish().await
}

pub fn open(
    endpoint: ClientEndpoint,
    id: Id,
    log_path: Option<std::path::PathBuf>,
    depth: Option<u8>,
    paint_full: bool,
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
    let mut wire = runtime.block_on(endpoint.connect())?;
    let mut view = runtime.block_on(View::attach(&mut wire, id))?;
    let ticket = runtime.block_on(view.authorize(&mut wire))?;
    let size = view.session.size;
    let class = wide("XBridge.Desktop");
    register(&class, Some(wndproc))?;
    let caption = format!("{}  ·  X-Bridge", view.session.name);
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
    let w = Box::new(Window {
        desktop: view.desktop.clone(),
        size: Cell::new(size),
        resizing: Cell::new(false),
        follow: Cell::new(false),
        pending: Cell::new(None),
        shared: Arc::new(Shared {
            log,
            damage,
            updates: (depth > 1).then_some(UpdateWindowConfig {
                depth,
                period_ms: 16,
            }),
            ..Shared::default()
        }),
        held: Cell::new(0),
        wheel: Cell::new(0),
        hwheel: Cell::new(0),
        cursor: cursor::Pointer::default(),
        actions: exchange::Actions::new(runtime.handle().clone(), endpoint, ticket, caption),
        layout: layout::Layout::default(),
        bar: menu::Capsule::default(),
        dirty: Cell::new(dirty_paint),
        shortcuts: Cell::new(0),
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
        w.update_controls(h);
        // Physical key forwarding uses the remote input method. Do not
        // simultaneously compose a second string in the local IME.
        windows_sys::Win32::UI::Input::Ime::ImmAssociateContextEx(h, null_mut(), 0);
        ShowWindow(h, SW_SHOWNORMAL);
        UpdateWindow(h);
        h
    };
    let window = hwnd as usize;
    let shared = w.shared.clone();
    let worker = runtime.spawn(async move {
        let result = stream(wire, view, shared.clone(), window).await;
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
    w.shared.input_ready.notify_one();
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
