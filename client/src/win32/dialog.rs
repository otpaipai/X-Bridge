//! Keep system dialogs when the message font can display the chosen language.
//! Otherwise request the launcher's verified face in a standard dialog template.
use super::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;

const BUTTON: u16 = 0x80;
const EDIT: u16 = 0x81;
const STATIC: u16 = 0x82;
const NO_PREFIX: u32 = 0x80; // SS_NOPREFIX
const BODY: i32 = 200;

struct Template(Vec<u16>);
impl Template {
    fn dword(&mut self, v: u32) {
        self.0.extend([v as u16, (v >> 16) as u16]);
    }
    fn text(&mut self, v: &str) {
        self.0
            .extend(v.encode_utf16().map(|c| if c == 0 { 0xfffd } else { c }));
        self.0.push(0);
    }
    fn align(&mut self) {
        if !self.0.len().is_multiple_of(2) {
            self.0.push(0);
        }
    }
    fn control(&mut self, class: u16, id: i32, scope: [u16; 4], style: u32, text: &str) {
        self.align();
        self.dword(WS_CHILD | WS_VISIBLE | style);
        self.dword(0);
        self.0.extend(scope);
        self.0.extend([id as u16, 0xffff, class]);
        self.text(text);
        self.0.push(0);
    }
    fn show(mut self, owner: HWND) -> isize {
        self.align();
        // A vector of DWORDs guarantees the alignment required by USER32.
        let words = self
            .0
            .as_chunks::<2>()
            .0
            .iter()
            .map(|w| u32::from(w[0]) | (u32::from(w[1]) << 16))
            .collect::<Vec<_>>();
        // SAFETY: every string and extra-data list is terminated, each
        // control starts on a DWORD boundary, words live until modal return.
        unsafe {
            DialogBoxIndirectParamW(instance(), words.as_ptr().cast(), owner, Some(procedure), 0)
        }
    }
}

unsafe extern "system" fn procedure(h: HWND, msg: u32, wp: WPARAM, _lp: LPARAM) -> isize {
    ffi::callback_guard(0, || {
        // SAFETY: standard modal messages with integer command IDs. Enter defaults
        // to the non-destructive choice, Escape and the title close button cancel.
        unsafe {
            match msg {
                WM_INITDIALOG => {
                    let cancel = GetDlgItem(h, IDNO);
                    SetFocus(if cancel.is_null() {
                        GetDlgItem(h, IDOK)
                    } else {
                        cancel
                    });
                    0
                }
                WM_CLOSE => EndDialog(h, IDCANCEL as isize) as isize,
                WM_COMMAND => {
                    let id = (wp & 0xffff) as i32;
                    if matches!(id, IDNO | IDYES | IDOK | IDCANCEL) {
                        EndDialog(h, id as isize) as isize
                    } else {
                        0
                    }
                }
                _ => 0,
            }
        }
    })
}

fn fallback(owner: HWND, title: &str, body: &str, action: Option<&str>) -> Option<isize> {
    if !launcher::zh() || menu::system_cjk(false) {
        return None;
    }
    let face = launcher::chinese_face()?;
    let mut t = Template(Vec::new());
    t.dword(WS_POPUP | WS_CAPTION | WS_SYSMENU | (DS_CENTER | DS_MODALFRAME | DS_SETFONT) as u32);
    t.dword(0);
    let (count, height) = if action.is_some() {
        (
            4,
            if body.lines().count() > 2 {
                174u16
            } else {
                94u16
            },
        )
    } else {
        (3, 150u16)
    };
    // Count, bounds in dialog units, no menu, default dialog class.
    t.0.extend([count, 0, 0, 258, height, 0, 0]);
    t.text("X-Bridge");
    t.0.push(11);
    t.text(face);
    t.control(STATIC, -1, [12, 10, 234, 15], NO_PREFIX, title);
    let y = height - 28;
    if let Some(action) = action {
        if height > 94 {
            // A complete fingerprint must remain readable and selectable,
            // even in the fallback font on a localized Windows installation.
            t.control(
                EDIT,
                BODY,
                [12, 27, 234, height - 61],
                WS_VSCROLL | WS_TABSTOP | (ES_READONLY | ES_MULTILINE | ES_AUTOVSCROLL) as u32,
                body,
            );
        } else {
            t.control(STATIC, BODY, [12, 27, 234, 36], NO_PREFIX, body);
        }
        t.control(
            BUTTON,
            IDYES,
            [110, y, 64, 18],
            WS_GROUP | WS_TABSTOP,
            action,
        );
        t.control(
            BUTTON,
            IDNO,
            [182, y, 64, 18],
            WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
            "取消",
        );
    } else {
        let body = body.replace("\r\n", "\n").replace('\n', "\r\n");
        t.control(
            EDIT,
            BODY,
            [12, 27, 234, 87],
            WS_VSCROLL | WS_TABSTOP | (ES_READONLY | ES_MULTILINE | ES_AUTOVSCROLL) as u32,
            &body,
        );
        t.control(
            BUTTON,
            IDOK,
            [182, y, 64, 18],
            WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
            "确定",
        );
    }
    Some(t.show(owner))
}

pub(super) fn confirm(owner: HWND, title: &str, body: &str, action: &str) -> bool {
    if let Some(answer) = fallback(owner, title, body, Some(action)) {
        return answer == IDYES as isize;
    }
    // SAFETY: both strings remain live throughout this modal call.
    unsafe {
        MessageBoxW(
            owner,
            wide(body).as_ptr(),
            wide(title).as_ptr(),
            MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING,
        ) == IDYES
    }
}
pub(super) fn info(owner: HWND, title: &str, body: &str) {
    let formatted = body.replace("\r\n", "\n").replace('\n', "\r\n");
    if fallback(owner, title, &formatted, None).is_some_and(|id| id != -1) {
        return;
    }
    // SAFETY: both strings remain live throughout this modal call.
    unsafe {
        MessageBoxW(
            owner,
            wide(&formatted).as_ptr(),
            wide(title).as_ptr(),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

pub(super) fn error(body: &str) {
    if fallback(null_mut(), "操作未完成", body, None).is_some_and(|id| id != -1) {
        return;
    }
    // SAFETY: both strings remain live throughout this modal call.
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(body).as_ptr(),
            wide("X-Bridge").as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}
