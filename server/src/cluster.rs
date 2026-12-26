//! Shared-directory multi-node HPC session publication and discovery.
//! Each user service running on an HPC compute node (`cad01..cad32`) periodically
//! publishes a small private (`0600`) heartbeat snapshot into `$HOME/.config/xbridge/cluster/nodes/`
//! (or an explicit `--cluster-dir`), allowing any peer node or login gateway to display
//! the user's cluster-wide sessions and provide P2P direct endpoints without a central DB.
use anyhow::{Context, Result};
use rustix::fs::{Mode, OFlags, openat};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};
use xb_protocol::{
    Size,
    control::{ClusterInfo, Id, Info, MAX_CLUSTER_SESSIONS},
};

pub const STALE_AFTER_MS: u64 = 15_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeSnapshot {
    pub instance_id: String,
    pub node: String,
    pub endpoint: String,
    pub owner: String,
    pub uid: u32,
    pub updated_ms: u64,
    pub sessions: Vec<PublishedSession>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishedSession {
    pub id: String,
    pub name: String,
    pub w: u32,
    pub h: u32,
    pub epoch: u64,
    pub busy: bool,
    pub live: bool,
    pub viewers: u8,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

pub fn default_node_name() -> String {
    if let Ok(h) = fs::read_to_string("/etc/hostname") {
        let trimmed = h.trim();
        if !trimmed.is_empty() && trimmed.len() <= 64 && !trimmed.chars().any(char::is_control) {
            return trimmed.to_owned();
        }
    }
    "local".to_owned()
}

pub fn cluster_nodes_dir(home: &Path) -> PathBuf {
    home.join(".config/xbridge/cluster/nodes")
}

pub struct NodePublisher {
    file_path: PathBuf,
    had_written: AtomicBool,
    pub instance_id: String,
    pub node: String,
    pub endpoint: String,
    pub owner: String,
    pub uid: u32,
}

impl NodePublisher {
    pub fn new(
        dir: &Path,
        node: String,
        endpoint: String,
        owner: String,
        uid: u32,
    ) -> Result<Self> {
        if !dir.exists() {
            if let Some(parent) = dir.parent() {
                fs::create_dir_all(parent)?;
            }
            let _ = DirBuilder::new().mode(0o700).create(dir);
        }
        let rand_id = getrandom::u64().unwrap_or(0);
        let clean_node: String = node
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.')
            .take(32)
            .collect();
        let prefix = if clean_node.is_empty() {
            "node"
        } else {
            &clean_node
        };
        let instance_id = format!("{prefix}-{rand_id:012x}");
        let file_path = dir.join(format!("{instance_id}.json"));
        let had_written = AtomicBool::new(file_path.exists());
        Ok(Self {
            file_path,
            had_written,
            instance_id,
            node,
            endpoint,
            owner,
            uid,
        })
    }

    pub fn publish(&self, items: &[(Info, u8)]) -> Result<()> {
        if items.is_empty() {
            if self.had_written.swap(false, Ordering::AcqRel) {
                let _ = fs::remove_file(&self.file_path);
            }
            return Ok(());
        }
        let sessions = items
            .iter()
            .map(|(s, viewers)| PublishedSession {
                id: s.id.to_string(),
                name: s.name.clone(),
                w: s.size.w,
                h: s.size.h,
                epoch: s.epoch,
                busy: s.busy,
                live: s.live,
                viewers: *viewers,
            })
            .collect();
        let snap = NodeSnapshot {
            instance_id: self.instance_id.clone(),
            node: self.node.clone(),
            endpoint: self.endpoint.clone(),
            owner: self.owner.clone(),
            uid: self.uid,
            updated_ms: now_ms(),
            sessions,
        };
        let bytes = serde_json::to_vec(&snap)?;
        let parent = self.file_path.parent().context("cluster dir parent")?;
        if !parent.exists() {
            if let Some(gp) = parent.parent() {
                fs::create_dir_all(gp)?;
            }
            let _ = DirBuilder::new().mode(0o700).create(parent);
        }
        let tmp = parent.join(format!(".tmp-{}.json", self.instance_id));
        {
            let mut f = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(&bytes)?;
        }
        fs::rename(&tmp, &self.file_path)?;
        self.had_written.store(true, Ordering::Release);
        Ok(())
    }

    pub async fn publish_async(self: &Arc<Self>, items: Vec<(Info, u8)>) -> Result<()> {
        let publisher = self.clone();
        tokio::task::spawn_blocking(move || publisher.publish(&items))
            .await
            .context("cluster publisher worker panicked")?
    }
}

impl Drop for NodePublisher {
    fn drop(&mut self) {
        if self.had_written.swap(false, Ordering::AcqRel) {
            let _ = fs::remove_file(&self.file_path);
        }
    }
}

/// Read fresh peer node sessions from a user's `cluster/nodes/` directory,
/// skipping `exclude_instance` (the caller's own in-memory local node).
/// Uses `openat(OFlags::NOFOLLOW)` + `fstat` and enforces `snap.uid == meta.uid()`
/// to prevent symlink TOCTOU and cross-user UID spoofing.
pub fn read_user_cluster_sessions(
    dir: &Path,
    expected_uid: Option<u32>,
    exclude_instance: Option<&str>,
) -> Vec<ClusterInfo> {
    let Ok(dir_fd) = rustix::fs::open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let current = now_ms();
    let mut out = Vec::new();
    for entry in entries.flatten().take(128) {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') || !name_str.ends_with(".json") {
            continue;
        }
        let Ok(fd) = openat(
            &dir_fd,
            name_str,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) else {
            continue;
        };
        let mut file = File::from(fd);
        let Ok(meta) = file.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() > 256 * 1024 || meta.mode() & 0o022 != 0 {
            continue;
        }
        if let Some(uid) = expected_uid
            && meta.uid() != uid
        {
            continue;
        }
        let mut bytes = Vec::with_capacity(meta.len().min(256 * 1024) as usize);
        if file.read_to_end(&mut bytes).is_err() {
            continue;
        }
        let Ok(snap) = serde_json::from_slice::<NodeSnapshot>(&bytes) else {
            continue;
        };
        if snap.uid != meta.uid() {
            continue;
        }
        if exclude_instance.is_some_and(|ex| ex == snap.instance_id) {
            continue;
        }
        if current.saturating_sub(snap.updated_ms) > STALE_AFTER_MS {
            continue;
        }
        for s in snap.sessions {
            let Ok(id) = s.id.parse::<Id>() else {
                continue;
            };
            let size = Size { w: s.w, h: s.h };
            if xb_protocol::control::desktop_size(size).is_err() {
                continue;
            }
            out.push(ClusterInfo {
                info: Info {
                    id,
                    name: s.name,
                    size,
                    epoch: s.epoch,
                    busy: s.busy,
                    live: s.live,
                },
                owner: snap.owner.clone(),
                node: snap.node.clone(),
                endpoint: snap.endpoint.clone(),
                viewers: s.viewers,
            });
            if out.len() >= MAX_CLUSTER_SESSIONS {
                return out;
            }
        }
    }
    out.sort_by(|a, b| {
        a.owner
            .cmp(&b.owner)
            .then_with(|| a.node.cmp(&b.node))
            .then_with(|| a.info.name.cmp(&b.info.name))
    });
    out
}

pub async fn read_user_cluster_sessions_async(
    dir: PathBuf,
    expected_uid: Option<u32>,
    exclude_instance: Option<String>,
) -> Vec<ClusterInfo> {
    tokio::task::spawn_blocking(move || {
        read_user_cluster_sessions(&dir, expected_uid, exclude_instance.as_deref())
    })
    .await
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_publisher_skips_writes_and_unlinks_when_sessions_drain() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("xb-cluster-idle-{}", getrandom::u64().unwrap_or(7)));
        let uid = rustix::process::getuid().as_raw();
        let pub_node = NodePublisher::new(
            &dir,
            "cad07".into(),
            "cad07.hpc.local:14500".into(),
            "alice".into(),
            uid,
        )?;

        // Idle publish must NOT create a snapshot file on disk.
        pub_node.publish(&[])?;
        assert!(!pub_node.file_path.exists());
        assert_eq!(fs::read_dir(&dir)?.count(), 0);

        // Non-empty session list writes the 0600 heartbeat snapshot.
        let info = Info {
            id: Id([0x11; 16]),
            name: "Virtuoso".into(),
            size: Size { w: 1920, h: 1080 },
            epoch: 2,
            busy: true,
            live: true,
        };
        pub_node.publish(&[(info.clone(), 2)])?;
        assert!(pub_node.file_path.exists());
        let discovered = read_user_cluster_sessions(&dir, Some(uid), None);
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].info, info);
        assert_eq!(discovered[0].node, "cad07");
        assert_eq!(discovered[0].viewers, 2);

        // Draining back to empty immediately unlinks the snapshot file and stops writes.
        pub_node.publish(&[])?;
        assert!(!pub_node.file_path.exists());
        assert_eq!(fs::read_dir(&dir)?.count(), 0);
        assert!(read_user_cluster_sessions(&dir, Some(uid), None).is_empty());

        // Subsequent idle ticks remain no-ops.
        pub_node.publish(&[])?;
        assert!(!pub_node.file_path.exists());

        // Spoofed snap.uid != file meta.uid() must be rejected.
        let spoof = NodeSnapshot {
            instance_id: "spoof-1".into(),
            node: "cad99".into(),
            endpoint: "10.0.0.99:14500".into(),
            owner: "mallory".into(),
            uid: uid.wrapping_add(1),
            updated_ms: now_ms(),
            sessions: vec![PublishedSession {
                id: info.id.to_string(),
                name: "Spoof".into(),
                w: 1920,
                h: 1080,
                epoch: 1,
                busy: false,
                live: true,
                viewers: 0,
            }],
        };
        let spoof_path = dir.join("spoof-1.json");
        fs::write(&spoof_path, serde_json::to_vec(&spoof)?)?;
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&spoof_path, fs::Permissions::from_mode(0o600))?;
        assert!(read_user_cluster_sessions(&dir, Some(uid), None).is_empty());

        // Symlinks must be ignored by openat(OFlags::NOFOLLOW).
        let target = std::env::temp_dir().join(format!(
            "xb-cluster-symtarget-{}",
            getrandom::u64().unwrap_or(11)
        ));
        let real = NodeSnapshot { uid, ..spoof };
        fs::write(&target, serde_json::to_vec(&real)?)?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600))?;
        let link = dir.join("symlink.json");
        std::os::unix::fs::symlink(&target, &link)?;
        assert!(read_user_cluster_sessions(&dir, Some(uid), None).is_empty());
        let _ = fs::remove_file(&target);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
