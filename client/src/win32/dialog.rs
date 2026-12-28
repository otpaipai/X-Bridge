//! Keep system dialogs when the message font can display the chosen language.
//! Otherwise request the launcher's verified face in a standard dialog template.
pub(super) mod transfers;
use super::*;
use windows_sys::Win32::UI::{Controls::EM_LIMITTEXT, Input::KeyboardAndMouse::SetFocus};
use xb_client::connection::MfaChallenge;

const BUTTON: u16 = 0x80;
const EDIT: u16 = 0x81;
const STATIC: u16 = 0x82;
const NO_PREFIX: u32 = 0x80; // SS_NOPREFIX
const BODY: i32 = 200;
const CHALLENGE_INFO: i32 = 201;
const CHALLENGE_PROMPT: i32 = 202;
const CHALLENGE_INPUT: i32 = 203;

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
        self.control_ex(class, id, scope, style, 0, text);
    }
    fn control_ex(
        &mut self,
        class: u16,
        id: i32,
        scope: [u16; 4],
        style: u32,
        ex_style: u32,
        text: &str,
    ) {
        self.align();
        self.dword(WS_CHILD | WS_VISIBLE | style);
        self.dword(ex_style);
        self.0.extend(scope);
        self.0.extend([id as u16, 0xffff, class]);
        self.text(text);
        self.0.push(0);
    }
    fn show_with(mut self, owner: HWND, proc: DLGPROC, param: LPARAM) -> isize {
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
        unsafe { DialogBoxIndirectParamW(instance(), words.as_ptr().cast(), owner, proc, param) }
    }
    fn show(self, owner: HWND) -> isize {
        self.show_with(owner, Some(procedure), 0)
    }
}

struct PromptState {
    limit: usize,
    result: Option<String>,
}

unsafe extern "system" fn prompt_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    ffi::callback_guard(0, || {
        // SAFETY: DialogBoxIndirectParamW keeps PromptState alive on the
        // calling stack through EndDialog; GWLP_USERDATA is cleared on WM_NCDESTROY.
        unsafe {
            match msg {
                WM_INITDIALOG => {
                    SetWindowLongPtrW(h, GWLP_USERDATA, lp);
                    let input = GetDlgItem(h, CHALLENGE_INPUT);
                    if !input.is_null() {
                        SendMessageW(input, EM_LIMITTEXT, (*(lp as *const PromptState)).limit, 0);
                        SetFocus(input);
                        if GetWindowTextLengthW(input) > 0 {
                            SendMessageW(input, windows_sys::Win32::UI::Controls::EM_SETSEL, 0, -1);
                        }
                    }
                    0
                }
                WM_CLOSE => {
                    EndDialog(h, IDCANCEL as isize);
                    1
                }
                WM_COMMAND => {
                    let id = (wp & 0xffff) as i32;
                    match id {
                        IDOK => {
                            let input = GetDlgItem(h, CHALLENGE_INPUT);
                            let len = if input.is_null() {
                                0
                            } else {
                                GetWindowTextLengthW(input).max(0) as usize
                            };
                            let mut buf = vec![0u16; len + 1];
                            let copied = if input.is_null() {
                                0
                            } else {
                                GetWindowTextW(input, buf.as_mut_ptr(), buf.len() as i32).max(0)
                                    as usize
                            };
                            let answer = String::from_utf16_lossy(&buf[..copied]);
                            let ptr = GetWindowLongPtrW(h, GWLP_USERDATA) as *mut PromptState;
                            if !ptr.is_null() {
                                (*ptr).result = Some(answer);
                            }
                            EndDialog(h, IDOK as isize);
                            1
                        }
                        IDCANCEL => {
                            EndDialog(h, IDCANCEL as isize);
                            1
                        }
                        _ => 0,
                    }
                }
                WM_NCDESTROY => {
                    SetWindowLongPtrW(h, GWLP_USERDATA, 0);
                    0
                }
                _ => 0,
            }
        }
    })
}

