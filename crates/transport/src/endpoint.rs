use super::*;
use crate::cert::{fingerprint_sha256, normalize_fingerprint};
use anyhow::Context;
use clap::Args;
use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
};
use tokio::{net::TcpStream, process::Command};
use tokio_rustls::{
    TlsAcceptor, TlsConnector,
    rustls::{
        self, CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName,
        Error as TlsError, RootCertStore, ServerConfig, SignatureScheme,
        client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        crypto::{verify_tls12_signature, verify_tls13_signature},
        pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject},
        server::{
            WebPkiClientVerifier,
            danger::{ClientCertVerified, ClientCertVerifier},
        },
    },
};

// This provider builds for our deployed GNU Windows toolchain. The
// selected rustls release flags ring's lack of post-quantum key exchange.
#[allow(deprecated)]
pub(super) fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

pub const DEFAULT_TLS_PORT: u16 = 14500;

pub(crate) fn configure_tcp(stream: &TcpStream) -> Result<()> {
    stream.set_nodelay(true)?;
    #[cfg(unix)]
    {
        rustix::net::sockopt::set_socket_keepalive(stream, true)?;
        #[cfg(target_os = "linux")]
        {
            rustix::net::sockopt::set_tcp_keepidle(stream, Duration::from_secs(10))?;
            rustix::net::sockopt::set_tcp_keepintvl(stream, Duration::from_secs(3))?;
            rustix::net::sockopt::set_tcp_keepcnt(stream, 3)?;
        }
    }
    #[cfg(windows)]
    {
        let sock = socket2::SockRef::from(stream);
        sock.set_keepalive(true)?;
        sock.set_tcp_keepalive(
            &socket2::TcpKeepalive::new()
                .with_time(Duration::from_secs(10))
                .with_interval(Duration::from_secs(3)),
        )?;
    }
    Ok(())
}

fn parse_tls_endpoint(endpoint: &str) -> Result<(&str, u16)> {
    let endpoint = endpoint.trim();
    ensure!(!endpoint.is_empty(), "empty TLS endpoint");
    if let Some(rest_after_open) = endpoint.strip_prefix('[') {
        let (inner, rest) = rest_after_open
            .split_once(']')
            .context("unclosed '[' in TLS endpoint")?;
        ensure!(
            !inner.is_empty() && !inner.contains(['[', ']']),
            "invalid bracketed TLS host"
        );
        if rest.is_empty() {
            return Ok((inner, DEFAULT_TLS_PORT));
        }
        let port_str = rest
            .strip_prefix(':')
            .context("unexpected characters after ']' in TLS endpoint")?;
        let port = port_str.parse::<u16>().context("invalid TLS port")?;
        ensure!(port > 0, "invalid TLS port");
        return Ok((inner, port));
    }
    ensure!(
        !endpoint.contains(['[', ']']),
        "unexpected brackets in TLS endpoint"
    );
    match endpoint.split_once(':') {
        None => Ok((endpoint, DEFAULT_TLS_PORT)),
        Some((host, port_str)) if !port_str.contains(':') => {
            ensure!(!host.is_empty(), "missing TLS host");
            let port = port_str.parse::<u16>().context("invalid TLS port")?;
            ensure!(port > 0, "invalid TLS port");
            Ok((host, port))
        }
        Some(_) => {
            endpoint
                .parse::<std::net::Ipv6Addr>()
                .context("bare IPv6 address with port must use [address]:port")?;
            Ok((endpoint, DEFAULT_TLS_PORT))
        }
    }
}

