//! Session commands are independent of TLS / SSH and never carry shell commands.
use super::*;
use std::fmt;

pub const MAX_CONTROL: usize = 65536;
pub const MAX_SESSIONS: usize = 32;
pub const MAX_CLUSTER_SESSIONS: usize = 256;
pub const MAX_PROFILES: usize = 32;
pub const MAX_NODES: usize = 64;
pub const MAX_DEVICES: usize = 128;
pub const MAX_CERT_DER: usize = 4096;
pub const MAX_PASSWORD: usize = 256;
/// Opaque per-conversation token for `AuthChallenge` / `AuthRespond`.
pub const MAX_CHALLENGE_TOKEN: usize = 64;
/// Visible prompt line of one PAM / 2FA round (e.g. `"Verification code: "`).
pub const MAX_CHALLENGE_PROMPT: usize = 256;
/// Accumulated `PAM_TEXT_INFO` / `PAM_ERROR_MSG` banner text (may contain `\n`).
pub const MAX_CHALLENGE_INFO: usize = 512;
/// User answer to one challenge round (may legitimately be empty, e.g. Duo push).
pub const MAX_CHALLENGE_RESPONSE: usize = 256;
/// XBR2 capability bitmask. All feature bits below are unified into
/// The unified v1.1.1 baseline is mandatory. Newer features may be optional.
/// - Bits 0..=12 (`0x1fff`): base, raster, masks, opaque XEDA, local cursor,
///   auxiliary streams, resize, async input, bounded update windows, lossless
///   scroll patches, per-download sender rate, Zstd / row-delta coding, mask history.
pub const BASE_FEATURES: u32 = 0x1fff;
/// Cluster session listing, routing, and shadow/assist viewing.
pub const FEAT_CLUSTER_SHADOW: u32 = 1 << 13;
/// Desktop launch profile catalog and `CreateDesktop`.
pub const FEAT_LAUNCH_CATALOG: u32 = 1 << 14;
/// Unified input/clipboard contract (part of the mandatory XBR2 baseline).
pub const FEAT_V07_INPUT_CLIP: u32 = 1 << 15;
/// Paired client device listing and revocation.
pub const FEAT_DEVICE_MGMT: u32 = 1 << 16;
/// Multi-round PAM / 2FA challenge-response (`AuthChallenge` / `AuthRespond`)
/// and data-loss-prevention policy (`QueryPolicy` / `Policy`).
pub const FEAT_MFA_DLP: u32 = 1 << 17;
/// Optional owner-only session details (`QueryDesktop` / `Canvas` / `DesktopDetails`).
pub const FEAT_DESKTOP_INFO: u32 = 1 << 18;
/// Bounded, sorted Outbox listing over multiple authenticated packets.
pub const FEAT_FILE_PAGES: u32 = 1 << 19;
/// Single-direction batches and typed, component-by-component folder traversal.
pub const FEAT_FILE_TREE: u32 = 1 << 20;
/// Partial files can be reused after verifying their contents.
pub const FEAT_FILE_RESUME: u32 = 1 << 21;
/// Explicit, version-checked edits in the session exchange folders.
pub const FEAT_FILE_MANAGE: u32 = 1 << 22;
/// v1.1 graphics wire semantics: subpixel LCD glyphs (`width | 0x80`),
/// 512 KiB streaming Zstd (`ZSTD_STREAM` / `ZSTD_STREAM_RESET`), and
/// ephemeral `PREVIEW_FRAME` (`tag = 4`). Bit 31 remains reserved for
/// hop-by-hop QUIC multi-stream framing.
pub const FEAT_V11_GRAPHICS_STREAM: u32 = 1 << 23;
/// v1.1.1 expanded XBL1 layer & capture capacity: MAX_LAYERS = 32,
/// MAX_CAPTURE_RESOURCES = 256 MiB, MAX_BODY = 192 MiB.
pub const FEAT_V111_LAYER_CAPACITY: u32 = 1 << 24;
/// Control tag for `Control::QueryDesktop`.
pub const TAG_QUERY_DESKTOP: u16 = 104;
/// Optional lossless translation inside an existing XBL1 surface.
pub const FEAT_LAYER_COPY: u32 = 1 << 25;
/// Independent LZ4 blocks in a single reliable frame.
pub const FEAT_LZ4_BLOCKS: u32 = 1 << 26;
/// Optional fine-grained independent LZ4 blocks (256 KiB min, 512 KiB..6 MiB frames).
pub const FEAT_LZ4_FINE_BLOCKS: u32 = 1 << 27;
/// XBR3 progressive multi-slice reliable frames (`FRAME_SLICE`, `tag = 5`).
pub const FEAT_XBR3_SLICES: u32 = 1 << 28;
/// Advisory placement hints for a confirmed interactive move.
pub const FEAT_INTERACTIVE_MOVE: u32 = 1 << 29;
/// Unified XBR3 baseline: all graphics, layer-copy, and multi-block / fine-block
/// parallel LZ4 capabilities are mandatory on every XBR3 peer.
pub const MIN_COMPAT_FEATURES: u32 = BASE_FEATURES
    | FEAT_CLUSTER_SHADOW
    | FEAT_LAUNCH_CATALOG
    | FEAT_V07_INPUT_CLIP
    | FEAT_DEVICE_MGMT
    | FEAT_MFA_DLP
    | FEAT_DESKTOP_INFO
    | FEAT_FILE_PAGES
    | FEAT_FILE_TREE
    | FEAT_FILE_RESUME
    | FEAT_FILE_MANAGE
    | FEAT_V11_GRAPHICS_STREAM
    | FEAT_V111_LAYER_CAPACITY
    | FEAT_LAYER_COPY
    | FEAT_LZ4_BLOCKS
    | FEAT_LZ4_FINE_BLOCKS;
pub const NEGOTIATE: u32 = MIN_COMPAT_FEATURES | FEAT_XBR3_SLICES | FEAT_INTERACTIVE_MOVE;
pub const PREAUTH: Stamp = Stamp { epoch: 0, frame: 0 };

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Negotiated {
    pub features: u32,
    pub max_body: u32,
}

impl Negotiated {
    pub fn has(self, bit: u32) -> bool {
        (self.features & bit) == bit
    }
}

/// Public compatibility data only. Peers may supply a version for error
/// display, never arbitrary text (including invisible control characters).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requirements {
    pub features: u32,
    pub max_body: u32,
    pub version: String,
}

impl Requirements {
    pub fn local() -> Self {
        Self {
            features: NEGOTIATE,
            max_body: MAX_BODY as u32,
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }

    pub fn negotiate(&self, peer: &Self) -> Option<Negotiated> {
        const MIN_MAX_BODY: u32 = 4 * 1024 * 1024;
        if (peer.features & MIN_COMPAT_FEATURES) != MIN_COMPAT_FEATURES
            || (self.features & MIN_COMPAT_FEATURES) != MIN_COMPAT_FEATURES
            || peer.max_body < MIN_MAX_BODY
            || self.max_body < MIN_MAX_BODY
        {
            return None;
        }
        Some(Negotiated {
            features: self.features & peer.features,
            max_body: self.max_body.min(peer.max_body),
        })
    }

    fn check(&self) -> Result<()> {
        if !self
            .version
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_digit)
            || !self
                .version
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'+'))
        {
            return Err(Error::Unsupported);
        }
        Ok(())
    }
}

