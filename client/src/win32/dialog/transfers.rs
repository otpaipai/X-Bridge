//! All dialogs run on the viewer UI thread. Network requests are queued
//! only after the modal dialog has closed and the session is rechecked.
use super::*;
use launcher::tr;
use std::{cell::Cell, ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf};
use windows_sys::Win32::{System::Com::*, UI::Shell::*};
use xb_client::files::{Area, Change, Directory, Request};

const PATH: i32 = 501;
const BROWSE: i32 = 502;
const ITEMS: i32 = 503;
const OPEN: i32 = 504;
const UP: i32 = 505;
const ALL: i32 = 506;
const SEARCH: i32 = 507;
const STATUS: i32 = 508;
const REFRESH: i32 = 509;
const MANAGE: i32 = 510;
const SWITCH: i32 = 511;
const RENAME: i32 = 512;
const MOVE: i32 = 513;
const DELETE: i32 = 514;
const HERE: i32 = 515;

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
    Remote(Request),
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
    if let Some(manager) = &d.management {
        // SAFETY: the controls are live for this entire modal call.
        unsafe {
            EnableWindow(GetDlgItem(h, OPEN), directory as i32);
            if let Some(moving) = &manager.moving {
                EnableWindow(GetDlgItem(h, HERE), (moving.folder != d.folder) as i32);
            } else {
                for id in [RENAME, MOVE, DELETE] {
                    EnableWindow(GetDlgItem(h, id), (n == 1) as i32);
                }
            }
        }
        return;
    }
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
                if let Some(item) = d.management.as_ref().and_then(|m| m.moving.as_ref())
                    && (e.size.is_some() || (d.folder == item.folder && e.name == item.name))
                {
                    continue;
                }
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
        } else if let Some(m) = &d.management {
            if m.moving.is_some() {
                tr(
                    "Open a folder, then choose Move here.",
                    "打开目标文件夹，然后选择“移到这里”。",
                )
            } else {
                tr(
                    "Choose one item to manage. Double-click a folder to open.",
                    "选择一项进行管理，双击打开文件夹。",
                )
            }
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

fn navigate(d: &Directory, folder: Vec<String>) -> Choice {
    Choice::Remote(match &d.management {
        None => Request::Browse(folder),
        Some(m) => Request::Manage(m.area, folder, m.moving.clone()),
    })
}

fn new_name(owner: HWND, name: &str) -> Option<String> {
    let title = tr("Rename remote item", "重命名远端项目");
    let mut t = template(title, 4, 300, 85);
    t.control(
        STATIC,
        0,
        [10, 10, 280, 14],
        NO_PREFIX,
        tr("New name", "新名称"),
    );
    t.control_ex(
        EDIT,
        CHALLENGE_INPUT,
        [10, 26, 280, 18],
        WS_TABSTOP | ES_AUTOHSCROLL as u32,
        WS_EX_CLIENTEDGE,
        name,
    );
    t.control(
        BUTTON,
        IDOK,
        [140, 56, 72, 19],
        WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
        tr("Rename", "重命名"),
    );
    t.control(
        BUTTON,
        IDCANCEL,
        [218, 56, 72, 19],
        WS_TABSTOP,
        tr("Cancel", "取消"),
    );
    let mut state = PromptState {
        limit: 240,
        result: None,
    };
    if t.show_with(
        owner,
        Some(prompt_proc),
        std::ptr::from_mut(&mut state) as LPARAM,
    ) != IDOK as isize
    {
        return None;
    }
    let value = state.result?;
    if value == name {
        return None;
    }
    if xb_protocol::exchange::check_name(&value).is_err() {
        info(
            owner,
            title,
            tr(
                "Enter one valid file name without a path.",
                "请填写有效的单个名称，不含路径。",
            ),
        );
        return None;
    }
    Some(value)
}

fn manage_choice(h: HWND, d: &Directory, id: i32) -> Option<Choice> {
    let m = d.management.as_ref()?;
    let available = |name: &str| {
        if d.entries.iter().any(|e| e.name == name) {
            info(
                h,
                tr("Name in use", "同名项目"),
                tr(
                    "The destination already contains that name. Choose a different name or folder.",
                    "目标位置已有同名项目。请更换名称或选择其他文件夹。",
                ),
            );
            false
        } else {
            true
        }
    };
    if id == HERE {
        let moving = m.moving.clone()?;
        return (moving.folder != d.folder && available(&moving.name))
            .then(|| Choice::Remote(Request::Edit(moving, Change::Move(d.folder.clone()))));
    }
    if m.moving.is_some() {
        return None;
    }
    if id == SWITCH {
        let area = if m.area == Area::Inbox {
            Area::Outbox
        } else {
            Area::Inbox
        };
        return Some(Choice::Remote(Request::Manage(area, vec![], None)));
    }
    let [index] = *selected(h).as_slice() else {
        return None;
    };
    let item = d.select(index)?;
    let change = match id {
        RENAME => {
            let to = new_name(h, &item.name)?;
            if !available(&to) {
                return None;
            }
            Change::Rename(to)
        }
        MOVE => {
            return Some(Choice::Remote(Request::Manage(
                m.area,
                d.folder.clone(),
                Some(item),
            )));
        }
        DELETE => {
            let recursive = d.entries[index].size.is_none();
            let detail = if recursive {
                tr(
                    "The folder and ALL its contents will be permanently deleted.",
                    "此文件夹及其全部内容将被永久删除。",
                )
            } else {
                tr(
                    "The file will be permanently deleted.",
                    "此文件将被永久删除。",
                )
            };
            let path = d
                .folder
                .iter()
                .chain([&item.name])
                .cloned()
                .collect::<Vec<_>>()
                .join("/");
            let body = format!("{detail}\r\n\r\n{} / {path}", m.area.label());
            if !confirm(
                h,
                tr("Delete remote item?", "确认删除远端项目？"),
                &body,
                tr("Delete", "删除"),
            ) {
                return None;
            }
            Change::Delete { recursive }
        }
        _ => return None,
    };
    Some(Choice::Remote(Request::Edit(item, change)))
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
                        MANAGE if d.management.is_none() => {
                            Choice::Remote(Request::Manage(Area::Outbox, d.folder.clone(), None))
                        }
                        SWITCH | RENAME | MOVE | DELETE | HERE => {
                            let Some(action) = manage_choice(h, d, id) else {
                                return 1;
                            };
                            action
                        }
                        ALL if d.management.is_none() => {
                            SendDlgItemMessageW(h, ITEMS, LB_SETSEL, 1, -1);
                            refresh_buttons(h, d);
                            return 1;
                        }
                        UP | REFRESH => {
                            let mut path = d.folder.clone();
                            if id == UP {
                                path.pop();
                            }
                            navigate(d, path)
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
                            if (id != IDOK || d.management.is_some())
                                && items.len() == 1
                                && items[0].size.is_none()
                            {
                                let mut path = d.folder.clone();
                                path.push(items[0].name.clone());
                                navigate(d, path)
                            } else if d.management.is_some() {
                                return 1;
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

pub(in crate::win32) fn choose_many(
    owner: HWND,
    directory: &Directory,
    can_manage: bool,
) -> Option<Choice> {
    let manager = directory.management.as_ref();
    let moving = manager.and_then(|m| m.moving.as_ref());
    let area = manager.map_or(Area::Outbox, |m| m.area);
    let (title, count) = if let Some(item) = moving {
        (
            format!("{}  {}", tr("Move remote item", "移动远端项目"), item.name),
            11,
        )
    } else if manager.is_some() {
        (
            format!(
                "{} · {}",
                area.label(),
                tr("Manage remote files", "管理远端文件")
            ),
            13,
        )
    } else {
        (
            tr("Outbox · Files and folders", "Outbox · 文件与文件夹").to_owned(),
            11 + u16::from(can_manage),
        )
    };
    let mut t = template(&title, count, 406, 295);
    let path = format!("{} / {}", area.label(), directory.folder.join(" / "));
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
    if manager.is_some() {
        let other = if area == Area::Inbox {
            "Outbox"
        } else {
            "Inbox"
        };
        t.control(
            BUTTON,
            SWITCH,
            [332, 32, 64, 18],
            if moving.is_some() {
                WS_DISABLED
            } else {
                WS_TABSTOP
            },
            other,
        );
    } else {
        t.control(
            BUTTON,
            ALL,
            [332, 32, 64, 18],
            WS_TABSTOP,
            tr("Select all", "全选"),
        );
    }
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
    if moving.is_some() {
        t.control(
            BUTTON,
            HERE,
            [204, 262, 120, 20],
            WS_TABSTOP,
            tr("Move here", "移到这里"),
        );
    } else if manager.is_some() {
        t.control(
            BUTTON,
            RENAME,
            [102, 262, 66, 20],
            WS_TABSTOP,
            tr("Rename…", "重命名…"),
        );
        t.control(
            BUTTON,
            MOVE,
            [173, 262, 66, 20],
            WS_TABSTOP,
            tr("Move…", "移动…"),
        );
        t.control(
            BUTTON,
            DELETE,
            [258, 262, 66, 20],
            WS_TABSTOP,
            tr("Delete…", "删除…"),
        );
    } else {
        if can_manage {
            t.control(
                BUTTON,
                MANAGE,
                [102, 262, 96, 20],
                WS_TABSTOP,
                tr("Manage files…", "管理远端文件…"),
            );
        }
        t.control(
            BUTTON,
            IDOK,
            [204, 262, 120, 20],
            WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
            tr("Save selected…", "保存所选…"),
        );
    }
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
