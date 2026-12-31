//! Composable command-line definitions for `xb-server`.
use crate::authn::PasswordAuthMode;
use crate::{display::DesktopMode, display::NumaMode, ingress, live, node, provision};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;
use xb_protocol::Size;

#[derive(Args, Clone, Copy)]
pub struct NativeOptions {
    /// Require QUIC alongside TCP. By default UDP bind failures only warn.
    #[arg(long, requires = "listen", conflicts_with = "no_quic")]
    quic: bool,
    /// Only listen on TCP/TLS. Native listeners otherwise try both transports.
    #[arg(long, requires = "listen")]
    no_quic: bool,
}

impl NativeOptions {
    pub fn mode(self) -> xb_transport::QuicMode {
        if self.no_quic {
            xb_transport::QuicMode::Disabled
        } else if self.quic {
            xb_transport::QuicMode::Required
        } else {
            xb_transport::QuicMode::Auto
        }
    }

    pub fn report(listener: &xb_transport::NativeListener) -> anyhow::Result<()> {
        if listener.quic_enabled() {
            eprintln!("QUIC listening on udp://{}", listener.local_addr()?);
        }
        Ok(())
    }
}

#[derive(Parser)]
#[command(version)]
pub struct Options {
    #[command(subcommand)]
    pub command: Action,
}

#[derive(Subcommand)]
pub enum Action {
    /// Create a new private server/client certificate set using local OpenSSL 1.1.1 or 3.x.
    InitTls(provision::Options),
    /// Resolve the selected desktop without starting a service or executing scripts.
    CheckDesktop {
        #[arg(long, default_value = "auto")]
        desktop: DesktopMode,
        #[arg(long)]
        xstartup: Option<PathBuf>,
        #[arg(long)]
        profiles: Option<PathBuf>,
        /// Also check the account's ~/.config/xbridge and /etc/xbridge.
        #[arg(long)]
        real_home: bool,
    },
    /// Run a single-user service. Only a private Unix socket is opened unless --listen is supplied.
    Serve(Box<Serve>),
    /// Route authenticated native connections to existing user services.
    Ingress(ingress::Options),
    /// Run a multi-user / multi-node HPC cluster gateway with NIS/LDAP admin shadow RBAC.
    Node(Box<node::Options>),
    /// Set or update an account password in a private PBKDF2 password file.
    Passwd(PasswdOptions),
    /// List or revoke paired client TLS device certificates.
    Devices(DevicesOptions),
    /// Fixed stdio entry for the OpenSSH xbridge subsystem.
    Gateway {
        /// Defaults to /run/xbridge-<real UID>/service.sock for the systemd template.
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// List active sessions directly on the local server over Unix domain socket.
    List(LocalList),
    /// Create a background desktop session directly on the local server.
    Create(LocalCreate),
    /// Terminate an idle session directly on the local server by ID, prefix, or name.
    #[command(visible_alias = "terminate")]
    Kill(LocalKill),
}

#[derive(Args)]
pub struct LocalSocket {
    /// Local user service Unix socket. Defaults to $XBRIDGE_SOCKET or /run/xbridge-<UID>/service.sock.
    #[arg(long)]
    pub socket: Option<PathBuf>,
    /// Optional profile directory to display local :DISPLAY numbers alongside session metadata.
    #[arg(long)]
    pub profiles: Option<PathBuf>,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args)]
pub struct LocalList {
    #[command(flatten)]
    pub conn: LocalSocket,
}

#[derive(Args)]
pub struct LocalCreate {
    /// Human-readable session name (1–64 UTF-8 bytes).
    pub name: String,
    /// Initial desktop resolution, e.g. 2560x1440. Defaults to the server's configured size.
    #[arg(long, value_parser = xb_protocol::control::parse_size)]
    pub size: Option<Size>,
    /// Optional desktop environment profile ID (e.g. 'auto', 'xfce', 'light-eda', 'xterm').
    #[arg(long)]
    pub desktop_profile: Option<String>,
    #[command(flatten)]
    pub conn: LocalSocket,
}

#[derive(Args)]
pub struct LocalKill {
    /// Session 32-hex ID, unique hex ID prefix (>=4 chars), or exact session name.
    pub target: String,
    /// Local user service Unix socket. Defaults to $XBRIDGE_SOCKET or /run/xbridge-<UID>/service.sock.
    #[arg(long)]
    pub socket: Option<PathBuf>,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args)]
pub struct PasswdOptions {
    /// Account name (defaults to current OS username).
    #[arg(long)]
    pub user: Option<String>,
    /// Target PBKDF2 password file (defaults to ~/.config/xbridge/passwd).
    #[arg(long)]
    pub file: Option<PathBuf>,
    /// Read the password from a single line on stdin.
    #[arg(long)]
    pub stdin: bool,
}

