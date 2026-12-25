//! Session commands are independent of TLS / SSH and never carry shell commands.
use super::*;
use std::fmt;

pub const MAX_CONTROL: usize = 8192;
pub const MAX_SESSIONS: usize = 32;
// Base, raster, masks, opaque XEDA, local cursor, auxiliary streams, resize,
// asynchronous input, bounded update windows, lossless scroll patches,
// per-download sender rate, Zstd / row-delta coding and mask history.
pub const NEGOTIATE: u32 = 1 | 2 | 4 | 8 | 16 | 32 | 64 | 128 | 256 | 512 | 1024 | 2048 | 4096;
pub const PREAUTH: Stamp = Stamp { epoch: 0, frame: 0 };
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
        })
    }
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
                _ => return Err(Error::Unsupported),
            }),
            _ => return Err(Error::Unsupported),
        };
        r.end()?;
        match &m {
            Attached(s)
                if s.busy && s.epoch != 0 && p.stamp.epoch == s.epoch && p.stamp.frame == 0 => {}
            Detach(s) | Detached(s) | Complete(s) | Authorize(s) | Resize(s, _) | Resized(s, _)
                if s.epoch != 0 => {}
            Granted(_) | Bind(_, _) | Bound(_, _) if p.stamp.epoch != 0 && p.stamp.frame == 0 => {}
            Attached(_)
            | Detach(_)
            | Detached(_)
            | Complete(_)
            | Authorize(_)
            | Resize(..)
            | Resized(..)
            | Granted(_)
            | Bind(_, _)
            | Bound(_, _) => return Err(Error::Sequence),
            _ if p.stamp != PREAUTH => return Err(Error::Sequence),
            _ => {}
        }
        Ok(m)
    }
}
