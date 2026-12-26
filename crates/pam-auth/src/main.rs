//! Isolated out-of-process Linux PAM authentication helper (`xb-pam-auth`).
//!
//! One-shot mode (no arguments):
//!   Reads `<service>\n<username>\n<password>` from stdin (with no command-line secrets),
//!   runs `pam_start` -> `pam_authenticate` -> `pam_acct_mgmt` -> `pam_end` via `libpam.so.0`,
//!   and exits with status 0 iff both authentication and account checks succeed.
//!
//! Daemon broker mode (`--daemon-socket <path> --allowed-uid <uid_or_username>...`):
//!   Listens on a restricted Unix domain socket (`0600`), verifies `SO_PEERCRED`,
//!   reads `<service>\n<user>\n<rhost>\n<password>\n` (up to 1024 bytes, 3s timeout),
//!   forks a fresh child per request for completely isolated `libpam` state,
//!   and replies `"OK\n"` or `"DENY\n"`.

#[cfg(not(target_os = "linux"))]
fn main() {
    std::process::exit(2);
}

#[cfg(target_os = "linux")]
mod linux {
    use libc::{RTLD_NOW, c_char, c_int, c_void, calloc, dlopen, dlsym, strdup};
    use std::{
        ffi::CString,
        fs,
        io::{self, Read, Write},
        os::{
            fd::AsRawFd,
            unix::{
                fs::{FileTypeExt, PermissionsExt},
                net::{UnixListener, UnixStream},
            },
        },
        path::{Path, PathBuf},
        ptr,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        thread,
        time::Duration,
    };

    const PAM_SUCCESS: c_int = 0;
    const PAM_RHOST: c_int = 4;
    const PAM_PROMPT_ECHO_OFF: c_int = 1;
    const PAM_PROMPT_ECHO_ON: c_int = 2;
    const PAM_ERROR_MSG: c_int = 3;
    const PAM_TEXT_INFO: c_int = 4;
    const PAM_DISALLOW_NULL_AUTHTOK: c_int = 0x0001;
    const MAX_REQUEST_BYTES: usize = 1024;
    const MAX_DAEMON_WORKERS: usize = 8;
    const IO_TIMEOUT: Duration = Duration::from_secs(3);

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

    #[derive(Clone, Copy)]
    struct PamApi {
        pam_start: FnPamStart,
        pam_set_item: FnPamSetItem,
        pam_authenticate: FnPamAuth,
        pam_acct_mgmt: FnPamAuth,
        pam_end: FnPamEnd,
    }

    unsafe impl Send for PamApi {}
    unsafe impl Sync for PamApi {}

    impl PamApi {
        fn load() -> Option<Self> {
            unsafe {
                let lib = dlopen(c"libpam.so.0".as_ptr(), RTLD_NOW);
                if lib.is_null() {
                    return None;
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
                    return None;
                }
                Some(Self {
                    pam_start: std::mem::transmute::<*mut c_void, FnPamStart>(s_start),
                    pam_set_item: std::mem::transmute::<*mut c_void, FnPamSetItem>(s_set_item),
                    pam_authenticate: std::mem::transmute::<*mut c_void, FnPamAuth>(s_auth),
                    pam_acct_mgmt: std::mem::transmute::<*mut c_void, FnPamAuth>(s_acct),
                    pam_end: std::mem::transmute::<*mut c_void, FnPamEnd>(s_end),
                })
            }
        }

        fn authenticate(
            self,
            service: &CString,
            user: &CString,
            rhost: Option<&CString>,
            password: &CString,
        ) -> i32 {
            let conv = PamConv {
                conv: conversation,
                appdata_ptr: password.as_ptr() as *mut c_void,
            };
            unsafe {
                let mut pamh: *mut PamHandle = ptr::null_mut();
                let mut rc = (self.pam_start)(service.as_ptr(), user.as_ptr(), &conv, &mut pamh);
                if rc != PAM_SUCCESS || pamh.is_null() {
                    return 1;
                }
                if let Some(r) = rhost {
                    rc = (self.pam_set_item)(pamh, PAM_RHOST, r.as_ptr().cast());
                    if rc != PAM_SUCCESS {
                        let _ = (self.pam_end)(pamh, rc);
                        return 1;
                    }
                }
                rc = (self.pam_authenticate)(pamh, PAM_DISALLOW_NULL_AUTHTOK);
                if rc == PAM_SUCCESS {
                    rc = (self.pam_acct_mgmt)(pamh, 0);
                }
                let _ = (self.pam_end)(pamh, rc);
                if rc == PAM_SUCCESS { 0 } else { 1 }
            }
        }
    }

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

