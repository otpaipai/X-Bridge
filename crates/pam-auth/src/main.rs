//! Isolated out-of-process Linux PAM authentication helper (`xb-pam-auth`).
//!
//! Local diagnostic mode (`--check-account <user> [client-ip]`):
//!   Test the packaged gateway and desktop PAM account stacks without credentials.
//!   This mode cannot be requested over the broker socket or create a session.
//!
//! After mTLS only (broker or --account-stdio): @ACCOUNT/1\n<service>\n<user>\n<ip>\n
//!   Runs only pam_acct_mgmt. ACCOUNT\tOK is deliberately distinct from a password
//!   verdict. The marker is not a valid legacy service name.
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
//!
//! Interactive multi-round (2FA / OTP / Duo) conversation, available both on the
//! daemon socket (when the first request line is `INTERACTIVE`) and on
//! stdin/stdout with `--interactive-stdio` (unprivileged / test fallback):
//!   request:   `INTERACTIVE\n<service>\n<user>\n<rhost>\n<hex(initial_password)>\n`
//!   helper:    `CHALLENGE\t<0|1 echo>\t<hex(prompt)>\t<hex(info)>\n`   (at most 6 rounds)
//!   client:    `RESPOND\t<hex(answer)>\n` or `CANCEL\n`                (60 s per round)
//!   helper:    `OK\n`, `DENY\n`, `DENY\tACCOUNT\n` or `DENY\tSERVICE\n`
//! The two extra denials are local audit information only. Legacy callers
//! reject unknown replies. Never include PAM text or credentials in a verdict.
//! The initial password (may be empty) answers only the first `PAM_PROMPT_ECHO_OFF`;
//! every later prompt (and any `PAM_PROMPT_ECHO_ON`) becomes a `CHALLENGE`, carrying
//! the `PAM_TEXT_INFO` / `PAM_ERROR_MSG` text accumulated since the previous round.

#[cfg(not(target_os = "linux"))]
fn main() {
    std::process::exit(2);
}

#[cfg(target_os = "linux")]
mod linux {
    use libc::{RTLD_NOW, c_char, c_int, c_void, calloc, dlopen, dlsym, strdup};
    use std::{
        ffi::{CStr, CString},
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
        time::{Duration, Instant},
    };

    const PAM_SUCCESS: c_int = 0;
    const PAM_OPEN_ERR: c_int = 1;
    const PAM_BUF_ERR: c_int = 5;
    const PAM_CRED_INSUFFICIENT: c_int = 8;
    const PAM_AUTHINFO_UNAVAIL: c_int = 9;
    const PAM_ABORT: c_int = 26;
    const PAM_MODULE_UNKNOWN: c_int = 28;
    const PAM_RHOST: c_int = 4;
    const PAM_PROMPT_ECHO_OFF: c_int = 1;
    const PAM_PROMPT_ECHO_ON: c_int = 2;
    const PAM_ERROR_MSG: c_int = 3;
    const PAM_TEXT_INFO: c_int = 4;
    const PAM_DISALLOW_NULL_AUTHTOK: c_int = 0x0001;
    const MAX_REQUEST_BYTES: usize = 1024;
    const MAX_DAEMON_WORKERS: usize = 8;
    const IO_TIMEOUT: Duration = Duration::from_secs(3);
    const PAM_CONV_ERR: c_int = 19;
    const MAX_PROMPT_ROUNDS: usize = 6;
    const MAX_LINE_BYTES: usize = 1024;
    const MAX_INFO_BYTES: usize = 2048;
    const MAX_PROMPT_BYTES: usize = 1024;
    const MAX_INITIAL_PASSWORD: usize = 256;
    const CHALLENGE_TIMEOUT: Duration = Duration::from_secs(60);
    const STDIO_HEADER_TIMEOUT: Duration = Duration::from_secs(10);
    const INTERACTIVE_DEADLINE: Duration =
        Duration::from_secs(60 * (MAX_PROMPT_ROUNDS as u64) + 60);
    const INTERACTIVE_MAGIC: &[u8] = b"INTERACTIVE\n";
    const ACCOUNT_MAGIC: &[u8] = b"@ACCOUNT/1\n";

    // Only the isolated child's exit status crosses back to the broker.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[repr(i32)]
    enum Verdict {
        Approved = 0,
        Denied = 1,
        AccountDenied = 2,
        ServiceError = 3,
    }

    impl Verdict {
        fn reply(self) -> &'static [u8] {
            match self {
                Self::Approved => b"OK\n",
                Self::Denied => b"DENY\n",
                Self::AccountDenied => b"DENY\tACCOUNT\n",
                Self::ServiceError => b"DENY\tSERVICE\n",
            }
        }

