//! Local, bounded list of previously authenticated endpoints. This is never
//! used as a session catalogue. No secrets or paths supplied by the server.
use serde_json::{Value, json};
use xb_protocol::{
    Size,
    control::{ClusterInfo, Id, parse_size},
    window::MAX_DEPTH,
};

const LIMIT: usize = 8;
pub const MAX_BYTES: usize = 512 * 1024;
pub const DEFAULT_WINDOW: u8 = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub ssh: bool,
    pub host: String,
    pub config: String,
    pub jump: String,
    pub window: u8,
    /// None inherits the process preference, Some(0) explicitly disables the limit.
    pub file_mbps: Option<u16>,
    /// False uses dirty-region GDI repaint (recommended); true forces full-frame GDI repaint.
    pub paint_full: bool,
    /// Preferred desktop environment profile ID on this server (empty = server default).
    pub desktop_profile: String,
    /// Local choice for the next desktop, independent of the current view.
    pub desktop_size: Option<Size>,
    pub last: Option<Id>,
    pub server_fp: Option<String>,
    pub ssh_host_fp: Option<String>,
    pub user: String,
    pub remember_device: bool,
    /// Hex digest of our own client certificate, never a path from a peer.
    pub device_id: Option<String>,
}

impl Profile {
    pub fn blank(ssh: bool, native_dir: &str) -> Self {
        Self {
            ssh,
            host: String::new(),
            config: if ssh {
                String::new()
            } else {
                native_dir.to_owned()
            },
            jump: String::new(),
            window: DEFAULT_WINDOW,
            file_mbps: None,
            paint_full: false,
            desktop_profile: String::new(),
            desktop_size: None,
            last: None,
            server_fp: None,
            ssh_host_fp: None,
            user: String::new(),
            remember_device: true,
            device_id: None,
        }
    }

    pub fn has_custom_advanced(&self, native_dir: &str) -> bool {
        let custom_route = if self.ssh {
            !self.config.is_empty() || !self.jump.is_empty()
        } else {
            !self.config.is_empty() && !self.config.eq_ignore_ascii_case(native_dir)
        };
        custom_route || self.window != DEFAULT_WINDOW || self.file_mbps.is_some() || self.paint_full
    }

    /// Authenticated site identity is independent of a native carrier
    /// preference. SSH aliases keep their own namespace and trust store.
    pub fn same_host(&self, other: &Self) -> bool {
        if self.ssh != other.ssh {
            return false;
        }
        if self.ssh || self.host == other.host {
            return self.host.eq_ignore_ascii_case(&other.host);
        }
        use crate::connection::native_host_port;
        matches!((native_host_port(&self.host), native_host_port(&other.host)),
            (Ok((a, x)), Ok((b, y))) if x == y && a.eq_ignore_ascii_case(b))
    }

    pub fn matches(&self, other: &Self) -> bool {
        self.same_host(other)
            && (!self.ssh || self.host == other.host)
            && self.config == other.config
            && self.jump == other.jump
    }

    fn decode(v: &Value, ssh: bool, native_dir: &str) -> Option<Self> {
        let field = |name: &str, default: &str| {
            let text = match v.get(name) {
                Some(v) => v.as_str()?,
                None => default,
            };
            (text.encode_utf16().count() <= 1024 && !text.chars().any(char::is_control))
                .then(|| text.trim().to_string())
        };
        let optional = |name: &str| match v.get(name) {
            Some(value) if !value.is_null() => field(name, "").map(Some),
            _ => Some(None),
        };
        let server_fp = optional("server_fp")?
            .map(|s| xb_transport::cert::normalize_fingerprint(&s))
            .transpose()
            .ok()?;
        let ssh_host_fp = optional("ssh_host_fp")?;
        if ssh_host_fp
            .as_ref()
            .is_some_and(|s| s.is_empty() || s.len() > 128)
        {
            return None;
        }
        let device_id = optional("device_id")?;
        if device_id.as_ref().is_some_and(|id| !valid_id(id)) {
            return None;
        }
        let host = field("host", "")?;
        if host.is_empty() {
            return None;
        }
        let window = v["window"]
            .as_u64()
            .and_then(|n| u8::try_from(n).ok())
            .filter(|n| (1..=MAX_DEPTH).contains(n))
            .unwrap_or(DEFAULT_WINDOW);
        Some(Self {
            ssh,
            host,
            window,
            file_mbps: v["file_mbps"].as_u64().and_then(|n| u16::try_from(n).ok()),
            paint_full: v["paint_full"].as_bool().unwrap_or(false),
            desktop_size: v["desktop_size"].as_str().and_then(|s| parse_size(s).ok()),
            desktop_profile: v["desktop_profile"]
                .as_str()
                .filter(|s| *s != "auto" && valid_profile_id(s))
                .unwrap_or("")
                .to_owned(),
            config: field("config", if ssh { "" } else { native_dir })?,
            jump: if ssh {
                field("jump", "")?
            } else {
                String::new()
            },
            server_fp,
            ssh_host_fp,
            user: field("user", "")?,
            remember_device: v["remember_device"].as_bool().unwrap_or(true),
            device_id,
            last: v["last"].as_str().and_then(|s| s.parse().ok()),
        })
    }