impl fmt::Display for Requirements {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({:#04x}, {} B)",
            self.version, self.features, self.max_body
        )
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Ord, PartialOrd, Hash)]
pub struct Id(pub [u8; 16]);

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}
impl std::str::FromStr for Id {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        if s.len() != 32 || !s.is_ascii() {
            return Err(Error::Length);
        }
        let mut buf = [0; 16];
        for (i, b) in buf.iter_mut().enumerate() {
            *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).map_err(|_| Error::Unsupported)?;
        }
        Ok(Self(buf))
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Info {
    pub id: Id,
    pub name: String,
    pub size: Size,
    pub epoch: u64,
    pub busy: bool,
    pub live: bool,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[repr(u32)]
pub enum Denial {
    Unavailable = 1,
    Busy = 2,
    Stale = 3,
    Capacity = 4,
    Protocol = 5,
    Geometry = 6,
    Unauthorized = 7,
    Forbidden = 8,
    RateLimited = 9,
}
impl fmt::Display for Denial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "session unavailable",
            Self::Busy => "session in use",
            Self::Stale => "session epoch changed",
            Self::Capacity => "session limit reached",
            Self::Protocol => "incompatible X-Bridge protocol",
            Self::Geometry => "desktop size unavailable",
            Self::Unauthorized => "authentication required or login denied",
            Self::Forbidden => "access denied by role policy",
            Self::RateLimited => "too many authentication attempts",
        })
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[repr(u8)]
pub enum ShadowAccess {
    ViewOnly = 1,
    SharedInput = 2,
}
impl ShadowAccess {
    pub(crate) fn read(r: &mut Reader<'_>) -> Result<Self> {
        match r.take(1)?[0] {
            1 => Ok(Self::ViewOnly),
            2 => Ok(Self::SharedInput),
            _ => Err(Error::Unsupported),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct DevicePair {
    pub label: String,
    pub cert_der: Vec<u8>,
}

#[derive(PartialEq, Eq, Clone)]
pub struct LoginRequest {
    pub user: String,
    pub password: String,
    pub pair: Option<DevicePair>,
}
impl fmt::Debug for LoginRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginRequest")
            .field("user", &self.user)
            .field("pair", &self.pair.as_ref().map(|p| &p.label))
            .finish_non_exhaustive()
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct AuthState {
    pub authenticated: bool,
    pub user: String,
    pub is_admin: bool,
    pub paired_fingerprint: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct TlsBootstrap {
    pub fingerprint: String,
    pub server_cert_der: Vec<u8>,
    pub tls_port: u16,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct ClusterInfo {
    pub info: Info,
    pub owner: String,
    pub node: String,
    pub endpoint: String,
    pub viewers: u8,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct DesktopProfile {
    pub id: String,
    pub label: String,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct LaunchCatalog {
    pub profiles: Vec<DesktopProfile>,
    pub nodes: Vec<String>,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct CanvasLimits {
    pub initial: Size,
    pub capacity: Size,
    pub fixed: bool,
}

impl CanvasLimits {
    pub fn for_size(self, size: Size) -> std::result::Result<Size, Denial> {
        if self.fixed && (size.w > self.capacity.w || size.h > self.capacity.h) {
            return Err(Denial::Geometry);
        }
        session_capacity(self.capacity, size)
    }
}

pub fn session_capacity(default_cap: Size, requested: Size) -> std::result::Result<Size, Denial> {
    desktop_size(requested).map_err(|_| Denial::Geometry)?;
    // Super-ultrawide requests (e.g. 5120x1440) keep their native height instead of
    // inflating Xvfb backing height to 2160, avoiding ~50% unnecessary RAM usage.
    // Standard displays (<= default_cap) retain full resize headroom up to MAX_PIXELS.
    if requested.w > default_cap.w && requested.h <= default_cap.h {
        return Ok(requested);
    }
    let expanded = Size {
        w: default_cap.w.max(requested.w),
        h: default_cap.h.max(requested.h),
    };
    if expanded.w <= MAX_SIDE
        && expanded.h <= MAX_SIDE
        && expanded.pixels().is_ok_and(|p| p <= MAX_PIXELS)
    {
        return Ok(expanded);
    }
    let max_w = ((MAX_PIXELS / requested.h as usize) as u32)
        .min(MAX_SIDE)
        .max(requested.w);
    let w = default_cap.w.min(max_w).max(requested.w);
    let max_h = ((MAX_PIXELS / w as usize) as u32)
        .min(MAX_SIDE)
        .max(requested.h);
    let h = default_cap.h.min(max_h).max(requested.h);
    Ok(Size { w, h })
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct DesktopInfo {
    pub id: Id,
    pub node: String,
    pub display: u32,
    pub capacity: Size,
    pub exchange: String,
    /// Path only. Never include X11 cookie contents.
    pub authority: String,
}

impl DesktopInfo {
    pub fn valid(&self) -> bool {
        [&self.exchange, &self.authority]
            .iter()
            .all(|s| s.starts_with('/') && s.len() <= 4096 && !s.chars().any(char::is_control))
            && !self.node.is_empty()
            && self.node.len() <= 64
            && !self.node.chars().any(char::is_control)
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct DeviceEntry {
    pub fingerprint: String,
    pub label: String,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[repr(u8)]
pub enum Channel {
    Clipboard = 1,
    Files = 2,
}
impl Channel {
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        match r.take(1)?[0] {
            1 => Ok(Self::Clipboard),
            2 => Ok(Self::Files),
            _ => Err(Error::Unsupported),
        }
    }
}

/// Private to a controller connection. Never part of Info, saved profiles or logs.
#[derive(PartialEq, Eq, Clone)]
pub struct Ticket {
    pub id: Id,
    pub epoch: u64,
    pub key: [u8; 32],
}
impl fmt::Debug for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ticket")
            .field("id", &self.id)
            .field("epoch", &self.epoch)
            .finish_non_exhaustive()
    }
}

/// Clipboard data-loss-prevention policy. Directions are named from the
/// remote session's point of view: "client-to-server" means the local
/// (viewer) clipboard may flow into the remote X session; "server-to-client"
/// means remote selections may flow out to the viewer's machine.
#[derive(Debug, PartialEq, Eq, Clone, Copy, Default)]
#[repr(u8)]
pub enum ClipboardPolicy {
    #[default]
    Bidirectional = 0,
    ClientToServerOnly = 1,
    ServerToClientOnly = 2,
    Disabled = 3,
}

impl ClipboardPolicy {
    /// Bit 0: client -> server allowed, bit 1: server -> client allowed.
    const fn mask(self) -> u8 {
        match self {
            Self::Bidirectional => 3,
            Self::ClientToServerOnly => 1,
            Self::ServerToClientOnly => 2,
            Self::Disabled => 0,
        }
    }
    const fn from_mask(m: u8) -> Self {
        match m & 3 {
            3 => Self::Bidirectional,
            1 => Self::ClientToServerOnly,
            2 => Self::ServerToClientOnly,
            _ => Self::Disabled,
        }
    }
    /// Intersection of the allowed directions of both policies.
    pub fn stricter(self, other: Self) -> Self {
        Self::from_mask(self.mask() & other.mask())
    }
    /// Local clipboard may be pasted into the remote session.
    pub fn allows_client_to_server(self) -> bool {
        self.mask() & 1 != 0
    }
    /// Remote selections may be copied out to the viewer.
    pub fn allows_server_to_client(self) -> bool {
        self.mask() & 2 != 0
    }
    fn from_wire(b: u8) -> Result<Self> {
        match b {
            0 => Ok(Self::Bidirectional),
            1 => Ok(Self::ClientToServerOnly),
            2 => Ok(Self::ServerToClientOnly),
            3 => Ok(Self::Disabled),
            _ => Err(Error::Unsupported),
        }
    }
}

impl fmt::Display for ClipboardPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Bidirectional => "bidirectional",
            Self::ClientToServerOnly => "c2s-only",
            Self::ServerToClientOnly => "s2c-only",
            Self::Disabled => "off",
        })
    }
}

impl std::str::FromStr for ClipboardPolicy {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "bidirectional" | "both" | "on" => Ok(Self::Bidirectional),
            "c2s-only" | "c2s" => Ok(Self::ClientToServerOnly),
            "s2c-only" | "s2c" => Ok(Self::ServerToClientOnly),
            "off" | "disabled" | "none" => Ok(Self::Disabled),
            _ => Err(Error::Unsupported),
        }
    }
}

/// File-transfer data-loss-prevention policy. "Upload" is viewer -> remote
/// session, "download" is remote session -> viewer.
#[derive(Debug, PartialEq, Eq, Clone, Copy, Default)]
#[repr(u8)]
pub enum FilePolicy {
    #[default]
    Bidirectional = 0,
    UploadOnly = 1,
    DownloadOnly = 2,
    Disabled = 3,
}

impl FilePolicy {
    /// Bit 0: upload allowed, bit 1: download allowed.
    const fn mask(self) -> u8 {
        match self {
            Self::Bidirectional => 3,
            Self::UploadOnly => 1,
            Self::DownloadOnly => 2,
            Self::Disabled => 0,
        }
    }
    const fn from_mask(m: u8) -> Self {
        match m & 3 {
            3 => Self::Bidirectional,
            1 => Self::UploadOnly,
            2 => Self::DownloadOnly,
            _ => Self::Disabled,
        }
    }
    /// Intersection of the allowed directions of both policies.
    pub fn stricter(self, other: Self) -> Self {
        Self::from_mask(self.mask() & other.mask())
    }
    pub fn allows_upload(self) -> bool {
        self.mask() & 1 != 0
    }
    pub fn allows_download(self) -> bool {
        self.mask() & 2 != 0
    }
    fn from_wire(b: u8) -> Result<Self> {
        match b {
            0 => Ok(Self::Bidirectional),
            1 => Ok(Self::UploadOnly),
            2 => Ok(Self::DownloadOnly),
            3 => Ok(Self::Disabled),
            _ => Err(Error::Unsupported),
        }
    }
}

impl fmt::Display for FilePolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Bidirectional => "bidirectional",
            Self::UploadOnly => "upload-only",
            Self::DownloadOnly => "download-only",
            Self::Disabled => "off",
        })
    }
}

impl std::str::FromStr for FilePolicy {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "bidirectional" | "both" | "on" => Ok(Self::Bidirectional),
            "upload-only" | "upload" => Ok(Self::UploadOnly),
            "download-only" | "download" => Ok(Self::DownloadOnly),
            "off" | "disabled" | "none" => Ok(Self::Disabled),
            _ => Err(Error::Unsupported),
        }
    }
}

/// Effective per-connection DLP policy (`Control::Policy`).
#[derive(Debug, PartialEq, Eq, Clone, Copy, Default)]
pub struct DlpPolicy {
    pub clipboard: ClipboardPolicy,
    pub files: FilePolicy,
}

impl DlpPolicy {
    /// Most restrictive combination (e.g. global config + per-user/role rule).
    pub fn stricter(self, other: Self) -> Self {
        Self {
            clipboard: self.clipboard.stricter(other.clipboard),
            files: self.files.stricter(other.files),
        }
    }
    /// The remote session may READ the viewer's clipboard (client -> server).
    pub fn allows_clipboard_read(self) -> bool {
        self.clipboard.allows_client_to_server()
    }
    /// The remote session may WRITE the viewer's clipboard (server -> client).
    pub fn allows_clipboard_write(self) -> bool {
        self.clipboard.allows_server_to_client()
    }
    /// Viewer -> remote file uploads.
    pub fn allows_file_upload(self) -> bool {
        self.files.allows_upload()
    }
    /// Remote -> viewer file downloads.
    pub fn allows_file_download(self) -> bool {
        self.files.allows_download()
    }
}

impl fmt::Display for DlpPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "clipboard={} files={}", self.clipboard, self.files)
    }
}

