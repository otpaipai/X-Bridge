//! `MIT-MAGIC-COOKIE-1` Xauthority file generation and `RealHomeXauthGuard`.
use super::catalog::find_in_std_path;
use anyhow::Result;
use rustix::process::getuid;
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

fn write_authority_record(out: &mut File, display_field: &[u8], cookie: &[u8; 16]) -> Result<()> {
    out.write_all(&0xffffu16.to_be_bytes())?; // FamilyWild on a local-only X server
    for field in [&[][..], display_field, b"MIT-MAGIC-COOKIE-1", cookie] {
        out.write_all(&(field.len() as u16).to_be_bytes())?;
        out.write_all(field)?;
    }
    Ok(())
}

pub(super) fn authority_wildcard(file: &Path, cookie: &[u8; 16]) -> Result<()> {
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(file)?;
    write_authority_record(&mut out, b"", cookie)?;
    out.sync_all()?;
    Ok(())
}

pub(super) fn authority(file: &Path, display: u32, cookie: &[u8; 16]) -> Result<()> {
    let tmp = file.with_file_name("Xauthority.tmp");
    let _ = fs::remove_file(&tmp);
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let disp_str = display.to_string();
    write_authority_record(&mut out, disp_str.as_bytes(), cookie)?;
    out.sync_all()?;
    drop(out);
    fs::rename(&tmp, file)?;
    Ok(())
}

fn local_hostname() -> Option<String> {
    for path in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
        if let Ok(raw) = fs::read_to_string(path) {
            let trimmed = raw.trim();
            if !trimmed.is_empty()
                && !trimmed
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace() || c == '/')
            {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn run_xauth_stdin(xauth_bin: &Path, xauth_file: &Path, script: &str) -> bool {
    for attempt in 0..3 {
        let child = Command::new(xauth_bin)
            .args(["-q", "-f"])
            .arg(xauth_file)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = child else {
            return false;
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(script.as_bytes());
        }
        let deadline = Instant::now() + Duration::from_millis(1200);
        let mut ok = false;
        let mut finished = false;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(status)) => {
                    ok = status.success();
                    finished = true;
                    break;
                }
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(_) => {
                    finished = true;
                    break;
                }
            }
        }
        if !finished {
            let _ = child.kill();
            let _ = child.wait();
        }
        if ok {
            return true;
        }
        if attempt < 2 {
            thread::sleep(Duration::from_millis(50));
        }
    }
    false
}

pub(super) struct RealHomeXauthGuard {
    xauth_bin: PathBuf,
    xauth_file: PathBuf,
    display_num: u32,
    hostname: Option<String>,
}

impl RealHomeXauthGuard {
    pub(super) fn sync_add(real_home: &Path, display_num: u32, cookie: &[u8; 16]) -> Option<Self> {
        let my_uid = getuid().as_raw();
        let meta = fs::symlink_metadata(real_home).ok()?;
        if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != my_uid {
            return None;
        }
        let xauth_file = real_home.join(".Xauthority");
        match fs::symlink_metadata(&xauth_file) {
            Ok(xm) => {
                if xm.file_type().is_symlink() || !xm.is_file() || xm.uid() != my_uid {
                    return None;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let _ = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&xauth_file)
                    .ok()?;
            }
            Err(_) => return None,
        }
        let xauth_bin = find_in_std_path("xauth")?;
        let hex: String = cookie.iter().map(|b| format!("{b:02x}")).collect();
        let hostname = local_hostname();
        let mut cmds = format!("add :{display_num} MIT-MAGIC-COOKIE-1 {hex}\n");
        if let Some(h) = &hostname {
            cmds.push_str(&format!(
                "add {h}/unix:{display_num} MIT-MAGIC-COOKIE-1 {hex}\n"
            ));
        }
        if !run_xauth_stdin(&xauth_bin, &xauth_file, &cmds) {
            return None;
        }
        Some(Self {
            xauth_bin,
            xauth_file,
            display_num,
            hostname,
        })
    }
}

impl Drop for RealHomeXauthGuard {
    fn drop(&mut self) {
        let my_uid = getuid().as_raw();
        let Ok(xm) = fs::symlink_metadata(&self.xauth_file) else {
            return;
        };
        if xm.file_type().is_symlink() || !xm.is_file() || xm.uid() != my_uid {
            return;
        }
        let mut cmds = format!("remove :{}\n", self.display_num);
        if let Some(h) = &self.hostname {
            cmds.push_str(&format!("remove {h}/unix:{}\n", self.display_num));
        }
        let _ = run_xauth_stdin(&self.xauth_bin, &self.xauth_file, &cmds);
    }
}
