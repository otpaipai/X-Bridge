//! Optional authenticated streams. No server paths are accepted from a peer.
use super::*;
use std::fmt;

pub const CHUNK: usize = 64 * 1024;
pub const FILE_LIMIT: u64 = 8 * 1024 * 1024 * 1024;
pub const NAME_BYTES: usize = 240;
pub const ENTRIES: usize = 128;
pub const TEXT_LIMIT: usize = 1024 * 1024;
const FILE_TAG: u16 = 48;

/// A single portable component. Exclude hidden files, Windows device names,
/// ADS, path separators and trailing characters Windows silently strips.
pub fn check_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > NAME_BYTES
        || name.starts_with(['.', ' '])
        || name.ends_with(['.', ' '])
        || name.chars().any(|c| {
            c.is_control()
                || r#"\/:*?"<>|"#.contains(c)
                || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
        })
    {
        return Err(Error::Bounds);
    }
    let stem = name
        .split('.')
        .next()
        .unwrap()
        .trim_end()
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "AUX" | "CON" | "PRN" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|tail| {
            matches!(
                tail,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    }) {
        return Err(Error::Bounds);
    }
    Ok(())
}

fn put_name(buf: &mut Vec<u8>, name: &str) -> Result<()> {
    check_name(name)?;
    buf.push(name.len() as u8);
    buf.extend_from_slice(name.as_bytes());
    Ok(())
}

fn read_name(r: &mut Reader<'_>) -> Result<String> {
    let len = r.take(1)?[0] as usize;
    let s = std::str::from_utf8(r.take(len)?).map_err(|_| Error::Unsupported)?;
    check_name(s)?;
    Ok(s.into())
}

#[derive(Clone, PartialEq, Eq)]
pub enum FileMessage {
    List,
    Names(Vec<String>),
    Upload(String, u64),
    /// Single file and maximum payload Mbit/s. Zero is unrestricted.
    Download(String, u16),
    Ready(u64),
    Data(u64, Vec<u8>),
    End(u64),
    Stored(u64),
    Cancel,
    Rejected,
}
impl fmt::Debug for FileMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use FileMessage::*;
        f.write_str(match self {
            List => "List",
            Names(_) => "Names",
            Upload(..) => "Upload",
            Download(..) => "Download",
            Ready(_) => "Ready",
            Data(..) => "Data",
            End(_) => "End",
            Stored(_) => "Stored",
            Cancel => "Cancel",
            Rejected => "Rejected",
        })
    }
}
impl FileMessage {
    pub fn encode(self, epoch: u64) -> Result<Packet> {
        use FileMessage::*;
        if epoch == 0 {
            return Err(Error::Sequence);
        }
        let mut body = Vec::new();
        let (kind, frame) = match self {
            List => (0, 0),
            Names(names) => {
                if names.len() > ENTRIES {
                    return Err(Error::Limit);
                }
                body.push(names.len() as u8);
                for name in names {
                    put_name(&mut body, &name)?;
                }
                (1, 0)
            }
            Upload(name, size) => {
                put_name(&mut body, &name)?;
                (2, size)
            }
            Download(name, mbps) => {
                put_name(&mut body, &name)?;
                (3, u64::from(mbps))
            }
            Ready(size) => (4, size),
            Data(offset, data) => {
                if data.is_empty() || data.len() > CHUNK || offset > FILE_LIMIT - data.len() as u64
                {
                    return Err(Error::Limit);
                }
                body = data;
                (5, offset)
            }
            End(n) => (6, n),
            Stored(n) => (7, n),
            Cancel => (8, 0),
            Rejected => (9, 0),
        };
        if frame > FILE_LIMIT {
            return Err(Error::Limit);
        }
        Ok(Packet {
            tag: FILE_TAG + kind,
            stamp: Stamp { epoch, frame },
            flags: 0,
            body,
        })
    }
    pub fn decode(p: Packet, epoch: u64) -> Result<Self> {
        use FileMessage::*;
        let n = p.stamp.frame;
        if epoch == 0
            || epoch != p.stamp.epoch
            || p.flags != 0
            || n > FILE_LIMIT
            || p.body.len() > CHUNK
        {
            return Err(Error::Sequence);
        }
        let kind = p.tag.checked_sub(FILE_TAG).ok_or(Error::Unsupported)?;
        if kind == 5 {
            if p.body.is_empty() || n > FILE_LIMIT - p.body.len() as u64 {
                return Err(Error::Limit);
            }
            return Ok(Data(n, p.body));
        }
        let mut r = Reader::new(&p.body);
        let message = match kind {
            0 if n == 0 => List,
            1 if n == 0 => {
                let count = usize::from(r.take(1)?[0]);
                if count > ENTRIES {
                    return Err(Error::Limit);
                }
                Names(
                    (0..count)
                        .map(|_| read_name(&mut r))
                        .collect::<Result<_>>()?,
                )
            }
            2 => Upload(read_name(&mut r)?, n),
            3 => Download(
                read_name(&mut r)?,
                u16::try_from(n).map_err(|_| Error::Limit)?,
            ),
            4 => Ready(n),
            6 => End(n),
            7 => Stored(n),
            8 if n == 0 => Cancel,
            9 if n == 0 => Rejected,
            _ => return Err(Error::Unsupported),
        };
        r.end()?;
        Ok(message)
    }
}

