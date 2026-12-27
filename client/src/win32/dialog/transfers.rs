//! All dialogs run on the viewer UI thread. Network requests are queued
//! only after the modal dialog has closed and the session is rechecked.
use super::*;
use launcher::tr;
use std::{cell::Cell, ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf};
use windows_sys::Win32::{System::Com::*, UI::Shell::*};
use xb_client::files::Directory;

const PATH: i32 = 501;
const BROWSE: i32 = 502;
const ITEMS: i32 = 503;
const OPEN: i32 = 504;
const UP: i32 = 505;
const ALL: i32 = 506;
const SEARCH: i32 = 507;
const STATUS: i32 = 508;
const REFRESH: i32 = 509;

fn template(title: &str, count: u16, width: u16, height: u16) -> Template {
    let mut t = Template(Vec::new());
    t.dword(WS_POPUP | WS_CAPTION | WS_SYSMENU | (DS_CENTER | DS_MODALFRAME | DS_SETFONT) as u32);
    t.dword(0);
    t.0.extend([count, 0, 0, width, height, 0, 0]);
    t.text(title);
    t.0.push(if launcher::zh() { 10 } else { 9 });
    t.text(launcher::chinese_face().unwrap_or("Segoe UI"));
    t
}

fn edit_text(h: HWND, id: i32) -> OsString {
    // SAFETY: read the child edit on this thread with a length-bounded buffer.
    unsafe {
        let field = GetDlgItem(h, id);
        let n = GetWindowTextLengthW(field).clamp(0, 32767);
        let mut buf = vec![0; n as usize + 1];
        let written = GetWindowTextW(field, buf.as_mut_ptr(), n + 1);
        OsString::from_wide(&buf[..written as usize])
    }
}

fn browse(owner: HWND) {
    // SAFETY: the shell owns the modal loop. Release its PIDL and balance
    // only a successful COM initialization on this thread.
    unsafe {
        let init = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        let title = wide(tr("Choose a local folder", "选择本机文件夹"));
        let mut name = [0u16; 260];
        let mut info: BROWSEINFOW = std::mem::zeroed();
        info.hwndOwner = owner;
        info.pszDisplayName = name.as_mut_ptr();
        info.lpszTitle = title.as_ptr();
        info.ulFlags = BIF_RETURNONLYFSDIRS
            | BIF_NOTRANSLATETARGETS
            | if init >= 0 { BIF_NEWDIALOGSTYLE } else { 0 };
        let id = SHBrowseForFolderW(&info);
        if !id.is_null() {
            let mut buf = [0u16; 260];
            if SHGetPathFromIDListW(id, buf.as_mut_ptr()) != 0 {
                SetDlgItemTextW(owner, PATH, buf.as_ptr());
            }
            CoTaskMemFree(id.cast());
        }
        if init >= 0 {
            CoUninitialize();
        }
    }
}

