//! Per-session NUMA node selection and `/dev/shm` capacity preflight for
//! multi-socket Linux servers (e.g. dual AMD EPYC).
use anyhow::{Context, Result, bail, ensure};
use rustix::fs::statvfs;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use xb_protocol::Size;

const NUMACTL: &str = "/usr/bin/numactl";
/// Headroom above one raw backing buffer for toolkit MIT-SHM segments.
const SHM_HEADROOM_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumaMode {
    Auto,
    Off,
    Node(u32),
}

impl std::str::FromStr for NumaMode {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim() {
            "auto" => Ok(Self::Auto),
            "off" | "none" => Ok(Self::Off),
            other => other.parse::<u32>().map(Self::Node).map_err(|_| {
                format!("expected 'auto', 'off', or a NUMA node number, got '{other}'")
            }),
        }
    }
}

#[derive(Clone, Debug)]
pub struct NumaPolicy {
    nodes: Arc<Vec<u32>>,
    next: Arc<AtomicUsize>,
}

impl Default for NumaPolicy {
    fn default() -> Self {
        Self {
            nodes: Arc::new(Vec::new()),
            next: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl NumaPolicy {
    pub fn resolve(mode: NumaMode) -> Result<Self> {
        match mode {
            NumaMode::Off => Ok(Self::default()),
            NumaMode::Node(node) => {
                ensure!(
                    is_executable(Path::new(NUMACTL)),
                    "--numa {node} requires {NUMACTL}"
                );
                let online = detect_online_nodes().unwrap_or_default();
                ensure!(
                    online.contains(&node),
                    "NUMA node {node} is not online (available: {online:?})"
                );
                Ok(Self {
                    nodes: Arc::new(vec![node]),
                    next: Arc::new(AtomicUsize::new(0)),
                })
            }
            NumaMode::Auto => {
                if !is_executable(Path::new(NUMACTL)) {
                    return Ok(Self::default());
                }
                let online = detect_online_nodes().unwrap_or_default();
                if online.len() < 2 {
                    return Ok(Self::default());
                }
                Ok(Self {
                    nodes: Arc::new(online),
                    next: Arc::new(AtomicUsize::new(0)),
                })
            }
        }
    }

    /// Pick the NUMA node for the next desktop session using round-robin
    /// assignment across online sockets. Returns `None` when binding is inactive.
    pub fn assign(&self) -> Option<u32> {
        if self.nodes.is_empty() {
            return None;
        }
        let idx = self.next.fetch_add(1, Ordering::Relaxed) % self.nodes.len();
        Some(self.nodes[idx])
    }

    pub fn numactl_path() -> &'static Path {
        Path::new(NUMACTL)
    }
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

pub fn parse_node_list(spec: &str) -> Result<Vec<u32>> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut nodes = Vec::new();
    for part in trimmed.split(',') {
        let part = part.trim();
        if part.is_empty() {
            bail!("empty entry in NUMA node list '{trimmed}'");
        }
        if let Some((a, b)) = part.split_once('-') {
            let start: u32 = a.trim().parse().context("invalid NUMA range start")?;
            let end: u32 = b.trim().parse().context("invalid NUMA range end")?;
            ensure!(
                start <= end && end <= 1024,
                "invalid NUMA node range {start}-{end}"
            );
            for n in start..=end {
                if !nodes.contains(&n) {
                    nodes.push(n);
                }
            }
        } else {
            let n: u32 = part.parse().context("invalid NUMA node id")?;
            ensure!(n <= 1024, "NUMA node id out of bounds");
            if !nodes.contains(&n) {
                nodes.push(n);
            }
        }
    }
    nodes.sort_unstable();
    Ok(nodes)
}

fn detect_online_nodes() -> Result<Vec<u32>> {
    let online = fs::read_to_string("/sys/devices/system/node/online")?;
    let candidates = parse_node_list(&online)?;
    Ok(candidates
        .into_iter()
        .filter(|n| {
            fs::read_to_string(format!("/sys/devices/system/node/node{n}/cpulist"))
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
        })
        .collect())
}

/// Verify `/dev/shm` has sufficient free space for the session backing and
/// application MIT-SHM buffers before spawning Xvfb and XFCE.
pub fn check_shm_capacity(capacity: Size) -> Result<()> {
    let shm = Path::new("/dev/shm");
    if !shm.is_dir() {
        return Ok(());
    }
    let stats = statvfs(shm).context("checking /dev/shm capacity")?;
    let block = if stats.f_frsize > 0 {
        stats.f_frsize
    } else {
        stats.f_bsize
    };
    let avail = stats.f_bavail.saturating_mul(block);
    let required = (capacity.pixels()? as u64)
        .saturating_mul(4)
        .saturating_add(SHM_HEADROOM_BYTES);
    ensure!(
        avail >= required,
        "insufficient /dev/shm free space ({} MiB available, need at least {} MiB)",
        avail / (1024 * 1024),
        required.div_ceil(1024 * 1024)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sysfs_node_ranges() -> Result<()> {
        assert_eq!(parse_node_list("0\n")?, vec![0]);
        assert_eq!(parse_node_list("0-1")?, vec![0, 1]);
        assert_eq!(parse_node_list("0,2-4,7")?, vec![0, 2, 3, 4, 7]);
        assert!(parse_node_list("3-1").is_err());
        Ok(())
    }

    #[test]
    fn round_robin_and_off_modes() -> Result<()> {
        let off = NumaPolicy::resolve(NumaMode::Off)?;
        assert_eq!(off.assign(), None);
        let dual = NumaPolicy {
            nodes: Arc::new(vec![0, 1]),
            next: Arc::new(AtomicUsize::new(0)),
        };
        assert_eq!(dual.assign(), Some(0));
        assert_eq!(dual.assign(), Some(1));
        assert_eq!(dual.assign(), Some(0));
        Ok(())
    }

    #[test]
    fn shm_check_passes_for_4k_backing() -> Result<()> {
        check_shm_capacity(Size { w: 4096, h: 2160 })
    }

    #[test]
    fn explicit_node_zero_executes_preserving_pid() -> Result<()> {
        if !is_executable(Path::new(NUMACTL))
            || !detect_online_nodes().unwrap_or_default().contains(&0)
        {
            return Ok(());
        }
        let policy = NumaPolicy::resolve(NumaMode::Node(0))?;
        assert_eq!(policy.assign(), Some(0));
        let status = std::process::Command::new(NumaPolicy::numactl_path())
            .args(["--cpunodebind=0", "--preferred=0", "--", "/bin/true"])
            .status()?;
        assert!(status.success());
        Ok(())
    }
}
