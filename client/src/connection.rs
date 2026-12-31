//! One in-memory login context for a desktop and its auxiliary connections.
//! Do not serialize this type or include it in diagnostics.
use crate::pairing::Pairing;
use anyhow::{Context, Result, bail, ensure};
use std::{sync::Arc, time::Duration};
use xb_protocol::{
    Size,
    control::{
        AuthState, CanvasLimits, Channel, ClusterInfo, Control, Denial, DesktopInfo, DlpPolicy,
        FEAT_DESKTOP_INFO, FEAT_MFA_DLP, Id, Info, LaunchCatalog, LoginRequest,
        MAX_CHALLENGE_RESPONSE, MAX_CONTROL, Ticket,
    },
};
use xb_transport::{
    ClientEndpoint, ProtocolFailure, Wire,
    portable::{SshCredential, SshHostPolicy, SshInteractiveChallenge, SshPrompter, open_direct},
};

/// Maximum interactive PAM / 2FA challenge rounds accepted for a single login.
pub const MAX_MFA_ROUNDS: usize = 6;

/// One interactive authentication prompt (PAM 2FA / OTP, SSH
/// `keyboard-interactive`, or encrypted SSH private-key passphrase).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MfaChallenge {
    pub header: String,
    pub info: String,
    pub prompt: String,
    pub echo: bool,
}

/// Blocking callback answering one [`MfaChallenge`]. Returning `Ok(None)`
/// cancels authentication. Always invoked on a blocking thread via
/// `tokio::task::spawn_blocking`.
pub type MfaPrompter = Arc<dyn Fn(&MfaChallenge) -> Result<Option<String>> + Send + Sync>;

/// Bridge a generic [`MfaPrompter`] to `xb_transport::portable::SshPrompter`
/// for SSH `keyboard-interactive` OTP prompts and encrypted SSH private-key
/// passphrases.
pub fn ssh_prompter(prompter: MfaPrompter) -> SshPrompter {
    Arc::new(move |challenge: SshInteractiveChallenge| {
        let mut answers = Vec::with_capacity(challenge.prompts.len());
        for (prompt, echo) in challenge.prompts {
            let prompt = if prompt.trim().is_empty() {
                "Response: ".to_owned()
            } else {
                prompt
            };
            let item = MfaChallenge {
                header: challenge.name.clone(),
                info: challenge.instructions.clone(),
                prompt,
                echo,
            };
            match prompter(&item)? {
                Some(answer) => answers.push(answer),
                None => bail!("multi-factor authentication cancelled"),
            }
        }
        Ok(answers)
    })
}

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
    mfa_prompter: Option<MfaPrompter>,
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

/// A plain launcher address prefers QUIC. Explicit prefixes also persist
/// the chosen transport in the existing per-site address field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeMode {
    Auto,
    Tcp,
    Quic,
}

impl NativeMode {
    pub fn split(value: &str) -> (Self, &str) {
        if let Some(addr) = value.strip_prefix("tcp://") {
            (Self::Tcp, addr)
        } else if let Some(addr) = value.strip_prefix("quic://") {
            (Self::Quic, addr)
        } else {
            (Self::Auto, value.strip_prefix("auto://").unwrap_or(value))
        }
    }

    pub fn prefix(self) -> &'static str {
        match self {
            Self::Auto => "",
            Self::Tcp => "tcp://",
            Self::Quic => "quic://",
        }
    }

    pub fn select(self, endpoint: &mut ClientEndpoint, addr: String) {
        endpoint.tls = None;
        endpoint.auto = None;
        endpoint.quic = None;
        match self {
            Self::Auto => endpoint.auto = Some(addr),
            Self::Tcp => endpoint.tls = Some(addr),
            Self::Quic => endpoint.quic = Some(addr),
        }
    }
}

pub(crate) fn native_host_port(value: &str) -> Result<(&str, u16)> {
    host_port(NativeMode::split(value).1, xb_transport::DEFAULT_TLS_PORT)
}

