//! The CPU scaler already produced destination pixels. Send 1:1 top-down
//! scanlines, bounded even on a 4K display. A WM_PAINT that fails after
//! BeginPaint must be retried explicitly; the desktop may be idle forever.
use super::*;
use xb_protocol::Rect;

const BAND_BYTES: usize = 1024 * 1024;

/// A slice starts at the first requested row. Scaled dirty rectangles can
/// reference a horizontal subrange of a wider, already resampled scanline.
#[derive(Clone, Copy)]
pub(super) struct Dib<'a> {
    pub pixels: &'a [u8],
    pub stride_px: i32,
    pub src_x: i32,
    pub dst: Rect,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
enum Probe {
    #[default]
    Pending,
    DarkSource,
    Unreadable,
    Black,
    Drawn,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Status {
    paints: u32,
    repairs: u32,
    failures: u32,
    use_bitmap: bool,
    probe: Probe,
}

impl Status {
    pub fn summary(self, zh: bool) -> String {
        let label = |en, cn| if zh { cn } else { en };
        let sample = match self.probe {
            Probe::Pending => label("pending", "未采样"),
            Probe::DarkSource => label("dark source samples", "源画面采样偏暗"),
            Probe::Unreadable => label("unreadable", "无法回读"),
            Probe::Black => label("black output", "窗口回读为黑"),
            Probe::Drawn => label("nonblack output", "窗口回读非黑"),
        };
        let Self {
            paints,
            repairs,
            failures,
            ..
        } = self;
        if zh {
            format!("GDI 绘制：{paints} 次，备用绘制 {repairs} 次，失败 {failures} 次，{sample}")
        } else {
            format!(
                "GDI paints: {paints}, alternate blits: {repairs}, failures: {failures}, {sample}"
            )
        }
    }
}

impl Dib<'_> {
    fn valid(self) -> bool {
        let Rect { x, y, size: s } = self.dst;
        self.src_x >= 0
            && s.w > 0
            && s.h > 0
            && self.stride_px > 0
            && u64::from(s.w) + self.src_x as u64 <= self.stride_px as u64
            && i64::from(x) + i64::from(s.w) <= i64::from(i32::MAX)
            && i64::from(y) + i64::from(s.h) <= i64::from(i32::MAX)
            && self.stride_px as usize <= BAND_BYTES / 4
            && s.h as usize <= self.pixels.len() / (self.stride_px as usize * 4)
    }

    // Read only points that belong to this paint DC. No screen capture, saved
    // pixels or assumption that the initial XFCE root must already be lit.
    fn probe(self, dc: HDC) -> Probe {
        let Rect { x, y, size: s } = self.dst;
        let mut result = Probe::DarkSource;
        for (i, j) in [(2, 2), (1, 1), (3, 3), (1, 3), (3, 1)] {
            let dx = s.w as usize * i / 4;
            let dy = s.h as usize * j / 4;
            let off = (dy * self.stride_px as usize + self.src_x as usize + dx) * 4;
            if self.pixels[off..off + 3].iter().all(|&v| v <= 16) {
                continue;
            }
            // SAFETY: the caller owns this DC for the duration of WM_PAINT.
            match unsafe { GetPixel(dc, x + dx as i32, y + dy as i32) } {
                CLR_INVALID if result == Probe::DarkSource => result = Probe::Unreadable,
                CLR_INVALID => (),
                0 => result = Probe::Black,
                _ => return Probe::Drawn,
            }
        }
        result
    }

    /// Blit from a compatible memory DC if direct scanline output was
    /// rejected, incomplete, or left a known nonblack region entirely black.
    fn copy_bitmap(self, dc: HDC, info: &BITMAPINFO) -> bool {
        let Rect { x, y, size: s } = self.dst;
        // SAFETY: valid() bounded the complete DIB. CreateDIBitmap copies it.
        // Only the temporary memory DC selects the bitmap. Delete that DC
        // before deleting the bitmap, including on a failed selection/blit.
        unsafe {
            let mem = CreateCompatibleDC(dc);
            if mem.is_null() {
                return false;
            }
            let bmp = CreateDIBitmap(
                dc,
                &info.bmiHeader,
                CBM_INIT as u32,
                self.pixels.as_ptr().cast(),
                info,
                DIB_RGB_COLORS,
            );
            let ok = !bmp.is_null()
                && !SelectObject(mem, bmp).is_null()
                && BitBlt(
                    dc, x, y, s.w as i32, s.h as i32, mem, self.src_x, 0, SRCCOPY,
                ) != 0;
            DeleteDC(mem);
            if !bmp.is_null() {
                DeleteObject(bmp);
            }
            ok
        }
    }

    fn scanlines(self, dc: HDC, info: &BITMAPINFO) -> i32 {
        let Rect { x, y, size: s } = self.dst;
        // SAFETY: each band is its own top-down DIB, with its full stride.
        unsafe {
            SetDIBitsToDevice(
                dc,
                x,
                y,
                s.w,
                s.h,
                self.src_x,
                0,
                0,
                s.h,
                self.pixels.as_ptr().cast(),
                info,
                DIB_RGB_COLORS,
            )
        }
    }

    pub(super) fn draw(self, dc: HDC, status: &mut Status) -> bool {
        self.transfer(dc, status, Self::scanlines)
    }