fn split_ssh_target(target: &str) -> Result<(String, Option<u16>)> {
    validate_host(target)?;
    let (user_prefix, host_part) = match target.split_once('@') {
        Some((user, rest)) => {
            ensure!(
                !user.is_empty() && !user.contains(['@', ':', '[', ']']),
                "invalid SSH user"
            );
            ensure!(
                !rest.is_empty() && !rest.starts_with('-'),
                "invalid SSH host"
            );
            (Some(user), rest)
        }
        None => (None, target),
    };
    let (clean_host, port) = if let Some(after_open) = host_part.strip_prefix('[') {
        let (inner, rest) = after_open
            .split_once(']')
            .context("unclosed '[' in SSH target")?;
        ensure!(
            !inner.is_empty() && !inner.starts_with('-') && !inner.contains(['[', ']', '@']),
            "invalid bracketed SSH host"
        );
        let port = if rest.is_empty() {
            None
        } else {
            let port_str = rest
                .strip_prefix(':')
                .context("unexpected characters after ']' in SSH target")?;
            let p = port_str.parse::<u16>().context("invalid SSH port")?;
            ensure!(p > 0, "invalid SSH port");
            Some(p)
        };
        (inner, port)
    } else {
        ensure!(
            !host_part.contains(['[', ']']),
            "unexpected brackets in SSH target"
        );
        match host_part.split_once(':') {
            None => (host_part, None),
            Some((h, port_str)) if !port_str.contains(':') => {
                ensure!(!h.is_empty() && !h.starts_with('-'), "invalid SSH host");
                let p = port_str.parse::<u16>().context("invalid SSH port")?;
                ensure!(p > 0, "invalid SSH port");
                (h, Some(p))
            }
            Some(_) => (host_part, None),
        }
    };
    let destination = match user_prefix {
        Some(u) => format!("{u}@{clean_host}"),
        None => clean_host.to_owned(),
    };
    validate_host(&destination)?;
    Ok((destination, port))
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

/// Typed error returned when connecting to a TLS endpoint without a CA or matching
/// pinned fingerprint (unless TOFU auto-accept was requested), allowing GUI/CLI
/// callers to display the exact server SHA-256 fingerprint for explicit user confirmation.
#[derive(Debug, Clone)]
pub struct UntrustedServerCert {
    pub endpoint: String,
    pub fingerprint: String,
    pub cert_der: Vec<u8>,
    pub mismatch_expected: Option<String>,
}

impl fmt::Display for UntrustedServerCert {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.mismatch_expected {
            Some(expected) => write!(
                f,
                "TLS server fingerprint mismatch for {}: expected {}, presented {}",
                self.endpoint, expected, self.fingerprint
            ),
            None => write!(
                f,
                "untrusted TLS server {} ({}): supply --ca, --server-fingerprint, or --tofu",
                self.endpoint, self.fingerprint
            ),
        }
    }
}
impl std::error::Error for UntrustedServerCert {}

#[derive(Clone, Debug)]
pub enum ClientServerTrust {
    CaFile(PathBuf),
    CaDer(Vec<u8>),
    Fingerprint(String),
    Tofu,
    Prompt,
}

type ObservedServer = Arc<Mutex<Option<(String, Vec<u8>)>>>;

#[derive(Debug)]
struct FingerprintVerifier {
    endpoint: String,
    expected: Option<String>,
    tofu: bool,
    observed: ObservedServer,
    rejected: Arc<Mutex<Option<UntrustedServerCert>>>,
}

impl ServerCertVerifier for FingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, TlsError> {
        let der = end_entity.as_ref().to_vec();
        let fp = fingerprint_sha256(&der);
        if let Some(exp) = &self.expected {
            if &fp == exp {
                *self.observed.lock().unwrap() = Some((fp, der));
                return Ok(ServerCertVerified::assertion());
            }
            *self.rejected.lock().unwrap() = Some(UntrustedServerCert {
                endpoint: self.endpoint.clone(),
                fingerprint: fp,
                cert_der: der,
                mismatch_expected: Some(exp.clone()),
            });
            return Err(TlsError::InvalidCertificate(
                CertificateError::UnknownIssuer,
            ));
        }
        if self.tofu {
            *self.observed.lock().unwrap() = Some((fp, der));
            return Ok(ServerCertVerified::assertion());
        }
        *self.rejected.lock().unwrap() = Some(UntrustedServerCert {
            endpoint: self.endpoint.clone(),
            fingerprint: fp,
            cert_der: der,
            mismatch_expected: None,
        });
        Err(TlsError::InvalidCertificate(
            CertificateError::UnknownIssuer,
        ))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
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

    /// Wrap a bound TCP listener, optionally adding QUIC on its UDP port.
    pub fn listen(
        &self,
        tcp: tokio::net::TcpListener,
        quic: impl Into<super::QuicMode>,
    ) -> Result<NativeListener> {
        NativeListener::new(tcp, &self.acceptor, quic.into())
    }