impl From<ClientEndpoint> for Connection {
    fn from(endpoint: ClientEndpoint) -> Self {
        Self {
            endpoint,
            password: None,
            ssh_host_fp: None,
            route: None,
            mfa_prompter: None,
        }
    }
}

impl Connection {
    pub fn set_mfa_prompter(&mut self, prompter: impl Into<Option<MfaPrompter>>) {
        self.mfa_prompter = prompter.into();
    }

    pub fn mfa_prompter(&self) -> Option<&MfaPrompter> {
        self.mfa_prompter.as_ref()
    }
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
            let credential = match &self.mfa_prompter {
                Some(prompter) => SshCredential::PasswordMfa {
                    password: pw.secret.to_string(),
                    prompter: ssh_prompter(Arc::clone(prompter)),
                },
                None => SshCredential::Password(pw.secret.to_string()),
            };
            let (wire, fp, _) = open_direct(host, port, &pw.user, credential, policy).await?;
            self.ssh_host_fp = Some(fp);
            wire
        } else {
            ensure!(
                pair.is_none()
                    || (self.password.is_some() && self.endpoint.native_address().is_some()),
                "pairing requires TLS login"
            );
            let (mut wire, server) = self.endpoint.connect_with_server_info().await?;
            if let Some((fp, der)) = server {
                if self.endpoint.ca.is_none() {
                    self.endpoint.server_fingerprint = Some(fp.clone());
                    self.endpoint.tofu = false;
                }
                if let Some(pw) = &self.password {
                    let identity = authenticate(
                        &mut wire,
                        &pw.user,
                        &pw.secret,
                        pair,
                        self.mfa_prompter.as_ref(),
                    )
                    .await
                    .map_err(|e| {
                        if pair.is_some() {
                            crate::pairing::pairing_error(e)
                        } else {
                            e
                        }
                    })?;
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
        let destination = native_host_port(&item.endpoint)
            .ok()
            .map(|(host, port)| address(host, port));
        let same = destination.as_ref().is_some_and(|addr| {
            self.endpoint
                .native_address()
                .is_some_and(|here| here.eq_ignore_ascii_case(addr))
        });
        if !same && let Some(destination) = destination {
            let mut direct = known
                .filter(|c| {
                    c.endpoint
                        .native_address()
                        .is_some_and(|host| host.eq_ignore_ascii_case(&destination))
                })
                .unwrap_or(self)
                .clone();
            if direct.endpoint.native_address().is_some()
                && (direct.endpoint.ca.is_some() || direct.endpoint.server_fingerprint.is_some())
            {
                // Only a local profile or an explicit CLI selection chooses
                // the transport. Keep that selection across direct hops.
                let mode = if direct.endpoint.uses_quic() {
                    NativeMode::Quic
                } else if direct.endpoint.uses_auto() {
                    NativeMode::Auto
                } else {
                    NativeMode::Tcp
                };
                mode.select(&mut direct.endpoint, destination);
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

pub async fn authenticate(
    wire: &mut Wire,
    user: &str,
    password: &str,
    device: Option<&Pairing>,
    prompter: Option<&MfaPrompter>,
) -> Result<AuthState> {
    let request = LoginRequest {
        user: user.into(),
        password: password.into(),
        pair: device.map(Pairing::request),
    };
    let mut response = wire.request(Control::Authenticate(request)).await?;
    for round in 0..=MAX_MFA_ROUNDS {
        match response {
            Control::Identity(state) => {
                ensure!(
                    state.authenticated && state.user == user,
                    "login was not confirmed"
                );
                return Ok(state);
            }
            Control::AuthChallenge {
                token,
                prompt,
                echo,
                info,
            } => {
                if round == MAX_MFA_ROUNDS {
                    bail!("multi-factor authentication exceeded {MAX_MFA_ROUNDS} rounds");
                }
                let Some(prompter) = prompter else {
                    bail!("server requires multi-factor authentication");
                };
                let challenge = MfaChallenge {
                    header: String::new(),
                    info,
                    prompt,
                    echo,
                };
                let cb = Arc::clone(prompter);
                let answer = tokio::task::spawn_blocking(move || cb(&challenge))
                    .await
                    .context("multi-factor authentication prompt task failed")??;
                let Some(answer) = answer else {
                    bail!("multi-factor authentication cancelled");
                };
                ensure!(
                    answer.len() <= MAX_CHALLENGE_RESPONSE && !answer.as_bytes().contains(&0),
                    "invalid authentication challenge response"
                );
                response = wire
                    .request(Control::AuthRespond {
                        token,
                        response: answer,
                    })
                    .await?;
            }
            _ => bail!("expected login response"),
        }
    }
    unreachable!()
}

/// Query the server's active DLP policy when `FEAT_MFA_DLP` was negotiated,
/// falling back gracefully to `DlpPolicy::default()` against 0.6–0.8 servers.
pub async fn query_policy(wire: &mut Wire) -> Result<DlpPolicy> {
    if !wire.negotiated().has(FEAT_MFA_DLP) {
        return Ok(DlpPolicy::default());
    }
    wire.control(Control::QueryPolicy).await?;
    match Control::decode(&wire.read(MAX_CONTROL).await?)? {
        Control::Policy(policy) => Ok(policy),
        Control::Denied(Denial::Protocol) => Ok(DlpPolicy::default()),
        Control::Denied(reason) => Err(anyhow::Error::new(ProtocolFailure::Denied(reason))),
        _ => bail!("expected DLP policy response"),
    }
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

async fn query_desktop(wire: &mut Wire, id: Option<Id>) -> Result<Option<Control>> {
    if !wire.negotiated().has(FEAT_DESKTOP_INFO) {
        return Ok(None);
    }
    wire.control(Control::QueryDesktop(id)).await?;
    match Control::decode(&wire.read(MAX_CONTROL).await?)? {
        Control::Denied(Denial::Protocol | Denial::Unavailable | Denial::Forbidden) => Ok(None),
        Control::Denied(reason) => Err(anyhow::Error::new(ProtocolFailure::Denied(reason))),
        reply => Ok(Some(reply)),
    }
}

pub async fn canvas_limits(wire: &mut Wire) -> Result<Option<CanvasLimits>> {
    match query_desktop(wire, None).await? {
        None => Ok(None),
        Some(Control::Canvas(limits)) => Ok(Some(limits)),
        _ => bail!("unexpected launch limits"),
    }
}

pub async fn desktop_info(wire: &mut Wire, id: Id) -> Result<Option<DesktopInfo>> {
    match query_desktop(wire, Some(id)).await? {
        None => Ok(None),
        Some(Control::DesktopDetails(d)) if d.id == id => Ok(Some(d)),
        _ => bail!("unexpected desktop details"),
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
    let Control::Details(s) = wire.request(request).await.map_err(|e| {
        if xb_transport::as_denial(&e) == Some(Denial::Unavailable) {
            e.context("desktop did not start. Check the selected X11 desktop, xstartup foreground command (exec xterm), and xbridge service journal")
        } else {e}
    })? else {
        bail!("expected new session");
    };
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use xb_protocol::control::{ClipboardPolicy, FilePolicy, Requirements};

    fn ok_identity(user: &str) -> AuthState {
        AuthState {
            authenticated: true,
            user: user.into(),
            is_admin: false,
            paired_fingerprint: None,
        }
    }

    async fn run_mfa_rounds(rounds: usize) -> Result<AuthState> {
        let (a, b) = tokio::io::duplex(8192);
        let mut client = Wire::new(a);
        let mut server = Wire::new(b);
        let seen = Arc::new(Mutex::new(Vec::<MfaChallenge>::new()));
        let seen_cb = Arc::clone(&seen);
        let prompter: MfaPrompter = Arc::new(move |c| {
            let mut log = seen_cb.lock().unwrap();
            let idx = log.len() + 1;
            log.push(c.clone());
            Ok(Some(format!("ans-{idx}")))
        });

        let server_task = async {
            let Control::Authenticate(req) = server.recv().await? else {
                bail!("expected Authenticate");
            };
            assert_eq!(req.user, "alice");
            assert_eq!(req.password, "pw");
            for r in 1..=rounds {
                server
                    .control(Control::AuthChallenge {
                        token: format!("tok-{r}"),
                        prompt: format!("Prompt {r}: "),
                        echo: r % 2 == 1,
                        info: format!("Banner round {r}"),
                    })
                    .await?;
                let Control::AuthRespond { token, response } = server.recv().await? else {
                    bail!("expected AuthRespond for round {r}");
                };
                assert_eq!(token, format!("tok-{r}"));
                assert_eq!(response, format!("ans-{r}"));
            }
            server
                .control(Control::Identity(ok_identity("alice")))
                .await?;
            Ok::<_, anyhow::Error>(())
        };

        let client_task = authenticate(&mut client, "alice", "pw", None, Some(&prompter));
        let ((), state) = tokio::try_join!(server_task, client_task)?;
        let log = seen.lock().unwrap();
        assert_eq!(log.len(), rounds);
        for (i, item) in log.iter().enumerate() {
            let r = i + 1;
            assert_eq!(item.prompt, format!("Prompt {r}: "));
            assert_eq!(item.info, format!("Banner round {r}"));
            assert_eq!(item.echo, r % 2 == 1);
        }
        Ok(state)
    }

    #[tokio::test]
    async fn authenticate_handles_zero_one_two_three_and_six_mfa_rounds() -> Result<()> {
        for rounds in [0, 1, 2, 3, MAX_MFA_ROUNDS] {
            let state = run_mfa_rounds(rounds).await?;
            assert!(state.authenticated);
            assert_eq!(state.user, "alice");
        }
        Ok(())
    }

    #[tokio::test]
    async fn authenticate_fails_cleanly_without_prompter() -> Result<()> {
        let (a, b) = tokio::io::duplex(4096);
        let mut client = Wire::new(a);
        let mut server = Wire::new(b);
        let server_task = async {
            let _ = server.recv().await?;
            server
                .control(Control::AuthChallenge {
                    token: "t1".into(),
                    prompt: "OTP: ".into(),
                    echo: false,
                    info: String::new(),
                })
                .await
        };
        let (srv, cli) = tokio::join!(
            server_task,
            authenticate(&mut client, "alice", "pw", None, None)
        );
        srv?;
        let err = cli.unwrap_err();
        assert!(
            err.to_string()
                .contains("server requires multi-factor authentication"),
            "{err:#}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn authenticate_propagates_user_cancel() -> Result<()> {
        let (a, b) = tokio::io::duplex(4096);
        let mut client = Wire::new(a);
        let mut server = Wire::new(b);
        let cancel: MfaPrompter = Arc::new(|_| Ok(None));
        let server_task = async {
            let _ = server.recv().await?;
            server
                .control(Control::AuthChallenge {
                    token: "t1".into(),
                    prompt: "Verification code: ".into(),
                    echo: true,
                    info: "Enter code".into(),
                })
                .await
        };
        let (srv, cli) = tokio::join!(
            server_task,
            authenticate(&mut client, "alice", "pw", None, Some(&cancel))
        );
        srv?;
        let err = cli.unwrap_err();
        assert!(err.to_string().contains("cancelled"), "{err:#}");
        Ok(())
    }

    #[tokio::test]
    async fn authenticate_rejects_exceeding_max_mfa_rounds() -> Result<()> {
        let (a, b) = tokio::io::duplex(8192);
        let mut client = Wire::new(a);
        let mut server = Wire::new(b);
        let prompter: MfaPrompter = Arc::new(|_| Ok(Some("123456".into())));
        let server_task = async {
            let _ = server.recv().await?;
            for r in 1..=MAX_MFA_ROUNDS {
                server
                    .control(Control::AuthChallenge {
                        token: format!("t{r}"),
                        prompt: "Code: ".into(),
                        echo: false,
                        info: String::new(),
                    })
                    .await?;
                let Control::AuthRespond { .. } = server.recv().await? else {
                    bail!("expected AuthRespond");
                };
            }
            // 7th challenge exceeds MAX_MFA_ROUNDS
            server
                .control(Control::AuthChallenge {
                    token: "t7".into(),
                    prompt: "Too many: ".into(),
                    echo: false,
                    info: String::new(),
                })
                .await
        };
        let (srv, cli) = tokio::join!(
            server_task,
            authenticate(&mut client, "alice", "pw", None, Some(&prompter))
        );
        srv?;
        let err = cli.unwrap_err();
        assert!(err.to_string().contains("exceeded"), "{err:#}");
        Ok(())
    }

    #[test]
    fn ssh_prompter_bridges_multi_prompt_passphrase_and_cancel() -> Result<()> {
        let captured = Arc::new(Mutex::new(Vec::<MfaChallenge>::new()));
        let cap = Arc::clone(&captured);
        let prompter: MfaPrompter = Arc::new(move |c| {
            cap.lock().unwrap().push(c.clone());
            Ok(Some(format!("reply:{}", c.prompt)))
        });
        let bridged = ssh_prompter(prompter);
        let answers = bridged(SshInteractiveChallenge {
            name: "Duo".into(),
            instructions: "Select option".into(),
            prompts: vec![("Option: ".into(), true), ("Passcode: ".into(), false)],
        })?;
        assert_eq!(answers, vec!["reply:Option: ", "reply:Passcode: "]);
        let seen = captured.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].header, "Duo");
        assert_eq!(seen[0].info, "Select option");
        assert!(seen[0].echo);
        assert!(!seen[1].echo);

        let cancel: MfaPrompter = Arc::new(|_| Ok(None));
        let cancel_bridge = ssh_prompter(cancel);
        let err = cancel_bridge(SshInteractiveChallenge {
            name: "SSH key passphrase".into(),
            instructions: "Enter passphrase".into(),
            prompts: vec![("SSH key passphrase".into(), false)],
        })
        .unwrap_err();
        assert!(err.to_string().contains("cancelled"), "{err:#}");
        Ok(())
    }

    #[tokio::test]
    async fn query_policy_negotiates_dlp_and_falls_back_for_legacy_servers() -> Result<()> {
        // v0.9 server with FEAT_MFA_DLP returns custom policy
        let (a, b) = tokio::io::duplex(4096);
        let mut client = Wire::new(a);
        let mut server = Wire::new(b);
        let expected = DlpPolicy {
            clipboard: ClipboardPolicy::ClientToServerOnly,
            files: FilePolicy::UploadOnly,
        };
        tokio::try_join!(client.hello(), server.accept_hello())?;
        let (srv, pol) = tokio::try_join!(
            async {
                assert_eq!(server.recv().await?, Control::QueryPolicy);
                server.control(Control::Policy(expected)).await
            },
            query_policy(&mut client)
        )?;
        let () = srv;
        assert_eq!(pol, expected);

        // Legacy v0.8 server without unified XBR3 baseline features is rejected.
        let (a, b) = tokio::io::duplex(4096);
        let mut client = Wire::new(a);
        let mut server = Wire::new(b);
        let v08 = Requirements {
            features: 0x1ffff,
            max_body: 72 * 1024 * 1024,
            version: "0.8.0".into(),
        };
        let (cli_res, srv_res) = tokio::join!(client.hello(), async {
            let Control::Hello(_) = server.recv().await? else {
                bail!("expected Hello");
            };
            server.control(Control::Welcome(v08.clone())).await
        });
        srv_res?;
        assert!(xb_transport::is_incompatible(&cli_res.unwrap_err()));
        Ok(())
    }
}
