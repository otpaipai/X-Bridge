//! Isolated out-of-process Linux PAM authentication helper (`xb-pam-auth`).
//! Reads `<service>\n<username>\n<password>` from stdin (with no command-line secrets),
//! runs `pam_start` -> `pam_authenticate` -> `pam_acct_mgmt` -> `pam_end` via `libpam.so.0`,
//! and exits with status 0 iff both authentication and account checks succeed.

#[cfg(not(target_os = "linux"))]
fn main() {
    std::process::exit(2);
}

#[cfg(target_os = "linux")]
mod linux {
    use libc::{RTLD_NOW, c_char, c_int, c_void, calloc, dlopen, dlsym, strdup};
    use std::{
        ffi::CString,
        io::{self, Read},
        ptr,
    };

    const PAM_SUCCESS: c_int = 0;
    const PAM_RHOST: c_int = 4;
    const PAM_PROMPT_ECHO_OFF: c_int = 1;
    const PAM_PROMPT_ECHO_ON: c_int = 2;
    const PAM_ERROR_MSG: c_int = 3;
    const PAM_TEXT_INFO: c_int = 4;
    const PAM_DISALLOW_NULL_AUTHTOK: c_int = 0x0001;

    #[repr(C)]
    struct PamMessage {
        msg_style: c_int,
        msg: *const c_char,
    }

    #[repr(C)]
    struct PamResponse {
        resp: *mut c_char,
        resp_retcode: c_int,
    }

    #[repr(C)]
    struct PamConv {
        conv: extern "C" fn(
            num_msg: c_int,
            msg: *mut *const PamMessage,
            resp: *mut *mut PamResponse,
            appdata_ptr: *mut c_void,
        ) -> c_int,
        appdata_ptr: *mut c_void,
    }

    type PamHandle = c_void;
    type FnPamStart = unsafe extern "C" fn(
        service_name: *const c_char,
        user: *const c_char,
        pam_conversation: *const PamConv,
        pamh: *mut *mut PamHandle,
    ) -> c_int;
    type FnPamAuth = unsafe extern "C" fn(pamh: *mut PamHandle, flags: c_int) -> c_int;
    type FnPamSetItem =
        unsafe extern "C" fn(pamh: *mut PamHandle, item_type: c_int, item: *const c_void) -> c_int;
    type FnPamEnd = unsafe extern "C" fn(pamh: *mut PamHandle, pam_status: c_int) -> c_int;

    extern "C" fn conversation(
        num_msg: c_int,
        msg: *mut *const PamMessage,
        resp: *mut *mut PamResponse,
        appdata_ptr: *mut c_void,
    ) -> c_int {
        if num_msg <= 0 || num_msg > 32 || msg.is_null() || resp.is_null() || appdata_ptr.is_null()
        {
            return 19; // PAM_CONV_ERR
        }
        unsafe {
            let secret = appdata_ptr as *const c_char;
            let replies =
                calloc(num_msg as usize, std::mem::size_of::<PamResponse>()) as *mut PamResponse;
            if replies.is_null() {
                return 19;
            }
            for i in 0..(num_msg as usize) {
                let item = *msg.add(i);
                if item.is_null() {
                    return 19;
                }
                let style = (*item).msg_style;
                let slot = replies.add(i);
                (*slot).resp_retcode = 0;
                (*slot).resp = match style {
                    PAM_PROMPT_ECHO_OFF | PAM_PROMPT_ECHO_ON => {
                        let copy = strdup(secret);
                        if copy.is_null() {
                            return 19;
                        }
                        copy
                    }
                    PAM_ERROR_MSG | PAM_TEXT_INFO => ptr::null_mut(),
                    _ => return 19,
                };
            }
            *resp = replies;
        }
        PAM_SUCCESS
    }

