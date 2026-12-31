//! Cross-platform logic for the Win32 view's coordinate and input handling.
use std::collections::VecDeque;
use xb_protocol::{
    Size,
    live::{Input, MAX_INPUT},
};

/// Windows reports the 4th/5th physical buttons in the high word of
/// WM_XBUTTON*. X11 reserves 4–7 for vertical and horizontal wheel ticks.
pub fn side_buttons(mask: u16) -> impl Iterator<Item = u8> {
    [(1, 8), (2, 9)]
        .into_iter()
        .filter_map(move |(bit, button)| (mask & bit != 0).then_some(button))
}

pub fn wheel_button(horizontal: bool, positive: bool) -> u8 {
    match (horizontal, positive) {
        (false, true) => 4,
        (false, false) => 5,
        (true, false) => 6,
        (true, true) => 7,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Viewport {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
    pub source: Size,
}

impl Viewport {
    /// Unscaled pixels, with independent scroll offsets for large desktops.
    pub fn native(width: i32, height: i32, source: Size, x: i32, y: i32) -> Option<Self> {
        Self::scaled(width, height, source, 100, x, y)
    }

    /// Round each axis once for painting, pointer mapping and scrollbar ranges.
    pub fn scaled_size(source: Size, percent: u16) -> Option<(i32, i32)> {
        source.pixels().ok()?;
        if percent == 0 {
            return None;
        }
        // MAX_SIDE times a u16 percentage fits in u32.
        let scale = |n: u32| ((n * u32::from(percent) + 50) / 100).max(1) as i32;
        Some((scale(source.w), scale(source.h)))
    }

    /// Fixed zoom. Scroll offsets are in displayed pixels, not source pixels.
    pub fn scaled(
        width: i32,
        height: i32,
        source: Size,
        percent: u16,
        x: i32,
        y: i32,
    ) -> Option<Self> {
        if width <= 0 || height <= 0 {
            return None;
        }
        let (w, h) = Self::scaled_size(source, percent)?;
        let origin = |page: i32, length: i32, offset: i32| {
            if page >= length {
                (page - length) / 2
            } else {
                -offset.clamp(0, length - page)
            }
        };
        Some(Self {
            left: origin(width, w, x),
            top: origin(height, h, y),
            width: w,
            height: h,
            source,
        })
    }
    /// Center the remote image and keep square pixels at any local DPI.
    pub fn fit(width: i32, height: i32, source: Size) -> Option<Self> {
        if width <= 0 || height <= 0 || source.w == 0 || source.h == 0 {
            return None;
        }
        let (w, h) =
            if i64::from(width) * i64::from(source.h) <= i64::from(height) * i64::from(source.w) {
                (
                    width,
                    (i64::from(width) * i64::from(source.h) / i64::from(source.w)) as i32,
                )
            } else {
                (
                    (i64::from(height) * i64::from(source.w) / i64::from(source.h)) as i32,
                    height,
                )
            };
        if w == 0 || h == 0 {
            return None;
        }
        Some(Self {
            left: (width - w) / 2,
            top: (height - h) / 2,
            width: w,
            height: h,
            source,
        })
    }

    pub fn point(self, x: i32, y: i32, captured: bool) -> Option<Input> {
        let x = x.saturating_sub(self.left);
        let y = y.saturating_sub(self.top);
        if !captured && (x < 0 || y < 0 || x >= self.width || y >= self.height) {
            return None;
        }
        let map = |p: i32, limit: i32, source: u32| {
            let p = i64::from(p.clamp(0, limit - 1));
            let span = i64::from((limit - 1).max(1));
            ((p * i64::from(source - 1) + span / 2) / span) as u16
        };
        Some(Input::Motion {
            x: map(x, self.width, self.source.w),
            y: map(y, self.height, self.source.h),
        })
    }
}

/// X11 evdev keycodes (`Linux input-event-codes.h KEY_* + 8`).
pub mod x11_key {
    pub const ESC: u8 = 9;
    pub const TAB: u8 = 23;
    pub const LCTRL: u8 = 37;
    pub const LALT: u8 = 64;
    pub const SPACE: u8 = 65;
    pub const F4: u8 = 70;
    pub const F8: u8 = 74;
    pub const NUMLOCK: u8 = 77;
    pub const SCROLLLOCK: u8 = 78;
    pub const RCTRL: u8 = 105;
    pub const SYSRQ: u8 = 107;
    pub const RALT: u8 = 108;
    pub const DELETE: u8 = 119;
    pub const PAUSE: u8 = 127;
    pub const LWIN: u8 = 133;
    pub const RWIN: u8 = 134;
}

/// PC set-1 physical scan codes to the Xvfb evdev keyboard map. Unsupported
/// extended keys are omitted rather than guessed from the translated character.
pub fn keycode(scan: u8, extended: bool) -> Option<u8> {
    if !extended {
        if scan == 0x45 {
            // Physical Pause/Break arrives as non-extended scan code 0x45 on Windows.
            return Some(x11_key::PAUSE);
        }
        return matches!(scan, 1..=83 | 86..=88).then(|| scan + 8);
    }
    Some(match scan {
        0x1c => 104,
        0x1d => x11_key::RCTRL,
        0x35 => 106,
        0x37 => x11_key::SYSRQ,
        0x38 => x11_key::RALT,
        0x45 => x11_key::NUMLOCK,
        0x46 => x11_key::PAUSE,
        0x47 => 110,
        0x48 => 111,
        0x49 => 112,
        0x4b => 113,
        0x4d => 114,
        0x4f => 115,
        0x50 => 116,
        0x51 => 117,
        0x52 => 118,
        0x53 => x11_key::DELETE,
        0x5b => x11_key::LWIN,
        0x5c => x11_key::RWIN,
        0x5d => 135,
        _ => return None,
    })
}

#[derive(Default)]
pub struct InputQueue(VecDeque<Input>);
impl InputQueue {
    pub fn push(&mut self, event: Input) {
        if event == Input::ReleaseAll {
            self.0.clear();
        } else if matches!(event, Input::Motion { .. })
            && matches!(self.0.back(), Some(Input::Motion { .. }))
        {
            self.0.pop_back();
        }
        // An input storm cannot consume unbounded memory or leave remote
        // modifiers held forever. Re-establish an all-up baseline on loss.
        if self.0.len() >= 4 * MAX_INPUT {
            self.0.clear();
            self.0.push_back(Input::ReleaseAll);
        }
        self.0.push_back(event);
    }
    /// Adjacent motion is already collapsed by push(). A button, key or
    /// release anywhere in the queue must bypass motion pacing.
    pub fn motion_only(&self) -> bool {
        self.0.len() == 1 && matches!(self.0.front(), Some(Input::Motion { .. }))
    }

    pub fn take(&mut self) -> Vec<Input> {
        self.0.drain(..self.0.len().min(MAX_INPUT)).collect()
    }
}

/// Maximum number of displays exposed as individually checkable menu commands.
pub const MAX_MONITORS: usize = 16;

/// Physical desktop coordinates; secondary monitors may have negative origins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MonitorRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl MonitorRect {
    pub fn width(self) -> i32 {
        self.right.saturating_sub(self.left)
    }
    pub fn height(self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }
    pub fn is_valid(self) -> bool {
        self.right > self.left && self.bottom > self.top
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorInfo {
    /// Stable display identifier (e.g. `\\.\DISPLAY1`), or fallback rect key.
    pub key: String,
    pub rect: MonitorRect,
    pub primary: bool,
}

/// Resolved window geometry and clipping mask for a selected monitor subset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorSelection {
    pub bounds: MonitorRect,
    /// Window-local monitor rectangles when the subset leaves gaps or dead corners
    /// inside `bounds`. `None` means the selected monitors tile `bounds` seamlessly.
    pub region_rects: Option<Vec<MonitorRect>>,
    pub effective_keys: Vec<String>,
    /// 1-based indices into the currently enumerated (spatially sorted) monitor list.
    pub effective_indices: Vec<usize>,
    /// Selected monitor used when showing non-pointer notices/capsules.
    pub anchor_rect: MonitorRect,
    /// True when one or more previously selected monitors vanished and were pruned/replaced.
    pub fell_back: bool,
    /// True when none of the previously selected monitors survived and a fallback was chosen.
    pub replaced_all: bool,
}

/// Sort monitors left-to-right, top-to-bottom (handling negative origins naturally)
/// and ensure every monitor key is unique even if a driver omits `szDevice`.
pub fn sort_monitors(mut monitors: Vec<MonitorInfo>) -> Vec<MonitorInfo> {
    monitors.retain(|m| m.rect.is_valid());
    monitors.sort_by(|a, b| {
        (a.rect.left, a.rect.top, !a.primary, &a.key).cmp(&(
            b.rect.left,
            b.rect.top,
            !b.primary,
            &b.key,
        ))
    });
    monitors.truncate(MAX_MONITORS);
    let mut seen = std::collections::BTreeMap::<String, usize>::new();
    for m in &mut monitors {
        if m.key.is_empty() {
            m.key = format!(
                "rect:{},{},{},{}",
                m.rect.left, m.rect.top, m.rect.right, m.rect.bottom
            );
        }
        let count = seen.entry(m.key.clone()).or_insert(0);
        if *count > 0 {
            m.key = format!("{}#{count}", m.key);
        }
        *count += 1;
    }
    monitors
}

/// Format a monitor menu entry showing its 1-based index, dimensions, primary tag, and origin.
pub fn format_monitor_label(index: usize, monitor: &MonitorInfo, zh: bool) -> String {
    let tag = if monitor.primary {
        if zh { "（主屏）" } else { " (Primary)" }
    } else {
        ""
    };
    let title = if zh {
        format!("显示器 {index}{tag}")
    } else {
        format!("Monitor {index}{tag}")
    };
    format!(
        "{title}  ·  {} × {}  ({}, {})",
        monitor.rect.width(),
        monitor.rect.height(),
        monitor.rect.left,
        monitor.rect.top
    )
}

/// Toggle one monitor in the currently active selection (starting from the current
/// single monitor, all monitors, or the active subset). Returns `None` when the user
/// unchecks the last remaining monitor (meaning: exit to windowed mode).
pub fn toggle_monitor_selection(
    monitors: &[MonitorInfo],
    current_keys: &[String],
    clicked_key: &str,
) -> Option<Vec<String>> {
    if !monitors.iter().any(|m| m.key == clicked_key) {
        return (!current_keys.is_empty()).then(|| current_keys.to_vec());
    }
    let mut next: Vec<String> = monitors
        .iter()
        .filter(|m| current_keys.iter().any(|k| k == &m.key))
        .map(|m| m.key.clone())
        .collect();
    if let Some(pos) = next.iter().position(|k| k == clicked_key) {
        next.remove(pos);
    } else {
        next.push(clicked_key.to_owned());
    }
    if next.is_empty() {
        return None;
    }
    // Keep canonical spatial order matching `monitors`.
    let ordered = monitors
        .iter()
        .filter(|m| next.iter().any(|k| k == &m.key))
        .map(|m| m.key.clone())
        .collect();
    Some(ordered)
}

fn covers_bounds(bounds: MonitorRect, local_rects: &[MonitorRect]) -> bool {
    let w = bounds.width();
    let h = bounds.height();
    if w <= 0 || h <= 0 || local_rects.is_empty() {
        return false;
    }
    let mut xs = vec![0, w];
    let mut ys = vec![0, h];
    for r in local_rects {
        xs.push(r.left.clamp(0, w));
        xs.push(r.right.clamp(0, w));
        ys.push(r.top.clamp(0, h));
        ys.push(r.bottom.clamp(0, h));
    }
    xs.sort_unstable();
    xs.dedup();
    ys.sort_unstable();
    ys.dedup();
    for xw in xs.windows(2) {
        for yw in ys.windows(2) {
            if !local_rects
                .iter()
                .any(|r| r.left <= xw[0] && r.right >= xw[1] && r.top <= yw[0] && r.bottom >= yw[1])
            {
                return false;
            }
        }
    }
    true
}

/// Resolve selected monitor keys against the live topology, falling back cleanly
/// when monitors are disconnected or rearranged.
pub fn resolve_monitor_selection(
    monitors: &[MonitorInfo],
    selected_keys: &[String],
    fallback_key: Option<&str>,
) -> Option<MonitorSelection> {
    if monitors.is_empty() {
        return None;
    }
    let mut chosen: Vec<(usize, &MonitorInfo)> = monitors
        .iter()
        .enumerate()
        .filter(|(_, m)| selected_keys.iter().any(|k| k == &m.key))
        .map(|(i, m)| (i + 1, m))
        .collect();
    let replaced_all = chosen.is_empty();
    let fell_back = replaced_all
        || selected_keys
            .iter()
            .any(|k| !chosen.iter().any(|(_, m)| &m.key == k));
    if replaced_all {
        let fb = fallback_key
            .and_then(|k| monitors.iter().enumerate().find(|(_, m)| m.key == k))
            .or_else(|| monitors.iter().enumerate().find(|(_, m)| m.primary))
            .unwrap_or((0, &monitors[0]));
        chosen.push((fb.0 + 1, fb.1));
    }

    let left = chosen.iter().map(|(_, m)| m.rect.left).min()?;
    let top = chosen.iter().map(|(_, m)| m.rect.top).min()?;
    let right = chosen.iter().map(|(_, m)| m.rect.right).max()?;
    let bottom = chosen.iter().map(|(_, m)| m.rect.bottom).max()?;
    let bounds = MonitorRect {
        left,
        top,
        right,
        bottom,
    };
    let local_rects: Vec<MonitorRect> = chosen
        .iter()
        .map(|(_, m)| MonitorRect {
            left: m.rect.left - left,
            top: m.rect.top - top,
            right: m.rect.right - left,
            bottom: m.rect.bottom - top,
        })
        .collect();
    let region_rects = (!covers_bounds(bounds, &local_rects)).then_some(local_rects);
    let anchor_rect = chosen
        .iter()
        .find(|(_, m)| m.primary)
        .map_or(chosen[0].1.rect, |(_, m)| m.rect);
    let effective_keys = chosen.iter().map(|(_, m)| m.key.clone()).collect();
    let effective_indices = chosen.iter().map(|(idx, _)| *idx).collect();

    Some(MonitorSelection {
        bounds,
        region_rects,
        effective_keys,
        effective_indices,
        anchor_rect,
        fell_back,
        replaced_all,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn side_buttons_never_generate_scroll() {
        for (bits, buttons) in [
            (0, vec![]),
            (1, vec![8]),
            (2, vec![9]),
            (3, vec![8, 9]),
            (4, vec![]),
        ] {
            assert_eq!(side_buttons(bits).collect::<Vec<_>>(), buttons);
        }
        assert_eq!(
            [
                wheel_button(false, true),
                wheel_button(false, false),
                wheel_button(true, false),
                wheel_button(true, true)
            ],
            [4, 5, 6, 7]
        );
    }
    #[test]
    fn fit_letterbox_and_capture() {
        let size = Size { w: 1280, h: 800 };
        let view = Viewport::fit(800, 800, size).unwrap();
        assert_eq!(
            (view.left, view.top, view.width, view.height),
            (0, 150, 800, 500)
        );
        assert_eq!(
            view.point(400, 400, false),
            Some(Input::Motion { x: 640, y: 400 })
        );
        assert_eq!(view.point(0, 149, false), None);
        assert_eq!(view.point(-1, -9, true), Some(Input::Motion { x: 0, y: 0 }));
        assert_eq!(
            view.point(9999, 9999, true),
            Some(Input::Motion { x: 1279, y: 799 })
        );
        assert!(Viewport::fit(0, 800, size).is_none());
    }

    #[test]
    fn unscaled_pan_and_center() {
        let size = Size { w: 3840, h: 2160 };
        let view = Viewport::native(1280, 800, size, 6000, 37).unwrap();
        assert_eq!(
            view.point(1279, 799, false),
            Some(Input::Motion { x: 3839, y: 836 })
        );
        let centered = Viewport::native(4000, 2200, size, 70, 300).unwrap();
        assert_eq!(
            (centered.left, centered.top, centered.width, centered.height),
            (80, 20, 3840, 2160)
        );
        assert_eq!(
            centered.point(80, 20, false),
            Some(Input::Motion { x: 0, y: 0 })
        );
        assert_eq!(centered.point(79, 20, false), None);
    }

    #[test]
    fn fixed_zoom_centers_and_maps_edges() {
        let source = Size { w: 1280, h: 800 };
        for percent in [50, 75, 100, 125, 150, 200] {
            let v = Viewport::scaled(3001, 1801, source, percent, 123, 456).unwrap();
            let (w, h) = (i32::from(percent) * 128 / 10, i32::from(percent) * 8);
            assert_eq!((v.width, v.height), (w, h));
            assert_eq!((v.left, v.top), ((3001 - w) / 2, (1801 - h) / 2));
            assert_eq!(v.point(v.left - 1, v.top, false), None);
            assert_eq!(v.point(v.left, v.top + h, false), None);
            assert_eq!(
                v.point(v.left + w - 1, v.top + h - 1, false),
                Some(Input::Motion { x: 1279, y: 799 })
            );
            assert_eq!(
                v.point(v.left, v.top, false),
                Some(Input::Motion { x: 0, y: 0 })
            );
        }
    }

    #[test]
    fn fixed_zoom_scrolls_each_axis_in_display_pixels() {
        let source = Size { w: 1280, h: 800 };
        let mixed = Viewport::scaled(1000, 1200, source, 125, 900, 20).unwrap();
        assert_eq!((mixed.left, mixed.top), (-600, 100));
        assert_eq!(mixed.point(0, 99, false), None);
        assert_eq!(
            mixed.point(0, 99, true),
            Some(Input::Motion { x: 480, y: 0 })
        );
        let v = Viewport::scaled(800, 600, source, 200, 101, 65).unwrap();
        for (x, y) in [(0, 0), (1, 1), (2, 2), (799, 599)] {
            assert_eq!(
                v.point(x, y, false),
                Some(Input::Motion {
                    x: ((101 + x) / 2) as u16,
                    y: ((65 + y) / 2) as u16
                })
            );
        }
        let end = Viewport::scaled(800, 600, source, 200, i32::MAX, i32::MAX).unwrap();
        assert_eq!((end.left, end.top), (-1760, -1000));
        let last = Some(Input::Motion { x: 1279, y: 799 });
        assert_eq!(end.point(799, 599, false), last);
        assert_eq!(end.point(i32::MAX, i32::MAX, true), last);
        assert_eq!(
            end.point(-9999, -9999, true),
            Some(Input::Motion { x: 0, y: 0 })
        );
    }

    #[test]
    fn fixed_zoom_rounding_and_invalid_geometry() {
        let source = Size { w: 1365, h: 767 };
        let v = Viewport::scaled(1024, 575, source, 75, -30, 10).unwrap();
        assert_eq!((v.width, v.height, v.left, v.top), (1024, 575, 0, 0));
        assert_eq!(Viewport::scaled_size(Size { w: 1, h: 3 }, 50), Some((1, 2)));
        assert!(Viewport::scaled(0, 575, source, 100, 0, 0).is_none());
        assert!(Viewport::scaled_size(source, 0).is_none());
        assert!(Viewport::scaled_size(Size { w: u32::MAX, h: 1 }, 200).is_none());
    }

    #[test]
    fn motion_pacing_never_holds_an_ordering_barrier() {
        let mut q = InputQueue::default();
        let point = Input::Motion { x: 2, y: 3 };
        assert!(!q.motion_only());
        q.push(Input::Motion { x: 1, y: 2 });
        q.push(point);
        assert!(q.motion_only());
        let up = Input::Button {
            button: 1,
            down: false,
        };
        q.push(up);
        q.push(point);
        assert!(!q.motion_only());
        assert_eq!(q.take(), [point, up, point]);
        q.push(point);
        q.push(Input::ReleaseAll);
        assert!(!q.motion_only());
        assert_eq!(q.take(), [Input::ReleaseAll]);
    }

    #[test]
    fn input_coalesces_only_adjacent_motion() {
        let mut queue = InputQueue::default();
        let at = |x| Input::Motion { x, y: 10 };
        let press = Input::Button {
            button: 1,
            down: true,
        };
        for e in [at(2), at(4), press, at(6), at(8)] {
            queue.push(e);
        }
        assert_eq!(queue.take(), vec![at(4), press, at(8)]);
        for _ in 0..(4 * MAX_INPUT + 1) {
            queue.push(press);
        }
        assert_eq!(queue.take(), vec![Input::ReleaseAll, press]);
        queue.push(press);
        queue.push(Input::ReleaseAll);
        assert_eq!(queue.take(), vec![Input::ReleaseAll]);
    }

    #[test]
    fn scan_codes_are_physical() {
        assert_eq!(keycode(0x1e, false), Some(38));
        assert_eq!(keycode(0x1d, false), Some(x11_key::LCTRL));
        assert_eq!(keycode(0x1d, true), Some(x11_key::RCTRL));
        assert_eq!(keycode(0x48, true), Some(111));
        assert_eq!(keycode(0xff, true), None);
    }

    #[test]
    fn numlock_pause_ctrl_break_scrolllock_and_win_keys_map_to_x11_evdev() {
        // Extended 0x45 (0xE045) is physical NumLock -> X11 77 (evdev 69 + 8).
        assert_eq!(keycode(0x45, true), Some(77));
        assert_eq!(keycode(0x45, true), Some(x11_key::NUMLOCK));
        // Non-extended 0x45 is Pause, extended 0x46 (0xE046) is Ctrl+Break -> X11 127 (evdev 119 + 8).
        assert_eq!(keycode(0x45, false), Some(127));
        assert_eq!(keycode(0x46, true), Some(127));
        assert_eq!(keycode(0x45, false), Some(x11_key::PAUSE));
        // Non-extended 0x46 is ScrollLock -> X11 78 (evdev 70 + 8).
        assert_eq!(keycode(0x46, false), Some(78));
        assert_eq!(keycode(0x46, false), Some(x11_key::SCROLLLOCK));
        // Extended 0x5b / 0x5c are LWin / RWin -> X11 133 / 134 (evdev 125 / 126 + 8).
        assert_eq!(keycode(0x5b, true), Some(133));
        assert_eq!(keycode(0x5c, true), Some(134));
        // F8 (scan 0x42), F4 (scan 0x3e), PrintScreen (0xE037), Delete (0xE053).
        assert_eq!(keycode(0x42, false), Some(x11_key::F8));
        assert_eq!(keycode(0x3e, false), Some(x11_key::F4));
        assert_eq!(keycode(0x37, true), Some(x11_key::SYSRQ));
        assert_eq!(keycode(0x53, true), Some(x11_key::DELETE));
    }

    fn mon(key: &str, left: i32, top: i32, right: i32, bottom: i32, primary: bool) -> MonitorInfo {
        MonitorInfo {
            key: key.into(),
            rect: MonitorRect {
                left,
                top,
                right,
                bottom,
            },
            primary,
        }
    }

    #[test]
    fn monitor_sort_handles_negative_origins_and_empty_or_duplicate_keys() {
        let sorted = sort_monitors(vec![
            mon("\\\\.\\DISPLAY3", 1920, 0, 3840, 1080, false),
            mon("\\\\.\\DISPLAY1", 0, 0, 1920, 1080, true),
            mon("\\\\.\\DISPLAY2", -1920, 0, 0, 1080, false),
            mon("", 0, -1080, 1920, 0, false),
            mon("\\\\.\\DISPLAY1", 0, 1080, 1920, 2160, false),
            mon("bad", 10, 10, 10, 100, false),
        ]);
        assert_eq!(sorted.len(), 5);
        assert_eq!(sorted[0].rect.left, -1920);
        assert_eq!(sorted[1].rect.top, -1080);
        assert_eq!(sorted[1].key, "rect:0,-1080,1920,0");
        assert_eq!(sorted[2].key, "\\\\.\\DISPLAY1");
        assert!(sorted[2].primary);
        assert_eq!(sorted[3].key, "\\\\.\\DISPLAY1#1");
        assert_eq!(sorted[4].rect.left, 1920);
        assert!(format_monitor_label(1, &sorted[0], false).contains("(-1920, 0)"));
        assert!(format_monitor_label(3, &sorted[2], true).contains("（主屏）"));
    }

    #[test]
    fn monitor_selection_masks_unselected_gaps_and_staggered_corners() {
        let monitors = sort_monitors(vec![
            mon("L", -1920, 0, 0, 1080, false),
            mon("M", 0, 0, 1920, 1080, true),
            mon("R", 1920, 0, 3840, 1080, false),
        ]);
        // Contiguous {L, M} fills bounds completely -> no window region mask needed.
        let lm = resolve_monitor_selection(&monitors, &["L".into(), "M".into()], None).unwrap();
        assert_eq!(
            lm.bounds,
            MonitorRect {
                left: -1920,
                top: 0,
                right: 1920,
                bottom: 1080
            }
        );
        assert_eq!(lm.region_rects, None);
        assert_eq!(lm.effective_indices, vec![1, 2]);
        assert_eq!(lm.anchor_rect, monitors[1].rect); // prefers primary
        assert!(!lm.fell_back);

        // Non-contiguous {L, R} leaves M uncovered via window-local region rects.
        let lr = resolve_monitor_selection(&monitors, &["L".into(), "R".into()], None).unwrap();
        assert_eq!(
            lr.bounds,
            MonitorRect {
                left: -1920,
                top: 0,
                right: 3840,
                bottom: 1080
            }
        );
        assert_eq!(
            lr.region_rects,
            Some(vec![
                MonitorRect {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1080
                },
                MonitorRect {
                    left: 3840,
                    top: 0,
                    right: 5760,
                    bottom: 1080
                },
            ])
        );
        assert_eq!(lr.effective_indices, vec![1, 3]);
        assert_eq!(lr.anchor_rect, monitors[0].rect); // never picks unselected M!

        // Staggered heights also apply a region mask so dead corners stay unclipped.
        let staggered = sort_monitors(vec![
            mon("A", 0, -300, 1920, 780, false),
            mon("B", 1920, 0, 3840, 1080, true),
        ]);
        let ab = resolve_monitor_selection(&staggered, &["A".into(), "B".into()], None).unwrap();
        assert_eq!(
            ab.bounds,
            MonitorRect {
                left: 0,
                top: -300,
                right: 3840,
                bottom: 1080
            }
        );
        assert!(ab.region_rects.is_some());
        assert_eq!(ab.anchor_rect, staggered[1].rect);
    }

    #[test]
    fn monitor_toggle_and_hotplug_fallback() {
        let monitors = sort_monitors(vec![
            mon("L", -1920, 0, 0, 1080, false),
            mon("M", 0, 0, 1920, 1080, true),
            mon("R", 1920, 0, 3840, 1080, false),
        ]);
        // Start from windowed -> pick L -> add R -> remove L -> remove R (exit to windowed).
        let s1 = toggle_monitor_selection(&monitors, &[], "L").unwrap();
        assert_eq!(s1, vec!["L"]);
        let s2 = toggle_monitor_selection(&monitors, &s1, "R").unwrap();
        assert_eq!(s2, vec!["L", "R"]);
        let s3 = toggle_monitor_selection(&monitors, &s2, "L").unwrap();
        assert_eq!(s3, vec!["R"]);
        assert_eq!(toggle_monitor_selection(&monitors, &s3, "R"), None);

        // Unplugging R from {L, R} keeps surviving L and flags fell_back=true.
        let without_r = &monitors[..2];
        let partial = resolve_monitor_selection(without_r, &s2, Some("M")).unwrap();
        assert_eq!(partial.effective_keys, vec!["L"]);
        assert!(partial.fell_back && !partial.replaced_all);
        assert_eq!(partial.region_rects, None);

        // Unplugging both L and R falls back to fallback/primary M.
        let only_m = &monitors[1..2];
        let replaced = resolve_monitor_selection(only_m, &s2, Some("M")).unwrap();
        assert_eq!(replaced.effective_keys, vec!["M"]);
        assert!(replaced.fell_back && replaced.replaced_all);

        // Empty transient topology returns None without panicking.
        assert_eq!(resolve_monitor_selection(&[], &s2, None), None);
    }
}