    #[derive(Debug, PartialEq, Eq)]
    pub(crate) struct PamRequest {
        pub(crate) service: String,
        pub(crate) user: String,
        pub(crate) rhost: Option<String>,
        pub(crate) password: String,
    }

    fn validate_request(
        service: &str,
        user: &str,
        rhost: Option<&str>,
        password: &str,
    ) -> Option<PamRequest> {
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
            || password.as_bytes().contains(&0)
        {
            return None;
        }
        let clean_rhost = match rhost {
            None | Some("") => None,
            Some(r) => {
                if r.len() > 255
                    || r.chars().any(|c| c.is_control() || c.is_whitespace())
                    || r.as_bytes().contains(&0)
                {
                    return None;
                }
                Some(r.to_owned())
            }
        };
        Some(PamRequest {
            service: service.to_owned(),
            user: user.to_owned(),
            rhost: clean_rhost,
            password: password.to_owned(),
        })
    }

    pub(crate) fn parse_oneshot_request(buf: &[u8]) -> Option<PamRequest> {
        if buf.len() > MAX_REQUEST_BYTES {
            return None;
        }
        let input = std::str::from_utf8(buf).ok()?;
        let mut lines = input.splitn(3, '\n');
        let (Some(service), Some(user), Some(password)) =
            (lines.next(), lines.next(), lines.next())
        else {
            return None;
        };
        validate_request(service, user, None, password)
    }

    pub(crate) fn parse_daemon_request(buf: &[u8]) -> Option<PamRequest> {
        if buf.len() > MAX_REQUEST_BYTES {
            return None;
        }
        let input = std::str::from_utf8(buf).ok()?;
        let mut lines = input.splitn(4, '\n');
        let (Some(service), Some(user), Some(rhost), Some(password)) =
            (lines.next(), lines.next(), lines.next(), lines.next())
        else {
            return None;
        };
        validate_request(service, user, Some(rhost), password)
    }

    pub(crate) fn sanitize_rhost(val: &str) -> Option<CString> {
        if val.is_empty() {
            return None;
        }
        CString::new(val).ok()
    }

