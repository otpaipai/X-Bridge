#![cfg_attr(windows, windows_subsystem = "windows")]
#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(windows)]
#[path = "../win32/mod.rs"]
mod win32;

#[cfg(windows)]
fn main() {
    if let Err(e) = win32::run() {
        win32::show_error(&format!("{e:#}"));
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("Build xb-viewer for Windows. For headless verification use xb-client observe.");
}
