//! Windows can select a menu font with no CJK glyphs even when the launcher
//! itself has an appropriate font. Keep native command routing and selection.
//! Store numeric indexes only in itemData. One table belongs to each UI owner.
use super::*;
use std::cell::RefCell;
use windows_sys::Win32::UI::Controls::{
    DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_CHECKED, ODS_DISABLED, ODS_GRAYED, ODS_HOTLIGHT,
    ODS_SELECTED, ODT_MENU,
};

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
                    let mut check = RECT {
                        right: r.left + self.px(24),
                        ..r
                    };
                    DrawTextW(dc, wide("●").as_ptr(), -1, &mut check, flags | DT_CENTER);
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
