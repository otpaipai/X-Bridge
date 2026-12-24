use super::*;
use anyhow::Context;
use clap::Args;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
};
use tokio::{net::TcpStream, process::Command};
use tokio_rustls::{
    TlsAcceptor, TlsConnector,
    rustls::{
        self, ClientConfig, RootCertStore, ServerConfig,
        pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject},
        server::WebPkiClientVerifier,
    },
};

// This provider builds for our deployed GNU Windows toolchain. The
// selected rustls release flags ring's lack of post-quantum key exchange.
#[allow(deprecated)]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn certs(file: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let chain = CertificateDer::pem_file_iter(file)?.collect::<std::result::Result<Vec<_>, _>>()?;
    ensure!(!chain.is_empty(), "empty certificate chain");
    Ok(chain)
}
fn roots(ca: &Path) -> Result<RootCertStore> {
    let mut root = RootCertStore::empty();
    for cert in certs(ca)? {
        root.add(cert)?;
    }
    Ok(root)
}

#[derive(Clone)]
pub struct TlsGate<R> {
    acceptor: TlsAcceptor,
    // Only the exact DER of the verified leaf selects a route. No subject
    // name, client-supplied user name or session ID participates in routing.
    allowed: Arc<BTreeMap<Vec<u8>, R>>,
}

impl<R: Clone> TlsGate<R> {
    pub fn new(
        ca: &Path,
        cert: &Path,
        key: &Path,
        clients: impl IntoIterator<Item = (PathBuf, R)>,
    ) -> Result<Self> {
        let verifier =
            WebPkiClientVerifier::builder_with_provider(Arc::new(roots(ca)?), provider())
                .build()?;
        let config = ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(verifier)
            .with_single_cert(certs(cert)?, PrivateKeyDer::from_pem_file(key)?)?;
        let mut allowed = BTreeMap::new();
        for (path, route) in clients {
            let leaf = CertificateDer::from_pem_file(path)?;
            ensure!(
                allowed.insert(leaf.to_vec(), route).is_none(),
                "duplicate client certificate"
            );
        }
        ensure!(!allowed.is_empty(), "no permitted clients");
        Ok(Self {
            acceptor: TlsAcceptor::from(Arc::new(config)),
            allowed: Arc::new(allowed),
        })
    }

    pub async fn accept(
        &self,
        stream: TcpStream,
    ) -> Result<(impl ByteStream + 'static + use<R>, R)> {
        stream.set_nodelay(true)?;
        let tls = timeout(HANDSHAKE, self.acceptor.accept(stream)).await??;
        let peer = tls
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|chain| chain.first())
            .context("missing client certificate")?;
        let route = self
            .allowed
            .get(peer.as_ref())
            .context("unmapped client certificate")?;
        Ok((tls, route.clone()))
    }
}

#[derive(Args, Clone)]
pub struct ClientEndpoint {
    /// Maximum file payload in Mbit/s for both directions (0 = unlimited).
    #[arg(long)]
    pub file_mbps: Option<u16>,
    /// TLS server host:port. IPv6 addresses use [address]:port.
    #[arg(long, conflicts_with="ssh", required_unless_present="ssh", requires_all=["ca","cert","key"])]
    pub tls: Option<String>,
    #[arg(long, requires = "tls")]
    pub ca: Option<PathBuf>,
    #[arg(long, requires = "tls")]
    pub cert: Option<PathBuf>,
    #[arg(long, requires = "tls")]
    pub key: Option<PathBuf>,
    /// OpenSSH target or alias with the xbridge subsystem.
    #[arg(long, conflicts_with = "tls", required_unless_present = "tls")]
    pub ssh: Option<String>,
    #[arg(long, requires = "ssh")]
    pub ssh_config: Option<PathBuf>,
    /// Portable SSH profile with a trusted host key and Ed25519 identity per alias.
    #[cfg(feature = "portable-ssh")]
    #[arg(long, requires = "ssh", conflicts_with = "ssh_config")]
    pub ssh_profile: Option<PathBuf>,
    #[arg(long, requires = "ssh")]
    pub jump: Option<String>,
}

impl ClientEndpoint {
    pub async fn connect(&self) -> Result<Wire> {
        let mut wire = match (&self.tls, &self.ssh) {
            (Some(endpoint), None) => timeout(HANDSHAKE, self.native(endpoint))
                .await
                .context("TLS connection timeout")??,
            #[cfg(feature = "portable-ssh")]
            (None, Some(host)) if self.ssh_profile.is_some() => {
                ensure!(self.ssh_config.is_none(), "choose only one SSH backend");
                timeout(
                    HANDSHAKE * 2,
                    portable::open(
                        self.ssh_profile.as_deref().unwrap(),
                        host,
                        self.jump.as_deref(),
                    ),
                )
                .await
                .context("portable SSH connection timeout")??
            }
            (None, Some(host)) => self.subsystem(host).await?,
            _ => bail!("choose one connection method"),
        };
        wire.hello().await.with_context(|| {
            format!(
                "X-Bridge negotiation failed (client {}). Check access and use matching packages",
                env!("CARGO_PKG_VERSION")
            )
        })?;
        Ok(wire)
    }

