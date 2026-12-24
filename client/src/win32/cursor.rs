//! Only the GUI thread owns HCURSORs. The networking thread posts plain data.
use super::*;
use std::cell::Cell;
use xb_protocol::live::CursorShape;

#[derive(Default)]
pub(super) struct Pointer {
    owned: Cell<HCURSOR>,
    hidden: Cell<bool>,
}

impl Pointer {
    pub(super) fn show(&self) {
        // SAFETY: The class cursor is shared, our copied icon is live until
        // replacement, and a null cursor explicitly means invisible.
        unsafe {
            let own = self.owned.get();
            let handle = if self.hidden.get() {
                null_mut()
            } else if own.is_null() {
                LoadCursorW(null_mut(), IDC_ARROW)
            } else {
                own
            };
            SetCursor(handle);
        }
    }

    pub(super) fn update(&self, shape: &CursorShape) {
        let hidden = !shape.argb.is_empty() && shape.argb.iter().all(|p| p >> 24 == 0);
        let icon = if hidden || shape.argb.is_empty() {
            null_mut()
        } else {
            make_cursor(shape)
        };
        self.hidden.set(hidden);
        let previous = self.owned.replace(icon);
        if !previous.is_null() {
            // SAFETY: SetCursor is updated before destroying the old object.
            // LoadCursor returns a shared handle which is never stored here.
            unsafe {
                if GetCursor() == previous {
                    self.show();
                }
                DestroyIcon(previous);
            }
        }
    }
}

impl Drop for Pointer {
    fn drop(&mut self) {
        self.update(&CursorShape::default());
    }
}

fn make_cursor(shape: &CursorShape) -> HCURSOR {
    if shape.check().is_err() || shape.argb.is_empty() {
        return null_mut();
    }
    let w = i32::from(shape.width);
    let h = i32::from(shape.height);
    let stride = usize::from(shape.width).div_ceil(16) * 2;
    let mut and_bits = vec![0u8; stride * h as usize];
    for (i, px) in shape.argb.iter().enumerate() {
        if *px >> 24 == 0 {
            let x = i % w as usize;
            let y = i / w as usize;
            and_bits[y * stride + x / 8] |= 0x80 >> (x % 8);
        }
    }
    // SAFETY: All bitmap lengths are validated. The color DIB is a fresh
    // top-down array of w*h aligned 32-bit entries. CreateIconIndirect
    // copies both bitmaps, so the caller deletes them on every return path.
    unsafe {
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = w;
        info.bmiHeader.biHeight = -h;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut dest = null_mut();
        let color = CreateDIBSection(null_mut(), &info, DIB_RGB_COLORS, &mut dest, null_mut(), 0);
        if color.is_null() {
            return null_mut();
        }
        let mask = CreateBitmap(w, h, 1, 1, and_bits.as_ptr().cast());
        let mut result = null_mut();
        if !dest.is_null() && !mask.is_null() {
            std::ptr::copy_nonoverlapping(
                shape.argb.as_ptr(),
                dest.cast::<u32>(),
                shape.argb.len(),
            );
            result = CreateIconIndirect(&ICONINFO {
                fIcon: 0,
                xHotspot: u32::from(shape.xhot),
                yHotspot: u32::from(shape.yhot),
                hbmMask: mask,
                hbmColor: color,
            });
        }
        if !mask.is_null() {
            DeleteObject(mask);
        }
        DeleteObject(color);
        result
    }
}
