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
        let w = i32::try_from(source.w).ok()?;
        let h = i32::try_from(source.h).ok()?;
        if width <= 0 || height <= 0 || w == 0 || h == 0 {
            return None;
        }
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
        let x = x - self.left;
        let y = y - self.top;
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

/// PC set-1 physical scan codes to the Xvfb evdev keyboard map. Unsupported
/// extended keys are omitted rather than guessed from the translated character.
pub fn keycode(scan: u8, extended: bool) -> Option<u8> {
    if !extended {
        return matches!(scan,1..=83|86..=88).then(|| scan + 8);
    }
    Some(match scan {
        0x1c => 104,
        0x1d => 105,
        0x35 => 106,
        0x37 => 107,
        0x38 => 108,
        0x47 => 110,
        0x48 => 111,
        0x49 => 112,
        0x4b => 113,
        0x4d => 114,
        0x4f => 115,
        0x50 => 116,
        0x51 => 117,
        0x52 => 118,
        0x53 => 119,
        0x5b => 133,
        0x5c => 134,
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
    pub fn take(&mut self) -> Vec<Input> {
        self.0.drain(..self.0.len().min(MAX_INPUT)).collect()
    }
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
        assert_eq!(keycode(0x1d, false), Some(37));
        assert_eq!(keycode(0x1d, true), Some(105));
        assert_eq!(keycode(0x48, true), Some(111));
        assert_eq!(keycode(0xff, true), None);
    }
}