    async fn native(&self, endpoint: &str) -> Result<Wire> {
        let (host, port) = endpoint.rsplit_once(':').context("expected host:port")?;
        let host = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host);
        let port = port.parse::<u16>()?;
        let name = ServerName::try_from(host.to_owned())?;
        let ca = self.ca.as_deref().context("CA required")?;
        let cert = self
            .cert
            .as_deref()
            .context("client certificate required")?;
        let key = self.key.as_deref().context("client private key required")?;
        let config = ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_root_certificates(roots(ca)?)
            .with_client_auth_cert(certs(cert)?, PrivateKeyDer::from_pem_file(key)?)?;
        let socket = TcpStream::connect((host, port)).await?;
        socket.set_nodelay(true)?;
        let tls = TlsConnector::from(Arc::new(config))
            .connect(name, socket)
            .await
            .context("TLS handshake or server identity check failed")?;
        Ok(Wire::new(tls))
    }

    fn openssh(&self) -> Result<Command> {
        #[cfg(windows)]
        let mut cmd = Command::new(
            PathBuf::from(
                std::env::var_os("SystemRoot").context("Windows system directory unavailable")?,
            )
            .join("System32/OpenSSH/ssh.exe"),
        );
        #[cfg(not(windows))]
        let mut cmd = Command::new("/usr/bin/ssh");
        #[cfg(windows)]
        cmd.creation_flags(0x08000000);
        if let Some(path) = &self.ssh_config {
            cmd.arg("-F").arg(path);
        }
        cmd.kill_on_drop(true);
        Ok(cmd)
    }

    // OpenSSH's -J helper does not inherit the target's -o arguments.
    // Check the helper's own effective local configuration. Never parse
    // output from a remote command, or synthesize a ProxyCommand.
    async fn check_jump(&self, jump: &str) -> Result<()> {
        validate_host(jump)?;
        ensure!(
            !jump.contains(['@', ':', '[', ']']),
            "use an OpenSSH alias for the jump user and port"
        );
        let mut cmd = self.openssh()?;
        cmd.args(["-G", "-T", "--", jump]).stdin(Stdio::null());
        let out = timeout(HANDSHAKE, cmd.output()).await??;
        ensure!(
            out.status.success(),
            "cannot read OpenSSH jump configuration"
        );
        let settings = std::str::from_utf8(&out.stdout)?;
        require_strict_jump(settings)
    }

    async fn subsystem(&self, host: &str) -> Result<Wire> {
        validate_host(host)?;
        let mut cmd = self.openssh()?;
        cmd.args([
            "-T",
            "-s",
            "-oBatchMode=yes",
            "-oStrictHostKeyChecking=yes",
            "-oVerifyHostKeyDNS=no",
            "-oUpdateHostKeys=no",
            "-oControlMaster=no",
            "-oControlPath=none",
            "-oClearAllForwardings=yes",
            "-oForwardAgent=no",
            "-oForwardX11=no",
            "-oConnectTimeout=8",
        ]);
        if let Some(jump) = &self.jump {
            self.check_jump(jump).await?;
            cmd.arg("-J").arg(jump);
        } else {
            // Direct means direct. Any jump is selected explicitly above.
            cmd.arg("-oProxyCommand=none");
        }
        let mut child = cmd
            .arg("--")
            .arg(host)
            .arg("xbridge")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .context("launching system OpenSSH")?;
        let pipes = tokio::io::join(child.stdout.take().unwrap(), child.stdin.take().unwrap());
        let mut wire = Wire::new(pipes);
        wire.child = Some(child);
        Ok(wire)
    }
}

fn require_strict_jump(settings: &str) -> Result<()> {
    let value = |key: &str| {
        settings
            .lines()
            .filter_map(|s| s.split_once(' '))
            .find_map(|(k, v)| (k == key).then_some(v.trim()))
    };
    let enabled = |key| matches!(value(key), Some("yes" | "true"));
    let disabled = |key| matches!(value(key), Some("no" | "false"));
    ensure!(
        enabled("stricthostkeychecking")
            && enabled("batchmode")
            && disabled("verifyhostkeydns")
            && disabled("updatehostkeys")
            && disabled("forwardagent")
            && disabled("controlmaster")
            && ["controlpath", "proxyjump", "proxycommand"]
                .iter()
                .all(|k| matches!(value(k), None | Some("none"))),
        "SSH jump requires an explicit strict OpenSSH profile without nested proxies or multiplexing"
    );
    Ok(())
}

#[test]
fn jump_has_its_own_host_policy() {
    let valid = "stricthostkeychecking true\nbatchmode yes\nverifyhostkeydns false\nupdatehostkeys false\nforwardagent no\ncontrolmaster false\n";
    require_strict_jump(valid).unwrap();
    assert!(require_strict_jump(&valid.replace("true", "ask")).is_err());
    assert!(require_strict_jump(&format!("{valid}proxyjump unexpected\n")).is_err());
    assert!(require_strict_jump(&format!("{valid}controlpath /tmp/untrusted\n")).is_err());
}

fn validate_host(s: &str) -> Result<()> {
    ensure!(
        !s.is_empty()
            && !s.starts_with('-')
            && s.len() <= 255
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-:@_[]".contains(&b)),
        "invalid SSH target or jump host"
    );
    Ok(())
}

#[test]
fn reject_option_and_command_strings() {
    for s in [
        "",
        "-oOption",
        "a b",
        "a\nb",
        "a/b",
        "$var",
        "a;command",
        "a,b",
    ] {
        assert!(validate_host(s).is_err());
    }
    for s in ["dev-server", "user@host", "[::1]:2200"] {
        validate_host(s).unwrap();
    }
}
