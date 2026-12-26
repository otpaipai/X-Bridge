//! Access CF_UNICODETEXT only on the UI thread. Files, rich text and images
//! never leave the host.
use super::*;
use anyhow::Context;
use windows_sys::Win32::System::{DataExchange::*, Memory::*, Ole::CF_UNICODETEXT};
use xb_protocol::exchange::{TEXT_LIMIT, text};

pub fn start_listener(hwnd: HWND) -> bool {
    // SAFETY: registers hwnd to receive WM_CLIPBOARDUPDATE on its UI thread.
    unsafe { AddClipboardFormatListener(hwnd) != 0 }
}

pub fn stop_listener(hwnd: HWND) {
    // SAFETY: paired with a prior successful AddClipboardFormatListener on hwnd.
    unsafe {
        let _ = RemoveClipboardFormatListener(hwnd);
    }
}

struct Guard;
impl Guard {
    fn open(hwnd: HWND) -> Result<Self> {
        // SAFETY: the UI thread owns hwnd and will drop the guard locally.
        ensure!(unsafe { OpenClipboard(hwnd) } != 0, "clipboard busy");
        Ok(Self)
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        // SAFETY: paired with our successful OpenClipboard call.
        unsafe {
            CloseClipboard();
        }
    }
}

pub fn revision() -> u32 {
    // SAFETY: no borrowed pointer.
    unsafe { GetClipboardSequenceNumber() }
}

pub fn read(hwnd: HWND) -> Result<String> {
    let _guard = Guard::open(hwnd)?;
    // SAFETY: the OS owns h. Copy only complete u16s within the allocation
    // while the handle is locked and the clipboard is held open.
    let units = unsafe {
        let h = GetClipboardData(CF_UNICODETEXT.into());
        ensure!(!h.is_null(), "no Unicode text");
        let len = (GlobalSize(h) / 2).min(2 * TEXT_LIMIT + 1);
        ensure!(len > 0, "invalid text allocation");
        let p = GlobalLock(h).cast::<u16>();
        ensure!(!p.is_null(), "text locked");
        let units = std::slice::from_raw_parts(p, len).to_vec();
        GlobalUnlock(h);
        units
    };
    let end = units
        .iter()
        .position(|&u| u == 0)
        .context("missing terminator")?;
    let s = String::from_utf16(&units[..end])?.replace("\r\n", "\n");
    text(s.as_bytes())?;
    Ok(s)
}

pub fn write(hwnd: HWND, expected: u32, s: &str) -> Result<()> {
    text(s.as_bytes())?;
    let utf16 = wide(&s.replace("\r\n", "\n").replace('\n', "\r\n"));
    let _guard = Guard::open(hwnd)?;
    // A selection that arrived over a slow link must not clobber a newer copy.
    ensure!(revision() == expected, "local clipboard changed");
    // SAFETY: allocate and fill before clearing. Ownership passes to the OS
    // only on successful SetClipboardData. Release all other paths locally.
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, utf16.len() * 2);
        ensure!(!h.is_null(), "cannot allocate text");
        let p = GlobalLock(h).cast::<u16>();
        if p.is_null() {
            GlobalFree(h);
            anyhow::bail!("cannot lock text");
        }
        std::ptr::copy_nonoverlapping(utf16.as_ptr(), p, utf16.len());
        GlobalUnlock(h);
        if EmptyClipboard() == 0 || SetClipboardData(CF_UNICODETEXT.into(), h).is_null() {
            GlobalFree(h);
            anyhow::bail!("clipboard rejected text");
        }
    }
    Ok(())
}

/// Write remote UTF-8 text from an active `Clipboard::Watch` stream and return
/// the post-write clipboard sequence number for echo suppression.
pub fn write_auto(hwnd: HWND, s: &str) -> Result<u32> {
    let rev = revision();
    write(hwnd, rev, s)?;
    Ok(revision())
}