    pub async fn accept(&self, stream: impl Into<NativeIncoming>) -> Result<(NativeStream, R)> {
        let (tls, peer) = stream.into().handshake(&self.acceptor).await?;
        let peer = peer.context("missing client certificate")?;
        let route = self
            .allowed
            .get(peer.as_ref())
            .context("unmapped client certificate")?;
        Ok((tls, route.clone()))
    }
}

type Resolver<R> = Arc<dyn Fn(&[u8]) -> Option<R> + Send + Sync>;

struct DynamicClientVerifier<R> {
    mandatory: bool,
    ca_verifier: Option<Arc<dyn ClientCertVerifier>>,
    resolver: Resolver<R>,
}

impl<R> fmt::Debug for DynamicClientVerifier<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DynamicClientVerifier")
            .field("mandatory", &self.mandatory)
            .finish_non_exhaustive()
    }
}

impl<R: Send + Sync + 'static> ClientCertVerifier for DynamicClientVerifier<R> {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        self.mandatory
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        // Empty hint tells TLS 1.3 clients to present their paired self-signed
        // or CA-issued device certificate whenever configured.
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> std::result::Result<ClientCertVerified, TlsError> {
        if !crate::cert::is_cert_time_valid(end_entity.as_ref(), now.as_secs()) {
            let err = match crate::cert::x509_validity_unix(end_entity.as_ref()) {
                Some((not_before, _)) if now.as_secs() < not_before => {
                    CertificateError::NotValidYet
                }
                Some(_) => CertificateError::Expired,
                None => CertificateError::BadEncoding,
            };
            return Err(TlsError::InvalidCertificate(err));
        }
        // Accept any leaf DER explicitly authorized in hot-reloaded authorized_clients/.
        if (self.resolver)(end_entity.as_ref()).is_some() {
            return Ok(ClientCertVerified::assertion());
        }
        // If a CA verifier is also configured, delegate CA chain checks so
        // CA-signed client certificates work properly.
        if let Some(ca) = &self.ca_verifier {
            return ca.verify_client_cert(end_entity, intermediates, now);
        }
        Err(TlsError::InvalidCertificate(
            CertificateError::UnknownIssuer,
        ))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// TLS 1.3 gate supporting hot-reloaded self-signed or CA-issued device certificates
/// (`authorized_clients/`) and optional unauthenticated pre-login connections for PAM/password auth.
#[derive(Clone)]
pub struct DynamicTlsGate<R> {
    acceptor: TlsAcceptor,
    resolver: Resolver<R>,
    allow_unauthenticated: bool,
    server_cert_der: Vec<u8>,
    server_fingerprint: String,
}

impl<R: Clone + Send + Sync + 'static> DynamicTlsGate<R> {
    pub fn new(
        ca: Option<&Path>,
        cert: &Path,
        key: &Path,
        allow_unauthenticated: bool,
        resolver: impl Fn(&[u8]) -> Option<R> + Send + Sync + 'static,
    ) -> Result<Self> {
        let chain = certs(cert)?;
        let server_cert_der = chain[0].as_ref().to_vec();
        let server_fingerprint = fingerprint_sha256(&server_cert_der);
        let ca_verifier = match ca {
            Some(ca_path) => Some(
                WebPkiClientVerifier::builder_with_provider(Arc::new(roots(ca_path)?), provider())
                    .build()?,
            ),
            None => None,
        };
        let resolver: Resolver<R> = Arc::new(resolver);
        let verifier = Arc::new(DynamicClientVerifier {
            mandatory: !allow_unauthenticated,
            ca_verifier,
            resolver: resolver.clone(),
        });
        let config = ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(verifier)
            .with_single_cert(chain, PrivateKeyDer::from_pem_file(key)?)?;
        Ok(Self {
            acceptor: TlsAcceptor::from(Arc::new(config)),
            resolver,
            allow_unauthenticated,
            server_cert_der,
            server_fingerprint,
        })
    }

    pub fn server_cert_der(&self) -> &[u8] {
        &self.server_cert_der
    }

    pub fn server_fingerprint(&self) -> &str {
        &self.server_fingerprint
    }

    /// Wrap a bound TCP listener, optionally adding QUIC on its UDP port.
    pub fn listen(
        &self,
        tcp: tokio::net::TcpListener,
        quic: impl Into<super::QuicMode>,
    ) -> Result<NativeListener> {
        NativeListener::new(tcp, &self.acceptor, quic.into())
    }

    pub async fn accept(
        &self,
        stream: impl Into<NativeIncoming>,
    ) -> Result<(NativeStream, Option<(R, String)>)> {
        let (tls, peer_cert) = stream.into().handshake(&self.acceptor).await?;
        match peer_cert {
            Some(leaf) => {
                let route =
                    (self.resolver)(leaf.as_ref()).context("unmapped client certificate")?;
                let fp = fingerprint_sha256(leaf.as_ref());
                Ok((tls, Some((route, fp))))
            }
            None if self.allow_unauthenticated => Ok((tls, None)),
            None => bail!("missing client certificate"),
        }
    }
}

