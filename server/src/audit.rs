//! Structured single-line JSON SIEM audit logger (`--audit-log <stderr|off|PATH>`).
//!
//! Every emitted record is serialized via `serde_json::to_vec` into a single
//! `\n`-terminated JSON line under a mutex so concurrent tasks never interleave
//! partial lines and untrusted user/file strings can never inject forged log lines.
use anyhow::{Context, Result, ensure};
use rustix::fs::{Mode, OFlags, open};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    fmt,
    fs::{self, DirBuilder, File},
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    str::FromStr,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AuditLogTarget {
    #[default]
    Off,
    Stderr,
    File(PathBuf),
}

impl FromStr for AuditLogTarget {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        let trimmed = s.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Err("expected 'stderr', 'off', or a file path".to_owned());
        }
        if trimmed.eq_ignore_ascii_case("off")
            || trimmed.eq_ignore_ascii_case("none")
            || trimmed.eq_ignore_ascii_case("disabled")
        {
            return Ok(Self::Off);
        }
        if trimmed.eq_ignore_ascii_case("stderr") || trimmed == "-" {
            return Ok(Self::Stderr);
        }
        Ok(Self::File(PathBuf::from(trimmed)))
    }
}

impl fmt::Display for AuditLogTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Off => f.write_str("off"),
            Self::Stderr => f.write_str("stderr"),
            Self::File(p) => write!(f, "{}", p.display()),
        }
    }
}

enum AuditSink {
    Off,
    Stderr,
    File(File),
    #[cfg(test)]
    Memory(Arc<Mutex<Vec<u8>>>),
}

struct AuditInner {
    node_name: Option<String>,
    sink: Mutex<AuditSink>,
}

#[derive(Clone)]
pub struct AuditLogger {
    inner: Arc<AuditInner>,
}

#[derive(Serialize)]
struct AuditRecord<'a> {
    ts_ms: u64,
    event: &'a str,
    user: Option<&'a str>,
    peer: Option<&'a str>,
    node: Option<&'a str>,
    session: Option<&'a str>,
    outcome: &'a str,
    details: Value,
}