        fn from_status(status: c_int) -> Self {
            if !libc::WIFEXITED(status) {
                return Self::ServiceError;
            }
            match libc::WEXITSTATUS(status) {
                0 => Self::Approved,
                1 => Self::Denied,
                2 => Self::AccountDenied,
                _ => Self::ServiceError,
            }
        }
    }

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

    type ConvFn = extern "C" fn(
        num_msg: c_int,
        msg: *mut *const PamMessage,
        resp: *mut *mut PamResponse,
        appdata_ptr: *mut c_void,
    ) -> c_int;

    #[repr(C)]
    struct PamConv {
        conv: ConvFn,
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
            i32::from(self.run(service, user, rhost, &conv) != Verdict::Approved)
        }

        /// Each caller owns exactly one PAM transaction, including error paths.
        fn with_handle<T>(
            self,
            service: &CStr,
            user: &CStr,
            rhost: Option<&CString>,
            conv: &PamConv,
            action: impl FnOnce(*mut PamHandle) -> (c_int, T),
        ) -> Result<T, c_int> {
            unsafe {
                let mut pamh: *mut PamHandle = ptr::null_mut();
                let rc = (self.pam_start)(service.as_ptr(), user.as_ptr(), conv, &mut pamh);
                if rc != PAM_SUCCESS || pamh.is_null() {
                    return Err(rc);
                }
                if let Some(r) = rhost {
                    let rc = (self.pam_set_item)(pamh, PAM_RHOST, r.as_ptr().cast());
                    if rc != PAM_SUCCESS {
                        let _ = (self.pam_end)(pamh, rc);
                        return Err(rc);
                    }
                }
                let (rc, result) = action(pamh);
                let _ = (self.pam_end)(pamh, rc);
                Ok(result)
            }
        }

        fn run(
            self,
            service: &CString,
            user: &CString,
            rhost: Option<&CString>,
            conv: &PamConv,
        ) -> Verdict {
            self.with_handle(service, user, rhost, conv, |pamh| unsafe {
                let mut rc = (self.pam_authenticate)(pamh, PAM_DISALLOW_NULL_AUTHTOK);
                let authenticated = rc == PAM_SUCCESS;
                if authenticated {
                    rc = (self.pam_acct_mgmt)(pamh, 0);
                }
                let result = match rc {
                    PAM_SUCCESS => Verdict::Approved,
                    PAM_OPEN_ERR..=PAM_BUF_ERR
                    | PAM_CRED_INSUFFICIENT
                    | PAM_AUTHINFO_UNAVAIL
                    | PAM_ABORT
                    | PAM_MODULE_UNKNOWN => Verdict::ServiceError,
                    _ if authenticated => Verdict::AccountDenied,
                    _ => Verdict::Denied,
                };
                (rc, result)
            })
            .unwrap_or(Verdict::ServiceError)
        }

        fn account_status(
            self,
            service: &CStr,
            user: &CStr,
            peer: Option<&CString>,
        ) -> Result<c_int, c_int> {
            // Accept PAM informational messages, refuse any password or OTP prompt.
            let conv = PamConv {
                conv: conversation,
                appdata_ptr: ptr::null_mut(),
            };
            self.with_handle(service, user, peer, &conv, |pamh| {
                // SAFETY: with_handle owns the live handle until the callback returns.
                let rc = unsafe { (self.pam_acct_mgmt)(pamh, 0) };
                (rc, rc)
            })
        }

        fn check_accounts(self, user: &CStr, rhost: Option<&CString>) -> bool {
            let mut ok = true;
            for (service, peer) in [(c"xbridge", rhost), (c"xbridge-session", None)] {
                let result = self.account_status(service, user, peer);
                let name = service.to_string_lossy();
                match result {
                    Ok(PAM_SUCCESS) => println!("{name} account OK"),
                    Ok(rc) => println!("{name} account denied (PAM {rc})"),
                    Err(rc) => println!("{name} PAM initialization failed ({rc})"),
                }
                ok &= result == Ok(PAM_SUCCESS);
            }
            ok
        }
    }

    fn parse_account_request(raw: &[u8]) -> Option<(CString, CString, CString)> {
        if raw.len() > MAX_REQUEST_BYTES {
            return None;
        }
        let fields = raw.strip_prefix(ACCOUNT_MAGIC)?.strip_suffix(b"\n")?;
        let mut fields = std::str::from_utf8(fields).ok()?.splitn(3, '\n');
        let (service, user, peer) = (fields.next()?, fields.next()?, fields.next()?);
        validate_identity(service, user, Some(peer))?;
        if user.starts_with('-') || user.contains([':', '/', '\\']) {
            return None;
        }
        let peer = peer.parse::<std::net::IpAddr>().ok()?;
        Some((
            CString::new(service).ok()?,
            CString::new(user).ok()?,
            CString::new(peer.to_string()).ok()?,
        ))
    }

    fn device_verdict(api: PamApi, service: &CStr, user: &CStr, peer: &CString) -> Verdict {
        match api.account_status(service, user, Some(peer)) {
            Ok(PAM_SUCCESS) => Verdict::Approved,
            Err(_)
            | Ok(
                PAM_OPEN_ERR..=PAM_BUF_ERR
                | PAM_CRED_INSUFFICIENT
                | PAM_AUTHINFO_UNAVAIL
                | PAM_ABORT
                | PAM_MODULE_UNKNOWN
                | PAM_CONV_ERR,
            ) => Verdict::ServiceError,
            Ok(_) => Verdict::AccountDenied,
        }
    }

    fn account_reply(verdict: Verdict) -> &'static [u8] {
        match verdict {
            Verdict::Approved => b"ACCOUNT\tOK\n",
            Verdict::AccountDenied => b"ACCOUNT\tDENY\n",
            _ => b"ACCOUNT\tERROR\n",
        }
    }

    extern "C" fn conversation(
        num_msg: c_int,
        msg: *mut *const PamMessage,
        resp: *mut *mut PamResponse,
        appdata_ptr: *mut c_void,
    ) -> c_int {
        if num_msg <= 0 || num_msg > 32 || msg.is_null() || resp.is_null() {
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
                    free_replies(replies, num_msg as usize);
                    return 19;
                }
                let style = (*item).msg_style;
                let slot = replies.add(i);
                (*slot).resp_retcode = 0;
                (*slot).resp = match style {
                    PAM_PROMPT_ECHO_OFF | PAM_PROMPT_ECHO_ON if !secret.is_null() => {
                        let copy = strdup(secret);
                        if copy.is_null() {
                            free_replies(replies, num_msg as usize);
                            return 19;
                        }
                        copy
                    }
                    PAM_ERROR_MSG | PAM_TEXT_INFO => ptr::null_mut(),
                    _ => {
                        free_replies(replies, num_msg as usize);
                        return 19;
                    }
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

    type Identity = (String, String, Option<String>);

    fn validate_identity(service: &str, user: &str, rhost: Option<&str>) -> Option<Identity> {
        if service.is_empty()
            || service.len() > 64
            || !service
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || user.is_empty()
            || user.len() > 64
            || user.chars().any(|c| c.is_control() || c.is_whitespace())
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
        Some((service.to_owned(), user.to_owned(), clean_rhost))
    }

    fn validate_request(
        service: &str,
        user: &str,
        rhost: Option<&str>,
        password: &str,
    ) -> Option<PamRequest> {
        let password = password.strip_suffix('\n').unwrap_or(password);
        if password.is_empty() || password.len() > 256 || password.as_bytes().contains(&0) {
            return None;
        }
        let (service, user, rhost) = validate_identity(service, user, rhost)?;
        Some(PamRequest {
            service,
            user,
            rhost,
            password: password.to_owned(),
        })
    }

    /// Parsed `INTERACTIVE` header. The initial password may be empty, in which
    /// case the first password prompt is relayed as a `CHALLENGE` too.
    #[derive(PartialEq, Eq)]
    pub(crate) struct InteractiveRequest {
        pub(crate) service: String,
        pub(crate) user: String,
        pub(crate) rhost: Option<String>,
        pub(crate) initial_password: Vec<u8>,
    }

    impl std::fmt::Debug for InteractiveRequest {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("InteractiveRequest")
                .field("service", &self.service)
                .field("user", &self.user)
                .field("rhost", &self.rhost)
                .field("has_initial_password", &!self.initial_password.is_empty())
                .finish()
        }
    }

    impl Drop for InteractiveRequest {
        fn drop(&mut self) {
            zeroize_bytes(&mut self.initial_password);
        }
    }

    pub(crate) fn parse_interactive_request(buf: &[u8]) -> Option<InteractiveRequest> {
        if buf.len() > MAX_REQUEST_BYTES {
            return None;
        }
        let rest = buf.strip_prefix(INTERACTIVE_MAGIC)?;
        let input = std::str::from_utf8(rest).ok()?;
        let mut lines = input.splitn(4, '\n');
        let (Some(service), Some(user), Some(rhost), Some(hex_pw)) =
            (lines.next(), lines.next(), lines.next(), lines.next())
        else {
            return None;
        };
        // Unlike the legacy format the interactive header must be complete.
        let hex_pw = hex_pw.strip_suffix('\n')?;
        let (service, user, rhost) = validate_identity(service, user, Some(rhost))?;
        let initial_password = hex_decode(hex_pw.as_bytes())?;
        if initial_password.len() > MAX_INITIAL_PASSWORD || initial_password.contains(&0) {
            let mut pw = initial_password;
            zeroize_bytes(&mut pw);
            return None;
        }
        Some(InteractiveRequest {
            service,
            user,
            rhost,
            initial_password,
        })
    }

    pub(crate) fn hex_encode(bytes: &[u8]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(bytes.len() * 2);
        for &b in bytes {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 15) as usize] as char);
        }
        out
    }

    pub(crate) fn hex_decode(s: &[u8]) -> Option<Vec<u8>> {
        if !s.len().is_multiple_of(2) {
            return None;
        }
        let nibble = |c: u8| -> Option<u8> {
            match c {
                b'0'..=b'9' => Some(c - b'0'),
                b'a'..=b'f' => Some(c - b'a' + 10),
                b'A'..=b'F' => Some(c - b'A' + 10),
                _ => None,
            }
        };
        let mut out = Vec::with_capacity(s.len() / 2);
        for &[hi, lo] in s.as_chunks::<2>().0 {
            match (nibble(hi), nibble(lo)) {
                (Some(h), Some(l)) => out.push((h << 4) | l),
                _ => {
                    zeroize_bytes(&mut out);
                    return None;
                }
            }
        }
        Some(out)
    }

    /// `RESPOND\t<hex>` -> answer bytes; `CANCEL` or anything malformed -> `None`.
    pub(crate) fn parse_respond(line: &[u8]) -> Option<Vec<u8>> {
        let hex = line.strip_prefix(b"RESPOND\t")?;
        let answer = hex_decode(hex)?;
        if answer.contains(&0) {
            let mut a = answer;
            zeroize_bytes(&mut a);
            return None;
        }
        Some(answer)
    }

    fn write_all_fd(fd: c_int, mut bytes: &[u8]) -> bool {
        while !bytes.is_empty() {
            let n = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
            if n < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return false;
            }
            if n == 0 {
                return false;
            }
            bytes = &bytes[n as usize..];
        }
        true
    }

    /// `poll` + `read` on any fd (socket or pipe) with a hard timeout.
    fn read_fd_timeout(fd: c_int, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ms = left.as_millis().clamp(1, i32::MAX as u128) as c_int;
            let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
            if rc < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if rc == 0 {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) {
                    continue;
                }
                return Err(e);
            }
            return Ok(n as usize);
        }
    }

    struct FdReader {
        fd: c_int,
        timeout: Duration,
    }

    impl Read for FdReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            read_fd_timeout(self.fd, buf, self.timeout)
        }
    }

    /// Per-attempt state of the interactive PAM conversation (`appdata_ptr`).
    struct ConvState {
        initial_password: Option<CString>,
        rounds: usize,
        info_acc: String,
        read_fd: c_int,
        write_fd: c_int,
        timeout: Duration,
        pending: Vec<u8>,
    }

    impl Drop for ConvState {
        fn drop(&mut self) {
            if let Some(pw) = self.initial_password.take() {
                zeroize_bytes(&mut pw.into_bytes());
            }
            zeroize_bytes(&mut self.pending);
        }
    }

    impl ConvState {
        fn push_info(&mut self, text: &str) {
            if text.is_empty() {
                return;
            }
            if !self.info_acc.is_empty() {
                self.info_acc.push('\n');
            }
            self.info_acc.push_str(text);
            if self.info_acc.len() > MAX_INFO_BYTES {
                let mut start = self.info_acc.len() - MAX_INFO_BYTES;
                while !self.info_acc.is_char_boundary(start) {
                    start += 1;
                }
                self.info_acc.drain(..start);
            }
        }

        /// Next `\n`-terminated line (without the newline), bounded by
        /// [`MAX_LINE_BYTES`] and the per-round timeout. `None` on EOF / timeout.
        fn read_line(&mut self) -> Option<Vec<u8>> {
            let deadline = Instant::now() + self.timeout;
            loop {
                if let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
                    if pos > MAX_LINE_BYTES {
                        return None;
                    }
                    let mut line: Vec<u8> = self.pending.drain(..=pos).collect();
                    line.pop();
                    return Some(line);
                }
                if self.pending.len() >= MAX_LINE_BYTES {
                    return None;
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return None;
                }
                let mut chunk = [0u8; 256];
                let want = chunk.len().min(MAX_LINE_BYTES + 1 - self.pending.len());
                let n = read_fd_timeout(self.read_fd, &mut chunk[..want], left).ok()?;
                if n == 0 {
                    return None;
                }
                self.pending.extend_from_slice(&chunk[..n]);
                zeroize_bytes(&mut chunk);
            }
        }

        /// One `CHALLENGE` round; returns a `strdup`'d answer owned by PAM.
        fn challenge(&mut self, echo: bool, prompt: &[u8]) -> Option<*mut c_char> {
            self.rounds += 1;
            if self.rounds > MAX_PROMPT_ROUNDS {
                return None;
            }
            let prompt = &prompt[..prompt.len().min(MAX_PROMPT_BYTES)];
            let line = format!(
                "CHALLENGE\t{}\t{}\t{}\n",
                u8::from(echo),
                hex_encode(prompt),
                hex_encode(self.info_acc.as_bytes())
            );
            self.info_acc.clear();
            if !write_all_fd(self.write_fd, line.as_bytes()) {
                return None;
            }
            let mut raw = self.read_line()?;
            let parsed = parse_respond(&raw);
            zeroize_bytes(&mut raw);
            let mut answer = parsed?;
            answer.push(0);
            let copy = unsafe { strdup(answer.as_ptr().cast()) };
            zeroize_bytes(&mut answer);
            (!copy.is_null()).then_some(copy)
        }
    }

    unsafe fn free_replies(replies: *mut PamResponse, n: usize) {
        unsafe {
            for i in 0..n {
                let slot = replies.add(i);
                let r = (*slot).resp;
                if !r.is_null() {
                    let len = libc::strlen(r);
                    zeroize_bytes(std::slice::from_raw_parts_mut(r.cast::<u8>(), len));
                    libc::free(r.cast());
                    (*slot).resp = ptr::null_mut();
                }
            }
            libc::free(replies.cast());
        }
    }

    extern "C" fn interactive_conversation(
        num_msg: c_int,
        msg: *mut *const PamMessage,
        resp: *mut *mut PamResponse,
        appdata_ptr: *mut c_void,
    ) -> c_int {
        if num_msg <= 0 || num_msg > 32 || msg.is_null() || resp.is_null() || appdata_ptr.is_null()
        {
            return PAM_CONV_ERR;
        }
        let n = num_msg as usize;
        unsafe {
            let state = &mut *(appdata_ptr as *mut ConvState);
            let replies = calloc(n, std::mem::size_of::<PamResponse>()) as *mut PamResponse;
            if replies.is_null() {
                return PAM_CONV_ERR;
            }
            for i in 0..n {
                let item = *msg.add(i);
                if item.is_null() {
                    free_replies(replies, n);
                    return PAM_CONV_ERR;
                }
                let text: &[u8] = if (*item).msg.is_null() {
                    b""
                } else {
                    CStr::from_ptr((*item).msg).to_bytes()
                };
                let answer = match (*item).msg_style {
                    PAM_ERROR_MSG | PAM_TEXT_INFO => {
                        state.push_info(&String::from_utf8_lossy(text));
                        Some(ptr::null_mut())
                    }
                    PAM_PROMPT_ECHO_OFF => match state.initial_password.take() {
                        Some(pw) if !pw.as_bytes().is_empty() => {
                            let copy = strdup(pw.as_ptr());
                            zeroize_bytes(&mut pw.into_bytes());
                            (!copy.is_null()).then_some(copy)
                        }
                        _ => state.challenge(false, text),
                    },
                    PAM_PROMPT_ECHO_ON => state.challenge(true, text),
                    _ => None,
                };
                let Some(answer) = answer else {
                    free_replies(replies, n);
                    return PAM_CONV_ERR;
                };
                let slot = replies.add(i);
                (*slot).resp_retcode = 0;
                (*slot).resp = answer;
            }
            *resp = replies;
        }
        PAM_SUCCESS
    }

    /// Runs one interactive PAM transaction in the current process.
    fn run_interactive(
        api: PamApi,
        req: &InteractiveRequest,
        read_fd: c_int,
        write_fd: c_int,
        pending: Vec<u8>,
        timeout: Duration,
    ) -> Verdict {
        let (Ok(c_service), Ok(c_user)) = (
            CString::new(req.service.as_str()),
            CString::new(req.user.as_str()),
        ) else {
            return Verdict::Denied;
        };
        let c_rhost = req.rhost.as_deref().and_then(sanitize_rhost);
        let initial_password = if req.initial_password.is_empty() {
            None
        } else {
            match CString::new(req.initial_password.clone()) {
                Ok(c) => Some(c),
                Err(e) => {
                    zeroize_bytes(&mut e.into_vec());
                    return Verdict::Denied;
                }
            }
        };
        let mut state = ConvState {
            initial_password,
            rounds: 0,
            info_acc: String::new(),
            read_fd,
            write_fd,
            timeout,
            pending,
        };
        let conv = PamConv {
            conv: interactive_conversation,
            appdata_ptr: (&mut state as *mut ConvState).cast(),
        };
        api.run(&c_service, &c_user, c_rhost.as_ref(), &conv)
    }

    /// Runs the interactive transaction (in a forked child when `isolate`),
    /// then writes the final verdict to `write_fd`.
    fn serve_interactive(
        api: PamApi,
        req: &InteractiveRequest,
        read_fd: c_int,
        write_fd: c_int,
        pending: Vec<u8>,
        timeout: Duration,
        isolate: bool,
    ) -> bool {
        let verdict = if isolate {
            let pid = unsafe { libc::fork() };
            if pid < 0 {
                Verdict::ServiceError
            } else if pid == 0 {
                let result = run_interactive(api, req, read_fd, write_fd, pending, timeout);
                unsafe { libc::_exit(result as c_int) };
            } else {
                let mut pending = pending;
                zeroize_bytes(&mut pending);
                wait_child(pid, Some(INTERACTIVE_DEADLINE))
            }
        } else {
            run_interactive(api, req, read_fd, write_fd, pending, timeout)
        };
        let _ = write_all_fd(write_fd, verdict.reply());
        verdict == Verdict::Approved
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
        InteractiveStdio,
        AccountStdio,
        CheckAccount {
            user: CString,
            peer: Option<CString>,
        },
        Daemon {
            socket: PathBuf,
            allowed_uids: Vec<String>,
        },
    }

    fn parse_cli(args: &[String]) -> Result<Mode, String> {
        if args.is_empty() {
            return Ok(Mode::OneShot);
        }
        if args == ["--account-stdio"] {
            return Ok(Mode::AccountStdio);
        }
        if args[0] == "--check-account" {
            if !(2..=3).contains(&args.len()) {
                return Err("expected --check-account USER [CLIENT_IP]".into());
            }
            let user = &args[1];
            if user.starts_with('-')
                || user.contains([':', '/', '\\'])
                || validate_identity("xbridge", user, None).is_none()
            {
                return Err("invalid account name".into());
            }
            let peer = args
                .get(2)
                .map(|s| s.parse::<std::net::IpAddr>())
                .transpose()
                .map_err(|_| "invalid client IP address")?
                .map(|ip| CString::new(ip.to_string()).expect("numeric IP address"));
            return Ok(Mode::CheckAccount {
                user: CString::new(user.as_str()).map_err(|_| "invalid account name")?,
                peer,
            });
        }
        let mut socket: Option<PathBuf> = None;
        let mut allowed_uids = Vec::new();
        let mut interactive_stdio = false;
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--interactive-stdio" => interactive_stdio = true,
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
        if interactive_stdio {
            if socket.is_some() || !allowed_uids.is_empty() {
                return Err("--interactive-stdio cannot be combined with daemon options".to_owned());
            }
            return Ok(Mode::InteractiveStdio);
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

    /// Reads one request header: 4 lines (legacy or account) or 5 lines when the first
    /// line is `INTERACTIVE`. Returns `(header, bytes read past the header)`.
    fn read_request<R: Read>(stream: &mut R) -> Option<(Vec<u8>, Vec<u8>)> {
        let mut buf = Vec::with_capacity(256);
        let mut chunk = [0u8; 256];
        let mut newlines = 0usize;
        let mut needed = 4usize;
        while buf.len() < MAX_REQUEST_BYTES {
            let remaining = MAX_REQUEST_BYTES - buf.len();
            let to_read = chunk.len().min(remaining);
            let n = match stream.read(&mut chunk[..to_read]) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    zeroize_bytes(&mut buf);
                    zeroize_bytes(&mut chunk);
                    return None;
                }
            };
            if n == 0 {
                break;
            }
            for (idx, &b) in chunk[..n].iter().enumerate() {
                buf.push(b);
                if b == b'\n' {
                    newlines += 1;
                    if newlines == 1 && buf == INTERACTIVE_MAGIC {
                        needed = 5;
                    }
                    if newlines >= needed {
                        let leftover = chunk[idx + 1..n].to_vec();
                        zeroize_bytes(&mut chunk);
                        return Some((buf, leftover));
                    }
                }
            }
        }
        zeroize_bytes(&mut chunk);
        (!buf.is_empty()).then(|| (buf, Vec::new()))
    }

    fn wait_child(pid: libc::pid_t, deadline: Option<Duration>) -> Verdict {
        let start = Instant::now();
        let mut status: c_int = 0;
        loop {
            let flags = if deadline.is_some() { libc::WNOHANG } else { 0 };
            let waited = unsafe { libc::waitpid(pid, &mut status, flags) };
            if waited == -1 {
                if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Verdict::ServiceError;
            }
            if waited == 0 {
                if deadline.is_some_and(|d| start.elapsed() >= d) {
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                        libc::waitpid(pid, &mut status, 0);
                    }
                    return Verdict::ServiceError;
                }
                thread::sleep(Duration::from_millis(50));
                continue;
            }
            break;
        }
        Verdict::from_status(status)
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
        wait_child(pid, None) == Verdict::Approved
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
        let Some((mut raw, mut leftover)) = read_request(&mut stream) else {
            let _ = stream.write_all(b"DENY\n");
            return;
        };
        if raw.starts_with(ACCOUNT_MAGIC) {
            let parsed = parse_account_request(&raw).filter(|_| leftover.is_empty());
            zeroize_bytes(&mut raw);
            zeroize_bytes(&mut leftover);
            let verdict = if let Some((service, user, peer)) = parsed {
                let pid = unsafe { libc::fork() };
                if pid < 0 {
                    Verdict::ServiceError
                } else if pid == 0 {
                    let result = device_verdict(api, &service, &user, &peer);
                    unsafe { libc::_exit(result as c_int) };
                } else {
                    wait_child(pid, Some(Duration::from_secs(10)))
                }
            } else {
                Verdict::ServiceError
            };
            let _ = stream.write_all(account_reply(verdict));
            return;
        }
        if raw.starts_with(INTERACTIVE_MAGIC) {
            let parsed = parse_interactive_request(&raw);
            zeroize_bytes(&mut raw);
            let Some(req) = parsed else {
                zeroize_bytes(&mut leftover);
                let _ = stream.write_all(b"DENY\n");
                return;
            };
            let _ = stream.set_read_timeout(Some(CHALLENGE_TIMEOUT));
            let fd = stream.as_raw_fd();
            serve_interactive(api, &req, fd, fd, leftover, CHALLENGE_TIMEOUT, true);
            return;
        }
        zeroize_bytes(&mut leftover);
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

    fn run_interactive_stdio() -> i32 {
        const STDIN: c_int = 0;
        const STDOUT: c_int = 1;
        let mut reader = FdReader {
            fd: STDIN,
            timeout: STDIO_HEADER_TIMEOUT,
        };
        let Some((mut raw, mut leftover)) = read_request(&mut reader) else {
            let _ = write_all_fd(STDOUT, b"DENY\n");
            return 3;
        };
        let parsed = parse_interactive_request(&raw);
        zeroize_bytes(&mut raw);
        let Some(req) = parsed else {
            zeroize_bytes(&mut leftover);
            let _ = write_all_fd(STDOUT, b"DENY\n");
            return 3;
        };
        let Some(api) = PamApi::load() else {
            eprintln!("libpam.so.0 unavailable");
            zeroize_bytes(&mut leftover);
            let _ = write_all_fd(STDOUT, Verdict::ServiceError.reply());
            return 4;
        };
        if serve_interactive(api, &req, STDIN, STDOUT, leftover, CHALLENGE_TIMEOUT, true) {
            0
        } else {
            1
        }
    }

    pub fn run() -> i32 {
        let args: Vec<String> = std::env::args().skip(1).collect();
        match parse_cli(&args) {
            Ok(Mode::OneShot) => run_oneshot(),
            Ok(Mode::AccountStdio) => {
                let mut raw = Vec::new();
                if io::stdin()
                    .take(MAX_REQUEST_BYTES as u64 + 1)
                    .read_to_end(&mut raw)
                    .is_err()
                {
                    return 3;
                }
                let Some((service, user, peer)) = parse_account_request(&raw) else {
                    return 3;
                };
                let Some(api) = PamApi::load() else { return 4 };
                let verdict = device_verdict(api, &service, &user, &peer);
                i32::from(!write_all_fd(libc::STDOUT_FILENO, account_reply(verdict)))
            }
            Ok(Mode::CheckAccount { user, peer }) => {
                let Some(api) = PamApi::load() else {
                    eprintln!("libpam.so.0 unavailable");
                    return 4;
                };
                i32::from(!api.check_accounts(&user, peer.as_ref()))
            }
            Ok(Mode::InteractiveStdio) => run_interactive_stdio(),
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
        fn hex_and_respond_lines_roundtrip_and_reject_garbage() {
            assert_eq!(hex_encode(b""), "");
            assert_eq!(hex_encode(b"\x00\xffOK"), "00ff4f4b");
            assert_eq!(hex_decode(b"00ff4F4b"), Some(b"\x00\xffOK".to_vec()));
            assert_eq!(hex_decode(b""), Some(vec![]));
            assert_eq!(hex_decode(b"0"), None);
            assert_eq!(hex_decode(b"zz"), None);
            assert_eq!(hex_decode(b"0 "), None);
            assert_eq!(parse_respond(b"RESPOND\t313233"), Some(b"123".to_vec()));
            assert_eq!(parse_respond(b"RESPOND\t"), Some(vec![]));
            assert_eq!(parse_respond(b"CANCEL"), None);
            assert_eq!(parse_respond(b"RESPOND\t31003"), None);
            assert_eq!(parse_respond(b"RESPOND\t3100"), None);
            assert_eq!(parse_respond(b"RESPOND 3132"), None);
            assert_eq!(parse_respond(b"respond\t3132"), None);
        }

        #[test]
        fn interactive_header_parsing_validates_strictly() {
            let req =
                parse_interactive_request(b"INTERACTIVE\nxbridge\nalice\n10.0.0.9\n733363726574\n")
                    .unwrap();
            assert_eq!(req.service, "xbridge");
            assert_eq!(req.user, "alice");
            assert_eq!(req.rhost.as_deref(), Some("10.0.0.9"));
            assert_eq!(req.initial_password, b"s3cret");
            assert!(!format!("{req:?}").contains("s3cret"));
            let empty = parse_interactive_request(b"INTERACTIVE\nxbridge\nbob\n\n\n").unwrap();
            assert!(empty.initial_password.is_empty());
            assert_eq!(empty.rhost, None);
            // The interactive header must be fully newline-terminated.
            assert!(parse_interactive_request(b"INTERACTIVE\nxbridge\nbob\n\n6869").is_none());
            for bad in [
                &b"INTERACTIVE\nxbridge\nalice\n10.0.0.9\n"[..],
                b"INTERACTIVE\nbad/svc\nalice\n\n70\n",
                b"INTERACTIVE\nxbridge\nal ice\n\n70\n",
                b"INTERACTIVE\nxbridge\nalice\n1.2.3.4 x\n70\n",
                b"INTERACTIVE\nxbridge\nalice\n\n7\n",
                b"INTERACTIVE\nxbridge\nalice\n\nzz\n",
                b"INTERACTIVE\nxbridge\nalice\n\n700070\n",
                b"INTERACTIVE\nxbridge\nalice\n\n70\nextra\n",
                b"interactive\nxbridge\nalice\n\n70\n",
                b"xbridge\nalice\n\n70\n",
            ] {
                assert!(parse_interactive_request(bad).is_none(), "{bad:?}");
            }
            let long = format!("INTERACTIVE\nxbridge\nalice\n\n{}\n", "61".repeat(257));
            assert!(parse_interactive_request(long.as_bytes()).is_none());
        }

        #[test]
        fn request_reader_distinguishes_legacy_and_interactive_headers() {
            let mut legacy = io::Cursor::new(b"xbridge\nalice\n1.2.3.4\npw\nTRAILING".to_vec());
            let (hdr, rest) = read_request(&mut legacy).unwrap();
            assert_eq!(hdr, b"xbridge\nalice\n1.2.3.4\npw\n");
            assert_eq!(rest, b"TRAILING");
            assert!(parse_daemon_request(&hdr).is_some());

            let mut inter =
                io::Cursor::new(b"INTERACTIVE\nxbridge\nalice\n\n7077\nRESPOND\t31\n".to_vec());
            let (hdr, rest) = read_request(&mut inter).unwrap();
            assert_eq!(hdr, b"INTERACTIVE\nxbridge\nalice\n\n7077\n");
            assert_eq!(rest, b"RESPOND\t31\n");

            let mut eof = io::Cursor::new(b"xbridge\nalice\n\npw".to_vec());
            let (hdr, rest) = read_request(&mut eof).unwrap();
            assert_eq!(hdr, b"xbridge\nalice\n\npw");
            assert!(rest.is_empty());
            assert!(read_request(&mut io::Cursor::new(Vec::new())).is_none());
        }

        // ---- Mock libpam function table -------------------------------------------------

        type Converse<'a> = &'a dyn Fn(&[(c_int, &str)]) -> Result<Vec<Option<String>>, c_int>;
        type Scenario = Box<dyn Fn(Converse<'_>) -> Result<(), c_int>>;

        thread_local! {
            static MOCK_CONV: std::cell::Cell<Option<(ConvFn, *mut c_void)>> =
                const { std::cell::Cell::new(None) };
            static MOCK_SCENARIO: std::cell::RefCell<Option<Scenario>> =
                const { std::cell::RefCell::new(None) };
            static MOCK_ENDED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
            static MOCK_ACCOUNT: std::cell::Cell<c_int> = const { std::cell::Cell::new(PAM_SUCCESS) };
            static ACCOUNT_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
            static MOCK_RHOST: std::cell::RefCell<Option<String>> =
                const { std::cell::RefCell::new(None) };
        }

        unsafe extern "C" fn mock_start(
            _service: *const c_char,
            _user: *const c_char,
            conv: *const PamConv,
            pamh: *mut *mut PamHandle,
        ) -> c_int {
            unsafe {
                MOCK_CONV.set(Some(((*conv).conv, (*conv).appdata_ptr)));
                *pamh = ptr::dangling_mut::<u8>().cast();
            }
            PAM_SUCCESS
        }

        unsafe extern "C" fn mock_set_item(
            _pamh: *mut PamHandle,
            item_type: c_int,
            item: *const c_void,
        ) -> c_int {
            if item_type == PAM_RHOST {
                let v = unsafe { CStr::from_ptr(item.cast()) };
                MOCK_RHOST.set(Some(v.to_string_lossy().into_owned()));
            }
            PAM_SUCCESS
        }

        unsafe extern "C" fn mock_authenticate(_pamh: *mut PamHandle, _flags: c_int) -> c_int {
            let (conv, appdata) = MOCK_CONV.get().expect("pam_start not called");
            let converse = |msgs: &[(c_int, &str)]| -> Result<Vec<Option<String>>, c_int> {
                let texts: Vec<CString> = msgs
                    .iter()
                    .map(|(_, t)| CString::new(*t).unwrap())
                    .collect();
                let items: Vec<PamMessage> = msgs
                    .iter()
                    .zip(&texts)
                    .map(|((style, _), t)| PamMessage {
                        msg_style: *style,
                        msg: t.as_ptr(),
                    })
                    .collect();
                let ptrs: Vec<*const PamMessage> =
                    items.iter().map(|m| m as *const PamMessage).collect();
                let mut out: *mut PamResponse = ptr::null_mut();
                let rc = conv(
                    msgs.len() as c_int,
                    ptrs.as_ptr() as *mut *const PamMessage,
                    &mut out,
                    appdata,
                );
                if rc != PAM_SUCCESS {
                    return Err(rc);
                }
                let mut answers = Vec::with_capacity(msgs.len());
                unsafe {
                    for i in 0..msgs.len() {
                        let slot = out.add(i);
                        if (*slot).resp.is_null() {
                            answers.push(None);
                        } else {
                            answers.push(Some(
                                CStr::from_ptr((*slot).resp).to_string_lossy().into_owned(),
                            ));
                            libc::free((*slot).resp.cast());
                        }
                    }
                    libc::free(out.cast());
                }
                Ok(answers)
            };
            MOCK_SCENARIO.with_borrow(|s| match (s.as_ref().expect("no scenario"))(&converse) {
                Ok(()) => PAM_SUCCESS,
                Err(rc) => rc,
            })
        }

        unsafe extern "C" fn mock_acct(_pamh: *mut PamHandle, _flags: c_int) -> c_int {
            ACCOUNT_CALLS.set(ACCOUNT_CALLS.get() + 1);
            MOCK_ACCOUNT.get()
        }

        unsafe extern "C" fn mock_end(_pamh: *mut PamHandle, _status: c_int) -> c_int {
            MOCK_ENDED.set(true);
            PAM_SUCCESS
        }

        fn mock_api() -> PamApi {
            PamApi {
                pam_start: mock_start,
                pam_set_item: mock_set_item,
                pam_authenticate: mock_authenticate,
                pam_acct_mgmt: mock_acct,
                pam_end: mock_end,
            }
        }

        const PAM_AUTH_ERR: c_int = 7;

        enum Reply {
            Respond(&'static str),
            Cancel,
            Silent,
            Close,
        }

        struct Expect {
            echo: bool,
            prompt: &'static str,
            info: &'static str,
            reply: Reply,
        }

        fn expect(echo: bool, prompt: &'static str, info: &'static str, reply: Reply) -> Expect {
            Expect {
                echo,
                prompt,
                info,
                reply,
            }
        }

        fn ask(conv: Converse<'_>, style: c_int, text: &str) -> Result<Option<String>, c_int> {
            Ok(conv(&[(style, text)])?.remove(0))
        }

        /// Drives `serve_interactive` (non-forking) against a scripted remote client.
        /// Returns the verdict and the final status line seen by the client.
        fn run_case(initial: &str, scenario: Scenario, script: Vec<Expect>) -> (bool, String) {
            use std::io::BufRead;
            let (srv, cli) = UnixStream::pair().unwrap();
            MOCK_SCENARIO.set(Some(scenario));
            MOCK_ENDED.set(false);
            MOCK_RHOST.set(None);
            let req = InteractiveRequest {
                service: "xbridge".into(),
                user: "alice".into(),
                rhost: Some("10.0.0.9".into()),
                initial_password: initial.as_bytes().to_vec(),
            };
            let client = thread::spawn(move || {
                let mut writer = cli.try_clone().unwrap();
                let mut reader = io::BufReader::new(cli);
                for step in script {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let fields: Vec<&str> = line.trim_end_matches('\n').split('\t').collect();
                    assert_eq!(fields.len(), 4, "bad challenge line {line:?}");
                    assert_eq!(fields[0], "CHALLENGE");
                    assert_eq!(fields[1], if step.echo { "1" } else { "0" });
                    let prompt = hex_decode(fields[2].as_bytes()).unwrap();
                    let info = hex_decode(fields[3].as_bytes()).unwrap();
                    assert_eq!(String::from_utf8(prompt).unwrap(), step.prompt);
                    assert_eq!(String::from_utf8(info).unwrap(), step.info);
                    match step.reply {
                        Reply::Respond(a) => writer
                            .write_all(
                                format!("RESPOND\t{}\n", hex_encode(a.as_bytes())).as_bytes(),
                            )
                            .unwrap(),
                        Reply::Cancel => writer.write_all(b"CANCEL\n").unwrap(),
                        Reply::Silent => {}
                        Reply::Close => writer.shutdown(std::net::Shutdown::Write).unwrap(),
                    }
                }
                let mut verdict = String::new();
                reader.read_line(&mut verdict).unwrap();
                verdict
            });
            let fd = srv.as_raw_fd();
            let ok = serve_interactive(
                mock_api(),
                &req,
                fd,
                fd,
                Vec::new(),
                Duration::from_millis(300),
                false,
            );
            let verdict = client.join().unwrap();
            assert!(MOCK_ENDED.get(), "pam_end must always be called");
            assert_eq!(MOCK_RHOST.take().as_deref(), Some("10.0.0.9"));
            (ok, verdict)
        }

        #[test]
        fn successful_authentication_does_not_override_account_denial() {
            MOCK_ACCOUNT.set(6); // PAM_PERM_DENIED
            let (ok, verdict) = run_case(
                "pw",
                Box::new(|conv| {
                    assert_eq!(
                        ask(conv, PAM_PROMPT_ECHO_OFF, "Password: ")?.as_deref(),
                        Some("pw")
                    );
                    Ok(())
                }),
                vec![],
            );
            assert!(!ok);
            assert_eq!(verdict, "DENY\tACCOUNT\n");
            assert_eq!(ACCOUNT_CALLS.get(), 1);
            let result = run_case("pw", Box::new(|_| Err(PAM_AUTHINFO_UNAVAIL)), vec![]);
            assert_eq!(result, (false, "DENY\tSERVICE\n".into()));
            assert_eq!(ACCOUNT_CALLS.get(), 1);
            assert_eq!(Verdict::from_status(2 << 8), Verdict::AccountDenied);
            assert_eq!(Verdict::from_status(127 << 8), Verdict::ServiceError);
            assert_eq!(Verdict::from_status(libc::SIGKILL), Verdict::ServiceError);
        }

        #[test]
        fn device_check_requires_a_complete_account_request_and_only_runs_account() {
            for malformed in [
                "xbridge\nalice\n127.0.0.1\npw\n",
                "@ACCOUNT/1\nxbridge\nalice\n\n",
                "@ACCOUNT/1\nxbridge\nalice\nnot-an-ip\n",
                "@ACCOUNT/1\nxbridge\nalice\n127.0.0.1",
                "@ACCOUNT/1\nxbridge\nalice\n127.0.0.1\nextra\n",
                "@ACCOUNT/1\n/invalid\nalice\n127.0.0.1\n",
                "@ACCOUNT/1\nxbridge\n-invalid\n127.0.0.1\n",
            ] {
                assert!(parse_account_request(malformed.as_bytes()).is_none());
            }
            assert!(validate_identity("@ACCOUNT/1", "alice", None).is_none());
            let raw = b"@ACCOUNT/1\nxbridge\nalice\n2001:db8::1\n";
            let (header, extra) = read_request(&mut &raw[..]).unwrap();
            assert!(extra.is_empty());
            let (service, user, peer) = parse_account_request(&header).unwrap();
            assert_eq!(service.as_bytes(), b"xbridge");
            assert_eq!(user.as_bytes(), b"alice");
            for (idx, (rc, expected)) in [
                (PAM_SUCCESS, "ACCOUNT\tOK\n"),
                (6, "ACCOUNT\tDENY\n"),
                (12, "ACCOUNT\tDENY\n"), // PAM_NEW_AUTHTOK_REQD
                (13, "ACCOUNT\tDENY\n"), // PAM_ACCT_EXPIRED
                (PAM_AUTHINFO_UNAVAIL, "ACCOUNT\tERROR\n"),
                (PAM_CONV_ERR, "ACCOUNT\tERROR\n"),
            ]
            .into_iter()
            .enumerate()
            {
                MOCK_ACCOUNT.set(rc);
                // mock_authenticate would require a password conversation scenario.
                let result = device_verdict(mock_api(), &service, &user, &peer);
                assert_eq!(account_reply(result), expected.as_bytes());
                assert_eq!(ACCOUNT_CALLS.get() as usize, idx + 1);
                assert_eq!(MOCK_RHOST.take().as_deref(), Some("2001:db8::1"));
                assert!(MOCK_ENDED.take());
            }
        }

        #[test]
        fn account_probe_is_local_and_never_authenticates() {
            let parse =
                |args: &[&str]| parse_cli(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
            assert!(parse(&["--check-account", "alice", "not-an-ip"]).is_err());
            assert!(parse(&["--check-account", "alice", "--interactive-stdio"]).is_err());
            assert!(parse(&["--check-account", "alice", "--daemon-socket", "/run/test"]).is_err());
            let Mode::CheckAccount { user, peer } =
                parse(&["--check-account", "alice", "192.0.2.1"]).unwrap()
            else {
                panic!("expected account check");
            };
            MOCK_ACCOUNT.set(6);
            assert!(!mock_api().check_accounts(&user, peer.as_ref()));
            assert_eq!(MOCK_RHOST.take().as_deref(), Some("192.0.2.1"));
            assert_eq!(ACCOUNT_CALLS.get(), 2);
            MOCK_ACCOUNT.set(PAM_SUCCESS);
            assert!(mock_api().check_accounts(&user, None));
            assert_eq!(ACCOUNT_CALLS.get(), 4);
        }

        #[test]
        fn interactive_one_round_password_only_uses_initial_password() {
            let (ok, verdict) = run_case(
                "s3cret",
                Box::new(
                    |conv| match ask(conv, PAM_PROMPT_ECHO_OFF, "Password: ")?.as_deref() {
                        Some("s3cret") => Ok(()),
                        _ => Err(PAM_AUTH_ERR),
                    },
                ),
                vec![],
            );
            assert!(ok);
            assert_eq!(verdict, "OK\n");
        }

        #[test]
        fn interactive_two_rounds_password_then_otp() {
            let (ok, verdict) = run_case(
                "s3cret",
                Box::new(|conv| {
                    if ask(conv, PAM_PROMPT_ECHO_OFF, "Password: ")?.as_deref() != Some("s3cret") {
                        return Err(PAM_AUTH_ERR);
                    }
                    if ask(conv, PAM_PROMPT_ECHO_ON, "Verification code: ")?.as_deref()
                        != Some("123456")
                    {
                        return Err(PAM_AUTH_ERR);
                    }
                    Ok(())
                }),
                vec![expect(
                    true,
                    "Verification code: ",
                    "",
                    Reply::Respond("123456"),
                )],
            );
            assert!(ok);
            assert_eq!(verdict, "OK\n");
        }

        #[test]
        fn interactive_second_echo_off_prompt_is_challenged_not_replayed() {
            // pam_google_authenticator style: two ECHO_OFF prompts. The initial
            // password must answer only the first one.
            let (ok, verdict) = run_case(
                "s3cret",
                Box::new(|conv| {
                    if ask(conv, PAM_PROMPT_ECHO_OFF, "Password: ")?.as_deref() != Some("s3cret") {
                        return Err(PAM_AUTH_ERR);
                    }
                    match ask(conv, PAM_PROMPT_ECHO_OFF, "OTP: ")?.as_deref() {
                        Some("777000") => Ok(()),
                        _ => Err(PAM_AUTH_ERR),
                    }
                }),
                vec![expect(false, "OTP: ", "", Reply::Respond("777000"))],
            );
            assert!(ok);
            assert_eq!(verdict, "OK\n");
        }

        #[test]
        fn interactive_three_rounds_duo_banner_option_and_otp() {
            let (ok, verdict) = run_case(
                "",
                Box::new(|conv| {
                    if ask(conv, PAM_PROMPT_ECHO_OFF, "Password: ")?.as_deref() != Some("s3cret") {
                        return Err(PAM_AUTH_ERR);
                    }
                    // Banner lines and the option prompt arrive in one conversation call.
                    let r = conv(&[
                        (PAM_TEXT_INFO, "Duo two-factor login for alice"),
                        (PAM_TEXT_INFO, " 1. Duo Push to XXX-1234\n 2. Passcode"),
                        (PAM_PROMPT_ECHO_ON, "Passcode or option (1-2): "),
                    ])?;
                    assert_eq!(r[0], None);
                    assert_eq!(r[1], None);
                    if r[2].as_deref() != Some("2") {
                        return Err(PAM_AUTH_ERR);
                    }
                    conv(&[(PAM_ERROR_MSG, "Push declined, enter passcode")])?;
                    match ask(conv, PAM_PROMPT_ECHO_ON, "Passcode: ")?.as_deref() {
                        Some("998877") => Ok(()),
                        _ => Err(PAM_AUTH_ERR),
                    }
                }),
                vec![
                    expect(false, "Password: ", "", Reply::Respond("s3cret")),
                    expect(
                        true,
                        "Passcode or option (1-2): ",
                        "Duo two-factor login for alice\n 1. Duo Push to XXX-1234\n 2. Passcode",
                        Reply::Respond("2"),
                    ),
                    expect(
                        true,
                        "Passcode: ",
                        "Push declined, enter passcode",
                        Reply::Respond("998877"),
                    ),
                ],
            );
            assert!(ok);
            assert_eq!(verdict, "OK\n");
        }

        #[test]
        fn interactive_wrong_otp_is_denied() {
            let (ok, verdict) = run_case(
                "s3cret",
                Box::new(|conv| {
                    ask(conv, PAM_PROMPT_ECHO_OFF, "Password: ")?;
                    match ask(conv, PAM_PROMPT_ECHO_ON, "Verification code: ")?.as_deref() {
                        Some("123456") => Ok(()),
                        _ => Err(PAM_AUTH_ERR),
                    }
                }),
                vec![expect(
                    true,
                    "Verification code: ",
                    "",
                    Reply::Respond("000000"),
                )],
            );
            assert!(!ok);
            assert_eq!(verdict, "DENY\n");
        }

        fn otp_scenario() -> Scenario {
            Box::new(|conv| {
                ask(conv, PAM_PROMPT_ECHO_OFF, "Password: ")?;
                ask(conv, PAM_PROMPT_ECHO_ON, "Verification code: ")?;
                Ok(())
            })
        }

        #[test]
        fn interactive_cancel_timeout_and_eof_return_conv_error() {
            for reply in [Reply::Cancel, Reply::Silent, Reply::Close] {
                let started = Instant::now();
                let (ok, verdict) = run_case(
                    "s3cret",
                    Box::new(|conv| {
                        let r = conv(&[(PAM_PROMPT_ECHO_OFF, "Password: ")]);
                        assert!(r.is_ok());
                        let r = conv(&[(PAM_PROMPT_ECHO_ON, "Verification code: ")]);
                        assert_eq!(r, Err(PAM_CONV_ERR));
                        r.map(|_| ())
                    }),
                    vec![expect(true, "Verification code: ", "", reply)],
                );
                assert!(!ok);
                assert_eq!(verdict, "DENY\n");
                assert!(started.elapsed() < Duration::from_secs(5));
            }
            // Malformed answers are treated like CANCEL.
            let (ok, verdict) = run_case(
                "s3cret",
                otp_scenario(),
                vec![expect(
                    true,
                    "Verification code: ",
                    "",
                    Reply::Respond("12\u{0}34"),
                )],
            );
            assert!(!ok);
            assert_eq!(verdict, "DENY\n");
        }

        #[test]
        fn interactive_rounds_are_capped_at_six() {
            let (ok, verdict) = run_case(
                "",
                Box::new(|conv| {
                    for _ in 0..MAX_PROMPT_ROUNDS {
                        ask(conv, PAM_PROMPT_ECHO_ON, "Again: ")?;
                    }
                    let r = conv(&[(PAM_PROMPT_ECHO_ON, "Again: ")]);
                    assert_eq!(r, Err(PAM_CONV_ERR));
                    r.map(|_| ())
                }),
                (0..MAX_PROMPT_ROUNDS)
                    .map(|_| expect(true, "Again: ", "", Reply::Respond("x")))
                    .collect(),
            );
            assert!(!ok);
            assert_eq!(verdict, "DENY\n");
        }

        #[test]
        fn interactive_pipelined_leftover_bytes_answer_first_challenge() {
            let (srv, cli) = UnixStream::pair().unwrap();
            MOCK_SCENARIO.set(Some(otp_scenario()));
            let req = InteractiveRequest {
                service: "xbridge".into(),
                user: "alice".into(),
                rhost: None,
                initial_password: b"pw".to_vec(),
            };
            let fd = srv.as_raw_fd();
            let ok = serve_interactive(
                mock_api(),
                &req,
                fd,
                fd,
                b"RESPOND\t313233\n".to_vec(),
                Duration::from_millis(300),
                false,
            );
            assert!(ok);
            drop(srv);
            let mut out = String::new();
            let mut cli = cli;
            cli.read_to_string(&mut out).unwrap();
            assert!(out.starts_with("CHALLENGE\t1\t"), "{out:?}");
            assert!(out.ends_with("\nOK\n"), "{out:?}");
        }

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
                parse_cli(&["--interactive-stdio".into()]),
                Ok(Mode::InteractiveStdio)
            );
            assert!(
                parse_cli(&[
                    "--interactive-stdio".into(),
                    "--daemon-socket".into(),
                    "/run/x.sock".into()
                ])
                .is_err()
            );
            assert!(
                parse_cli(&[
                    "--interactive-stdio".into(),
                    "--allowed-uid".into(),
                    "1000".into()
                ])
                .is_err()
            );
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