fn challenge_token_ok(s: &str) -> bool {
    (1..=MAX_CHALLENGE_TOKEN).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn prompt_text_ok(s: &str) -> bool {
    (1..=MAX_CHALLENGE_PROMPT).contains(&s.len()) && !s.chars().any(|c| c.is_control() && c != '\t')
}

fn info_text_ok(s: &str) -> bool {
    s.len() <= MAX_CHALLENGE_INFO
        && !s
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
}

fn response_text_ok(s: &str) -> bool {
    s.len() <= MAX_CHALLENGE_RESPONSE && !s.as_bytes().contains(&0)
}

fn truncate_utf8(s: &mut String, max: usize) {
    if s.len() > max {
        let mut cut = max;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
    }
}

/// Turn raw PAM conversation text into a valid `AuthChallenge` prompt / info
/// pair. Multi-line prompts (e.g. `pam_duo` menus) keep only their last
/// non-empty line as the prompt and move preceding lines to the info banner;
/// control characters (other than `\n` in info and `\t`) are dropped and
/// both parts are truncated at UTF-8 boundaries to the wire limits. An empty
/// prompt becomes `"Response: "`.
pub fn sanitize_challenge_text(prompt: &str, info: &str) -> (String, String) {
    let clean = |s: &str, keep_nl: bool| -> String {
        s.chars()
            .filter(|&c| !c.is_control() || c == '\t' || (keep_nl && c == '\n'))
            .collect()
    };
    let raw_prompt = prompt.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = raw_prompt.trim_end_matches('\n');
    let (head, last) = match trimmed.rfind('\n') {
        Some(i) => (&trimmed[..i], &trimmed[i + 1..]),
        None => ("", trimmed),
    };
    let mut out_info = clean(&info.replace("\r\n", "\n").replace('\r', "\n"), true);
    let head = clean(head, true);
    if !head.trim().is_empty() {
        if !out_info.is_empty() && !out_info.ends_with('\n') {
            out_info.push('\n');
        }
        out_info.push_str(&head);
    }
    let mut out_prompt = clean(last, false);
    if out_prompt.trim().is_empty() {
        out_prompt = "Response: ".to_owned();
    }
    truncate_utf8(&mut out_prompt, MAX_CHALLENGE_PROMPT);
    if out_info.len() > MAX_CHALLENGE_INFO {
        // Keep the tail: the most recent banner lines are the relevant ones.
        let mut start = out_info.len() - MAX_CHALLENGE_INFO;
        while !out_info.is_char_boundary(start) {
            start += 1;
        }
        out_info = out_info[start..].to_owned();
    }
    (out_prompt, out_info)
}

#[derive(PartialEq, Eq, Clone)]
pub enum Control {
    Hello(Requirements),
    Welcome(Requirements),
    Incompatible(Requirements),
    List,
    Sessions(Vec<Info>),
    Create(String),
    CreateSized(String, Size),
    Get(Id),
    Details(Info),
    Attach(Id),
    Attached(Info),
    Detach(Stamp),
    Detached(Stamp),
    Terminate(Id, u64),
    Terminated(Id),
    Complete(Stamp),
    Denied(Denial),
    Authorize(Stamp),
    Granted(Ticket),
    Bind(Ticket, Channel),
    Bound(u64, Channel),
    Resize(Stamp, Size),
    Resized(Stamp, Size),
    WhoAmI,
    Identity(AuthState),
    Authenticate(LoginRequest),
    PairDevice(DevicePair),
    Paired(TlsBootstrap),
    ListCluster {
        all_users: bool,
    },
    ClusterSessions(Vec<ClusterInfo>),
    RouteNode {
        node: String,
        target_user: Option<String>,
    },
    Routed,
    AttachShadow {
        id: Id,
        access: ShadowAccess,
        assistant: String,
    },
    SetShadowAccess(Stamp, ShadowAccess),
    ShadowAccessChanged(Stamp, ShadowAccess),
    ListCatalog,
    Catalog(LaunchCatalog),
    CreateDesktop {
        name: String,
        size: Option<Size>,
        profile: Option<String>,
    },
    ListDevices,
    Devices(Vec<DeviceEntry>),
    RevokeDevice(String),
    DeviceRevoked(String),
    /// Server -> client: one interactive PAM / 2FA round. `token` binds the
    /// answer to this login attempt; `info` carries accumulated
    /// `PAM_TEXT_INFO` / `PAM_ERROR_MSG` banners (may contain `\n`).
    AuthChallenge {
        token: String,
        prompt: String,
        echo: bool,
        info: String,
    },
    /// Client -> server: answer to `AuthChallenge` (redacted in `Debug`).
    AuthRespond {
        token: String,
        response: String,
    },
    QueryDesktop(Option<Id>),
    Canvas(CanvasLimits),
    DesktopDetails(DesktopInfo),
    QueryPolicy,
    Policy(DlpPolicy),
}

impl fmt::Debug for Control {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use Control::*;
        macro_rules! t {
            ($name:literal $(, $v:expr)*) => {
                f.debug_tuple($name)$(.field($v))*.finish()
            };
        }
        match self {
            Hello(r) => t!("Hello", r),
            Welcome(r) => t!("Welcome", r),
            Incompatible(r) => t!("Incompatible", r),
            List => f.write_str("List"),
            Sessions(v) => t!("Sessions", v),
            Create(n) => t!("Create", n),
            CreateSized(n, s) => t!("CreateSized", n, s),
            Get(i) => t!("Get", i),
            Details(i) => t!("Details", i),
            Attach(i) => t!("Attach", i),
            Attached(i) => t!("Attached", i),
            Detach(s) => t!("Detach", s),
            Detached(s) => t!("Detached", s),
            Terminate(i, e) => t!("Terminate", i, e),
            Terminated(i) => t!("Terminated", i),
            Complete(s) => t!("Complete", s),
            Denied(d) => t!("Denied", d),
            Authorize(s) => t!("Authorize", s),
            Granted(tk) => t!("Granted", tk),
            Bind(tk, c) => t!("Bind", tk, c),
            Bound(e, c) => t!("Bound", e, c),
            Resize(s, z) => t!("Resize", s, z),
            Resized(s, z) => t!("Resized", s, z),
            WhoAmI => f.write_str("WhoAmI"),
            Identity(a) => t!("Identity", a),
            Authenticate(r) => t!("Authenticate", r),
            PairDevice(p) => t!("PairDevice", p),
            Paired(b) => t!("Paired", b),
            ListCluster { all_users } => f
                .debug_struct("ListCluster")
                .field("all_users", all_users)
                .finish(),
            ClusterSessions(v) => t!("ClusterSessions", v),
            RouteNode { node, target_user } => f
                .debug_struct("RouteNode")
                .field("node", node)
                .field("target_user", target_user)
                .finish(),
            Routed => f.write_str("Routed"),
            AttachShadow {
                id,
                access,
                assistant,
            } => f
                .debug_struct("AttachShadow")
                .field("id", id)
                .field("access", access)
                .field("assistant", assistant)
                .finish(),
            SetShadowAccess(s, a) => t!("SetShadowAccess", s, a),
            ShadowAccessChanged(s, a) => t!("ShadowAccessChanged", s, a),
            ListCatalog => f.write_str("ListCatalog"),
            Catalog(c) => t!("Catalog", c),
            CreateDesktop {
                name,
                size,
                profile,
            } => f
                .debug_struct("CreateDesktop")
                .field("name", name)
                .field("size", size)
                .field("profile", profile)
                .finish(),
            ListDevices => f.write_str("ListDevices"),
            Devices(v) => t!("Devices", v),
            RevokeDevice(fp) => t!("RevokeDevice", fp),
            DeviceRevoked(fp) => t!("DeviceRevoked", fp),
            AuthChallenge {
                token,
                prompt,
                echo,
                info,
            } => f
                .debug_struct("AuthChallenge")
                .field("token", token)
                .field("prompt", prompt)
                .field("echo", echo)
                .field("info", info)
                .finish(),
            AuthRespond { token, .. } => f
                .debug_struct("AuthRespond")
                .field("token", token)
                .finish_non_exhaustive(),
            QueryDesktop(id) => t!("QueryDesktop", id),
            Canvas(c) => t!("Canvas", c),
            DesktopDetails(d) => t!("DesktopDetails", &d.id),
            QueryPolicy => f.write_str("QueryPolicy"),
            Policy(p) => t!("Policy", p),
        }
    }
}

pub fn desktop_size(size: Size) -> Result<Size> {
    if size.w < 320 || size.h < 240 || size.pixels()? > MAX_PIXELS {
        return Err(Error::Bounds);
    }
    Ok(size)
}

pub fn parse_size(s: &str) -> Result<Size> {
    let (w, h) = s.split_once('x').ok_or(Error::Bounds)?;
    desktop_size(Size {
        w: w.parse().map_err(|_| Error::Bounds)?,
        h: h.parse().map_err(|_| Error::Bounds)?,
    })
}

fn put_size(v: &mut Vec<u8>, size: Size) -> Result<()> {
    desktop_size(size)?;
    v.extend(size.w.to_le_bytes());
    v.extend(size.h.to_le_bytes());
    Ok(())
}

