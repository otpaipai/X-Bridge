//! OS NSS (NIS/LDAP/SSSD) account discovery and administrator shadow RBAC.
use super::authorized_dir_for_home;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, fs, os::unix::fs::MetadataExt, path::PathBuf, process::Stdio};
use xb_protocol::control::Denial;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NssAccount {
    pub uid: u32,
    pub gid: u32,
    pub user: String,
    pub home: PathBuf,
    #[serde(default = "default_shell")]
    pub shell: PathBuf,
    #[serde(default)]
    pub groups: BTreeSet<String>,
    #[serde(default = "default_channel")]
    pub channel: String,
}

fn default_channel() -> String {
    "default".to_owned()
}

fn default_shell() -> PathBuf {
    PathBuf::from("/bin/bash")
}

impl NssAccount {
    pub fn is_admin(&self, admin_groups: &BTreeSet<String>) -> bool {
        self.groups.iter().any(|g| admin_groups.contains(g))
    }

    pub fn authorized_clients_dir(&self) -> PathBuf {
        authorized_dir_for_home(&self.home)
    }
}

pub fn validate_username(user: &str) -> Result<()> {
    ensure!(
        !user.is_empty()
            && user.len() <= 64
            && !user.starts_with('-')
            && !user.chars().any(|c| c.is_control() || c.is_whitespace())
            && !user.contains([':', '/', '\\', '\0']),
        "invalid account name"
    );
    Ok(())
}

/// Optional rootless test override or static account directory; falls back to OS NSS
/// (`getent passwd` + `id -Gn`, which natively queries local files, NIS, LDAP, and SSSD).
#[derive(Clone, Default)]
pub struct AccountDirectory {
    override_file: Option<PathBuf>,
    shared_auth_root: Option<PathBuf>,
}

impl AccountDirectory {
    pub fn with_shared_auth(
        override_file: Option<PathBuf>,
        shared_auth_root: Option<PathBuf>,
    ) -> Result<Self> {
        if let Some(path) = &override_file {
            ensure!(
                path.is_absolute(),
                "--accounts-file must be an absolute path"
            );
            let m = fs::symlink_metadata(path)?;
            ensure!(
                m.is_file() && m.mode() & 0o022 == 0,
                "--accounts-file must be a private regular file"
            );
        }
        Ok(Self {
            override_file,
            shared_auth_root,
        })
    }

    pub fn list_known_accounts(&self) -> Result<Vec<NssAccount>> {
        if let Some(path) = &self.override_file {
            let list: Vec<NssAccount> = serde_json::from_slice(&fs::read(path)?)?;
            return Ok(list);
        }
        // In OS NSS mode without enumerating an entire 50,000-user LDAP directory,
        // discover accounts that currently have an active /run/xbridge-<uid> runtime dir,
        // a paired device directory under shared_auth_root/<uid>, or are the current owner.
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        if let Ok(me) = current_os_account() {
            seen.insert(me.uid);
            out.push(me);
        }
        if let Ok(entries) = fs::read_dir("/run") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if let Some(uid_str) = name.to_str().and_then(|s| s.strip_prefix("xbridge-"))
                    && let Ok(uid) = uid_str.parse::<u32>()
                    && uid != 0
                    && seen.insert(uid)
                    && let Ok(acct) = resolve_os_uid(uid)
                {
                    out.push(acct);
                }
            }
        }
        if let Some(auth_root) = &self.shared_auth_root
            && let Ok(entries) = fs::read_dir(auth_root)
        {
            for entry in entries.flatten() {
                if let Some(uid_str) = entry.file_name().to_str()
                    && let Ok(uid) = uid_str.parse::<u32>()
                    && uid != 0
                    && seen.insert(uid)
                    && let Ok(acct) = resolve_os_uid(uid)
                {
                    out.push(acct);
                }
            }
        }
        Ok(out)
    }

    pub fn resolve_user(&self, user: &str) -> Result<NssAccount> {
        validate_username(user)?;
        if let Some(path) = &self.override_file {
            let list: Vec<NssAccount> = serde_json::from_slice(&fs::read(path)?)?;
            return list
                .into_iter()
                .find(|a| a.user == user)
                .context("account not found");
        }
        resolve_os_user(user)
    }
}

pub fn current_os_account() -> Result<NssAccount> {
    resolve_os_uid(crate::uid())
}

pub fn resolve_os_uid(uid: u32) -> Result<NssAccount> {
    let out = std::process::Command::new("/usr/bin/getent")
        .env_clear()
        .args(["passwd", "--", &uid.to_string()])
        .stdin(Stdio::null())
        .output()
        .context("invoking getent passwd")?;
    ensure!(out.status.success(), "UID {uid} not found in NSS");
    parse_passwd_line(std::str::from_utf8(&out.stdout)?)
}

