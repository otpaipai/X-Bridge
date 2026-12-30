//! Resolve local launcher preferences without storing login secrets in profiles.
use crate::{
    connection::{Connection, NativeMode, address, host_port, native_host_port},
    profiles::{History, Profile, valid_id},
};
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};
use xb_transport::ClientEndpoint;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Login {
    Ssh,
    Password,
    Device,
    Certificate,
}

#[test]
fn quic_launcher_site_preserves_protocol_and_ipv6() -> Result<()> {
    let mut site = Profile::blank(false, "");
    site.host = "quic://[::1]".into();
    site.user = "test".into();
    let conn = connection(&site, Login::Password, None, "temporary".into())?;
    assert!(conn.endpoint.uses_quic());
    assert_eq!(conn.endpoint.native_address(), Some("[::1]:14500"));
    assert!(host_port(&site.host, 22).is_err());
    Ok(())
}

pub fn certs_ready(dir: &str) -> bool {
    !dir.is_empty()
        && ["ca.pem", "client.pem", "client.key"]
            .into_iter()
            .all(|file| Path::new(dir).join(file).is_file())
}

pub fn device_dir(site: &Profile, root: Option<&Path>) -> Option<PathBuf> {
    let id = site.device_id.as_ref().filter(|id| valid_id(id))?;
    let dir = root?.join(id);
    (site.server_fp.is_some()
        && dir.join("client.pem").is_file()
        && dir.join("client.key").is_file())
    .then_some(dir)
}

pub fn login_kind(site: &Profile, root: Option<&Path>, force_password: bool) -> Login {
    if site.ssh {
        Login::Ssh
    } else if force_password {
        Login::Password
    } else if site.device_id.is_some() {
        if site.remember_device && device_dir(site, root).is_some() {
            Login::Device
        } else {
            Login::Password
        }
    } else if certs_ready(&site.config) {
        Login::Certificate
    } else {
        Login::Password
    }
}

pub fn connection(
    site: &Profile,
    mode: Login,
    root: Option<&Path>,
    password: String,
) -> Result<Connection> {
    ensure!(!site.host.is_empty(), "enter a server address");
    let mut endpoint = ClientEndpoint {
        file_mbps: site.file_mbps,
        ..Default::default()
    };
    if mode == Login::Ssh {
        endpoint.ssh = Some(site.host.clone());
        if !site.config.is_empty() {
            if site.config.to_ascii_lowercase().ends_with(".json") {
                endpoint.ssh_profile = Some(site.config.clone().into());
            } else {
                endpoint.ssh_config = Some(site.config.clone().into());
            }
        }
        endpoint.jump = (!site.jump.is_empty()).then(|| site.jump.clone());
    } else {
        let (host, port) = native_host_port(&site.host)?;
        let target = address(host, port);
        NativeMode::split(&site.host)
            .0
            .select(&mut endpoint, target);
        let dir = Path::new(&site.config);
        if mode == Login::Certificate {
            endpoint.ca = Some(dir.join("ca.pem"));
            endpoint.cert = Some(dir.join("client.pem"));
            endpoint.key = Some(dir.join("client.key"));
        } else {
            if let Some(fp) = &site.server_fp {
                endpoint.server_fingerprint = Some(fp.clone());
            } else if !site.config.is_empty() && dir.join("ca.pem").is_file() {
                endpoint.ca = Some(dir.join("ca.pem"));
            }
            if mode == Login::Device {
                let device = device_dir(site, root).context("device certificate unavailable")?;
                endpoint.cert = Some(device.join("client.pem"));
                endpoint.key = Some(device.join("client.key"));
            }
        }
    }
    let mut connection = Connection::from(endpoint);
    connection.ssh_host_fp = site.ssh_host_fp.clone();
    if mode == Login::Password || (mode == Login::Ssh && !password.is_empty()) {
        connection.password(site.user.clone(), password)?;
    }
    Ok(connection)
}

/// For a peer with a different TLS certificate (or an SSH entry point),
/// prefer a saved device for this account on the exact advertised endpoint.
pub fn known_peer(
    history: &History,
    endpoint: &str,
    user: &str,
    root: Option<&Path>,
) -> Option<Connection> {
    let (remote, port) = native_host_port(endpoint).ok()?;
    history.entries().iter().find_map(|site| {
        if site.ssh || site.user != user || user.is_empty() {
            return None;
        }
        let (host, p) = native_host_port(&site.host).ok()?;
        if p != port || !host.eq_ignore_ascii_case(remote) {
            return None;
        }
        let mode = login_kind(site, root, false);
        if !matches!(mode, Login::Device | Login::Certificate) {
            return None;
        }
        connection(site, mode, root, String::new()).ok()
    })
}

pub fn paired_profile(
    ssh: &Profile,
    port: u16,
    server_fp: String,
    id: &str,
    native_dir: &str,
) -> Result<Profile> {
    // A portable profile may use a local alias that DNS cannot resolve.
    let json = if ssh.config.to_ascii_lowercase().ends_with(".json") {
        use std::io::Read;
        let file = std::fs::File::open(&ssh.config)?;
        Some(serde_json::from_reader::<_, Vec<serde_json::Value>>(
            file.take(256 * 1024),
        )?)
    } else {
        None
    };
    let host = match &json {
        Some(sites) => sites
            .iter()
            .find(|v| v["alias"].as_str() == Some(&ssh.host))
            .and_then(|v| v["host"].as_str())
            .context("unknown SSH alias")?,
        None => &ssh.host,
    };
    let destination = host.rsplit('@').next().unwrap_or_default();
    let (host, _) = host_port(destination, 22)?;
    Ok(Profile {
        host: address(host, port),
        user: ssh.user.clone(),
        server_fp: Some(server_fp),
        device_id: Some(id.into()),
        window: ssh.window,
        file_mbps: ssh.file_mbps,
        paint_full: ssh.paint_full,
        desktop_size: ssh.desktop_size,
        ..Profile::blank(false, native_dir)
    })
}

#[test]
fn native_transport_preferences_keep_the_site_account_and_trust() -> Result<()> {
    let mut site = Profile::blank(false, "");
    site.host = "Desk".into();
    site.user = "test".into();
    site.server_fp = Some(format!("sha256:{}", "a".repeat(64)));
    site.device_id = Some("b".repeat(64));
    let mut history = History::default();
    for (addr, mode) in [
        ("Desk", NativeMode::Auto),
        ("tcp://desk:14500", NativeMode::Tcp),
        ("quic://desk", NativeMode::Quic),
        ("auto://Desk:14500", NativeMode::Auto),
    ] {
        let mut other = site.clone();
        other.host = addr.into();
        assert!(other.matches(&site));
        let conn = connection(&other, Login::Password, None, "test-only".into())?;
        assert_eq!(conn.endpoint.uses_quic(), mode == NativeMode::Quic);
        assert_eq!(conn.endpoint.uses_auto(), mode == NativeMode::Auto);
        assert_eq!(conn.endpoint.server_fingerprint, site.server_fp);
        history.remember(other);
        assert_eq!(history.entries().len(), 1);
    }
    let mut unrelated = site.clone();
    unrelated.host = "quic://desk:14501".into();
    assert!(!unrelated.same_host(&site));
    unrelated.host = "tcp://other".into();
    assert!(!unrelated.same_host(&site));
    let nested = "auto://quic://desk";
    assert!(native_host_port(nested).is_err());
    Ok(())
}