    fn encode(&self) -> Value {
        json!({"ssh":self.ssh,"host":self.host,"config":self.config,
            "user":self.user,"server_fp":self.server_fp,"ssh_host_fp":self.ssh_host_fp,
            "remember_device":self.remember_device,"device_id":self.device_id,
            "jump":self.jump,"window":self.window,"file_mbps":self.file_mbps,
            "paint_full":self.paint_full,"desktop_profile":self.desktop_profile,
            "desktop_size":self.desktop_size.map(|s| format!("{}x{}",s.w,s.h)),
            "last":self.last.map(|id|id.to_string())})
    }
}

/// Fixed command order shared by the launcher and the live desktop menus.
/// Group boundaries keep the first level short even on a laptop screen.
pub const COMMON: &[(u32, u32)] = &[
    (1280, 720),
    (1280, 800),
    (1600, 900),
    (1920, 1080),
    (1920, 1200),
    (2560, 1440),
    (2560, 1600),
    (3840, 2160),
];
pub const ULTRAWIDE: &[(u32, u32)] = &[
    (2560, 1080),
    (3440, 1440),
    (3840, 1080),
    (3840, 1600),
    (5120, 1440),
    (5120, 2160),
];
pub const PORTRAIT: &[(u32, u32)] = &[
    (1080, 1920),
    (1200, 1920),
    (1440, 2560),
    (1600, 2560),
    (2160, 3840),
];

pub fn resolution_presets() -> impl Iterator<Item = Size> {
    COMMON
        .iter()
        .chain(ULTRAWIDE)
        .chain(PORTRAIT)
        .map(|&(w, h)| Size { w, h })
}

pub fn suggested_name(base: &str, sessions: &[ClusterInfo]) -> String {
    for index in 1..=sessions.len() + 1 {
        let value = if index == 1 {
            base.to_owned()
        } else {
            format!("{base} {index}")
        };
        if !sessions.iter().any(|row| row.info.name == value) {
            return value;
        }
    }
    unreachable!("more candidates than sessions")
}

pub fn session_label(row: &ClusterInfo) -> String {
    let location = match (row.owner.is_empty(), row.node.is_empty()) {
        (false, false) => format!("{} @ {}    ·    ", row.owner, row.node),
        (false, true) => format!("{}    ·    ", row.owner),
        (true, false) => format!("{}    ·    ", row.node),
        _ => String::new(),
    };
    format!(
        "{location}{} × {}    ·    {}",
        row.info.size.w,
        row.info.size.h,
        &row.info.id.to_string()[..8]
    )
}

pub fn valid_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|c| c.is_ascii_hexdigit())
}