pub fn resolve_os_user(user: &str) -> Result<NssAccount> {
    validate_username(user)?;
    let out = std::process::Command::new("/usr/bin/getent")
        .env_clear()
        .args(["passwd", "--", user])
        .stdin(Stdio::null())
        .output()
        .context("invoking getent passwd")?;
    ensure!(out.status.success(), "user '{user}' not found in NSS");
    parse_passwd_line(std::str::from_utf8(&out.stdout)?)
}

fn parse_passwd_line(text: &str) -> Result<NssAccount> {
    let line = text.lines().next().context("empty passwd entry")?.trim();
    let parts: Vec<&str> = line.split(':').collect();
    ensure!(parts.len() >= 7, "malformed NSS passwd entry");
    let user = parts[0].to_owned();
    validate_username(&user)?;
    let uid: u32 = parts[2].parse().context("invalid NSS UID")?;
    let gid: u32 = parts[3].parse().context("invalid NSS GID")?;
    let home = PathBuf::from(parts[5]);
    let raw_shell = PathBuf::from(parts[6].trim());
    let shell = if !parts[6].trim().is_empty() && raw_shell.is_file() {
        raw_shell
    } else {
        default_shell()
    };
    let groups_out = std::process::Command::new("/usr/bin/id")
        .env_clear()
        .args(["-Gn", "--", &user])
        .stdin(Stdio::null())
        .output()
        .context("invoking id -Gn")?;
    let mut groups = BTreeSet::new();
    if groups_out.status.success()
        && let Ok(names) = std::str::from_utf8(&groups_out.stdout)
    {
        for g in names.split_whitespace() {
            groups.insert(g.to_owned());
        }
    }
    Ok(NssAccount {
        uid,
        gid,
        user,
        home,
        shell,
        groups,
        channel: default_channel(),
    })
}

/// Core HPC RBAC policy:
/// - Any user can access their own sessions (`caller.user == target.user`).
/// - A member of `admin_groups` can shadow any regular user's sessions.
/// - An administrator can NEVER access `root` or ANOTHER administrator's sessions!
pub fn check_admin_shadow_policy(
    caller: &NssAccount,
    target: &NssAccount,
    admin_groups: &BTreeSet<String>,
) -> std::result::Result<(), Denial> {
    if caller.user == target.user {
        return Ok(());
    }
    if !caller.is_admin(admin_groups) {
        eprintln!(
            "AUDIT DENY user={} target={} reason=caller_not_admin",
            caller.user, target.user
        );
        return Err(Denial::Forbidden);
    }
    if target.uid == 0 || target.user == "root" || target.is_admin(admin_groups) {
        eprintln!(
            "AUDIT DENY admin={} target={} reason=target_is_admin_or_root",
            caller.user, target.user
        );
        return Err(Denial::Forbidden);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rbac_allows_admin_to_regular_user_but_blocks_admin_to_admin_and_root() {
        let admin_groups = BTreeSet::from(["xbridge-admins".to_owned()]);
        let mk = |uid: u32, user: &str, groups: &[&str]| NssAccount {
            uid,
            gid: uid,
            user: user.to_owned(),
            home: PathBuf::from(format!("/home/{user}")),
            shell: default_shell(),
            groups: groups.iter().map(|s| (*s).to_owned()).collect(),
            channel: "default".into(),
        };
        let alice = mk(1001, "alice", &["eda"]);
        let bob = mk(1002, "bob", &["eda"]);
        let admin1 = mk(2001, "admin_wang", &["eda", "xbridge-admins"]);
        let admin2 = mk(2002, "admin_li", &["xbridge-admins"]);
        let root = mk(0, "root", &["root"]);

        assert_eq!(
            check_admin_shadow_policy(&alice, &alice, &admin_groups),
            Ok(())
        );
        assert_eq!(
            check_admin_shadow_policy(&admin1, &admin1, &admin_groups),
            Ok(())
        );
        assert_eq!(
            check_admin_shadow_policy(&alice, &bob, &admin_groups),
            Err(Denial::Forbidden)
        );
        assert_eq!(
            check_admin_shadow_policy(&alice, &admin1, &admin_groups),
            Err(Denial::Forbidden)
        );
        assert_eq!(
            check_admin_shadow_policy(&admin1, &alice, &admin_groups),
            Ok(())
        );
        assert_eq!(
            check_admin_shadow_policy(&admin1, &bob, &admin_groups),
            Ok(())
        );
        assert_eq!(
            check_admin_shadow_policy(&admin1, &admin2, &admin_groups),
            Err(Denial::Forbidden)
        );
        assert_eq!(
            check_admin_shadow_policy(&admin2, &admin1, &admin_groups),
            Err(Denial::Forbidden)
        );
        assert_eq!(
            check_admin_shadow_policy(&admin1, &root, &admin_groups),
            Err(Denial::Forbidden)
        );
    }
}