/// DPI-aware bilingual modal dialog for interactive 2FA / OTP / SSH challenge
/// prompts. Returns `Some(response)` on Verify/Enter, `None` on Cancel/Esc/Close.
pub(super) fn prompt_challenge(parent: HWND, challenge: &MfaChallenge) -> Option<String> {
    let title = if challenge.header.trim().is_empty() {
        launcher::tr("Two-Factor Authentication", "双因素身份验证")
    } else {
        challenge.header.trim()
    };
    let info_text = challenge
        .info
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim_end_matches('\n')
        .replace('\n', "\r\n");
    let prompt_text = if challenge.prompt.trim().is_empty() {
        launcher::tr("Verification code:", "验证码：")
    } else {
        challenge.prompt.as_str()
    };

    prompt(
        parent,
        title,
        &info_text,
        prompt_text,
        challenge.echo,
        xb_protocol::control::MAX_CHALLENGE_RESPONSE,
        launcher::tr("Verify", "验证"),
    )
}

pub(super) fn input(parent: HWND, title: &str, label: &str) -> Option<String> {
    prompt(
        parent,
        title,
        "",
        label,
        true,
        256,
        launcher::tr("OK", "确定"),
    )
}

fn prompt(
    parent: HWND,
    title: &str,
    info_text: &str,
    prompt_text: &str,
    echo: bool,
    limit: usize,
    action: &str,
) -> Option<String> {
    let has_info = !info_text.trim().is_empty();
    let width: u16 = 264;
    let margin: u16 = 12;
    let inner_w: u16 = width - margin * 2;
    let mut y: u16 = 10;
    let info_layout = if has_info {
        let lines = info_text.lines().count().clamp(2, 6) as u16;
        let h = 10 + lines * 10;
        let top = y;
        y += h + 8;
        Some((top, h))
    } else {
        None
    };
    let prompt_h: u16 = if prompt_text.len() > 44 { 22 } else { 14 };
    let prompt_y = y;
    y += prompt_h + 4;
    let input_y = y;
    let input_h: u16 = 16;
    y += input_h + 14;
    let btn_y = y;
    let btn_h: u16 = 18;
    let height = btn_y + btn_h + 10;

    let count: u16 = if has_info { 5 } else { 4 };
    let face = if launcher::zh() {
        launcher::chinese_face().unwrap_or("Segoe UI")
    } else {
        "Segoe UI"
    };
    let font_pt: u16 = if launcher::zh() { 10 } else { 9 };

    let mut t = Template(Vec::new());
    t.dword(WS_POPUP | WS_CAPTION | WS_SYSMENU | (DS_CENTER | DS_MODALFRAME | DS_SETFONT) as u32);
    t.dword(0);
    t.0.extend([count, 0, 0, width, height, 0, 0]);
    t.text(title);
    t.0.push(font_pt);
    t.text(face);

    if let Some((top, h)) = info_layout {
        t.control_ex(
            EDIT,
            CHALLENGE_INFO,
            [margin, top, inner_w, h],
            WS_BORDER
                | WS_VSCROLL
                | WS_TABSTOP
                | (ES_READONLY | ES_MULTILINE | ES_AUTOVSCROLL) as u32,
            WS_EX_CLIENTEDGE,
            info_text,
        );
    }
    t.control(
        STATIC,
        CHALLENGE_PROMPT,
        [margin, prompt_y, inner_w, prompt_h],
        NO_PREFIX,
        prompt_text,
    );
    let edit_style =
        WS_BORDER | WS_TABSTOP | ES_AUTOHSCROLL as u32 | if echo { 0 } else { ES_PASSWORD as u32 };
    t.control_ex(
        EDIT,
        CHALLENGE_INPUT,
        [margin, input_y, inner_w, input_h],
        edit_style,
        WS_EX_CLIENTEDGE,
        "",
    );
    t.control(
        BUTTON,
        IDOK,
        [width - margin - 126, btn_y, 60, btn_h],
        WS_GROUP | WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
        action,
    );
    t.control(
        BUTTON,
        IDCANCEL,
        [width - margin - 60, btn_y, 60, btn_h],
        WS_TABSTOP,
        launcher::tr("Cancel", "取消"),
    );

    let mut state = PromptState {
        limit,
        result: None,
    };
    let ret = t.show_with(
        parent,
        Some(prompt_proc),
        (&mut state as *mut PromptState) as LPARAM,
    );
    if ret == IDOK as isize {
        state.result
    } else {
        None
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
