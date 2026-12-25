//! One in-memory login context for a desktop and its auxiliary connections.
//! Do not serialize this type or include it in diagnostics.
use crate::pairing::Pairing;
use anyhow::{Context, Result, bail, ensure};
use std::{sync::Arc, time::Duration};
use xb_protocol::{
    Size,
    control::{
        AuthState, Channel, ClusterInfo, Control, Denial, Info, LaunchCatalog, LoginRequest,
        MAX_CONTROL, Ticket,
    },
};
use xb_transport::{
    ClientEndpoint, Wire,
    portable::{SshCredential, SshHostPolicy, open_direct},
};

#[derive(Clone)]
struct Password {
    user: String,
    secret: Arc<str>,
}

#[derive(Clone)]
pub struct Connection {
    pub endpoint: ClientEndpoint,
    password: Option<Password>,
    pub ssh_host_fp: Option<String>,
    route: Option<(String, Option<String>)>,
}

pub fn host_port(address: &str, default: u16) -> Result<(&str, u16)> {
    let (host, port) = if let Some(v6) = address.strip_prefix('[') {
        let (host, suffix) = v6.split_once(']').context("unclosed IPv6 address")?;
        host.parse::<std::net::Ipv6Addr>()?;
        (
            host,
            if suffix.is_empty() {
                default
            } else {
                suffix.strip_prefix(':').context("invalid port")?.parse()?
            },
        )
    } else if address.parse::<std::net::Ipv6Addr>().is_ok() {
        (address, default)
    } else if let Some((host, port)) = address.split_once(':') {
        (host, port.parse()?)
    } else {
        (address, default)
    };
    ensure!(
        !host.is_empty()
            && port != 0
            && !host.contains(['@', '/', '\\', '[', ']'])
            && !host.chars().any(|c| c.is_control() || c.is_whitespace()),
        "invalid server address"
    );
    Ok((host, port))
}

