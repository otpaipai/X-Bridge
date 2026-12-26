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
// Base, raster, masks, opaque XEDA, local cursor, auxiliary streams, resize,
// asynchronous input, bounded update windows, lossless scroll patches,
// per-download sender rate, Zstd / row-delta coding, and mask history.
pub const MIN_COMPAT_FEATURES: u32 =
    1 | 2 | 4 | 8 | 16 | 32 | 64 | 128 | 256 | 512 | 1024 | 2048 | 4096;
pub const FEAT_CLUSTER_SHADOW: u32 = 8192;
pub const FEAT_LAUNCH_CATALOG: u32 = 16384;
pub const FEAT_V07_INPUT_CLIP: u32 = 32768;
pub const FEAT_DEVICE_MGMT: u32 = 65536;
pub const NEGOTIATE: u32 = MIN_COMPAT_FEATURES
    | FEAT_CLUSTER_SHADOW
    | FEAT_LAUNCH_CATALOG
    | FEAT_V07_INPUT_CLIP
    | FEAT_DEVICE_MGMT;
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
            Self::Unauthorized => "authentication required or invalid credentials",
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

#[derive(Debug, PartialEq, Eq, Clone)]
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

    #[test]
    fn requirements_negotiate_ignores_version_and_checks_baseline() {
        let v06 = Requirements {
            features: 0x7fff,
            max_body: 36 * 1024 * 1024,
            version: "0.6.0".into(),
        };
        let v07 = Requirements {
            features: 0xffff,
            max_body: 72 * 1024 * 1024,
            version: "0.7.0".into(),
        };
        let v08 = Requirements::local();
        assert_eq!(v08.features, 0x1ffff);
        assert_eq!(
            v08.negotiate(&v06),
            Some(Negotiated {
                features: 0x7fff,
                max_body: 36 * 1024 * 1024
            })
        );
        assert_eq!(
            v06.negotiate(&v08),
            Some(Negotiated {
                features: 0x7fff,
                max_body: 36 * 1024 * 1024
            })
        );
        assert_eq!(
            v08.negotiate(&v07),
            Some(Negotiated {
                features: 0xffff,
                max_body: 72 * 1024 * 1024
            })
        );
        let neg = v08.negotiate(&v08).unwrap();
        assert!(neg.has(FEAT_DEVICE_MGMT));
        assert!(!v08.negotiate(&v07).unwrap().has(FEAT_DEVICE_MGMT));

        let missing_base = Requirements {
            features: MIN_COMPAT_FEATURES ^ 128,
            ..v08.clone()
        };
        assert_eq!(v08.negotiate(&missing_base), None);

        let tiny_body = Requirements {
            max_body: 4 * 1024 * 1024 - 1,
            ..v08.clone()
        };
        assert_eq!(v08.negotiate(&tiny_body), None);
    }
}