pub fn check_chunk(size: u64, received: u64, offset: u64, bytes: usize) -> Result<u64> {
    if size > FILE_LIMIT
        || received != offset
        || received > size
        || bytes == 0
        || bytes > CHUNK
        || bytes as u64 > size - received
    {
        return Err(Error::Sequence);
    }
    Ok(received + bytes as u64)
}

pub fn text(data: &[u8]) -> Result<&str> {
    if data.len() > TEXT_LIMIT || data.contains(&0) {
        return Err(Error::Limit);
    }
    std::str::from_utf8(data).map_err(|_| Error::Unsupported)
}

#[derive(Clone, PartialEq, Eq)]
pub enum Clipboard {
    Read,
    Write(String),
    Value(String),
    Unsupported,
    Done,
    Watch,
}
impl fmt::Debug for Clipboard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Read => "Read",
            Self::Write(_) => "Write",
            Self::Value(_) => "Value",
            Self::Unsupported => "Unsupported",
            Self::Done => "Done",
            Self::Watch => "Watch",
        })
    }
}
impl Clipboard {
    pub fn encode(self, epoch: u64) -> Result<Packet> {
        if epoch == 0 {
            return Err(Error::Sequence);
        }
        let (tag, body) = match self {
            Self::Read => (40, vec![]),
            Self::Write(s) => (41, s.into_bytes()),
            Self::Value(s) => (42, s.into_bytes()),
            Self::Unsupported => (43, vec![]),
            Self::Done => (44, vec![]),
            Self::Watch => (45, vec![]),
        };
        text(&body)?;
        Ok(Packet {
            tag,
            flags: 0,
            body,
            stamp: Stamp { epoch, frame: 0 },
        })
    }
    pub fn decode(p: Packet, epoch: u64) -> Result<Self> {
        if epoch == 0 || epoch != p.stamp.epoch || p.stamp.frame != 0 || p.flags != 0 {
            return Err(Error::Sequence);
        }
        let data = text(&p.body)?;
        match p.tag {
            40 if data.is_empty() => Ok(Self::Read),
            41 => Ok(Self::Write(data.into())),
            42 => Ok(Self::Value(data.into())),
            43 if data.is_empty() => Ok(Self::Unsupported),
            44 if data.is_empty() => Ok(Self::Done),
            45 if data.is_empty() => Ok(Self::Watch),
            _ => Err(Error::Unsupported),
        }
    }
}
