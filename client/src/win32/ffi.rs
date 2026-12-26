//! Centralized Win32 FFI safety guards shared across `win32/` modules.
use std::sync::{Mutex, MutexGuard};
use windows_sys::Win32::UI::WindowsAndMessaging::{HHOOK, UnhookWindowsHookEx};

/// Catch any Rust panic before unwinding across an `extern "system"` Win32
/// callback boundary (which would be undefined behavior).
pub(super) fn callback_guard<R>(default: R, f: impl FnOnce() -> R) -> R {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(default)
}

/// Acquire a mutex, recovering the inner value if a previous holder panicked.
pub(super) fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Read UTF-16 code units from a locked `HGLOBAL` buffer up to the first NUL
/// terminator (inclusive), without creating a slice over uninitialized trailing
/// allocation slack.
///
/// # Safety
/// `ptr` must either be null or point to readable memory containing at least
/// `max_units` initialized/valid-to-probe `u16` slots up to and including the
/// first `0u16` terminator.
pub unsafe fn read_hglobal_utf16_nul(ptr: *const u16, max_units: usize) -> Vec<u16> {
    if ptr.is_null() || max_units == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for i in 0..max_units {
        // SAFETY: caller guarantees readability up to the first NUL within max_units.
        let unit = unsafe { ptr.add(i).read() };
        out.push(unit);
        if unit == 0 {
            break;
        }
    }
    out
}

/// RAII wrapper ensuring an installed `WH_KEYBOARD_LL` hook is always unhooked.
pub(super) struct KeyboardHookGuard(HHOOK);

impl KeyboardHookGuard {
    /// Wrap a non-null hook handle returned by `SetWindowsHookExW`.
    pub(super) fn new(hook: HHOOK) -> Option<Self> {
        (!hook.is_null()).then_some(Self(hook))
    }
}

impl Drop for KeyboardHookGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: owns the handle returned by SetWindowsHookExW on this UI thread.
            unsafe {
                let _ = UnhookWindowsHookEx(self.0);
            }
            self.0 = std::ptr::null_mut();
        }
    }
}