fn string(bytes: &mut Vec<u8>, s: &str) -> Result<()> {
    if s.is_empty() || s.len() > 64 || s.chars().any(char::is_control) {
        return Err(Error::Length);
    }
    bytes.push(s.len() as u8);
    bytes.extend(s.as_bytes());
    Ok(())
}
fn read_string(r: &mut Reader<'_>) -> Result<String> {
    let len = r.take(1)?[0] as usize;
    if !(1..=64).contains(&len) {
        return Err(Error::Length);
    }
    let s = std::str::from_utf8(r.take(len)?).map_err(|_| Error::Unsupported)?;
    if s.chars().any(char::is_control) {
        return Err(Error::Unsupported);
    }
    Ok(s.to_owned())
}
fn opt_string(bytes: &mut Vec<u8>, s: &str, max: usize) -> Result<()> {
    if s.len() > max || s.chars().any(char::is_control) {
        return Err(Error::Length);
    }
    bytes.push(s.len() as u8);
    bytes.extend(s.as_bytes());
    Ok(())
}
fn read_opt_string(r: &mut Reader<'_>, max: usize) -> Result<String> {
    let len = r.take(1)?[0] as usize;
    if len > max {
        return Err(Error::Length);
    }
    let s = std::str::from_utf8(r.take(len)?).map_err(|_| Error::Unsupported)?;
    if s.chars().any(char::is_control) {
        return Err(Error::Unsupported);
    }
    Ok(s.to_owned())
}
fn account(bytes: &mut Vec<u8>, s: &str) -> Result<()> {
    if s.is_empty() || s.len() > 64 || s.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(Error::Length);
    }
    bytes.push(s.len() as u8);
    bytes.extend(s.as_bytes());
    Ok(())
}
fn read_account(r: &mut Reader<'_>) -> Result<String> {
    let s = read_string(r)?;
    if s.chars().any(char::is_whitespace) {
        return Err(Error::Unsupported);
    }
    Ok(s)
}
fn profile_id(bytes: &mut Vec<u8>, s: &str) -> Result<()> {
    if !(1..=32).contains(&s.len()) {
        return Err(Error::Length);
    }
    if !s
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(Error::Unsupported);
    }
    bytes.push(s.len() as u8);
    bytes.extend(s.as_bytes());
    Ok(())
}
fn read_profile_id(r: &mut Reader<'_>) -> Result<String> {
    let len = r.take(1)?[0] as usize;
    if !(1..=32).contains(&len) {
        return Err(Error::Length);
    }
    let raw = r.take(len)?;
    if !raw
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(Error::Unsupported);
    }
    Ok(std::str::from_utf8(raw)
        .map_err(|_| Error::Unsupported)?
        .to_owned())
}
fn fingerprint_str(bytes: &mut Vec<u8>, s: &str) -> Result<()> {
    if s.is_empty() {
        return Err(Error::Length);
    }
    opt_string(bytes, s, 80)
}
fn read_fingerprint_str(r: &mut Reader<'_>) -> Result<String> {
    let s = read_opt_string(r, 80)?;
    if s.is_empty() {
        return Err(Error::Length);
    }
    Ok(s)
}
fn put_device_pair(v: &mut Vec<u8>, pair: &DevicePair) -> Result<()> {
    string(v, &pair.label)?;
    if !(64..=MAX_CERT_DER).contains(&pair.cert_der.len()) {
        return Err(Error::Length);
    }
    v.extend((pair.cert_der.len() as u16).to_le_bytes());
    v.extend(&pair.cert_der);
    Ok(())
}
fn read_device_pair(r: &mut Reader<'_>) -> Result<DevicePair> {
    let label = read_string(r)?;
    let len = r.u16()? as usize;
    if !(64..=MAX_CERT_DER).contains(&len) {
        return Err(Error::Length);
    }
    let cert_der = r.take(len)?.to_vec();
    Ok(DevicePair { label, cert_der })
}
fn read_challenge_token(r: &mut Reader<'_>) -> Result<String> {
    let len = r.take(1)?[0] as usize;
    if !(1..=MAX_CHALLENGE_TOKEN).contains(&len) {
        return Err(Error::Length);
    }
    let s = std::str::from_utf8(r.take(len)?).map_err(|_| Error::Unsupported)?;
    if !challenge_token_ok(s) {
        return Err(Error::Unsupported);
    }
    Ok(s.to_owned())
}
fn read_text16(r: &mut Reader<'_>, max: usize) -> Result<String> {
    let len = r.u16()? as usize;
    if len > max {
        return Err(Error::Length);
    }
    Ok(std::str::from_utf8(r.take(len)?)
        .map_err(|_| Error::Unsupported)?
        .to_owned())
}
fn info(v: &mut Vec<u8>, s: &Info) -> Result<()> {
    v.extend(s.id.0);
    v.extend(s.epoch.to_le_bytes());
    v.extend(s.size.w.to_le_bytes());
    v.extend(s.size.h.to_le_bytes());
    v.push(u8::from(s.busy) | u8::from(s.live) << 1);
    string(v, &s.name)
}
fn read_id(r: &mut Reader<'_>) -> Result<Id> {
    Ok(Id(r.take(16)?.try_into().unwrap()))
}
fn read_info(r: &mut Reader<'_>) -> Result<Info> {
    let id = read_id(r)?;
    let epoch = r.u64()?;
    let size = r.size()?;
    if size.pixels()? > MAX_PIXELS {
        return Err(Error::Limit);
    }
    let status = r.take(1)?[0];
    if status > 3 {
        return Err(Error::Unsupported);
    }
    let busy = status & 1 != 0;
    let live = status & 2 != 0;
    let name = read_string(r)?;
    Ok(Info {
        id,
        epoch,
        size,
        busy,
        live,
        name,
    })
}

impl Control {
    pub fn encode(&self) -> Result<Packet> {
        use Control::*;
        let mut v = vec![];
        let mut stamp = PREAUTH;
        let tag = match self {
            Hello(info) | Welcome(info) | Incompatible(info) => {
                info.check()?;
                v.extend(info.features.to_le_bytes());
                v.extend(info.max_body.to_le_bytes());
                string(&mut v, &info.version)?;
                match self {
                    Hello(_) => 16,
                    Welcome(_) => 17,
                    _ => 47,
                }
            }
            List => 18,
            Sessions(items) => {
                if items.len() > MAX_SESSIONS {
                    return Err(Error::Limit);
                }
                v.push(items.len() as u8);
                for s in items {
                    info(&mut v, s)?;
                }
                19
            }
            Create(name) => {
                string(&mut v, name)?;
                20
            }
            CreateSized(name, size) => {
                string(&mut v, name)?;
                put_size(&mut v, *size)?;
                31
            }
            Resize(s, size) | Resized(s, size) => {
                if s.epoch == 0 {
                    return Err(Error::Sequence);
                }
                stamp = *s;
                put_size(&mut v, *size)?;
                if matches!(self, Resize(..)) { 39 } else { 45 }
            }
            Get(id) => {
                v.extend(id.0);
                21
            }
            Details(s) => {
                info(&mut v, s)?;
                22
            }
            Attach(id) => {
                v.extend(id.0);
                23
            }
            Attached(s) => {
                stamp.epoch = s.epoch;
                info(&mut v, s)?;
                24
            }
            Detach(s) => {
                stamp = *s;
                25
            }
            Detached(s) => {
                stamp = *s;
                26
            }
            Terminate(id, expected) => {
                v.extend(id.0);
                v.extend(expected.to_le_bytes());
                27
            }
            Terminated(id) => {
                v.extend(id.0);
                28
            }
            Complete(s) => {
                stamp = *s;
                29
            }
            Denied(reason) => {
                v.extend((*reason as u32).to_le_bytes());
                30
            }
            Authorize(s) => {
                stamp = *s;
                35
            }
            Granted(t) | Bind(t, _) => {
                stamp.epoch = t.epoch;
                v.extend(t.id.0);
                v.extend(t.key);
                if let Bind(_, channel) = self {
                    v.push(*channel as u8);
                    37
                } else {
                    36
                }
            }
            Bound(epoch, channel) => {
                stamp.epoch = *epoch;
                v.push(*channel as u8);
                38
            }
            WhoAmI => 80,
            Identity(state) => {
                v.push(u8::from(state.authenticated) | (u8::from(state.is_admin) << 1));
                if state.authenticated {
                    account(&mut v, &state.user)?;
                } else {
                    if !state.user.is_empty()
                        || state.is_admin
                        || state.paired_fingerprint.is_some()
                    {
                        return Err(Error::Sequence);
                    }
                    v.push(0);
                }
                match &state.paired_fingerprint {
                    Some(fp) => {
                        if fp.is_empty() {
                            return Err(Error::Length);
                        }
                        opt_string(&mut v, fp, 80)?;
                    }
                    None => v.push(0),
                }
                81
            }
            Authenticate(req) => {
                account(&mut v, &req.user)?;
                if req.password.is_empty()
                    || req.password.len() > MAX_PASSWORD
                    || req.password.as_bytes().contains(&0)
                {
                    return Err(Error::Length);
                }
                v.extend((req.password.len() as u16).to_le_bytes());
                v.extend(req.password.as_bytes());
                match &req.pair {
                    Some(pair) => {
                        v.push(1);
                        put_device_pair(&mut v, pair)?;
                    }
                    None => v.push(0),
                }
                82
            }
            PairDevice(pair) => {
                put_device_pair(&mut v, pair)?;
                83
            }
            Paired(boot) => {
                opt_string(&mut v, &boot.fingerprint, 80)?;
                if boot.server_cert_der.len() > MAX_CERT_DER {
                    return Err(Error::Length);
                }
                v.extend((boot.server_cert_der.len() as u16).to_le_bytes());
                v.extend(&boot.server_cert_der);
                v.extend(boot.tls_port.to_le_bytes());
                84
            }
            ListCluster { all_users } => {
                v.push(u8::from(*all_users));
                85
            }
            ClusterSessions(items) => {
                if items.len() > MAX_CLUSTER_SESSIONS {
                    return Err(Error::Limit);
                }
                v.extend((items.len() as u16).to_le_bytes());
                for item in items {
                    info(&mut v, &item.info)?;
                    account(&mut v, &item.owner)?;
                    string(&mut v, &item.node)?;
                    opt_string(&mut v, &item.endpoint, 128)?;
                    v.push(item.viewers);
                }
                86
            }
            RouteNode { node, target_user } => {
                opt_string(&mut v, node, 128)?;
                match target_user {
                    Some(user) => {
                        v.push(1);
                        account(&mut v, user)?;
                    }
                    None => {
                        if node.is_empty() {
                            return Err(Error::Length);
                        }
                        v.push(0);
                    }
                }
                87
            }
            Routed => 88,
            AttachShadow {
                id,
                access,
                assistant,
            } => {
                v.extend(id.0);
                v.push(*access as u8);
                opt_string(&mut v, assistant, 64)?;
                89
            }
            SetShadowAccess(s, access) | ShadowAccessChanged(s, access) => {
                if s.epoch == 0 {
                    return Err(Error::Sequence);
                }
                stamp = *s;
                v.push(*access as u8);
                if matches!(self, SetShadowAccess(..)) {
                    90
                } else {
                    91
                }
            }
            ListCatalog => 93,
            Catalog(cat) => {
                if cat.profiles.len() > MAX_PROFILES || cat.nodes.len() > MAX_NODES {
                    return Err(Error::Limit);
                }
                v.push(cat.profiles.len() as u8);
                for p in &cat.profiles {
                    profile_id(&mut v, &p.id)?;
                    string(&mut v, &p.label)?;
                }
                v.push(cat.nodes.len() as u8);
                for n in &cat.nodes {
                    string(&mut v, n)?;
                }
                94
            }
            CreateDesktop {
                name,
                size,
                profile,
            } => {
                string(&mut v, name)?;
                match size {
                    Some(sz) => {
                        v.push(1);
                        put_size(&mut v, *sz)?;
                    }
                    None => v.push(0),
                }
                match profile {
                    Some(pid) => {
                        v.push(1);
                        profile_id(&mut v, pid)?;
                    }
                    None => v.push(0),
                }
                95
            }
            ListDevices => 96,
            Devices(items) => {
                if items.len() > MAX_DEVICES {
                    return Err(Error::Limit);
                }
                v.push(items.len() as u8);
                for item in items {
                    fingerprint_str(&mut v, &item.fingerprint)?;
                    opt_string(&mut v, &item.label, 64)?;
                }
                97
            }
            RevokeDevice(fp) => {
                fingerprint_str(&mut v, fp)?;
                98
            }
            DeviceRevoked(fp) => {
                fingerprint_str(&mut v, fp)?;
                99
            }
            AuthChallenge {
                token,
                prompt,
                echo,
                info,
            } => {
                if !challenge_token_ok(token) {
                    return Err(Error::Length);
                }
                if !prompt_text_ok(prompt) || !info_text_ok(info) {
                    return Err(Error::Length);
                }
                v.push(token.len() as u8);
                v.extend(token.as_bytes());
                v.extend((prompt.len() as u16).to_le_bytes());
                v.extend(prompt.as_bytes());
                v.push(u8::from(*echo));
                v.extend((info.len() as u16).to_le_bytes());
                v.extend(info.as_bytes());
                100
            }
            AuthRespond { token, response } => {
                if !challenge_token_ok(token) || !response_text_ok(response) {
                    return Err(Error::Length);
                }
                v.push(token.len() as u8);
                v.extend(token.as_bytes());
                v.extend((response.len() as u16).to_le_bytes());
                v.extend(response.as_bytes());
                101
            }
            QueryDesktop(id) => {
                if let Some(id) = id {
                    v.extend(id.0);
                }
                TAG_QUERY_DESKTOP
            }
            Canvas(c) => {
                put_size(&mut v, c.initial)?;
                put_size(&mut v, c.capacity)?;
                v.push(c.fixed as u8);
                105
            }
            DesktopDetails(d) => {
                if !d.valid() {
                    return Err(Error::Length);
                }
                v.extend(d.id.0);
                string(&mut v, &d.node)?;
                v.extend(d.display.to_le_bytes());
                put_size(&mut v, d.capacity)?;
                for field in [&d.exchange, &d.authority] {
                    v.extend((field.len() as u16).to_le_bytes());
                    v.extend(field.as_bytes());
                }
                106
            }
            QueryPolicy => 102,
            Policy(p) => {
                v.push(p.clipboard as u8);
                v.push(p.files as u8);
                103
            }
        };
        Ok(Packet {
            tag,
            flags: 0,
            stamp,
            body: v,
        })
    }