#[derive(Args, Clone, Default)]
pub struct ClientEndpoint {
    /// Maximum file payload in Mbit/s for both directions (0 = unlimited).
    #[arg(long)]
    pub file_mbps: Option<u16>,
    /// TLS host[:port] (default 14500). Use [IPv6]:port or quic://host[:port].
    #[arg(long, group = "native", conflicts_with = "ssh", required_unless_present_any = ["ssh", "quic", "auto"])]
    pub tls: Option<String>,
    /// Try QUIC first and use TCP/TLS if UDP is unavailable.
    #[arg(long, group = "native", conflicts_with_all = ["ssh", "tls", "quic"], value_name = "HOST[:PORT]")]
    pub auto: Option<String>,
    /// Connect over QUIC (UDP) with the same TLS credentials and no TCP fallback.
    #[arg(long, group = "native", conflicts_with_all = ["ssh", "tls"], value_name = "HOST[:PORT]")]
    pub quic: Option<String>,
    #[arg(long, requires = "native")]
    pub ca: Option<PathBuf>,
    /// Expected server leaf SHA-256 fingerprint (sha256:<64-hex>) when not using --ca.
    #[arg(long, requires = "native", conflicts_with = "ca")]
    pub server_fingerprint: Option<String>,
    /// Trust-on-first-use for server TLS certificate when neither --ca nor --server-fingerprint is set.
    #[arg(long, requires = "native", conflicts_with_all = ["ca", "server_fingerprint"])]
    pub tofu: bool,
    #[arg(long, requires_all = ["native", "key"])]
    pub cert: Option<PathBuf>,
    #[arg(long, requires_all = ["native", "cert"])]
    pub key: Option<PathBuf>,
    /// OpenSSH target or alias with the xbridge subsystem.
    #[arg(long, conflicts_with = "native")]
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
    /// Unqualified native address for matching saved peers. SSH has no native address.
    pub fn native_address(&self) -> Option<&str> {
        let s = self
            .quic
            .as_ref()
            .or(self.auto.as_ref())
            .or(self.tls.as_ref())?
            .trim();
        Some(
            s.strip_prefix("quic://")
                .or_else(|| s.strip_prefix("tcp://"))
                .or_else(|| s.strip_prefix("auto://"))
                .unwrap_or(s),
        )
    }

    pub fn uses_auto(&self) -> bool {
        self.auto.is_some()
            || self
                .tls
                .as_deref()
                .is_some_and(|s| s.trim().starts_with("auto://"))
    }

    pub fn uses_quic(&self) -> bool {
        self.quic.is_some()
            || self
                .tls
                .as_deref()
                .is_some_and(|s| s.trim().starts_with("quic://"))
    }

    pub async fn connect(&self) -> Result<Wire> {
        Ok(self.connect_with_server_info().await?.0)
    }

