//! Win32 calls are confined to this binary. No raw pointer crosses into
//! the protocol, replay engine or networking tasks.
mod clipboard;
mod cursor;
mod d3d11;
mod dialog;
mod exchange;
mod ffi;
mod gdi;
mod launcher;
mod layout;
mod menu;
mod viewer;
mod vsync;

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
    /// Write a new bounded CSV of receive, replay, ACK and presentation timings.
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
    } else if s.contains("authentication required or login denied")
        || s.contains("authentication required or invalid credentials")
    {
        launcher::tr(
            "Check your account and sign-in method. Your administrator can review the gateway logs and run /opt/xbridge/check-runtime.sh --auth USER CLIENT_IP on the server.\n\n",
            "登录未通过。请核对账号和登录方式。若信息无误，请管理员按登录时间查看网关日志，并在服务器上运行 /opt/xbridge/check-runtime.sh --auth 用户名 客户端IP 检查权限。\n\n",
        )
    } else if s.contains("authentication rejected") {
        launcher::tr(
            "",
            "登录失败。请核对账号和密码，或切换到临时登录后重试。\n\n",
        )
    } else if s.contains("too many authentication attempts") {
        launcher::tr("", "登录尝试次数过多，请稍后再试。\n\n")
    } else if s.contains("xbridge subsystem") || s.contains("check-runtime.sh --ssh") {
        launcher::tr(
            "",
            "SSH 连接未完成。请核对账号及主机配置，若子系统未启用，请管理员运行 sudo /opt/xbridge/check-runtime.sh --ssh。\n\n",
        )
    } else if s.contains("session unavailable") {
        launcher::tr(
            "Check the session and its host. A personal service may require SSH or a tunnel instead of the system gateway.\n\n",
            "会话不可用。请确认会话仍在运行、节点和入口正确。个人服务请使用 SSH 或个人端口隧道，系统网关默认使用 14500。\n\n",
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
            |_| {},
        )
    }
}