    pub fn decode(p: &Packet) -> Result<Self> {
        use Control::*;
        if p.flags != 0 || p.body.len() > MAX_CONTROL {
            return Err(Error::Unsupported);
        }
        let mut r = Reader::new(&p.body);
        let m = match p.tag {
            16 | 17 | 47 => {
                let info = Requirements {
                    features: r.u32()?,
                    max_body: r.u32()?,
                    version: read_string(&mut r)?,
                };
                info.check()?;
                match p.tag {
                    16 => Hello(info),
                    17 => Welcome(info),
                    _ => Incompatible(info),
                }
            }
            18 => List,
            19 => {
                let n = r.take(1)?[0] as usize;
                if n > MAX_SESSIONS {
                    return Err(Error::Limit);
                }
                let mut items = Vec::with_capacity(n);
                for _ in 0..n {
                    items.push(read_info(&mut r)?);
                }
                Sessions(items)
            }
            20 => Create(read_string(&mut r)?),
            31 => CreateSized(read_string(&mut r)?, desktop_size(r.size()?)?),
            39 => Resize(p.stamp, desktop_size(r.size()?)?),
            45 => Resized(p.stamp, desktop_size(r.size()?)?),
            21 => Get(read_id(&mut r)?),
            22 => Details(read_info(&mut r)?),
            23 => Attach(read_id(&mut r)?),
            24 => Attached(read_info(&mut r)?),
            25 => Detach(p.stamp),
            26 => Detached(p.stamp),
            27 => Terminate(read_id(&mut r)?, r.u64()?),
            28 => Terminated(read_id(&mut r)?),
            29 => Complete(p.stamp),
            35 => Authorize(p.stamp),
            36 | 37 => {
                let t = Ticket {
                    id: read_id(&mut r)?,
                    epoch: p.stamp.epoch,
                    key: r.take(32)?.try_into().unwrap(),
                };
                if p.tag == 36 {
                    Granted(t)
                } else {
                    Bind(t, Channel::read(&mut r)?)
                }
            }
            38 => Bound(p.stamp.epoch, Channel::read(&mut r)?),
            30 => Denied(match r.u32()? {
                1 => Denial::Unavailable,
                2 => Denial::Busy,
                3 => Denial::Stale,
                4 => Denial::Capacity,
                5 => Denial::Protocol,
                6 => Denial::Geometry,
                7 => Denial::Unauthorized,
                8 => Denial::Forbidden,
                9 => Denial::RateLimited,
                _ => return Err(Error::Unsupported),
            }),
            80 => WhoAmI,
            81 => {
                let flags = r.take(1)?[0];
                if flags > 3 {
                    return Err(Error::Unsupported);
                }
                let authenticated = flags & 1 != 0;
                let is_admin = flags & 2 != 0;
                let user = if authenticated {
                    read_account(&mut r)?
                } else {
                    if is_admin || r.take(1)?[0] != 0 {
                        return Err(Error::Sequence);
                    }
                    String::new()
                };
                let fp = read_opt_string(&mut r, 80)?;
                if !authenticated && !fp.is_empty() {
                    return Err(Error::Sequence);
                }
                Identity(AuthState {
                    authenticated,
                    user,
                    is_admin,
                    paired_fingerprint: (!fp.is_empty()).then_some(fp),
                })
            }
            82 => {
                let user = read_account(&mut r)?;
                let pw_len = r.u16()? as usize;
                if !(1..=MAX_PASSWORD).contains(&pw_len) {
                    return Err(Error::Length);
                }
                let pw_bytes = r.take(pw_len)?;
                if pw_bytes.contains(&0) {
                    return Err(Error::Unsupported);
                }
                let password = std::str::from_utf8(pw_bytes)
                    .map_err(|_| Error::Unsupported)?
                    .to_owned();
                let pair = match r.take(1)?[0] {
                    0 => None,
                    1 => Some(read_device_pair(&mut r)?),
                    _ => return Err(Error::Unsupported),
                };
                Authenticate(LoginRequest {
                    user,
                    password,
                    pair,
                })
            }
            83 => PairDevice(read_device_pair(&mut r)?),
            84 => {
                let fingerprint = read_opt_string(&mut r, 80)?;
                let der_len = r.u16()? as usize;
                if der_len > MAX_CERT_DER {
                    return Err(Error::Length);
                }
                let server_cert_der = r.take(der_len)?.to_vec();
                let tls_port = r.u16()?;
                Paired(TlsBootstrap {
                    fingerprint,
                    server_cert_der,
                    tls_port,
                })
            }
            85 => {
                let flag = r.take(1)?[0];
                if flag > 1 {
                    return Err(Error::Unsupported);
                }
                ListCluster {
                    all_users: flag == 1,
                }
            }
            86 => {
                let n = r.u16()? as usize;
                if n > MAX_CLUSTER_SESSIONS {
                    return Err(Error::Limit);
                }
                let mut items = Vec::with_capacity(n);
                for _ in 0..n {
                    items.push(ClusterInfo {
                        info: read_info(&mut r)?,
                        owner: read_account(&mut r)?,
                        node: read_string(&mut r)?,
                        endpoint: read_opt_string(&mut r, 128)?,
                        viewers: r.take(1)?[0],
                    });
                }
                ClusterSessions(items)
            }
            87 => {
                let node = read_opt_string(&mut r, 128)?;
                let target_user = match r.take(1)?[0] {
                    0 => {
                        if node.is_empty() {
                            return Err(Error::Length);
                        }
                        None
                    }
                    1 => Some(read_account(&mut r)?),
                    _ => return Err(Error::Unsupported),
                };
                RouteNode { node, target_user }
            }
            88 => Routed,
            89 => AttachShadow {
                id: read_id(&mut r)?,
                access: ShadowAccess::read(&mut r)?,
                assistant: read_opt_string(&mut r, 64)?,
            },
            90 => SetShadowAccess(p.stamp, ShadowAccess::read(&mut r)?),
            91 => ShadowAccessChanged(p.stamp, ShadowAccess::read(&mut r)?),
            93 => ListCatalog,
            94 => {
                let np = r.take(1)?[0] as usize;
                if np > MAX_PROFILES {
                    return Err(Error::Limit);
                }
                let mut profiles = Vec::with_capacity(np);
                for _ in 0..np {
                    profiles.push(DesktopProfile {
                        id: read_profile_id(&mut r)?,
                        label: read_string(&mut r)?,
                    });
                }
                let nn = r.take(1)?[0] as usize;
                if nn > MAX_NODES {
                    return Err(Error::Limit);
                }
                let mut nodes = Vec::with_capacity(nn);
                for _ in 0..nn {
                    nodes.push(read_string(&mut r)?);
                }
                Catalog(LaunchCatalog { profiles, nodes })
            }
            95 => {
                let name = read_string(&mut r)?;
                let size = match r.take(1)?[0] {
                    0 => None,
                    1 => Some(desktop_size(r.size()?)?),
                    _ => return Err(Error::Unsupported),
                };
                let profile = match r.take(1)?[0] {
                    0 => None,
                    1 => Some(read_profile_id(&mut r)?),
                    _ => return Err(Error::Unsupported),
                };
                CreateDesktop {
                    name,
                    size,
                    profile,
                }
            }
            96 => ListDevices,
            97 => {
                let n = r.take(1)?[0] as usize;
                if n > MAX_DEVICES {
                    return Err(Error::Limit);
                }
                let mut items = Vec::with_capacity(n);
                for _ in 0..n {
                    items.push(DeviceEntry {
                        fingerprint: read_fingerprint_str(&mut r)?,
                        label: read_opt_string(&mut r, 64)?,
                    });
                }
                Devices(items)
            }
            98 => RevokeDevice(read_fingerprint_str(&mut r)?),
            99 => DeviceRevoked(read_fingerprint_str(&mut r)?),
            100 => {
                let token = read_challenge_token(&mut r)?;
                let prompt = read_text16(&mut r, MAX_CHALLENGE_PROMPT)?;
                if !prompt_text_ok(&prompt) {
                    return Err(Error::Unsupported);
                }
                let echo = match r.take(1)?[0] {
                    0 => false,
                    1 => true,
                    _ => return Err(Error::Unsupported),
                };
                let info = read_text16(&mut r, MAX_CHALLENGE_INFO)?;
                if !info_text_ok(&info) {
                    return Err(Error::Unsupported);
                }
                AuthChallenge {
                    token,
                    prompt,
                    echo,
                    info,
                }
            }
            101 => {
                let token = read_challenge_token(&mut r)?;
                let response = read_text16(&mut r, MAX_CHALLENGE_RESPONSE)?;
                if !response_text_ok(&response) {
                    return Err(Error::Unsupported);
                }
                AuthRespond { token, response }
            }
            TAG_QUERY_DESKTOP => QueryDesktop(if p.body.is_empty() {
                None
            } else {
                Some(read_id(&mut r)?)
            }),
            105 => {
                let initial = desktop_size(r.size()?)?;
                let capacity = desktop_size(r.size()?)?;
                let fixed = match r.take(1)?[0] {
                    0 => false,
                    1 => true,
                    _ => return Err(Error::Unsupported),
                };
                if initial.w > capacity.w || initial.h > capacity.h {
                    return Err(Error::Bounds);
                }
                Canvas(CanvasLimits {
                    initial,
                    capacity,
                    fixed,
                })
            }
            106 => {
                let d = DesktopInfo {
                    id: read_id(&mut r)?,
                    node: read_string(&mut r)?,
                    display: r.u32()?,
                    capacity: desktop_size(r.size()?)?,
                    exchange: read_text16(&mut r, 4096)?,
                    authority: read_text16(&mut r, 4096)?,
                };
                if !d.valid() {
                    return Err(Error::Length);
                }
                DesktopDetails(d)
            }
            102 => QueryPolicy,
            103 => {
                let raw = r.take(2)?;
                Policy(DlpPolicy {
                    clipboard: ClipboardPolicy::from_wire(raw[0])?,
                    files: FilePolicy::from_wire(raw[1])?,
                })
            }
            _ => return Err(Error::Unsupported),
        };
        r.end()?;
        match &m {
            Attached(s)
                if s.busy && s.epoch != 0 && p.stamp.epoch == s.epoch && p.stamp.frame == 0 => {}
            Detach(s)
            | Detached(s)
            | Complete(s)
            | Authorize(s)
            | Resize(s, _)
            | Resized(s, _)
            | SetShadowAccess(s, _)
            | ShadowAccessChanged(s, _)
                if s.epoch != 0 => {}
            Granted(_) | Bind(_, _) | Bound(_, _) if p.stamp.epoch != 0 && p.stamp.frame == 0 => {}
            Attached(_)
            | Detach(_)
            | Detached(_)
            | Complete(_)
            | Authorize(_)
            | Resize(..)
            | Resized(..)
            | SetShadowAccess(..)
            | ShadowAccessChanged(..)
            | Granted(_)
            | Bind(_, _)
            | Bound(_, _) => return Err(Error::Sequence),
            _ if p.stamp != PREAUTH => return Err(Error::Sequence),
            _ => {}
        }
        Ok(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_query_roundtrips_and_bounds_metadata() {
        let id = Id([7; 16]);
        let initial = Size { w: 1280, h: 800 };
        let capacity = Size { w: 4096, h: 2160 };
        let mut limits = CanvasLimits {
            initial,
            capacity,
            fixed: true,
        };
        let tall = Size { w: 1440, h: 2560 };
        assert_eq!(limits.for_size(tall), Err(Denial::Geometry));
        limits.fixed = false;
        assert_eq!(limits.for_size(tall).unwrap().h, 2560);
        let mut d = DesktopInfo {
            id,
            node: "cad01".into(),
            display: 21,
            capacity,
            exchange: "/home/用户 A/X-Bridge".into(),
            authority: "/var/tmp/xb/.run/Xauthority".into(),
        };
        for c in [
            Control::QueryDesktop(None),
            Control::QueryDesktop(Some(id)),
            Control::Canvas(limits),
            Control::DesktopDetails(d.clone()),
        ] {
            let mut p = c.encode().unwrap();
            assert_eq!(Control::decode(&p).unwrap(), c);
            p.body.push(0);
            assert!(Control::decode(&p).is_err());
        }
        let mut p = Control::DesktopDetails(d.clone()).encode().unwrap();
        *p.body.last_mut().unwrap() = b'\n';
        assert!(Control::decode(&p).is_err());
        d.authority = "relative".into();
        assert!(Control::DesktopDetails(d.clone()).encode().is_err());
        d.authority = "/".repeat(4097);
        assert!(Control::DesktopDetails(d).encode().is_err());
    }

    #[test]
    fn catalog_and_create_desktop_roundtrip_and_validate() {
        let cat = LaunchCatalog {
            profiles: vec![
                DesktopProfile {
                    id: "auto".into(),
                    label: "Default Desktop (Auto)".into(),
                },
                DesktopProfile {
                    id: "light-eda_v2.1".into(),
                    label: "轻量 EDA 环境 (xfwm4 + 终端)".into(),
                },
            ],
            nodes: vec!["cad01".into(), "cad02.hpc.local".into()],
        };
        let cases = [
            Control::ListCatalog,
            Control::Catalog(LaunchCatalog {
                profiles: vec![],
                nodes: vec![],
            }),
            Control::Catalog(cat),
            Control::CreateDesktop {
                name: "Virtuoso-IC23".into(),
                size: None,
                profile: None,
            },
            Control::CreateDesktop {
                name: "Calibre-DRC".into(),
                size: Some(Size { w: 2560, h: 1440 }),
                profile: Some("light-eda_v2.1".into()),
            },
            Control::CreateDesktop {
                name: "Xterm-Only".into(),
                size: None,
                profile: Some("xterm".into()),
            },
            Control::CreateDesktop {
                name: "Sized-Default".into(),
                size: Some(Size { w: 1920, h: 1080 }),
                profile: None,
            },
        ];

        for msg in cases {
            let mut pkt = msg.encode().unwrap();
            assert_eq!(pkt.stamp, PREAUTH);
            assert_eq!(Control::decode(&pkt), Ok(msg.clone()));

            // Reject trailing bytes
            pkt.body.push(0);
            assert!(Control::decode(&pkt).is_err());

            // Reject non-PREAUTH stamps
            let mut bad_stamp = msg.encode().unwrap();
            bad_stamp.stamp = Stamp { epoch: 1, frame: 0 };
            assert_eq!(Control::decode(&bad_stamp), Err(Error::Sequence));
        }

        // Verify exact wire tags
        assert_eq!(Control::ListCatalog.encode().unwrap().tag, 93);
        assert_eq!(
            Control::Catalog(LaunchCatalog {
                profiles: vec![],
                nodes: vec![],
            })
            .encode()
            .unwrap()
            .tag,
            94
        );
        assert_eq!(
            Control::CreateDesktop {
                name: "s".into(),
                size: None,
                profile: None,
            }
            .encode()
            .unwrap()
            .tag,
            95
        );

        // Profile ID validation: 1..=32 ASCII [A-Za-z0-9._-]
        for bad_pid in [
            "",
            &"a".repeat(33),
            "xfce 4",
            "eda/1",
            "中文",
            "a:b",
            "a\nb",
        ] {
            assert!(
                Control::CreateDesktop {
                    name: "Desk".into(),
                    size: None,
                    profile: Some(bad_pid.into()),
                }
                .encode()
                .is_err(),
                "expected invalid profile_id: {bad_pid:?}"
            );
        }

        // Corrupt flag bytes on CreateDesktop must fail with Error::Unsupported
        let base_pkt = Control::CreateDesktop {
            name: "Desk".into(),
            size: None,
            profile: None,
        }
        .encode()
        .unwrap();
        // body: [4, 'D', 'e', 's', 'k', 0 (size flag), 0 (profile flag)]
        let mut bad_size_flag = base_pkt.clone();
        bad_size_flag.body[5] = 2;
        assert_eq!(Control::decode(&bad_size_flag), Err(Error::Unsupported));

        let mut bad_prof_flag = base_pkt;
        bad_prof_flag.body[6] = 0xff;
        assert_eq!(Control::decode(&bad_prof_flag), Err(Error::Unsupported));

        // Corrupt profile_id bytes on wire
        let mut bad_wire_pid = Control::CreateDesktop {
            name: "Desk".into(),
            size: None,
            profile: Some("xfce".into()),
        }
        .encode()
        .unwrap();
        let last = bad_wire_pid.body.len() - 1;
        bad_wire_pid.body[last] = b'/';
        assert_eq!(Control::decode(&bad_wire_pid), Err(Error::Unsupported));

        // Enforce MAX_PROFILES and MAX_NODES on encode & decode
        let too_many_profiles = LaunchCatalog {
            profiles: (0..=MAX_PROFILES)
                .map(|i| DesktopProfile {
                    id: format!("p{i}"),
                    label: format!("Profile {i}"),
                })
                .collect(),
            nodes: vec![],
        };
        assert_eq!(
            Control::Catalog(too_many_profiles).encode(),
            Err(Error::Limit)
        );
        let too_many_nodes = LaunchCatalog {
            profiles: vec![],
            nodes: (0..=MAX_NODES).map(|i| format!("n{i}")).collect(),
        };
        assert_eq!(Control::Catalog(too_many_nodes).encode(), Err(Error::Limit));

        let bad_cat_pkt = Packet {
            tag: 94,
            flags: 0,
            stamp: PREAUTH,
            body: vec![(MAX_PROFILES as u8) + 1],
        };
        assert_eq!(Control::decode(&bad_cat_pkt), Err(Error::Limit));
    }

    #[test]
    fn devices_management_verbs_roundtrip_and_validate() {
        let fp1 = format!("sha256:{}", "ab".repeat(32));
        let fp2 = format!("sha256:{}", "cd".repeat(32));
        let cases = [
            Control::ListDevices,
            Control::Devices(vec![]),
            Control::Devices(vec![
                DeviceEntry {
                    fingerprint: fp1.clone(),
                    label: "workstation-win11".into(),
                },
                DeviceEntry {
                    fingerprint: fp2.clone(),
                    label: String::new(),
                },
            ]),
            Control::RevokeDevice(fp1.clone()),
            Control::DeviceRevoked(fp2),
        ];
        for msg in cases {
            let mut pkt = msg.encode().unwrap();
            assert_eq!(pkt.stamp, PREAUTH);
            assert_eq!(Control::decode(&pkt), Ok(msg.clone()));

            pkt.body.push(0);
            assert!(Control::decode(&pkt).is_err());

            let mut bad_stamp = msg.encode().unwrap();
            bad_stamp.stamp = Stamp { epoch: 2, frame: 0 };
            assert_eq!(Control::decode(&bad_stamp), Err(Error::Sequence));
        }

        assert_eq!(Control::ListDevices.encode().unwrap().tag, 96);
        assert_eq!(Control::Devices(vec![]).encode().unwrap().tag, 97);
        assert_eq!(Control::RevokeDevice(fp1.clone()).encode().unwrap().tag, 98);
        assert_eq!(Control::DeviceRevoked(fp1).encode().unwrap().tag, 99);

        // Empty or oversized fingerprints rejected
        assert_eq!(
            Control::RevokeDevice(String::new()).encode(),
            Err(Error::Length)
        );
        assert_eq!(
            Control::DeviceRevoked("a".repeat(81)).encode(),
            Err(Error::Length)
        );
        assert_eq!(
            Control::Devices(vec![DeviceEntry {
                fingerprint: String::new(),
                label: "laptop".into(),
            }])
            .encode(),
            Err(Error::Length)
        );
        // Reject trailing / oversized count
        let too_many = (0..=MAX_DEVICES)
            .map(|i| DeviceEntry {
                fingerprint: format!("sha256:{i:064x}"),
                label: format!("dev-{i}"),
            })
            .collect();
        assert_eq!(Control::Devices(too_many).encode(), Err(Error::Limit));
        let bad_count = Packet {
            tag: 97,
            flags: 0,
            stamp: PREAUTH,
            body: vec![(MAX_DEVICES as u8) + 1],
        };
        assert_eq!(Control::decode(&bad_count), Err(Error::Limit));
    }

    fn challenge(token: &str, prompt: &str, echo: bool, info: &str) -> Control {
        Control::AuthChallenge {
            token: token.into(),
            prompt: prompt.into(),
            echo,
            info: info.into(),
        }
    }

    #[test]
    fn mfa_challenge_and_policy_roundtrip_with_exact_tags() {
        let duo_banner = "Duo two-factor login for alice\n\nEnter a passcode or select one of the following options:\n\n 1. Duo Push to XXX-XXX-1234\n 2. Phone call to XXX-XXX-1234";
        let cases = [
            (challenge("a1b2c3", "Password: ", false, ""), 100),
            (challenge("deadbeef", "Verification code: ", true, ""), 100),
            (
                challenge(
                    &"f".repeat(64),
                    "Passcode or option (1-2): ",
                    true,
                    duo_banner,
                ),
                100,
            ),
            (
                challenge("t", &"p".repeat(256), false, &"\n".repeat(512)),
                100,
            ),
            (
                challenge("tok-1_x.y", "Код подтверждения:\t", true, "提示\n信息"),
                100,
            ),
            (
                Control::AuthRespond {
                    token: "a1b2c3".into(),
                    response: "123456".into(),
                },
                101,
            ),
            (
                Control::AuthRespond {
                    token: "a1b2c3".into(),
                    response: String::new(),
                },
                101,
            ),
            (
                Control::AuthRespond {
                    token: "a1b2c3".into(),
                    response: "é".repeat(128),
                },
                101,
            ),
            (Control::QueryPolicy, 102),
            (Control::Policy(DlpPolicy::default()), 103),
            (
                Control::Policy(DlpPolicy {
                    clipboard: ClipboardPolicy::ServerToClientOnly,
                    files: FilePolicy::Disabled,
                }),
                103,
            ),
        ];
        for (msg, tag) in cases {
            let mut pkt = msg.encode().unwrap();
            assert_eq!(pkt.tag, tag);
            assert_eq!(pkt.stamp, PREAUTH);
            assert_eq!(Control::decode(&pkt), Ok(msg.clone()));
            pkt.body.push(0);
            assert!(Control::decode(&pkt).is_err());
            let mut bad_stamp = msg.encode().unwrap();
            bad_stamp.stamp = Stamp { epoch: 3, frame: 0 };
            assert_eq!(Control::decode(&bad_stamp), Err(Error::Sequence));
            let mut bad_flags = msg.encode().unwrap();
            bad_flags.flags = 1;
            assert!(Control::decode(&bad_flags).is_err());
            // Every strict prefix must be rejected without panicking.
            let full = msg.encode().unwrap();
            for cut in 0..full.body.len() {
                let mut short = full.clone();
                short.body.truncate(cut);
                assert!(Control::decode(&short).is_err(), "{msg:?} cut at {cut}");
            }
        }
        assert_eq!(
            Control::Policy(DlpPolicy {
                clipboard: ClipboardPolicy::Disabled,
                files: FilePolicy::UploadOnly,
            })
            .encode()
            .unwrap()
            .body,
            vec![3, 1]
        );
        assert!(Control::QueryPolicy.encode().unwrap().body.is_empty());
    }

    #[test]
    fn mfa_challenge_validation_rejects_adversarial_fields() {
        // Encode-side validation.
        for bad in [
            challenge("", "Password: ", false, ""),
            challenge(&"a".repeat(65), "Password: ", false, ""),
            challenge("bad token", "Password: ", false, ""),
            challenge("tok/1", "Password: ", false, ""),
            challenge("tök", "Password: ", false, ""),
            challenge("tok", "", false, ""),
            challenge("tok", &"p".repeat(257), false, ""),
            challenge("tok", "Pass\0word", false, ""),
            challenge("tok", "Pass\nword", false, ""),
            challenge("tok", "\u{1b}[2JPassword", false, ""),
            challenge("tok", "Password: ", false, &"i".repeat(513)),
            challenge("tok", "Password: ", false, "a\0b"),
            challenge("tok", "Password: ", false, "\u{1b}]0;pwned\u{7}"),
            challenge("tok", "Password: ", false, "a\rb"),
            Control::AuthRespond {
                token: String::new(),
                response: "1".into(),
            },
            Control::AuthRespond {
                token: "tok".into(),
                response: "a".repeat(257),
            },
            Control::AuthRespond {
                token: "tok".into(),
                response: "12\u{0}3456".into(),
            },
        ] {
            assert!(bad.encode().is_err(), "expected encode failure: {bad:?}");
        }

        let base = challenge("abc", "OTP: ", true, "hi").encode().unwrap();
        // body: [3,'a','b','c', 5,0,'O','T','P',':',' ', 1, 2,0,'h','i']
        let mut bad_echo = base.clone();
        bad_echo.body[11] = 2;
        assert_eq!(Control::decode(&bad_echo), Err(Error::Unsupported));
        let mut zero_token = base.clone();
        zero_token.body[0] = 0;
        assert_eq!(Control::decode(&zero_token), Err(Error::Length));
        let mut long_token = base.clone();
        long_token.body[0] = 65;
        assert_eq!(Control::decode(&long_token), Err(Error::Length));
        let mut bad_token_byte = base.clone();
        bad_token_byte.body[1] = b' ';
        assert_eq!(Control::decode(&bad_token_byte), Err(Error::Unsupported));
        let mut nul_prompt = base.clone();
        nul_prompt.body[6] = 0;
        assert_eq!(Control::decode(&nul_prompt), Err(Error::Unsupported));
        let mut empty_prompt = base.clone();
        empty_prompt.body.splice(4..11, [0, 0]);
        assert!(Control::decode(&empty_prompt).is_err());
        let mut huge_prompt = base.clone();
        huge_prompt.body[4] = 0x01;
        huge_prompt.body[5] = 0x01; // 257
        assert_eq!(Control::decode(&huge_prompt), Err(Error::Length));
        let mut huge_info = base.clone();
        huge_info.body[12] = 0x01;
        huge_info.body[13] = 0x02; // 513
        assert_eq!(Control::decode(&huge_info), Err(Error::Length));
        let mut esc_info = base.clone();
        esc_info.body[14] = 0x1b;
        assert_eq!(Control::decode(&esc_info), Err(Error::Unsupported));
        let mut bad_utf8 = base.clone();
        bad_utf8.body[15] = 0xff;
        assert_eq!(Control::decode(&bad_utf8), Err(Error::Unsupported));

        let resp = Control::AuthRespond {
            token: "abc".into(),
            response: "12".into(),
        }
        .encode()
        .unwrap();
        // body: [3,'a','b','c', 2,0,'1','2']
        let mut nul_resp = resp.clone();
        nul_resp.body[6] = 0;
        assert_eq!(Control::decode(&nul_resp), Err(Error::Unsupported));
        let mut huge_resp = resp.clone();
        huge_resp.body[4] = 0x01;
        huge_resp.body[5] = 0x01;
        assert_eq!(Control::decode(&huge_resp), Err(Error::Length));

        for body in [vec![4, 0], vec![0, 4], vec![0xff, 0xff], vec![0], vec![]] {
            let pkt = Packet {
                tag: 103,
                flags: 0,
                stamp: PREAUTH,
                body,
            };
            assert!(Control::decode(&pkt).is_err());
        }
        let pkt = Packet {
            tag: 102,
            flags: 0,
            stamp: PREAUTH,
            body: vec![0],
        };
        assert!(Control::decode(&pkt).is_err());

        // Deterministic random fuzz of the new tags: never panic.
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for i in 0..20_000u32 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let len = (x % 600) as usize;
            let body: Vec<u8> = (0..len)
                .map(|j| (x.rotate_left((j % 64) as u32) as u8) ^ (j as u8))
                .collect();
            let pkt = Packet {
                tag: 100 + (i % 4) as u16,
                flags: 0,
                stamp: PREAUTH,
                body,
            };
            if let Ok(m) = Control::decode(&pkt) {
                assert_eq!(m.encode().unwrap().body, pkt.body);
            }
        }
    }

    #[test]
    fn auth_respond_debug_redacts_response() {
        let msg = Control::AuthRespond {
            token: "abc123".into(),
            response: "999111-super-secret".into(),
        };
        let dbg = format!("{msg:?}");
        assert!(dbg.contains("abc123"));
        assert!(!dbg.contains("999111"), "{dbg}");
        let login = Control::Authenticate(LoginRequest {
            user: "alice".into(),
            password: "hunter2".into(),
            pair: None,
        });
        assert!(!format!("{login:?}").contains("hunter2"));
        assert_eq!(format!("{:?}", Control::QueryPolicy), "QueryPolicy");
        assert_eq!(
            format!("{:?}", Control::Create("x".into())),
            "Create(\"x\")"
        );
    }

    #[test]
    fn dlp_policy_parse_display_and_stricter() {
        use std::str::FromStr;
        for (s, p) in [
            ("bidirectional", ClipboardPolicy::Bidirectional),
            ("c2s-only", ClipboardPolicy::ClientToServerOnly),
            ("s2c-only", ClipboardPolicy::ServerToClientOnly),
            ("off", ClipboardPolicy::Disabled),
            ("disabled", ClipboardPolicy::Disabled),
            (" C2S-ONLY ", ClipboardPolicy::ClientToServerOnly),
        ] {
            assert_eq!(ClipboardPolicy::from_str(s), Ok(p));
            assert_eq!(ClipboardPolicy::from_str(&p.to_string()), Ok(p));
        }
        for (s, p) in [
            ("bidirectional", FilePolicy::Bidirectional),
            ("upload-only", FilePolicy::UploadOnly),
            ("download-only", FilePolicy::DownloadOnly),
            ("off", FilePolicy::Disabled),
            ("disabled", FilePolicy::Disabled),
        ] {
            assert_eq!(FilePolicy::from_str(s), Ok(p));
            assert_eq!(FilePolicy::from_str(&p.to_string()), Ok(p));
        }
        assert!(ClipboardPolicy::from_str("upload-only").is_err());
        assert!(FilePolicy::from_str("c2s-only").is_err());
        assert!(FilePolicy::from_str("").is_err());

        use ClipboardPolicy as C;
        let all = [
            C::Bidirectional,
            C::ClientToServerOnly,
            C::ServerToClientOnly,
            C::Disabled,
        ];
        for a in all {
            assert_eq!(a.stricter(C::Bidirectional), a);
            assert_eq!(a.stricter(C::Disabled), C::Disabled);
            assert_eq!(a.stricter(a), a);
            for b in all {
                assert_eq!(a.stricter(b), b.stricter(a));
            }
        }
        assert_eq!(
            C::ClientToServerOnly.stricter(C::ServerToClientOnly),
            C::Disabled
        );
        assert_eq!(
            FilePolicy::UploadOnly.stricter(FilePolicy::DownloadOnly),
            FilePolicy::Disabled
        );
        assert_eq!(
            FilePolicy::Bidirectional.stricter(FilePolicy::DownloadOnly),
            FilePolicy::DownloadOnly
        );

        let open = DlpPolicy::default();
        assert!(open.allows_clipboard_read() && open.allows_clipboard_write());
        assert!(open.allows_file_upload() && open.allows_file_download());
        let p = DlpPolicy {
            clipboard: C::ServerToClientOnly,
            files: FilePolicy::UploadOnly,
        }
        .stricter(DlpPolicy {
            clipboard: C::Bidirectional,
            files: FilePolicy::Bidirectional,
        });
        assert!(!p.allows_clipboard_read() && p.allows_clipboard_write());
        assert!(p.allows_file_upload() && !p.allows_file_download());
        assert_eq!(p.to_string(), "clipboard=s2c-only files=upload-only");
        let locked = p.stricter(DlpPolicy {
            clipboard: C::ClientToServerOnly,
            files: FilePolicy::DownloadOnly,
        });
        assert_eq!(
            locked,
            DlpPolicy {
                clipboard: C::Disabled,
                files: FilePolicy::Disabled
            }
        );
    }

    #[test]
    fn sanitize_challenge_text_produces_encodable_challenges() {
        let (p, i) = sanitize_challenge_text(
            "Duo two-factor login for alice\n\n 1. Duo Push\n 2. Phone call\nPasscode or option (1-2): ",
            "",
        );
        assert_eq!(p, "Passcode or option (1-2): ");
        assert_eq!(
            i,
            "Duo two-factor login for alice\n\n 1. Duo Push\n 2. Phone call"
        );
        let (p, i) = sanitize_challenge_text("Password: ", "Last login failed\r\n");
        assert_eq!(p, "Password: ");
        assert_eq!(i, "Last login failed\n");
        let (p, i) = sanitize_challenge_text("\u{1b}[31mOTP\u{7}: \n", &"x".repeat(900));
        assert_eq!(p, "[31mOTP: ");
        assert_eq!(i.len(), MAX_CHALLENGE_INFO);
        let (p, _) = sanitize_challenge_text("", "");
        assert_eq!(p, "Response: ");
        let (p, i) = sanitize_challenge_text(&"é".repeat(300), &"ü".repeat(300));
        assert!(p.len() <= MAX_CHALLENGE_PROMPT && i.len() <= MAX_CHALLENGE_INFO);
        for (prompt, info) in [("a\0b\nc\rd", "\0\u{1b}"), ("\n\n\n", "\n"), ("x", "y")] {
            let (p, i) = sanitize_challenge_text(prompt, info);
            challenge("tok", &p, false, &i).encode().unwrap();
        }
    }

    #[test]
    fn requirements_negotiate_requires_unified_xbr3_baseline() {
        let current = Requirements::local();
        assert_eq!(MIN_COMPAT_FEATURES, 0x0fff_ffff);
        assert_eq!(NEGOTIATE, 0x3fff_ffff);
        let peer = Requirements {
            features: MIN_COMPAT_FEATURES,
            ..current.clone()
        };
        assert_eq!(
            current.negotiate(&peer).unwrap().features,
            MIN_COMPAT_FEATURES
        );
        assert!(current.negotiate(&current).unwrap().has(FEAT_LAYER_COPY));
        assert!(current.negotiate(&current).unwrap().has(FEAT_LZ4_BLOCKS));
        assert!(
            current
                .negotiate(&current)
                .unwrap()
                .has(FEAT_LZ4_FINE_BLOCKS)
        );
        // Earlier XBR2 peers lacking mandatory XBR3 bits (e.g. bit 27) are rejected.
        let v120 = Requirements {
            features: 0x07ff_ffff,
            version: "1.2.0".into(),
            ..current.clone()
        };
        assert_eq!(current.negotiate(&v120), None);
        assert_eq!(
            current.negotiate(&current),
            Some(Negotiated {
                features: NEGOTIATE,
                max_body: MAX_BODY as u32,
            })
        );
        let with_future_bit = Requirements {
            features: NEGOTIATE | (1 << 30),
            max_body: 36 * 1024 * 1024,
            version: "3.1.0".into(),
        };
        assert_eq!(
            current.negotiate(&with_future_bit),
            Some(Negotiated {
                features: NEGOTIATE,
                max_body: 36 * 1024 * 1024,
            })
        );
        let v100 = Requirements {
            features: 0x7fffff,
            max_body: MAX_BODY as u32,
            version: "1.0.0".into(),
        };
        assert_eq!(current.negotiate(&v100), None);
        let v110 = Requirements {
            features: 0xffffff,
            max_body: 72 * 1024 * 1024,
            version: "1.1.0".into(),
        };
        assert_eq!(current.negotiate(&v110), None);
        for bit in 0..25u32 {
            let missing = Requirements {
                features: NEGOTIATE ^ (1 << bit),
                ..current.clone()
            };
            assert_eq!(current.negotiate(&missing), None, "bit {bit}");
        }
        let tiny_body = Requirements {
            max_body: 4 * 1024 * 1024 - 1,
            ..current.clone()
        };
        assert_eq!(current.negotiate(&tiny_body), None);
    }
}