    /// Connect and also return `(Option<(server_fingerprint, server_cert_der)>)` for TLS links.
    pub async fn connect_with_server_info(&self) -> Result<(Wire, Option<(String, Vec<u8>)>)> {
        if self.quic.is_some() || self.auto.is_some() {
            ensure!(
                self.tls.is_none()
                    && self.ssh.is_none()
                    && !(self.quic.is_some() && self.auto.is_some()),
                "choose one connection method"
            );
            let (scheme, value) = match (&self.quic, &self.auto) {
                (Some(s), None) => ("quic://", s.trim()),
                (None, Some(s)) => ("auto://", s.trim()),
                _ => bail!("choose one connection method"),
            };
            let address = value.strip_prefix(scheme).unwrap_or(value);
            ensure!(!address.contains("://"), "conflicting native transport");
            return self.native(&format!("{scheme}{address}")).await;
        }
        match (&self.tls, &self.ssh) {
            (Some(endpoint), None) => self.native(endpoint).await,
            #[cfg(feature = "portable-ssh")]
            (None, Some(host)) if self.ssh_profile.is_some() => {
                ensure!(self.ssh_config.is_none(), "choose only one SSH backend");
                let wire = timeout(
                    HANDSHAKE * 2,
                    portable::open(
                        self.ssh_profile.as_deref().unwrap(),
                        host,
                        self.jump.as_deref(),
                    ),
                )
                .await
                .context("portable SSH connection timeout")??;
                Ok((wire, None))
            }
            (None, Some(host)) => {
                let mut wire = self.subsystem(host).await?;
                wire.hello()
                    .await
                    .with_context(|| format!(
                        "{}. For SSH subsystem errors ask the administrator to run sudo /opt/xbridge/check-runtime.sh --ssh",
                        Self::negotiation_error()
                    ))?;
                Ok((wire, None))
            }
            _ => bail!("choose one connection method"),
        }
    }

    fn negotiation_error() -> String {
        format!(
            "X-Bridge negotiation failed (client {}). Check access and use matching packages",
            env!("CARGO_PKG_VERSION")
        )
    }

    /// The authenticated node-to-node leg carries the final client's limits.
    pub async fn connect_relay(
        endpoint: &str,
        trust: ClientServerTrust,
        client_identity: Option<(&Path, &Path)>,
        downstream: RelayOffer,
    ) -> Result<Wire> {
        let (mut wire, _, _) = timeout(HANDSHAKE, Self::dial_tls(endpoint, trust, client_identity))
            .await
            .context("gateway connection timeout")??;
        wire.hello_for_relay(Some(downstream)).await?;
        Ok(wire)
    }

    /// Programmatic TLS connection helper for GUI/CLI TOFU, password login, and P2P node hops.
    pub async fn connect_tls_custom(
        endpoint: &str,
        trust: ClientServerTrust,
        client_identity: Option<(&Path, &Path)>,
    ) -> Result<(Wire, String, Vec<u8>)> {
        let (mut wire, fp, der) =
            timeout(HANDSHAKE, Self::dial_tls(endpoint, trust, client_identity))
                .await
                .context("TLS connection timeout")??;
        wire.hello().await.with_context(Self::negotiation_error)?;
        Ok((wire, fp, der))
    }