    fn transfer(
        self,
        dc: HDC,
        status: &mut Status,
        mut send: impl FnMut(Self, HDC, &BITMAPINFO) -> i32,
    ) -> bool {
        if !self.valid() {
            return false;
        }
        status.paints = status.paints.saturating_add(1);
        let stride = self.stride_px as usize * 4;
        let rows = BAND_BYTES / stride;
        let h = self.dst.size.h as usize;
        // SAFETY: BITMAPINFO is a plain C structure with integer fields.
        let mut info: BITMAPINFO = unsafe { std::mem::zeroed() };
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        info.bmiHeader.biWidth = self.stride_px;
        let verify = status.paints <= 16 && status.probe != Probe::Drawn;
        let mut sampled = Probe::Pending;
        for top in (0..h).step_by(rows) {
            let count = rows.min(h - top);
            let mut band = self;
            band.dst.y += top as i32;
            band.dst.size.h = count as u32;
            band.pixels = &self.pixels[top * stride..(top + count) * stride];
            info.bmiHeader.biHeight = -(count as i32);
            info.bmiHeader.biSizeImage = band.pixels.len() as u32;
            let r = RECT {
                left: band.dst.x,
                top: band.dst.y,
                right: band.dst.x + band.dst.size.w as i32,
                bottom: band.dst.y + count as i32,
            };
            // SAFETY: the bounding box can include gaps between dirty rects.
            if unsafe { RectVisible(dc, &r) } == 0 {
                continue;
            }
            let sent = !status.use_bitmap && send(band, dc, &info) == count as i32;
            let mut probe = if verify && sent {
                band.probe(dc)
            } else {
                Probe::Pending
            };
            if !sent || probe == Probe::Black {
                // A driver may report success while dropping the write. In
                // that case also protect later bands and incremental paints.
                status.use_bitmap |= probe == Probe::Black;
                status.repairs = status.repairs.saturating_add(1);
                let ok = band.copy_bitmap(dc, &info);
                if ok && verify {
                    probe = band.probe(dc);
                }
                if !ok || probe == Probe::Black {
                    status.probe = probe;
                    status.use_bitmap = false;
                    status.failures = status.failures.saturating_add(1);
                    return false;
                }
            }
            if sampled == Probe::Pending
                || probe == Probe::Drawn
                || (probe == Probe::Unreadable && sampled != Probe::Drawn)
            {
                sampled = probe;
            }
        }
        if verify {
            status.probe = sampled;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xb_protocol::Size;

    struct Target(HDC, HBITMAP);
    impl Target {
        fn black() -> Self {
            // SAFETY: isolated, offscreen test DC. No desktop pixels are read.
            unsafe {
                let dc = CreateCompatibleDC(null_mut());
                let bmp = CreateBitmap(1024, 600, 1, 32, null());
                assert!(!dc.is_null() && !bmp.is_null());
                assert!(!SelectObject(dc, bmp).is_null());
                assert_ne!(PatBlt(dc, 0, 0, 1024, 600, BLACKNESS), 0);
                Self(dc, bmp)
            }
        }
    }

    impl Drop for Target {
        fn drop(&mut self) {
            unsafe {
                DeleteDC(self.0);
                DeleteObject(self.1);
            }
        }
    }

    #[test]
    fn native_and_clipped_dibs_survive_rejected_short_and_silent_writes() {
        // Three unequal bands with a padded source and nonzero offsets.
        let mut pixels = [0, 0, 0, 255].repeat(1037 * 515);
        for (y, row) in pixels
            .as_chunks_mut::<{ 1037 * 4 }>()
            .0
            .iter_mut()
            .enumerate()
        {
            for pixel in row[13 * 4..1013 * 4].as_chunks_mut::<4>().0 {
                pixel.copy_from_slice(&[88, y as u8, 201, 255]);
            }
        }
        let dib = Dib {
            pixels: &pixels,
            stride_px: 1037,
            src_x: 13,
            dst: Rect {
                x: 12,
                y: 10,
                size: Size { w: 1000, h: 515 },
            },
        };
        for mode in ["normal", "rejected", "short", "silent"] {
            let Target(dc, _) = &Target::black();
            let mut status = Status::default();
            assert!(
                dib.transfer(*dc, &mut status, |band, hdc, info| {
                    assert!(band.pixels.len() <= BAND_BYTES);
                    match mode {
                        "rejected" => 0,
                        "short" => band.dst.size.h as i32 - 1,
                        "silent" => band.dst.size.h as i32,
                        _ => band.scanlines(hdc, info),
                    }
                }),
                "{mode}"
            );
            assert_eq!(status.probe, Probe::Drawn);
            assert_eq!(
                status.repairs,
                if mode == "normal" { 0 } else { 3 },
                "{mode}"
            );
            assert_eq!(status.use_bitmap, mode == "silent");
            for y in 0..515 {
                let expected = 201 | ((y as u32 & 255) << 8) | (88 << 16);
                for x in [12, 1011] {
                    assert_eq!(
                        unsafe { GetPixel(*dc, x, 10 + y) },
                        expected,
                        "{mode} at {x},{y}"
                    );
                }
            }
            assert_eq!(unsafe { GetPixel(*dc, 11, 11) }, 0);
            assert_eq!(unsafe { GetPixel(*dc, 1012, 11) }, 0);
        }
    }

    #[test]
    fn real_black_desktop_does_not_trigger_repair() {
        let dc = Target::black();
        let mut status = Status::default();
        let dib = Dib {
            pixels: &[0; 256],
            stride_px: 8,
            src_x: 0,
            dst: Rect {
                x: 0,
                y: 0,
                size: Size { w: 8, h: 8 },
            },
        };
        assert!(dib.draw(dc.0, &mut status));
        assert_eq!(status.probe, Probe::DarkSource);
        assert_eq!(status.repairs, 0);
        assert!(!Dib { src_x: 1, ..dib }.valid());
        assert!(
            !Dib {
                pixels: &[0; 255],
                ..dib
            }
            .valid()
        );
    }
}
