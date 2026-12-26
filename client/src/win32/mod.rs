//! Win32 calls are confined to this binary. No raw pointer crosses into
//! the protocol, replay engine or networking tasks.
mod clipboard;
mod cursor;
mod dialog;
mod exchange;
mod ffi;
mod launcher;
mod layout;
mod menu;
mod viewer;

use xb_client::timing;

use anyhow::{Result, ensure};
use clap::Parser;
use std::ptr::{null, null_mut};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    System::LibraryLoader::GetModuleHandleW,
    UI::{HiDpi::*, WindowsAndMessaging::*},
};
use xb_protocol::control::Id;
use xb_transport::ClientEndpoint;

#[derive(Parser)]
struct Direct {
    /// Directly attach to this session. Without arguments open the launcher.
    #[arg(long)]
    open: Id,
    /// Join an active desktop without taking over its controller lease.
    #[arg(long, value_parser=xb_client::live::parse_shadow, value_name="view|input")]
    shadow: Option<xb_protocol::control::ShadowAccess>,
    /// Write a new bounded CSV of receive, replay, ACK and GDI durations.
    #[arg(long)]
    presentation_log: Option<std::path::PathBuf>,
    /// Limit outstanding replies. 1 uses individual polling.
    #[arg(long,value_parser=clap::value_parser!(u8).range(1..=8))]
    window: Option<u8>,
    #[command(flatten)]
    endpoint: ClientEndpoint,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

pub fn show_error(s: &str) {
    let guidance = if s.contains("X-Bridge version mismatch") {
        launcher::tr(
            "",
            "客户端与服务端版本或协议能力不匹配，请使用同一批配套安装包。\n\n",
        )
    } else if s.contains("X-Bridge negotiation failed") {
        launcher::tr("", "握手未完成，请核对连接入口、登录权限和两端版本。\n\n")
    } else {
        ""
    };
    dialog::error(&format!("{guidance}{s}"));
}

pub fn show_anyhow_error(err: &anyhow::Error) {
    let guidance = if xb_client::reconnect::is_version_mismatch(err) {
        launcher::tr(
            "",
            "客户端与服务端版本或协议能力不匹配，请使用同一批配套安装包。\n\n",
        )
    } else {
        ""
    };
    let text = format!("{err:#}");
    if !guidance.is_empty() {
        dialog::error(&format!("{guidance}{text}"));
    } else {
        show_error(&text);
    }
}

fn instance() -> HINSTANCE {
    // SAFETY: null requests the current process module.
    unsafe { GetModuleHandleW(null()) }
}

fn register(name: &[u16], proc: WNDPROC) -> Result<()> {
    // SAFETY: the class name is a NUL-terminated UTF-16 string and remains
    // live through RegisterClassW. Our procedures have static lifetime.
    unsafe {
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: proc,
            hInstance: instance(),
            lpszClassName: name.as_ptr(),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hIcon: LoadIconW(null_mut(), IDI_APPLICATION),
            ..std::mem::zeroed()
        };
        let atom = RegisterClassW(&class);
        ensure!(
            atom != 0 || GetLastError() == ERROR_CLASS_ALREADY_EXISTS,
            "window registration failed"
        );
    }
    Ok(())
}

fn event_loop() -> Result<()> {
    // SAFETY: this loop runs on the window owner thread, with a valid MSG.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        loop {
            match GetMessageW(&mut msg, null_mut(), 0, 0) {
                -1 => return Err(std::io::Error::last_os_error().into()),
                0 => return Ok(()),
                _ => {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    }
}

pub fn run() -> Result<()> {
    // SAFETY: set once before creating a window on any thread.
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    if std::env::args_os().len() == 1 {
        launcher::run()
    } else {
        let args = Direct::try_parse()?;
        viewer::open(
            args.endpoint.into(),
            viewer::Target::Direct(args.open, args.shadow),
            args.presentation_log,
            args.window,
            false,
        )
    }
}