    async fn dial_tls(
        endpoint: &str,
        trust: ClientServerTrust,
        client_identity: Option<(&Path, &Path)>,
    ) -> Result<(Wire, String, Vec<u8>)> {
        let endpoint = endpoint.trim();
        let quic_host = endpoint.strip_prefix("quic://");
        let auto_host = endpoint.strip_prefix("auto://");
        let target = quic_host
            .or(auto_host)
            .or_else(|| endpoint.strip_prefix("tcp://"))
            .unwrap_or(endpoint);
        let (host, port) = parse_tls_endpoint(target)?;
        let name = ServerName::try_from(host.to_owned())?;

        let observed = Arc::new(Mutex::new(None));
        let rejected = Arc::new(Mutex::new(None));
        let builder = ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?;

        let config = match trust {
            ClientServerTrust::CaFile(ca_path) => {
                let b = builder.with_root_certificates(roots(&ca_path)?);
                match client_identity {
                    Some((cert, key)) => {
                        b.with_client_auth_cert(certs(cert)?, PrivateKeyDer::from_pem_file(key)?)?
                    }
                    None => b.with_no_client_auth(),
                }
            }
            ClientServerTrust::CaDer(der) => {
                let mut root = RootCertStore::empty();
                root.add(CertificateDer::from(der))?;
                let b = builder.with_root_certificates(root);
                match client_identity {
                    Some((cert, key)) => {
                        b.with_client_auth_cert(certs(cert)?, PrivateKeyDer::from_pem_file(key)?)?
                    }
                    None => b.with_no_client_auth(),
                }
            }
            ClientServerTrust::Fingerprint(fp) => {
                let verifier = Arc::new(FingerprintVerifier {
                    endpoint: endpoint.to_owned(),
                    expected: Some(normalize_fingerprint(&fp)?),
                    tofu: false,
                    observed: observed.clone(),
                    rejected: rejected.clone(),
                });
                let b = builder
                    .dangerous()
                    .with_custom_certificate_verifier(verifier);
                match client_identity {
                    Some((cert, key)) => {
                        b.with_client_auth_cert(certs(cert)?, PrivateKeyDer::from_pem_file(key)?)?
                    }
                    None => b.with_no_client_auth(),
                }
            }
            ClientServerTrust::Tofu | ClientServerTrust::Prompt => {
                let verifier = Arc::new(FingerprintVerifier {
                    endpoint: endpoint.to_owned(),
                    expected: None,
                    tofu: matches!(trust, ClientServerTrust::Tofu),
                    observed: observed.clone(),
                    rejected: rejected.clone(),
                });
                let b = builder
                    .dangerous()
                    .with_custom_certificate_verifier(verifier);
                match client_identity {
                    Some((cert, key)) => {
                        b.with_client_auth_cert(certs(cert)?, PrivateKeyDer::from_pem_file(key)?)?
                    }
                    None => b.with_no_client_auth(),
                }
            }
        };

        let result = async {
            if quic_host.is_some() || auto_host.is_some() {
                let auto = auto_host.is_some();
                if let Some((stream, leaf)) =
                    quic::connect(host, port, config.clone(), auto).await?
                {
                    return Ok((Wire::new(stream), leaf));
                }
                // Do not retry an identity decision, even if a local timeout
                // and a verifier callback completed on the same scheduler tick.
                ensure!(
                    auto && rejected.lock().unwrap().is_none()
                        && observed.lock().unwrap().is_none(),
                    "QUIC identity check interrupted"
                );
            }
            let socket = TcpStream::connect((host, port)).await?;
            configure_tcp(&socket)?;
            let tls = TlsConnector::from(Arc::new(config))
                .connect(name, socket)
                .await?;
            let leaf = tls
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|c| c.first())
                .context("missing TLS server certificate")?
                .to_vec();
            Ok::<_, anyhow::Error>((Wire::new(tls), leaf))
        }
        .await;
        let (wire, leaf) = match result {
            Ok(pair) => pair,
            Err(e) => {
                if let Some(untrusted) = rejected.lock().unwrap().take() {
                    return Err(anyhow::Error::new(untrusted));
                }
                return Err(e).context(if quic_host.is_some() {
                    "QUIC handshake or server identity check failed"
                } else {
                    "TLS handshake or server identity check failed"
                });
            }
        };
        let (fp, der) = observed
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| (fingerprint_sha256(&leaf), leaf));
        Ok((wire, fp, der))
    }

    async fn native(&self, endpoint: &str) -> Result<(Wire, Option<(String, Vec<u8>)>)> {
        let trust = if let Some(ca) = &self.ca {
            ClientServerTrust::CaFile(ca.clone())
        } else if let Some(fp) = &self.server_fingerprint {
            ClientServerTrust::Fingerprint(fp.clone())
        } else if self.tofu {
            ClientServerTrust::Tofu
        } else {
            ClientServerTrust::Prompt
        };
        let client_id = match (&self.cert, &self.key) {
            (Some(c), Some(k)) => Some((c.as_path(), k.as_path())),
            (None, None) => None,
            _ => bail!("both --cert and --key must be supplied together"),
        };
        let (wire, fp, der) = Self::connect_tls_custom(endpoint, trust, client_id).await?;
        Ok((wire, Some((fp, der))))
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
        let (clean_host, port) = split_ssh_target(host)?;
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
        if let Some(p) = port {
            cmd.arg("-p").arg(p.to_string());
        }
        let mut child = cmd
            .arg("--")
            .arg(&clean_host)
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

#[test]
fn openssh_target_splits_ipv6_brackets_and_ports() {
    assert_eq!(
        split_ssh_target("example.com").unwrap(),
        ("example.com".to_owned(), None)
    );
    assert_eq!(
        split_ssh_target("example.com:2222").unwrap(),
        ("example.com".to_owned(), Some(2222))
    );
    assert_eq!(split_ssh_target("::1").unwrap(), ("::1".to_owned(), None));
    assert_eq!(split_ssh_target("[::1]").unwrap(), ("::1".to_owned(), None));
    assert_eq!(
        split_ssh_target("[::1]:2200").unwrap(),
        ("::1".to_owned(), Some(2200))
    );
    assert_eq!(
        split_ssh_target("alice@[::1]:2200").unwrap(),
        ("alice@::1".to_owned(), Some(2200))
    );
    assert_eq!(
        split_ssh_target("alice@example.com:2222").unwrap(),
        ("alice@example.com".to_owned(), Some(2222))
    );
    for bad in [
        "",
        "[-oProxyCommand]:22",
        "[::1]:0",
        "[::1]:70000",
        "[::1",
        "::1]",
        "example.com:0",
        "example.com:notaport",
        "@example.com",
        "alice@",
    ] {
        assert!(split_ssh_target(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn tls_endpoint_defaults_missing_port_to_14500() {
    assert_eq!(
        parse_tls_endpoint("192.168.1.10").unwrap(),
        ("192.168.1.10", 14500)
    );
    assert_eq!(
        parse_tls_endpoint("192.168.1.10:8443").unwrap(),
        ("192.168.1.10", 8443)
    );
    assert_eq!(
        parse_tls_endpoint("cad01.hpc.local").unwrap(),
        ("cad01.hpc.local", 14500)
    );
    assert_eq!(parse_tls_endpoint("[::1]").unwrap(), ("::1", 14500));
    assert_eq!(parse_tls_endpoint("::1").unwrap(), ("::1", 14500));
    assert_eq!(
        parse_tls_endpoint("2001:db8::1").unwrap(),
        ("2001:db8::1", 14500)
    );
    assert_eq!(parse_tls_endpoint("[::1]:14500").unwrap(), ("::1", 14500));
    assert_eq!(parse_tls_endpoint("[::1]:9443").unwrap(), ("::1", 9443));
    for bad in [
        "",
        "[]",
        "[::1",
        "::1]",
        "[::1]:0",
        "[::1]:70000",
        "example.com:0",
        "example.com:abc",
        ":14500",
        "not:an:ipv6",
    ] {
        assert!(parse_tls_endpoint(bad).is_err(), "{bad:?}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn configure_tcp_enables_nodelay_and_keepalive() -> Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let client = TcpStream::connect(addr).await?;
    configure_tcp(&client)?;
    assert!(client.nodelay()?);
    assert!(rustix::net::sockopt::socket_keepalive(&client)?);
    Ok(())
}

#[cfg(test)]
mod dynamic_tests {
    use super::*;
    use crate::cert::{generate_client_identity, generate_server_identity};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn dynamic_gate_supports_tofu_unauthenticated_and_hot_paired_client_cert() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "xb-transport-test-{}",
            getrandom::u64().unwrap_or(1)
        ));
        std::fs::create_dir_all(&dir)?;
        let srv = generate_server_identity(&["127.0.0.1".into()], 7)?;
        let srv_cert = dir.join("server.pem");
        let srv_key = dir.join("server.key");
        std::fs::write(&srv_cert, &srv.cert_pem)?;
        std::fs::write(&srv_key, &srv.key_pem)?;

        let authorized: Arc<Mutex<BTreeMap<Vec<u8>, String>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let auth_lookup = authorized.clone();
        let gate = DynamicTlsGate::new(None, &srv_cert, &srv_key, true, move |der| {
            auth_lookup.lock().unwrap().get(der).cloned()
        })?;
        assert_eq!(gate.server_fingerprint(), srv.fingerprint);

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = listener.local_addr()?.to_string();

        let server_gate = gate.clone();
        let server_task = tokio::spawn(async move {
            // 1. Prompt without fingerprint -> client rejects before Hello
            let _ = server_gate.accept(listener.accept().await.unwrap().0).await;
            // 2. TOFU unauthenticated (ephemeral password login flow)
            let (s2, id2) = server_gate
                .accept(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            assert!(id2.is_none());
            let mut w2 = Wire::new(s2);
            w2.accept_hello().await.unwrap();
            // 3. Hot-paired client device cert -> immediately authenticated as "alice"!
            let (s3, id3) = server_gate
                .accept(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            assert_eq!(id3.unwrap().0, "alice");
            let mut w3 = Wire::new(s3);
            w3.accept_hello().await.unwrap();
        });

        // 1. Prompt mode returns typed UntrustedServerCert carrying exact server fingerprint
        let err = ClientEndpoint::connect_tls_custom(&endpoint, ClientServerTrust::Prompt, None)
            .await
            .err()
            .expect("must prompt");
        let untrusted = err
            .downcast_ref::<UntrustedServerCert>()
            .expect("typed UntrustedServerCert");
        assert_eq!(untrusted.fingerprint, srv.fingerprint);

        // 2. Connect unauthenticated using user-confirmed fingerprint
        let (_w2, fp2, _) = ClientEndpoint::connect_tls_custom(
            &endpoint,
            ClientServerTrust::Fingerprint(untrusted.fingerprint.clone()),
            None,
        )
        .await?;
        assert_eq!(fp2, srv.fingerprint);

        // 3. Generate client cert in pure Rust, hot-insert into authorized map, reconnect mTLS!
        let cli = generate_client_identity("laptop", 30)?;
        let cli_cert = dir.join("client.pem");
        let cli_key = dir.join("client.key");
        std::fs::write(&cli_cert, &cli.cert_pem)?;
        std::fs::write(&cli_key, &cli.key_pem)?;
        authorized
            .lock()
            .unwrap()
            .insert(cli.cert_der.clone(), "alice".into());

        let (_w3, fp3, _) = ClientEndpoint::connect_tls_custom(
            &endpoint,
            ClientServerTrust::Fingerprint(srv.fingerprint.clone()),
            Some((&cli_cert, &cli_key)),
        )
        .await?;
        assert_eq!(fp3, srv.fingerprint);

        server_task.await?;
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn dynamic_client_verifier_checks_validity_and_ca_branch() -> Result<()> {
        let cli = generate_client_identity("expiry-check", 7)?;
        let cert_der = CertificateDer::from(cli.cert_der.clone());
        let (nb, na) = crate::cert::x509_validity_unix(&cli.cert_der).unwrap();

        // 1. Resolver-authorized cert: valid inside window, rejected before/after
        let allowed_der = cli.cert_der.clone();
        let verifier = DynamicClientVerifier {
            mandatory: true,
            ca_verifier: None,
            resolver: Arc::new(move |der| (der == allowed_der.as_slice()).then_some("alice")),
        };
        assert!(
            verifier
                .verify_client_cert(
                    &cert_der,
                    &[],
                    UnixTime::since_unix_epoch(Duration::from_secs(nb + 10))
                )
                .is_ok()
        );
        assert!(matches!(
            verifier.verify_client_cert(
                &cert_der,
                &[],
                UnixTime::since_unix_epoch(Duration::from_secs(nb - 1))
            ),
            Err(TlsError::InvalidCertificate(CertificateError::NotValidYet))
        ));
        assert!(matches!(
            verifier.verify_client_cert(
                &cert_der,
                &[],
                UnixTime::since_unix_epoch(Duration::from_secs(na + 1))
            ),
            Err(TlsError::InvalidCertificate(CertificateError::Expired))
        ));

        // 2. CA-verifier branch accepts a CA-trusted cert even when not in resolver
        let mut ca_roots = RootCertStore::empty();
        ca_roots.add(cert_der.clone())?;
        let ca_verifier =
            WebPkiClientVerifier::builder_with_provider(Arc::new(ca_roots), provider()).build()?;
        let verifier_with_ca = DynamicClientVerifier {
            mandatory: true,
            ca_verifier: Some(ca_verifier),
            resolver: Arc::new(|_| None::<&'static str>),
        };
        assert!(
            verifier_with_ca
                .verify_client_cert(
                    &cert_der,
                    &[],
                    UnixTime::since_unix_epoch(Duration::from_secs(nb + 10))
                )
                .is_ok()
        );

        let other = generate_client_identity("untrusted", 7)?;
        let other_der = CertificateDer::from(other.cert_der.clone());
        let (onb, _) = crate::cert::x509_validity_unix(&other.cert_der).unwrap();
        assert!(
            verifier_with_ca
                .verify_client_cert(
                    &other_der,
                    &[],
                    UnixTime::since_unix_epoch(Duration::from_secs(onb + 10))
                )
                .is_err()
        );
        Ok(())
    }
}