pub fn valid_profile_id(id: &str) -> bool {
    (1..=32).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

#[derive(Debug, Default)]
pub struct History {
    entries: Vec<Profile>,
}
impl History {
    pub fn decode(bytes: &[u8], native_dir: &str) -> Self {
        let mut history = Self::default();
        if bytes.len() > MAX_BYTES {
            return history;
        }
        let Ok(data) = serde_json::from_slice::<Value>(bytes) else {
            return history;
        };
        if let Some(items) = data["recent"].as_array() {
            for item in items.iter().take(LIMIT).rev() {
                if let Some(ssh) = item["ssh"].as_bool()
                    && let Some(e) = Profile::decode(item, ssh, native_dir)
                {
                    history.remember(e);
                }
            }
        } else {
            // 0.1 and 0.2 stored the two tabs and one global last selection.
            let active = data["ssh"].as_bool().unwrap_or(false);
            for ssh in [!active, active] {
                let tab = if ssh { "openssh" } else { "native" };
                if let Some(mut e) = Profile::decode(&data[tab], ssh, native_dir) {
                    if ssh == active {
                        e.last = data["last"].as_str().and_then(|s| s.parse().ok());
                    }
                    history.remember(e);
                }
            }
        }
        history
    }

    pub fn entries(&self) -> &[Profile] {
        &self.entries
    }

    pub fn drafts(&self, native_dir: &str) -> [Profile; 2] {
        [false, true].map(|ssh| {
            self.entries
                .iter()
                .find(|e| e.ssh == ssh)
                .cloned()
                .unwrap_or_else(|| Profile::blank(ssh, native_dir))
        })
    }

    pub fn remember(&mut self, p: Profile) {
        self.entries
            .retain(|e| !e.matches(&p) || (!e.user.is_empty() && e.user != p.user));
        self.entries.insert(0, p);
        self.entries.truncate(LIMIT);
    }

    pub fn encode(&self) -> serde_json::Result<Vec<u8>> {
        let selected = self.entries.first();
        let entry = |ssh| {
            self.entries
                .iter()
                .find(|p| p.ssh == ssh)
                .map(Profile::encode)
        };
        serde_json::to_vec_pretty(&json!({
            "ssh":selected.is_some_and(|p|p.ssh),
            "native":entry(false),"openssh":entry(true),
            "last":selected.and_then(|p|p.last).map(|id|id.to_string()),
            "recent":self.entries.iter().map(Profile::encode).collect::<Vec<_>>(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggested_names_preserve_user_choices_and_labels_identify_duplicates() {
        let entry = |id, name: &str| ClusterInfo {
            info: xb_protocol::control::Info {
                id: Id([id; 16]),
                name: name.into(),
                size: Size { w: 1920, h: 1080 },
                epoch: 0,
                live: true,
                busy: false,
            },
            node: "cad01".into(),
            owner: "anna".into(),
            viewers: 0,
            endpoint: String::new(),
        };
        let rows = [
            entry(1, "我的桌面"),
            entry(2, "我的桌面"),
            entry(3, "我的桌面 2"),
        ];
        assert_eq!(suggested_name("我的桌面", &rows), "我的桌面 3");
        assert_eq!(suggested_name("Desk", &rows), "Desk");
        assert_ne!(session_label(&rows[0]), session_label(&rows[1]));
        assert!(session_label(&rows[1]).contains("anna @ cad01"));
        assert!(session_label(&rows[1]).contains("02020202"));
    }

    #[test]
    fn resolution_presets_are_unique_valid_and_persist_by_site() {
        let mut site = Profile::blank(false, "");
        site.host = "example".into();
        let mut seen = std::collections::BTreeSet::new();
        for size in resolution_presets() {
            assert!(seen.insert((size.w, size.h)));
            site.desktop_size = Some(size);
            assert_eq!(
                Profile::decode(&site.encode(), false, ""),
                Some(site.clone())
            );
        }
        let widths: Vec<_> = ULTRAWIDE
            .iter()
            .filter_map(|&(w, h)| (h == 1440).then_some(w))
            .collect();
        assert_eq!(widths, [3440, 5120]);
        assert!(PORTRAIT.contains(&(1440, 2560)));
        let mut bad = site.encode();
        bad["desktop_size"] = "invalid".into();
        assert!(
            Profile::decode(&bad, false, "")
                .unwrap()
                .desktop_size
                .is_none()
        );
    }

    #[test]
    fn migrates_both_tabs_without_copying_unknown_fields() {
        let id = Id([0xa7; 16]);
        let old = json!({"ssh":true,"native":{"host":"one","jump":"ignored"},
            "openssh":{"host":"two","jump":"via","config":"profile.json","ticket":"do-not-save"},
            "last":id.to_string(),"password":"do-not-save"});
        let h = History::decode(old.to_string().as_bytes(), "cert");
        let [direct, ssh] = h.drafts("other");
        assert_eq!(direct.config, "cert");
        assert!(direct.jump.is_empty());
        assert_eq!(direct.last, None);
        assert_eq!(direct.file_mbps, None);
        assert_eq!(ssh.last, Some(id));
        assert_eq!(ssh.jump, "via");
        let bytes = h.encode().unwrap();
        assert!(!std::str::from_utf8(&bytes).unwrap().contains("do-not-save"));
        assert_eq!(History::decode(&bytes, "other").entries(), h.entries());
    }

    #[test]
    fn bookmarks_distinguish_routes_users_and_devices() {
        let mut h = History::default();
        let mut p = Profile::blank(false, "cert A");
        p.host = "desk".into();
        h.remember(p.clone());
        p.config = "cert B".into();
        h.remember(p.clone());
        p.ssh = true;
        h.remember(p.clone());
        p.jump = "via".into();
        h.remember(p.clone());
        p.window = 6;
        p.file_mbps = Some(6);
        p.last = Some(Id([7; 16]));
        h.remember(p.clone());
        assert_eq!(h.entries().len(), 4);
        assert_eq!(h.entries()[0], p);
        for n in 1..=20 {
            p.host = format!("server-{n}");
            h.remember(p.clone());
        }
        assert_eq!(h.entries().len(), LIMIT);
        assert_eq!(h.entries().first().unwrap().host, "server-20");
        assert_eq!(h.entries().last().unwrap().host, "server-13");
    }

    #[test]
    fn per_connection_file_limit_preserves_inherit_and_unlimited() {
        let old = json!({"recent":[
            {"ssh":false,"host":"one","file_mbps":0},
            {"ssh":true,"host":"one","file_mbps":6},
            {"ssh":true,"host":"two","file_mbps":65536},
            {"ssh":true,"host":"three","file_mbps":-2},
            {"ssh":true,"host":"also","file_mbps":"12"}
        ]});
        let h = History::decode(old.to_string().as_bytes(), "");
        let limits: Vec<_> = h.entries().iter().map(|s| s.file_mbps).collect();
        assert_eq!(limits, [Some(0), Some(6), None, None, None]);
        assert_eq!(
            History::decode(&h.encode().unwrap(), "").entries(),
            h.entries()
        );
    }

    #[test]
    fn rejects_malformed_labels_and_limits_local_preferences() {
        let bad = json!({"recent":[{"ssh":true,"host":"a\tb"},
            {"ssh":false,"host":"ok","config":"\0hidden"},
            {"ssh":true,"host":"good","window":300,"paint_full":true,"desktop_profile":"../bad","last":"?"},
            {"ssh":false,"host":"eda","desktop_profile":"light-eda"},
            {"ssh":false,"host":"auto-host","desktop_profile":"auto"}]});
        let h = History::decode(bad.to_string().as_bytes(), "");
        assert_eq!(h.entries().len(), 3);
        assert_eq!(h.entries()[0].host, "good");
        assert_eq!(h.entries()[0].window, DEFAULT_WINDOW);
        assert!(h.entries()[0].paint_full);
        assert!(h.entries()[0].desktop_profile.is_empty());
        assert!(h.entries()[0].last.is_none());
        assert_eq!(h.entries()[1].desktop_profile, "light-eda");
        assert!(h.entries()[2].desktop_profile.is_empty());
        assert_eq!(
            History::decode(&h.encode().unwrap(), "").entries(),
            h.entries()
        );
        assert!(History::decode(b"{", "").entries().is_empty());
        assert!(
            History::decode(&vec![0; MAX_BYTES + 1], "")
                .entries()
                .is_empty()
        );
        assert!(
            History::decode(&History::default().encode().unwrap(), "")
                .entries()
                .is_empty()
        );
    }
}