    fn zeroize_bytes(bytes: &mut [u8]) {
        for b in bytes {
            unsafe { ptr::write_volatile(b, 0) };
        }
        std::sync::atomic::compiler_fence(Ordering::SeqCst);
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Mode {
        OneShot,
        Daemon {
            socket: PathBuf,
            allowed_uids: Vec<String>,
        },
    }

    fn parse_cli(args: &[String]) -> Result<Mode, String> {
        if args.is_empty() {
            return Ok(Mode::OneShot);
        }
        let mut socket: Option<PathBuf> = None;
        let mut allowed_uids = Vec::new();
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--daemon-socket" => {
                    i += 1;
                    let val = args
                        .get(i)
                        .ok_or_else(|| "missing path after --daemon-socket".to_owned())?;
                    let path = PathBuf::from(val);
                    if !path.is_absolute() {
                        return Err("--daemon-socket must be an absolute path".to_owned());
                    }
                    socket = Some(path);
                }
                "--allowed-uid" => {
                    i += 1;
                    let val = args
                        .get(i)
                        .ok_or_else(|| "missing value after --allowed-uid".to_owned())?;
                    if val.is_empty() || val.contains('\0') {
                        return Err("invalid --allowed-uid value".to_owned());
                    }
                    allowed_uids.push(val.clone());
                }
                other => return Err(format!("unexpected argument: {other}")),
            }
            i += 1;
        }
        let Some(socket) = socket else {
            return Err("--allowed-uid requires --daemon-socket".to_owned());
        };
        Ok(Mode::Daemon {
            socket,
            allowed_uids,
        })
    }

    fn resolve_uid_and_gid(spec: &str) -> Result<(u32, Option<u32>), String> {
        if let Ok(uid) = spec.parse::<u32>() {
            let gid = unsafe {
                let pw = libc::getpwuid(uid);
                if pw.is_null() {
                    None
                } else {
                    Some((*pw).pw_gid)
                }
            };
            return Ok((uid, gid));
        }
        let c_name = CString::new(spec).map_err(|_| format!("invalid username: {spec}"))?;
        unsafe {
            let pw = libc::getpwnam(c_name.as_ptr());
            if pw.is_null() {
                return Err(format!("unknown user for --allowed-uid: {spec}"));
            }
            Ok(((*pw).pw_uid, Some((*pw).pw_gid)))
        }
    }

    fn peer_uid(stream: &UnixStream) -> Option<u32> {
        let mut cred = libc::ucred {
            pid: 0,
            uid: u32::MAX,
            gid: u32::MAX,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        if rc == 0 && len as usize == std::mem::size_of::<libc::ucred>() {
            Some(cred.uid)
        } else {
            None
        }
    }

    fn read_daemon_message(stream: &mut UnixStream) -> Option<Vec<u8>> {
        let mut buf = Vec::with_capacity(256);
        let mut chunk = [0u8; 256];
        let mut newlines = 0usize;
        while buf.len() < MAX_REQUEST_BYTES {
            let remaining = MAX_REQUEST_BYTES - buf.len();
            let to_read = chunk.len().min(remaining);
            let n = stream.read(&mut chunk[..to_read]).ok()?;
            if n == 0 {
                break;
            }
            for &b in &chunk[..n] {
                buf.push(b);
                if b == b'\n' {
                    newlines += 1;
                    if newlines >= 4 {
                        return Some(buf);
                    }
                }
            }
        }
        (!buf.is_empty()).then_some(buf)
    }

    fn authenticate_forked(
        api: PamApi,
        service: &CString,
        user: &CString,
        rhost: Option<&CString>,
        password: &CString,
    ) -> bool {
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return false;
        }
        if pid == 0 {
            let rc = api.authenticate(service, user, rhost, password);
            unsafe { libc::_exit(rc) };
        }
        let mut status: c_int = 0;
        loop {
            let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
            if waited == -1 {
                if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return false;
            }
            break;
        }
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
    }

    struct WorkerSlot(Arc<AtomicUsize>);
    impl Drop for WorkerSlot {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn try_acquire_worker(active: &Arc<AtomicUsize>) -> Option<WorkerSlot> {
        let mut cur = active.load(Ordering::Acquire);
        loop {
            if cur >= MAX_DAEMON_WORKERS {
                return None;
            }
            match active.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Some(WorkerSlot(active.clone())),
                Err(next) => cur = next,
            }
        }
    }

    fn bind_daemon_socket(
        path: &Path,
        chown_target: Option<(u32, Option<u32>)>,
    ) -> Result<UnixListener, String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && !parent.exists()
        {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create socket parent {}: {e}", parent.display()))?;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o755));
        }
        if let Ok(meta) = fs::symlink_metadata(path) {
            if !meta.file_type().is_socket() {
                return Err(format!(
                    "refusing to unlink non-socket path {}",
                    path.display()
                ));
            }
            fs::remove_file(path)
                .map_err(|e| format!("remove stale socket {}: {e}", path.display()))?;
        }
        let listener = UnixListener::bind(path)
            .map_err(|e| format!("bind daemon socket {}: {e}", path.display()))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod daemon socket {}: {e}", path.display()))?;
        if unsafe { libc::geteuid() } == 0
            && let Some((uid, gid_opt)) = chown_target
            && let Ok(c_path) = CString::new(path.to_string_lossy().as_bytes())
        {
            let gid = gid_opt.unwrap_or(libc::gid_t::MAX);
            let rc = unsafe { libc::chown(c_path.as_ptr(), uid, gid) };
            if rc != 0 {
                return Err(format!(
                    "chown daemon socket {} to uid {uid}: {}",
                    path.display(),
                    io::Error::last_os_error()
                ));
            }
        }
        Ok(listener)
    }

    fn handle_client(mut stream: UnixStream, allowed_uids: &[u32], api: PamApi) {
        let Some(uid) = peer_uid(&stream) else {
            return;
        };
        if uid != 0 && !allowed_uids.contains(&uid) {
            return;
        }
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
        let Some(mut raw) = read_daemon_message(&mut stream) else {
            let _ = stream.write_all(b"DENY\n");
            return;
        };
        let parsed = parse_daemon_request(&raw);
        zeroize_bytes(&mut raw);
        let ok = match parsed {
            Some(mut req) => {
                let res = (
                    CString::new(req.service.as_str()),
                    CString::new(req.user.as_str()),
                    CString::new(req.password.as_str()),
                );
                let rhost_c = req.rhost.as_deref().and_then(sanitize_rhost);
                let auth_ok = match res {
                    (Ok(c_service), Ok(c_user), Ok(c_pass)) => {
                        let ok = authenticate_forked(
                            api,
                            &c_service,
                            &c_user,
                            rhost_c.as_ref(),
                            &c_pass,
                        );
                        let mut pass_bytes = c_pass.into_bytes();
                        zeroize_bytes(&mut pass_bytes);
                        ok
                    }
                    _ => false,
                };
                unsafe { zeroize_bytes(req.password.as_bytes_mut()) };
                auth_ok
            }
            None => false,
        };
        let reply = if ok {
            b"OK\n".as_slice()
        } else {
            b"DENY\n".as_slice()
        };
        let _ = stream.write_all(reply);
        let _ = stream.flush();
    }

    fn run_daemon(socket: &Path, allowed_specs: &[String]) -> i32 {
        let mut resolved = Vec::with_capacity(allowed_specs.len());
        let mut first_target = None;
        for spec in allowed_specs {
            match resolve_uid_and_gid(spec) {
                Ok((uid, gid)) => {
                    if first_target.is_none() {
                        first_target = Some((uid, gid));
                    }
                    resolved.push(uid);
                }
                Err(e) => {
                    eprintln!("xb-pam-auth: {e}");
                    return 2;
                }
            }
        }
        let Some(api) = PamApi::load() else {
            eprintln!("libpam.so.0 unavailable");
            return 4;
        };
        let listener = match bind_daemon_socket(socket, first_target) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("xb-pam-auth: {e}");
                return 5;
            }
        };
        let allowed_uids = Arc::new(resolved);
        let active = Arc::new(AtomicUsize::new(0));
        for incoming in listener.incoming() {
            let Ok(mut stream) = incoming else {
                continue;
            };
            let Some(slot) = try_acquire_worker(&active) else {
                let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                let _ = stream.write_all(b"DENY\n");
                continue;
            };
            let uids = allowed_uids.clone();
            thread::spawn(move || {
                let _slot = slot;
                handle_client(stream, &uids, api);
            });
        }
        0
    }

    fn run_oneshot() -> i32 {
        let mut buf = Vec::with_capacity(512);
        if io::stdin()
            .take(MAX_REQUEST_BYTES as u64)
            .read_to_end(&mut buf)
            .is_err()
        {
            return 3;
        }
        let Some(mut req) = parse_oneshot_request(&buf) else {
            zeroize_bytes(&mut buf);
            return 3;
        };
        zeroize_bytes(&mut buf);
        let (Ok(c_service), Ok(c_user), Ok(c_pass)) = (
            CString::new(req.service.as_str()),
            CString::new(req.user.as_str()),
            CString::new(req.password.as_str()),
        ) else {
            unsafe { zeroize_bytes(req.password.as_bytes_mut()) };
            return 3;
        };
        unsafe { zeroize_bytes(req.password.as_bytes_mut()) };
        let c_rhost = std::env::var("XB_PAM_RHOST")
            .ok()
            .and_then(|v| sanitize_rhost(&v));
        let Some(api) = PamApi::load() else {
            eprintln!("libpam.so.0 unavailable");
            return 4;
        };
        let rc = api.authenticate(&c_service, &c_user, c_rhost.as_ref(), &c_pass);
        let mut pass_bytes = c_pass.into_bytes();
        zeroize_bytes(&mut pass_bytes);
        rc
    }

    pub fn run() -> i32 {
        let args: Vec<String> = std::env::args().skip(1).collect();
        match parse_cli(&args) {
            Ok(Mode::OneShot) => run_oneshot(),
            Ok(Mode::Daemon {
                socket,
                allowed_uids,
            }) => run_daemon(&socket, &allowed_uids),
            Err(e) => {
                eprintln!("xb-pam-auth: {e}");
                2
            }
        }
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

        #[test]
        fn oneshot_and_daemon_request_parsing_validate_strictly() {
            assert_eq!(
                parse_oneshot_request(b"xbridge\nalice\ns3cret\n"),
                Some(PamRequest {
                    service: "xbridge".into(),
                    user: "alice".into(),
                    rhost: None,
                    password: "s3cret".into(),
                })
            );
            assert_eq!(
                parse_daemon_request(b"xbridge\nalice\n10.0.0.9\ns3cret\n"),
                Some(PamRequest {
                    service: "xbridge".into(),
                    user: "alice".into(),
                    rhost: Some("10.0.0.9".into()),
                    password: "s3cret".into(),
                })
            );
            assert_eq!(
                parse_daemon_request(b"pam_svc-1\nbob\n\npass with spaces\n"),
                Some(PamRequest {
                    service: "pam_svc-1".into(),
                    user: "bob".into(),
                    rhost: None,
                    password: "pass with spaces".into(),
                })
            );
            // Reject missing fields, bad service/user/rhost, empty/nul/oversized password
            assert_eq!(parse_daemon_request(b"xbridge\nalice\ns3cret\n"), None);
            assert_eq!(parse_daemon_request(b"bad/svc\nalice\n1.2.3.4\npw\n"), None);
            assert_eq!(
                parse_daemon_request(b"xbridge\nali ce\n1.2.3.4\npw\n"),
                None
            );
            assert_eq!(
                parse_daemon_request(b"xbridge\nalice\n1.2.3.4 bad\npw\n"),
                None
            );
            assert_eq!(parse_daemon_request(b"xbridge\nalice\n1.2.3.4\n\n"), None);
            assert_eq!(
                parse_daemon_request(b"xbridge\nalice\n1.2.3.4\npw\0bad\n"),
                None
            );
            let long_pw = format!("xbridge\nalice\n1.2.3.4\n{}\n", "a".repeat(257));
            assert_eq!(parse_daemon_request(long_pw.as_bytes()), None);
            let huge = vec![b'a'; MAX_REQUEST_BYTES + 1];
            assert_eq!(parse_daemon_request(&huge), None);
        }

        #[test]
        fn cli_parses_oneshot_and_daemon_modes() {
            assert_eq!(parse_cli(&[]), Ok(Mode::OneShot));
            assert_eq!(
                parse_cli(&[
                    "--daemon-socket".into(),
                    "/run/xbridge/pam.sock".into(),
                    "--allowed-uid".into(),
                    "1000".into(),
                    "--allowed-uid".into(),
                    "xbridge".into(),
                ]),
                Ok(Mode::Daemon {
                    socket: PathBuf::from("/run/xbridge/pam.sock"),
                    allowed_uids: vec!["1000".into(), "xbridge".into()],
                })
            );
            assert!(parse_cli(&["--daemon-socket".into(), "relative.sock".into()]).is_err());
            assert!(parse_cli(&["--allowed-uid".into(), "1000".into()]).is_err());
            assert!(parse_cli(&["--unknown".into()]).is_err());
        }
    }
}

#[cfg(target_os = "linux")]
fn main() {
    std::process::exit(linux::run());
}