    pub fn run() -> i32 {
        let mut buf = Vec::with_capacity(512);
        if io::stdin().take(1024).read_to_end(&mut buf).is_err() {
            return 3;
        }
        let Ok(input) = std::str::from_utf8(&buf) else {
            return 3;
        };
        let mut lines = input.splitn(3, '\n');
        let (Some(service), Some(user), Some(password)) =
            (lines.next(), lines.next(), lines.next())
        else {
            return 3;
        };
        let password = password.strip_suffix('\n').unwrap_or(password);
        if service.is_empty()
            || service.len() > 64
            || !service
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || user.is_empty()
            || user.len() > 64
            || user.chars().any(|c| c.is_control() || c.is_whitespace())
            || password.is_empty()
            || password.len() > 256
        {
            return 3;
        }
        let (Ok(c_service), Ok(c_user), Ok(c_pass)) = (
            CString::new(service),
            CString::new(user),
            CString::new(password),
        ) else {
            return 3;
        };
        let c_rhost = std::env::var("XB_PAM_RHOST")
            .ok()
            .and_then(|v| sanitize_rhost(&v));

        unsafe {
            let lib = dlopen(c"libpam.so.0".as_ptr(), RTLD_NOW);
            if lib.is_null() {
                eprintln!("libpam.so.0 unavailable");
                return 4;
            }
            let s_start = dlsym(lib, c"pam_start".as_ptr());
            let s_set_item = dlsym(lib, c"pam_set_item".as_ptr());
            let s_auth = dlsym(lib, c"pam_authenticate".as_ptr());
            let s_acct = dlsym(lib, c"pam_acct_mgmt".as_ptr());
            let s_end = dlsym(lib, c"pam_end".as_ptr());
            if s_start.is_null()
                || s_set_item.is_null()
                || s_auth.is_null()
                || s_acct.is_null()
                || s_end.is_null()
            {
                return 4;
            }
            let pam_start: FnPamStart = std::mem::transmute(s_start);
            let pam_set_item: FnPamSetItem = std::mem::transmute(s_set_item);
            let pam_authenticate: FnPamAuth = std::mem::transmute(s_auth);
            let pam_acct_mgmt: FnPamAuth = std::mem::transmute(s_acct);
            let pam_end: FnPamEnd = std::mem::transmute(s_end);

            let conv = PamConv {
                conv: conversation,
                appdata_ptr: c_pass.as_ptr() as *mut c_void,
            };
            let mut pamh: *mut PamHandle = ptr::null_mut();
            let mut rc = pam_start(c_service.as_ptr(), c_user.as_ptr(), &conv, &mut pamh);
            if rc != PAM_SUCCESS || pamh.is_null() {
                return 1;
            }
            if let Some(ref rhost) = c_rhost {
                rc = pam_set_item(pamh, PAM_RHOST, rhost.as_ptr().cast());
                if rc != PAM_SUCCESS {
                    let _ = pam_end(pamh, rc);
                    return 1;
                }
            }
            rc = pam_authenticate(pamh, PAM_DISALLOW_NULL_AUTHTOK);
            if rc == PAM_SUCCESS {
                rc = pam_acct_mgmt(pamh, 0);
            }
            let _ = pam_end(pamh, rc);
            if rc == PAM_SUCCESS { 0 } else { 1 }
        }
    }

    pub(crate) fn sanitize_rhost(val: &str) -> Option<CString> {
        if val.is_empty() {
            return None;
        }
        CString::new(val).ok()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn rhost_accepts_non_empty_c_strings_only() {
            assert_eq!(sanitize_rhost(""), None);
            assert_eq!(sanitize_rhost("10.0.0.1\0bad"), None);
            assert_eq!(
                sanitize_rhost("192.168.1.42").unwrap().to_str().unwrap(),
                "192.168.1.42"
            );
            assert_eq!(
                sanitize_rhost("2001:db8::9").unwrap().to_str().unwrap(),
                "2001:db8::9"
            );
        }
    }
}

#[cfg(target_os = "linux")]
fn main() {
    std::process::exit(linux::run());
}