#[derive(Args)]
pub struct DevicesOptions {
    #[command(subcommand)]
    pub action: DeviceAction,
    /// Authorized client certificates directory (defaults to ~/.config/xbridge/authorized_clients).
    #[arg(long)]
    pub dir: Option<PathBuf>,
    /// Optional shared node-readable authorized directory (defaults to /var/lib/xbridge-auth/<UID> if present).
    #[arg(long)]
    pub extra_dir: Option<PathBuf>,
    /// Optional node gateway TLS directory containing paired_clients.json (defaults to ~/.config/xbridge/node-tls).
    #[arg(long)]
    pub node_tls_dir: Option<PathBuf>,
    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    pub json: bool,
}

#[derive(Subcommand)]
pub enum DeviceAction {
    /// List all paired device certificates and their SHA-256 fingerprints.
    List,
    /// Revoke a paired device certificate by filename or SHA-256 fingerprint prefix.
    Revoke { target: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Profile {
    #[default]
    Default,
    Eda,
}

impl std::str::FromStr for Profile {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim() {
            "default" => Ok(Self::Default),
            "eda" => Ok(Self::Eda),
            other => Err(format!("expected 'default' or 'eda', got '{other}'")),
        }
    }
}

#[derive(Args)]
pub struct Serve {
    /// Installed wrappers share one managed backend per UID on this host.
    #[arg(long, hide = true)]
    pub managed: bool,
    /// Unix socket in a private directory owned by the current user.
    #[arg(long)]
    pub socket: PathBuf,
    /// Use a synthetic .cap recording for transport verification.
    #[arg(
        long,
        hide = true,
        conflicts_with = "xvfb",
        required_unless_present = "xvfb"
    )]
    pub trace: Option<PathBuf>,
    /// Use the X-Bridge Xvfb binary for persistent XFCE desktops.
    #[arg(long, requires = "profiles", required_unless_present = "trace")]
    pub xvfb: Option<PathBuf>,
    /// Private persistent profile directory. Files are kept after logout.
    #[arg(long, requires = "xvfb")]
    pub profiles: Option<PathBuf>,
    #[arg(long, default_value_t = 1920)]
    pub width: u32,
    #[arg(long, default_value_t = 1080)]
    pub height: u32,
    /// Hard width and height limits for creation and resize, e.g. 5120x1440.
    #[arg(long, requires = "xvfb", value_parser = xb_protocol::control::parse_size)]
    pub max_size: Option<Size>,
    /// Desktop environment to launch: 'auto' (<profiles>/xstartup or XFCE), 'xfce', 'mate', 'gnome', 'openbox', 'xterm', or 'xstartup'.
    #[arg(long, requires = "xvfb", default_value = "auto")]
    pub desktop: DesktopMode,
    /// Executable VNC-style startup script for new sessions (overrides default XFCE session command).
    #[arg(long, requires = "xvfb")]
    pub xstartup: Option<PathBuf>,
    /// Enable offline Fcitx5 Pinyin in new desktop profiles (Ctrl+Space).
    #[arg(long, requires = "xvfb")]
    pub pinyin: bool,
    /// Use the current user's real HOME, USER, SHELL, and native XFCE desktop instead of a synthetic sandbox HOME.
    #[arg(long, requires = "xvfb")]
    pub real_home: bool,
    /// Compatibility with pipeline comparisons in the test harness.
    #[arg(long, hide = true, requires = "xvfb", conflicts_with = "pixels")]
    profile: Option<Profile>,
    /// Disable drawing commands and send only lossless images.
    #[arg(long, hide = true, requires = "xvfb")]
    pub pixels: bool,
    /// Split mixed-validity copies into known rectangles and lossless residuals.
    #[arg(long, hide = true, requires = "xvfb", conflicts_with = "pixels")]
    pub split: bool,
    /// Combine compatible root copies within a single window movement update.
    #[arg(long, hide = true, requires = "xvfb", conflicts_with = "pixels")]
    pub merge_moves: bool,
    /// Enable the experimental window tree and verified underlay. Implies --split.
    #[arg(long, hide = true, requires = "xvfb", conflicts_with = "pixels")]
    pub layers: bool,
    /// Cache visible areas of regular pixmaps on the client. Implies --split.
    #[arg(long, hide = true, requires = "xvfb", conflicts_with = "pixels")]
    pub pixmaps: bool,
    /// Replay reduced X11 solid raster operations and verified zero-width lines.
    #[arg(long, hide = true, requires = "xvfb", conflicts_with = "pixels")]
    pub raster: bool,
    /// Use visible monochrome glyphs and verified binary patterns. Implies --split.
    #[arg(long, hide = true, requires = "xvfb", conflicts_with = "pixels")]
    pub masks: bool,
    /// Compare root patches with the ordered client shadow. Costs an extra desktop.
    #[arg(long, hide = true, requires = "xvfb", conflicts_with = "pixels")]
    pub delta: bool,
    /// Reuse byte-exact translations, including diagonal moves, in root patches. Implies --delta.
    #[arg(long, hide = true, requires = "xvfb", conflicts_with = "pixels")]
    pub scroll: bool,
    /// Encode eligible remaining patches as opaque XEDA tiles before frame compression.
    #[arg(long, hide = true, requires = "xvfb", conflicts_with = "pixels")]
    pub xeda: bool,
    /// Cache recurring residual root image patches across frames in bounded client surfaces.
    #[arg(long, hide = true, requires = "xvfb", conflicts_with = "pixels")]
    pub image_cache: bool,
    /// Frame compression policy ('auto' by default, 'lz4', 'zstd1', or 'zstd4').
    #[arg(long)]
    pub compression: Option<live::CompressionMode>,
    /// Forbid temporary downsampled previews and predictive window movement.
    #[arg(long, requires = "xvfb")]
    pub strict_lossless: bool,
    /// Test only. Grab the isolated X server and compare every tick to GetImage.
    #[arg(long, hide = true, requires = "xvfb")]
    pub audit: bool,
    /// Wake idle update windows on X11 damage instead of sending continuous idle replies.
    #[arg(long, hide = true, requires = "xvfb")]
    pub idle_wake: bool,
    /// Per-session NUMA socket affinity: 'auto' (round-robin on multi-socket), 'off', or node ID.
    #[arg(long, requires = "xvfb", default_value = "auto")]
    pub numa: NumaMode,
    /// Diagnostic only. Write local, per-sample counts and timings to a new CSV file.
    #[arg(long, hide = true, requires = "xvfb")]
    pub capture_stats: Option<PathBuf>,
    #[arg(long)]
    pub listen: Option<std::net::SocketAddr>,
    #[command(flatten)]
    pub transport: crate::cli::NativeOptions,
    /// Automatically generate/load server TLS credentials and enable hot-reloaded device pairing.
    #[arg(long, requires = "listen")]
    pub auto_tls: bool,
    /// Directory for --auto-tls server credentials (defaults to ~/.config/xbridge/tls).
    #[arg(long, requires = "auto_tls")]
    pub tls_dir: Option<PathBuf>,
    /// Extra DNS/IP SubjectAltNames for --auto-tls server certificate generation.
    #[arg(long, requires = "auto_tls")]
    pub tls_host: Vec<String>,
    /// Hot-reloaded directory of paired client .pem certificates.
    #[arg(long)]
    pub authorized_dir: Option<PathBuf>,
    /// Secondary directory where paired client .pem certificates are mirrored (e.g. for xbridge-node when $HOME is 0700).
    #[arg(long)]
    pub extra_authorized_dir: Option<PathBuf>,
    /// Public server TLS certificate PEM advertised during SSH PairDevice when an external node gateway owns TLS.
    #[arg(long)]
    pub public_tls_cert: Option<PathBuf>,
    /// Public TLS port advertised during SSH PairDevice when an external node gateway owns TLS.
    #[arg(long)]
    pub public_tls_port: Option<u16>,
    /// Password login on --listen: 'off', 'passwd' (default with --auto-tls), 'pam', or 'auto'.
    #[arg(long)]
    pub password_auth: Option<PasswordAuthMode>,
    /// Require PAM account approval on device connections even in passwd/off mode.
    #[arg(long)]
    pub pam_check_devices: bool,
    /// Linux PAM service name when password-auth uses PAM.
    #[arg(long, default_value = "xbridge")]
    pub pam_service: String,
    /// Private PBKDF2 password file (defaults to ~/.config/xbridge/passwd).
    #[arg(long)]
    pub passwd_file: Option<PathBuf>,
    /// Logical owner username (defaults to current OS account name).
    #[arg(long)]
    pub owner_user: Option<String>,
    /// Logical owner HOME directory override (defaults to current OS account HOME).
    #[arg(long)]
    pub owner_home: Option<PathBuf>,
    /// Logical node name for cluster session discovery (defaults to hostname).
    #[arg(long)]
    pub node_name: Option<String>,
    /// Direct P2P host:port advertised for this node in cluster session discovery.
    #[arg(long)]
    pub advertise_endpoint: Option<String>,
    /// Shared directory for multi-node cluster session discovery.
    #[arg(long)]
    pub cluster_dir: Option<PathBuf>,
    #[arg(long, requires = "listen")]
    pub ca: Option<PathBuf>,
    #[arg(long, requires = "listen")]
    pub cert: Option<PathBuf>,
    #[arg(long, requires = "listen")]
    pub key: Option<PathBuf>,
    /// Public certificate of an authorized device. Repeat for additional devices.
    #[arg(long, requires = "listen")]
    pub allow_client: Vec<PathBuf>,
    /// Also accept local connections from the service account running ingress.
    #[arg(long)]
    pub ingress_uid: Option<u32>,
    /// Name shared with the ingress route, independent of the X11 display.
    #[arg(long, default_value = "default", requires = "ingress_uid")]
    pub channel: String,
    /// Clipboard data-loss-prevention policy: 'bidirectional', 'c2s-only', 's2c-only', or 'off'.
    #[arg(
        long,
        default_value = "bidirectional",
        value_parser = crate::dlp::parse_clipboard_policy
    )]
    pub clipboard_policy: xb_protocol::control::ClipboardPolicy,
    /// File-transfer data-loss-prevention policy: 'bidirectional', 'upload-only', 'download-only', or 'off'.
    #[arg(
        long,
        default_value = "bidirectional",
        value_parser = crate::dlp::parse_file_policy
    )]
    pub file_policy: xb_protocol::control::FilePolicy,
    /// Structured JSON SIEM audit log destination: 'stderr', 'off', or file path.
    #[arg(long, default_value = "off")]
    pub audit_log: crate::audit::AuditLogTarget,
}