unsafe extern "system" fn local_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    ffi::callback_guard(0, || {
        // SAFETY: the dialog runs synchronously with the caller's Cell alive.
        unsafe {
            match msg {
                WM_INITDIALOG => {
                    SetWindowLongPtrW(h, GWLP_USERDATA, lp);
                    SendDlgItemMessageW(h, PATH, EM_LIMITTEXT, 32767, 0);
                    SetFocus(GetDlgItem(h, PATH));
                    0
                }
                WM_COMMAND => match (wp & 65535) as i32 {
                    BROWSE => {
                        browse(h);
                        1
                    }
                    IDOK => {
                        let selected = PathBuf::from(edit_text(h, PATH));
                        if !selected.is_absolute() || !selected.is_dir() {
                            info(
                                h,
                                tr("Local folder", "本机文件夹"),
                                tr(
                                    "Choose an existing folder or paste its full path.",
                                    "请选择已有文件夹或粘贴完整路径。",
                                ),
                            );
                            return 1;
                        }
                        let state =
                            GetWindowLongPtrW(h, GWLP_USERDATA) as *const Cell<Option<PathBuf>>;
                        if let Some(cell) = state.as_ref() {
                            cell.set(Some(selected));
                            EndDialog(h, IDOK as isize);
                        }
                        1
                    }
                    IDCANCEL => {
                        EndDialog(h, 0);
                        1
                    }
                    _ => 0,
                },
                WM_CLOSE => {
                    EndDialog(h, 0);
                    1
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

pub(in crate::win32) fn local_folder(owner: HWND, upload: bool) -> Option<PathBuf> {
    let mut t = template(
        if upload {
            tr("Send folder to Inbox", "发送文件夹到 Inbox")
        } else {
            tr("Save selection to folder", "将所选项目保存到文件夹")
        },
        5,
        352,
        94,
    );
    t.control(
        STATIC,
        0,
        [12, 10, 328, 14],
        NO_PREFIX,
        if upload {
            tr(
                "Choose a folder to send with all its contents. Existing items are kept.",
                "连同子目录一起发送。已有同名项目不会被覆盖。",
            )
        } else {
            tr(
                "Choose a destination. Existing items are never overwritten.",
                "选择本机保存位置。已有同名项目不会被覆盖。",
            )
        },
    );
    t.control_ex(
        EDIT,
        PATH,
        [12, 30, 257, 18],
        WS_TABSTOP | ES_AUTOHSCROLL as u32,
        WS_EX_CLIENTEDGE,
        "",
    );
    t.control(
        BUTTON,
        BROWSE,
        [274, 29, 66, 20],
        WS_TABSTOP,
        tr("Browse…", "浏览…"),
    );
    t.control(
        BUTTON,
        IDOK,
        [200, 61, 68, 20],
        WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
        if upload {
            tr("Send", "发送")
        } else {
            tr("Save", "保存")
        },
    );
    t.control(
        BUTTON,
        IDCANCEL,
        [273, 61, 67, 20],
        WS_TABSTOP,
        tr("Cancel", "取消"),
    );
    let result: Cell<Option<PathBuf>> = Cell::new(None);
    t.show_with(
        owner,
        Some(local_proc),
        std::ptr::from_ref(&result) as LPARAM,
    );
    result.take()
}

pub(in crate::win32) enum Choice {
    Navigate(Vec<String>),
    Save(Vec<String>),
}
struct Picker<'a> {
    directory: &'a Directory,
    result: Cell<Option<Choice>>,
}

fn selected(h: HWND) -> Vec<usize> {
    // SAFETY: LB_GETSELITEMS writes at most the requested number of integers.
    unsafe {
        let list = GetDlgItem(h, ITEMS);
        let count = SendMessageW(list, LB_GETSELCOUNT, 0, 0).max(0) as usize;
        if count == 0 {
            return vec![];
        }
        let mut rows = vec![0i32; count];
        let n = SendMessageW(list, LB_GETSELITEMS, count, rows.as_mut_ptr() as LPARAM);
        rows.into_iter()
            .take(n.max(0) as usize)
            .filter_map(|row| {
                usize::try_from(SendMessageW(list, LB_GETITEMDATA, row as usize, 0)).ok()
            })
            .collect()
    }
}

fn refresh_buttons(h: HWND, d: &Directory) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
    let ids = selected(h);
    let directory = ids.len() == 1
        && d.entries
            .get(ids[0])
            .is_some_and(|entry| entry.size.is_none());
    let n = ids.len();
    let caption = if launcher::zh() {
        format!("保存所选 ({n})…")
    } else {
        format!("Save selected ({n})…")
    };
    // SAFETY: each child control belongs to the active dialog.
    unsafe {
        EnableWindow(GetDlgItem(h, OPEN), directory as i32);
        EnableWindow(GetDlgItem(h, IDOK), (n > 0) as i32);
        SetDlgItemTextW(h, IDOK, wide(&caption).as_ptr());
    }
}

fn refill(h: HWND, d: &Directory) {
    let query = edit_text(h, SEARCH).to_string_lossy().to_lowercase();
    let mut count = 0;
    // SAFETY: LB_ADDSTRING copies text into a non-owner-drawn list.
    unsafe {
        let list = GetDlgItem(h, ITEMS);
        SendMessageW(list, WM_SETREDRAW, 0, 0);
        SendMessageW(list, LB_RESETCONTENT, 0, 0);
        SendMessageW(list, LB_INITSTORAGE, d.entries.len(), 0);
        for folders in [true, false] {
            for (i, e) in d.entries.iter().enumerate() {
                if folders != e.size.is_none()
                    || (!query.is_empty() && !e.name.to_lowercase().contains(&query))
                {
                    continue;
                }
                let label = match e.size {
                    Some(size) => format!("{}      ·      {size} B", e.name),
                    None => format!("{}  {}", tr("[Folder]", "[文件夹]"), e.name),
                };
                let idx = SendMessageW(list, LB_ADDSTRING, 0, wide(&label).as_ptr() as LPARAM);
                if idx < 0 || SendMessageW(list, LB_SETITEMDATA, idx as usize, i as LPARAM) < 0 {
                    EndDialog(h, 0);
                    return;
                }
                count += 1;
            }
        }
        SendMessageW(list, LB_SETHORIZONTALEXTENT, 3000, 0);
        SendMessageW(list, WM_SETREDRAW, 1, 0);
        InvalidateRect(list, null(), 1);
        let note = if !d.complete {
            tr(
                "Some items excluded or scan limit reached.",
                "部分项目不可传输或已达到扫描上限。",
            )
        } else {
            tr(
                "Ctrl / Shift to select. Double-click a folder to open.",
                "Ctrl / Shift 多选，双击打开文件夹。",
            )
        };
        SetDlgItemTextW(h, STATUS, wide(&format!("{count}  ·  {note}")).as_ptr());
    }
    refresh_buttons(h, d);
}

unsafe extern "system" fn picker_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    ffi::callback_guard(0, || {
        // SAFETY: shared state lives on the modal caller's stack until
        // DialogBoxIndirectParamW returns. Commands only mutate the Cell.
        unsafe {
            match msg {
                WM_INITDIALOG => {
                    SetWindowLongPtrW(h, GWLP_USERDATA, lp);
                    let d = (*(lp as *const Picker<'_>)).directory;
                    windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow(
                        GetDlgItem(h, UP),
                        (!d.folder.is_empty()) as i32,
                    );
                    SendDlgItemMessageW(h, SEARCH, EM_LIMITTEXT, 240, 0);
                    refill(h, d);
                    SetFocus(GetDlgItem(h, ITEMS));
                    0
                }
                WM_COMMAND => {
                    let state = GetWindowLongPtrW(h, GWLP_USERDATA) as *const Picker<'_>;
                    let Some(state) = state.as_ref() else {
                        return 0;
                    };
                    let d = state.directory;
                    let id = (wp & 65535) as i32;
                    let code = (wp >> 16) as u32;
                    let choice = match id {
                        SEARCH if code == EN_CHANGE => {
                            refill(h, d);
                            return 1;
                        }
                        ITEMS if code == LBN_SELCHANGE => {
                            refresh_buttons(h, d);
                            return 1;
                        }
                        ALL => {
                            SendDlgItemMessageW(h, ITEMS, LB_SETSEL, 1, -1);
                            refresh_buttons(h, d);
                            return 1;
                        }
                        UP | REFRESH => {
                            let mut path = d.folder.clone();
                            if id == UP {
                                path.pop();
                            }
                            Choice::Navigate(path)
                        }
                        OPEN | ITEMS | IDOK if id != ITEMS || code == LBN_DBLCLK => {
                            let indices = selected(h);
                            if indices.is_empty() {
                                return 1;
                            }
                            let Some(items) = indices
                                .iter()
                                .map(|&i| d.entries.get(i))
                                .collect::<Option<Vec<_>>>()
                            else {
                                return 1;
                            };
                            if id != IDOK && items.len() == 1 && items[0].size.is_none() {
                                let mut path = d.folder.clone();
                                path.push(items[0].name.clone());
                                Choice::Navigate(path)
                            } else {
                                Choice::Save(items.into_iter().map(|e| e.name.clone()).collect())
                            }
                        }
                        IDCANCEL => {
                            EndDialog(h, 0);
                            return 1;
                        }
                        _ => return 0,
                    };
                    state.result.set(Some(choice));
                    EndDialog(h, IDOK as isize);
                    1
                }
                WM_CLOSE => {
                    EndDialog(h, 0);
                    1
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

pub(in crate::win32) fn choose_many(owner: HWND, directory: &Directory) -> Option<Choice> {
    let mut t = template(
        tr("Outbox · Files and folders", "Outbox · 文件与文件夹"),
        11,
        406,
        295,
    );
    let path = format!("Outbox / {}", directory.folder.join(" / "));
    t.control(STATIC, 0, [10, 12, 251, 16], NO_PREFIX | 0x4000, &path);
    t.control(BUTTON, UP, [264, 9, 64, 18], WS_TABSTOP, tr("Up", "上一级"));
    t.control(
        BUTTON,
        REFRESH,
        [332, 9, 64, 18],
        WS_TABSTOP,
        tr("Refresh", "刷新"),
    );
    t.control(STATIC, 0, [10, 36, 44, 14], NO_PREFIX, tr("Search", "搜索"));
    t.control_ex(
        EDIT,
        SEARCH,
        [56, 32, 272, 18],
        WS_TABSTOP | ES_AUTOHSCROLL as u32,
        WS_EX_CLIENTEDGE,
        "",
    );
    t.control(
        BUTTON,
        ALL,
        [332, 32, 64, 18],
        WS_TABSTOP,
        tr("Select all", "全选"),
    );
    t.control_ex(
        0x83,
        ITEMS,
        [10, 56, 386, 176],
        WS_TABSTOP
            | WS_VSCROLL
            | WS_HSCROLL
            | (LBS_EXTENDEDSEL | LBS_NOTIFY | LBS_NOINTEGRALHEIGHT) as u32,
        WS_EX_CLIENTEDGE,
        "",
    );
    t.control(STATIC, STATUS, [10, 237, 386, 17], NO_PREFIX, "");
    t.control(
        BUTTON,
        OPEN,
        [10, 262, 87, 20],
        WS_TABSTOP,
        tr("Open folder", "打开文件夹"),
    );
    t.control(
        BUTTON,
        IDOK,
        [204, 262, 120, 20],
        WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
        tr("Save selected…", "保存所选…"),
    );
    t.control(
        BUTTON,
        IDCANCEL,
        [329, 262, 67, 20],
        WS_TABSTOP,
        tr("Cancel", "取消"),
    );
    let state = Picker {
        directory,
        result: Cell::new(None),
    };
    t.show_with(
        owner,
        Some(picker_proc),
        std::ptr::from_ref(&state) as LPARAM,
    );
    state.result.take()
}