pub fn address(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

impl From<ClientEndpoint> for Connection {
    fn from(endpoint: ClientEndpoint) -> Self {
        Self {
            endpoint,
            password: None,
            ssh_host_fp: None,
            route: None,
        }
    }
}

impl Connection {
    pub fn password(&mut self, user: String, secret: String) -> Result<()> {
        ensure!(
            !secret.is_empty()
                && secret.len() <= xb_protocol::control::MAX_PASSWORD
                && !secret.as_bytes().contains(&0),
            "invalid password length or character"
        );
        ensure!(
            !user.is_empty()
                && user.len() <= 64
                && !user.chars().any(|c| c.is_whitespace() || c.is_control()),
            "invalid user name"
        );
        self.password = Some(Password {
            user,
            secret: secret.into(),
        });
        Ok(())
    }

    pub fn route(&mut self, node: String, target_user: Option<String>) {
        self.route = Some((node, target_user));
    }

    /// TOFU can be requested explicitly by the CLI. Reconnects, including
    /// clipboard/files, are always pinned to the negotiated server.
    pub async fn login(&mut self, pair: Option<&Pairing>) -> Result<Wire> {
        let mut wire = if let (Some(host), Some(pw)) = (&self.endpoint.ssh, &self.password) {
            ensure!(
                pair.is_none()
                    && self.endpoint.jump.is_none()
                    && self.endpoint.ssh_profile.is_none()
                    && self.endpoint.ssh_config.is_none(),
                "password SSH requires a direct host without a jump or config file"
            );
            let (host, port) = host_port(host, 22)?;
            let policy = self
                .ssh_host_fp
                .clone()
                .map_or(SshHostPolicy::Prompt, SshHostPolicy::Fingerprint);
            let (wire, fp, _) = open_direct(
                host,
                port,
                &pw.user,
                SshCredential::Password(pw.secret.to_string()),
                policy,
            )
            .await?;
            self.ssh_host_fp = Some(fp);
            wire
        } else {
            ensure!(
                pair.is_none() || (self.password.is_some() && self.endpoint.tls.is_some()),
                "pairing requires TLS login"
            );
            let (mut wire, server) = self.endpoint.connect_with_server_info().await?;
            if let Some((fp, der)) = server {
                if self.endpoint.ca.is_none() {
                    self.endpoint.server_fingerprint = Some(fp.clone());
                    self.endpoint.tofu = false;
                }
                if let Some(pw) = &self.password {
                    let identity = authenticate(&mut wire, &pw.user, &pw.secret, pair).await?;
                    if let Some(device) = pair {
                        ensure!(
                            identity.paired_fingerprint.as_deref() == Some(device.fingerprint()),
                            "device registration not confirmed"
                        );
                        device.save(&fp, &der)?;
                        self.endpoint.server_fingerprint = Some(fp);
                        self.endpoint.ca = None;
                        self.endpoint.cert = Some(device.directory().join("client.pem"));
                        self.endpoint.key = Some(device.directory().join("client.key"));
                        self.password = None;
                    }
                }
            }
            wire
        };
        if let Some((node, target_user)) = &self.route {
            ensure!(
                wire.request(Control::RouteNode {
                    node: node.clone(),
                    target_user: target_user.clone()
                })
                .await?
                    == Control::Routed,
                "route not confirmed"
            );
        }
        Ok(wire)
    }

    pub async fn bind(&self, ticket: &Ticket, channel: Channel) -> Result<Wire> {
        let mut wire = self.clone().login(None).await?;
        ensure!(
            wire.request(Control::Bind(ticket.clone(), channel)).await?
                == Control::Bound(ticket.epoch, channel),
            "incorrect session binding"
        );
        Ok(wire)
    }

    /// Try only a locally trusted TLS endpoint. A catalogue entry cannot
    /// provide its own trust anchor or change the account used for a hop.
    pub async fn for_session(
        &self,
        item: &ClusterInfo,
        user: &str,
        known: Option<&Connection>,
    ) -> Result<(Self, Wire)> {
        let target = (!item.owner.is_empty() && item.owner != user).then(|| item.owner.clone());
        let destination = host_port(&item.endpoint, 14500)
            .ok()
            .map(|(host, port)| address(host, port));
        let same = destination.as_ref().is_some_and(|addr| {
            self.endpoint
                .tls
                .as_ref()
                .is_some_and(|here| here.eq_ignore_ascii_case(addr))
        });
        if !same && let Some(destination) = destination {
            let mut direct = known
                .filter(|c| {
                    c.endpoint
                        .tls
                        .as_ref()
                        .is_some_and(|host| host.eq_ignore_ascii_case(&destination))
                })
                .unwrap_or(self)
                .clone();
            if direct.endpoint.tls.is_some()
                && (direct.endpoint.ca.is_some() || direct.endpoint.server_fingerprint.is_some())
            {
                direct.endpoint.tls = Some(destination);
                direct.endpoint.file_mbps = self.endpoint.file_mbps;
                if target.is_some() {
                    direct.route(String::new(), target.clone());
                }
                let connect = async {
                    let mut wire = direct.login(None).await?;
                    if let Some(identity) = whoami(&mut wire).await? {
                        ensure!(
                            identity.authenticated && identity.user == user,
                            "different node account"
                        );
                    }
                    Ok::<_, anyhow::Error>(wire)
                };
                if let Ok(Ok(wire)) = tokio::time::timeout(Duration::from_secs(4), connect).await {
                    return Ok((direct, wire));
                }
            }
        }
        let mut gateway = self.clone();
        if target.is_some() || !same && !item.node.is_empty() {
            gateway.route(
                if same {
                    String::new()
                } else {
                    item.node.clone()
                },
                target,
            );
        }
        let wire = gateway.login(None).await?;
        Ok((gateway, wire))
    }
}

async fn authenticate(
    wire: &mut Wire,
    user: &str,
    password: &str,
    device: Option<&Pairing>,
) -> Result<AuthState> {
    let request = LoginRequest {
        user: user.into(),
        password: password.into(),
        pair: device.map(Pairing::request),
    };
    let Control::Identity(state) = wire.request(Control::Authenticate(request)).await? else {
        bail!("expected login response");
    };
    ensure!(
        state.authenticated && state.user == user,
        "login was not confirmed"
    );
    Ok(state)
}

// Only unsupported requests fall back. A denial of access, malformed reply or
// broken transport must never be confused with a legacy single-node service.
async fn optional(wire: &mut Wire, request: Control) -> Result<Option<Control>> {
    wire.control(request).await?;
    match Control::decode(&wire.read(MAX_CONTROL).await?)? {
        Control::Denied(Denial::Protocol) => Ok(None),
        Control::Denied(reason) => bail!("{reason}"),
        response => Ok(Some(response)),
    }
}

pub async fn whoami(wire: &mut Wire) -> Result<Option<AuthState>> {
    match optional(wire, Control::WhoAmI).await? {
        None => Ok(None),
        Some(Control::Identity(state)) => Ok(Some(state)),
        _ => bail!("expected identity"),
    }
}

pub async fn cluster(wire: &mut Wire, all_users: bool) -> Result<Vec<ClusterInfo>> {
    match optional(wire, Control::ListCluster { all_users }).await? {
        Some(Control::ClusterSessions(items)) => Ok(items),
        None => {
            let Control::Sessions(sessions) = wire.request(Control::List).await? else {
                bail!("expected session list")
            };
            Ok(sessions
                .into_iter()
                .map(|info| ClusterInfo {
                    info,
                    owner: String::new(),
                    node: String::new(),
                    endpoint: String::new(),
                    viewers: 0,
                })
                .collect())
        }
        _ => bail!("expected cluster session list"),
    }
}

pub async fn catalog(wire: &mut Wire) -> Result<LaunchCatalog> {
    let Control::Catalog(cat) = wire.request(Control::ListCatalog).await? else {
        bail!("expected launch catalog");
    };
    Ok(cat)
}

pub async fn create_desktop(
    wire: &mut Wire,
    name: String,
    size: Option<Size>,
    profile: Option<String>,
) -> Result<Info> {
    let profile = profile.filter(|p| !p.is_empty() && p != "auto");
    let request = match (profile, size) {
        (Some(p), size) => Control::CreateDesktop {
            name,
            size,
            profile: Some(p),
        },
        (None, Some(sz)) => Control::CreateSized(name, sz),
        (None, None) => Control::Create(name),
    };
    let Control::Details(s) = wire.request(request).await? else {
        bail!("expected new session");
    };
    Ok(s)
}