impl Serve {
    /// Live desktops use the complete pipeline. Only isolated algorithm fixtures
    /// and synthetic trace replay start with the conservative set of operations.
    pub fn configure_graphics(&mut self) -> live::CompressionMode {
        let isolated = self.pixels
            || self.split
            || self.merge_moves
            || self.layers
            || self.pixmaps
            || self.raster
            || self.masks
            || self.delta
            || self.scroll
            || self.xeda
            || self.image_cache
            || self.idle_wake;
        let full = self.xvfb.is_some() && self.profile.map_or(!isolated, |p| p == Profile::Eda);
        if full {
            self.split = true;
            self.merge_moves = true;
            self.layers = true;
            self.pixmaps = true;
            self.raster = true;
            self.masks = true;
            self.delta = true;
            self.scroll = true;
            self.xeda = true;
            self.image_cache = true;
            self.idle_wake = true;
        }
        self.compression.unwrap_or(if full {
            live::CompressionMode::Auto
        } else {
            live::CompressionMode::Lz4
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use live::CompressionMode;

    fn desktop(extra: &[&str]) -> Box<Serve> {
        let args = [
            "xb-server",
            "serve",
            "--socket",
            "s",
            "--xvfb",
            "Xvfb",
            "--profiles",
            "p",
        ];
        let Action::Serve(opts) =
            Options::try_parse_from(args.into_iter().chain(extra.iter().copied()))
                .unwrap()
                .command
        else {
            unreachable!()
        };
        opts
    }

    #[test]
    fn live_defaults_enable_full_pipeline_without_forcing_strict_mode() {
        let mut live = desktop(&[]);
        assert_eq!(live.configure_graphics(), CompressionMode::Auto);
        assert!(
            live.split
                && live.merge_moves
                && live.layers
                && live.pixmaps
                && live.raster
                && live.masks
        );
        assert!(live.delta && live.scroll && live.xeda && live.image_cache && live.idle_wake);
        assert!(!live.pixels && !live.strict_lossless);
        let mut strict = desktop(&[
            "--compression",
            "zstd4",
            "--strict-lossless",
            "--audit",
            "--capture-stats",
            "log",
        ]);
        assert_eq!(strict.configure_graphics(), CompressionMode::Zstd4);
        assert!(strict.xeda && strict.idle_wake && strict.strict_lossless);
        let mut fixture = desktop(&["--pixmaps"]);
        assert_eq!(fixture.configure_graphics(), CompressionMode::Lz4);
        assert!(fixture.pixmaps && !fixture.xeda && !fixture.idle_wake);
    }

    #[test]
    fn serve_help_shows_operations_and_hides_algorithm_fixtures() {
        let mut cmd = Options::command();
        let serve = cmd.find_subcommand_mut("serve").unwrap();
        let help = serve.render_long_help().to_string();
        for arg in [
            "compression",
            "strict-lossless",
            "numa",
            "quic",
            "audit-log",
        ] {
            assert!(help.contains(&format!("--{arg}")), "{arg}");
        }
        for arg in [
            "trace",
            "profile",
            "audit",
            "capture-stats",
            "pixels",
            "split",
            "merge-moves",
            "layers",
            "pixmaps",
            "raster",
            "masks",
            "delta",
            "scroll",
            "xeda",
            "image-cache",
            "idle-wake",
        ] {
            assert!(
                !help.split_whitespace().any(|s| s == format!("--{arg}")),
                "{arg}"
            );
        }
    }
}