fn open_audit_file(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
        && !parent.exists()
    {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .with_context(|| format!("creating audit log directory {}", parent.display()))?;
    }
    let fd = open(
        path,
        OFlags::CREATE | OFlags::APPEND | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .with_context(|| format!("opening audit log {}", path.display()))?;
    let file = File::from(fd);
    let meta = file
        .metadata()
        .with_context(|| format!("stat audit log {}", path.display()))?;
    ensure!(
        meta.is_file(),
        "audit log path {} must be a regular file",
        path.display()
    );
    let my_uid = rustix::process::getuid().as_raw();
    if meta.uid() == my_uid && (meta.mode() & 0o777) != 0o600 {
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .with_context(|| format!("setting 0600 permissions on {}", path.display()))?;
    }
    let meta = file
        .metadata()
        .with_context(|| format!("re-stat audit log {}", path.display()))?;
    ensure!(
        meta.mode() & 0o077 == 0 || meta.uid() != my_uid,
        "audit log {} must be mode 0600",
        path.display()
    );
    Ok(file)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64
}

impl AuditLogger {
    pub fn open(target: &AuditLogTarget, node_name: Option<String>) -> Result<Self> {
        let sink = match target {
            AuditLogTarget::Off => AuditSink::Off,
            AuditLogTarget::Stderr => AuditSink::Stderr,
            AuditLogTarget::File(path) => AuditSink::File(open_audit_file(path)?),
        };
        let clean_node = node_name.filter(|s| !s.is_empty());
        Ok(Self {
            inner: Arc::new(AuditInner {
                node_name: clean_node,
                sink: Mutex::new(sink),
            }),
        })
    }

    #[cfg(test)]
    pub fn noop() -> Self {
        Self {
            inner: Arc::new(AuditInner {
                node_name: None,
                sink: Mutex::new(AuditSink::Off),
            }),
        }
    }

    #[cfg(test)]
    pub fn memory(node_name: Option<&str>) -> (Self, Arc<Mutex<Vec<u8>>>) {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let logger = Self {
            inner: Arc::new(AuditInner {
                node_name: node_name.map(str::to_owned),
                sink: Mutex::new(AuditSink::Memory(buf.clone())),
            }),
        };
        (logger, buf)
    }

    pub fn emit(
        &self,
        event: &str,
        user: Option<&str>,
        peer: Option<&str>,
        session: Option<&str>,
        outcome: &str,
        details: Value,
    ) {
        let mut guard = self
            .inner
            .sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(*guard, AuditSink::Off) {
            return;
        }
        let details = if details.is_object() {
            details
        } else {
            json!({ "value": details })
        };
        let rec = AuditRecord {
            ts_ms: now_unix_ms(),
            event,
            user,
            peer,
            node: self.inner.node_name.as_deref(),
            session,
            outcome,
            details,
        };
        let Ok(mut line) = serde_json::to_vec(&rec) else {
            return;
        };
        debug_assert!(!line.contains(&b'\n') && !line.contains(&b'\r'));
        line.push(b'\n');
        match &mut *guard {
            AuditSink::Off => {}
            AuditSink::Stderr => {
                let _ = std::io::stderr().write_all(&line);
            }
            AuditSink::File(file) => {
                let _ = file.write_all(&line);
            }
            #[cfg(test)]
            AuditSink::Memory(buf) => {
                buf.lock().unwrap().extend_from_slice(&line);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn target_parses_off_stderr_and_paths() {
        assert_eq!(
            "off".parse::<AuditLogTarget>().unwrap(),
            AuditLogTarget::Off
        );
        assert_eq!(
            "OFF".parse::<AuditLogTarget>().unwrap(),
            AuditLogTarget::Off
        );
        assert_eq!(
            "stderr".parse::<AuditLogTarget>().unwrap(),
            AuditLogTarget::Stderr
        );
        assert_eq!(
            "-".parse::<AuditLogTarget>().unwrap(),
            AuditLogTarget::Stderr
        );
        assert_eq!(
            "/var/log/xbridge/audit.jsonl"
                .parse::<AuditLogTarget>()
                .unwrap(),
            AuditLogTarget::File(PathBuf::from("/var/log/xbridge/audit.jsonl"))
        );
        assert!("".parse::<AuditLogTarget>().is_err());
        assert!("bad\0path".parse::<AuditLogTarget>().is_err());
    }

    #[test]
    fn json_schema_escapes_newlines_and_control_chars_into_single_line() {
        let (logger, buf) = AuditLogger::memory(Some("cad01"));
        let malicious_user = "alice\n{\"ts_ms\":0,\"event\":\"forged\",\"outcome\":\"ok\"}\r\n\0";
        let malicious_file = "top\nsecret\r\"quote\"\\slash.gds";
        logger.emit(
            "file_upload",
            Some(malicious_user),
            Some("10.0.0.42"),
            Some("00112233445566778899aabbccddeeff"),
            "ok",
            json!({
                "filename": malicious_file,
                "bytes": 4096,
                "sha256": "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            }),
        );

        let raw = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = raw.split('\n').filter(|l| !l.is_empty()).collect();
        assert_eq!(lines.len(), 1, "expected strictly one JSON line: {raw:?}");
        assert!(!lines[0].contains('\r'));

        let parsed: Value = serde_json::from_str(lines[0]).unwrap();
        assert!(parsed["ts_ms"].as_u64().unwrap() > 1_700_000_000_000);
        assert_eq!(parsed["event"], "file_upload");
        assert_eq!(parsed["user"], malicious_user);
        assert_eq!(parsed["peer"], "10.0.0.42");
        assert_eq!(parsed["node"], "cad01");
        assert_eq!(parsed["session"], "00112233445566778899aabbccddeeff");
        assert_eq!(parsed["outcome"], "ok");
        assert_eq!(parsed["details"]["filename"], malicious_file);
        assert_eq!(parsed["details"]["bytes"], 4096);
    }

    #[test]
    fn file_sink_enforces_0600_appends_and_rejects_symlinks() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("xb-audit-test-{}", getrandom::u64().unwrap_or(11)));
        DirBuilder::new().mode(0o700).create(&dir)?;
        let log_path = dir.join("nested/audit.jsonl");

        let l1 = AuditLogger::open(
            &AuditLogTarget::File(log_path.clone()),
            Some("node-a".into()),
        )?;
        l1.emit(
            "auth_login",
            Some("alice"),
            Some("127.0.0.1"),
            None,
            "ok",
            json!({"method": "passwd"}),
        );
        drop(l1);

        let meta = fs::symlink_metadata(&log_path)?;
        assert_eq!(meta.mode() & 0o777, 0o600);

        // Re-opening appends without truncating existing audit lines, and fixes broadened perms.
        fs::set_permissions(&log_path, fs::Permissions::from_mode(0o644))?;
        let l2 = AuditLogger::open(
            &AuditLogTarget::File(log_path.clone()),
            Some("node-a".into()),
        )?;
        assert_eq!(fs::symlink_metadata(&log_path)?.mode() & 0o777, 0o600);
        l2.emit(
            "session_create",
            Some("alice"),
            Some("127.0.0.1"),
            Some("abcdef0123456789abcdef0123456789"),
            "ok",
            json!({"name": "Virtuoso"}),
        );
        drop(l2);

        let contents = fs::read_to_string(&log_path)?;
        let lines: Vec<Value> = contents
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["event"], "auth_login");
        assert_eq!(lines[1]["event"], "session_create");

        // Symlink target must be refused via O_NOFOLLOW.
        let sym = dir.join("symlink.jsonl");
        symlink(&log_path, &sym)?;
        assert!(AuditLogger::open(&AuditLogTarget::File(sym), None).is_err());

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
