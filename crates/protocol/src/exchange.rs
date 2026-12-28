//! Optional authenticated streams. No server paths are accepted from a peer.
use super::*;
use std::fmt;

pub const CHUNK: usize = 64 * 1024;
pub const FILE_LIMIT: u64 = 8 * 1024 * 1024 * 1024;
pub const NAME_BYTES: usize = 240;
pub const ENTRIES: usize = 128;
/// Bound total memory and work for one directory snapshot, independently
/// of the wire packet size. The user is told when the scan stops early.
pub const MAX_LISTING: usize = 16_384;
pub const MAX_DEPTH: usize = 32;

/// A tree stream cannot switch directions. Only normal file messages may
/// carry payload. Enter and Leave always operate on one checked component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Upload,
    Download,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    /// A directory has no size. Empty files carry Some(0).
    pub size: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PageEnd {
    More = 0,
    Complete = 1,
    Truncated = 2,
}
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

fn put_names(buf: &mut Vec<u8>, names: Vec<String>, end: Option<PageEnd>) -> Result<()> {
    if names.len() > ENTRIES || (end == Some(PageEnd::More) && names.len() != ENTRIES) {
        return Err(Error::Limit);
    }
    buf.push(names.len() as u8);
    for name in names {
        put_name(buf, &name)?;
    }
    Ok(())
}

/// Management is separate from the two directional file batches.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Area {
    Inbox,
    Outbox,
}

impl Area {
    pub fn label(self) -> &'static str {
        match self {
            Self::Inbox => "Inbox",
            Self::Outbox => "Outbox",
        }
    }
}

pub type Revision = [u8; 16];
#[derive(Clone, PartialEq, Eq)]
pub enum Change {
    Rename(String),
    Move(Vec<String>),
    Delete { recursive: bool },
}

fn put_folder(buf: &mut Vec<u8>, parts: Vec<String>) -> Result<()> {
    if parts.len() > MAX_DEPTH {
        return Err(Error::Limit);
    }
    buf.push(parts.len() as u8);
    for part in parts {
        put_name(buf, &part)?;
    }
    Ok(())
}

fn read_folder(r: &mut Reader<'_>) -> Result<Vec<String>> {
    let count = usize::from(r.take(1)?[0]);
    if count > MAX_DEPTH {
        return Err(Error::Limit);
    }
    (0..count).map(|_| read_name(r)).collect()
}

#[derive(Clone, PartialEq, Eq)]
pub enum FileMessage {
    Manage(Area, Vec<String>),
    Inventory(Vec<(Entry, Revision)>, PageEnd),
    Edit(String, Revision, Change),
    Batch(Direction),
    Enter(String),
    Leave,
    Children(Vec<Entry>, PageEnd),
    List,
    ListPages,
    Page(Vec<String>, PageEnd),
    Names(Vec<String>),
    Upload(String, u64),
    /// Single file and maximum payload Mbit/s. Zero is unrestricted.
    Download(String, u16),
    Ready(u64),
    ResumeReady(u64),
    Offset(u64),
    Prefix(u64, [u8; 32]),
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
            Manage(..) => "Manage",
            Inventory(..) => "Inventory",
            Edit(..) => "Edit",
            Batch(_) => "Batch",
            Enter(_) => "Enter",
            Leave => "Leave",
            Children(..) => "Children",
            List => "List",
            ListPages => "ListPages",
            Page(..) => "Page",
            Names(_) => "Names",
            Upload(..) => "Upload",
            Download(..) => "Download",
            Ready(_) => "Ready",
            ResumeReady(_) => "ResumeReady",
            Offset(_) => "Offset",
            Prefix(..) => "Prefix",
            Data(..) => "Data",
            End(_) => "End",
            Stored(_) => "Stored",
            Cancel => "Cancel",
            Rejected => "Rejected",
        })
    }
}
impl FileMessage {
    // Only an opening request can opt into the extended handshake. Normalise
    // it before enforcing gateway policy, including on a retained desktop.
    pub fn encode_open(self, epoch: u64, resume: bool) -> Result<Packet> {
        let mut packet = self.encode(epoch)?;
        if resume {
            packet.tag = match packet.tag {
                50 => 66,
                51 => 67,
                60 => 68,
                _ => return Err(Error::Unsupported),
            };
        }
        Ok(packet)
    }

    pub fn decode_open(mut packet: Packet, epoch: u64) -> Result<(Self, bool)> {
        let original = packet.tag;
        packet.tag = match original {
            66 => 50,
            67 => 51,
            68 => 60,
            tag => tag,
        };
        let resume = packet.tag != original;
        Ok((Self::decode(packet, epoch)?, resume))
    }

    pub fn encode(self, epoch: u64) -> Result<Packet> {
        use FileMessage::*;
        if epoch == 0 {
            return Err(Error::Sequence);
        }
        let mut body = Vec::new();
        let (kind, frame) = match self {
            Manage(area, path) => {
                put_folder(&mut body, path)?;
                (24, u64::from(area == Area::Outbox))
            }
            Edit(name, rev, change) => {
                put_name(&mut body, &name)?;
                body.extend_from_slice(&rev);
                let mode = match change {
                    Change::Rename(to) => {
                        put_name(&mut body, &to)?;
                        0
                    }
                    Change::Move(path) => {
                        put_folder(&mut body, path)?;
                        1
                    }
                    Change::Delete { recursive } => 2 + u64::from(recursive),
                };
                (26, mode)
            }
            Inventory(items, end) => {
                if items.len() > ENTRIES || (end == PageEnd::More && items.len() != ENTRIES) {
                    return Err(Error::Limit);
                }
                body.push(items.len() as u8);
                for (entry, rev) in items {
                    put_name(&mut body, &entry.name)?;
                    if entry.size.is_some_and(|n| n > FILE_LIMIT) {
                        return Err(Error::Limit);
                    }
                    body.extend_from_slice(&entry.size.unwrap_or(u64::MAX).to_le_bytes());
                    body.extend_from_slice(&rev);
                }
                (25, end as u64)
            }
            Batch(direction) => (12, u64::from(direction == Direction::Download)),
            Enter(name) => {
                put_name(&mut body, &name)?;
                (13, 0)
            }
            Leave => (14, 0),
            Children(entries, end) => {
                if entries.len() > ENTRIES || (end == PageEnd::More && entries.len() != ENTRIES) {
                    return Err(Error::Limit);
                }
                body.push(entries.len() as u8);
                for entry in entries {
                    put_name(&mut body, &entry.name)?;
                    if entry.size.is_some_and(|n| n > FILE_LIMIT) {
                        return Err(Error::Limit);
                    }
                    body.extend_from_slice(&entry.size.unwrap_or(u64::MAX).to_le_bytes());
                }
                (15, end as u64)
            }
            List => (0, 0),
            ListPages => (10, 0),
            Page(names, end) => {
                put_names(&mut body, names, Some(end))?;
                (11, end as u64)
            }
            Names(names) => {
                put_names(&mut body, names, None)?;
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
            ResumeReady(size) => (21, size),
            Offset(pos) => (22, pos),
            Prefix(pos, digest) => {
                body.extend_from_slice(&digest);
                (23, pos)
            }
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
            12 if n == 0 => Batch(Direction::Upload),
            12 if n == 1 => Batch(Direction::Download),
            13 if n == 0 => Enter(read_name(&mut r)?),
            14 if n == 0 => Leave,
            24 if n <= 1 => Manage(
                if n == 0 { Area::Inbox } else { Area::Outbox },
                read_folder(&mut r)?,
            ),
            26 if n <= 3 => {
                let name = read_name(&mut r)?;
                let rev = r.take(16)?.try_into().unwrap();
                let action = match n {
                    0 => Change::Rename(read_name(&mut r)?),
                    1 => Change::Move(read_folder(&mut r)?),
                    _ => Change::Delete { recursive: n == 3 },
                };
                Edit(name, rev, action)
            }
            15 | 25 if n <= 2 => {
                let count = usize::from(r.take(1)?[0]);
                if count > ENTRIES || (n == 0 && count != ENTRIES) {
                    return Err(Error::Limit);
                }
                let mut entries = Vec::with_capacity(count);
                let mut marked = Vec::new();
                for _ in 0..count {
                    let name = read_name(&mut r)?;
                    let size = match u64::from_le_bytes(r.take(8)?.try_into().unwrap()) {
                        u64::MAX => None,
                        n if n <= FILE_LIMIT => Some(n),
                        _ => return Err(Error::Limit),
                    };
                    let entry = Entry { name, size };
                    if kind == 25 {
                        marked.push((entry, r.take(16)?.try_into().unwrap()));
                    } else {
                        entries.push(entry);
                    }
                }
                let end = match n {
                    0 => PageEnd::More,
                    1 => PageEnd::Complete,
                    _ => PageEnd::Truncated,
                };
                if kind == 25 {
                    Inventory(marked, end)
                } else {
                    Children(entries, end)
                }
            }
            0 if n == 0 => List,
            10 if n == 0 => ListPages,
            1 | 11 if (kind == 1 && n == 0) || (kind == 11 && n <= 2) => {
                let count = usize::from(r.take(1)?[0]);
                if count > ENTRIES || (kind == 11 && n == 0 && count != ENTRIES) {
                    return Err(Error::Limit);
                }
                let names = (0..count)
                    .map(|_| read_name(&mut r))
                    .collect::<Result<_>>()?;
                match (kind, n) {
                    (1, _) => Names(names),
                    (_, 0) => Page(names, PageEnd::More),
                    (_, 1) => Page(names, PageEnd::Complete),
                    _ => Page(names, PageEnd::Truncated),
                }
            }
            2 => Upload(read_name(&mut r)?, n),
            3 => Download(
                read_name(&mut r)?,
                u16::try_from(n).map_err(|_| Error::Limit)?,
            ),
            4 => Ready(n),
            21 => ResumeReady(n),
            22 => Offset(n),
            23 => Prefix(n, r.take(32)?.try_into().unwrap()),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_openers_preserve_direction_and_validate_lengths() {
        use FileMessage::*;
        for msg in [
            Upload("f".into(), FILE_LIMIT),
            Download("f".into(), 3),
            Batch(Direction::Upload),
            Batch(Direction::Download),
        ] {
            for extended in [false, true] {
                let p = msg.clone().encode_open(2, extended).unwrap();
                assert_eq!(
                    FileMessage::decode_open(p, 2).unwrap(),
                    (msg.clone(), extended)
                );
            }
        }
        assert!(List.encode_open(2, true).is_err());
        for msg in [ResumeReady(0), Offset(FILE_LIMIT), Prefix(10, [0x54; 32])] {
            let mut p = msg.clone().encode(1).unwrap();
            assert_eq!(FileMessage::decode(p.clone(), 1).unwrap(), msg);
            p.body.push(0);
            assert!(FileMessage::decode(p, 1).is_err());
        }
        let mut short = Prefix(4, [0; 32]).encode(1).unwrap();
        short.body.pop();
        assert!(FileMessage::decode(short, 1).is_err());
        assert!(Offset(FILE_LIMIT + 1).encode(1).is_err());
    }

    #[test]
    fn remote_edit_messages_are_bounded_and_cannot_target_the_root() {
        use FileMessage::*;
        for msg in [
            Manage(Area::Inbox, vec![]),
            Manage(Area::Outbox, vec!["目录".into(); MAX_DEPTH]),
            Edit("one".into(), [1; 16], Change::Rename("two".into())),
            Edit("one".into(), [2; 16], Change::Move(vec![])),
            Edit("one".into(), [3; 16], Change::Delete { recursive: false }),
            Edit("one".into(), [4; 16], Change::Delete { recursive: true }),
            Inventory(
                vec![
                    (
                        Entry {
                            name: "x".repeat(NAME_BYTES),
                            size: None
                        },
                        [2; 16]
                    );
                    ENTRIES
                ],
                PageEnd::More,
            ),
        ] {
            let mut p = msg.clone().encode(3).unwrap();
            assert_eq!(FileMessage::decode(p.clone(), 3).unwrap(), msg);
            p.body.push(0);
            assert!(FileMessage::decode(p, 3).is_err());
        }
        assert!(
            Manage(Area::Inbox, vec!["x".into(); MAX_DEPTH + 1])
                .encode(1)
                .is_err()
        );
        assert!(
            Edit(".".into(), [0; 16], Change::Delete { recursive: true })
                .encode(1)
                .is_err()
        );
        assert!(
            Edit("x".into(), [0; 16], Change::Move(vec!["..".into()]))
                .encode(1)
                .is_err()
        );
        assert!(
            Edit("x".into(), [0; 16], Change::Rename("a/b".into()))
                .encode(1)
                .is_err()
        );
    }

    #[test]
    fn directory_messages_are_bounded_components() {
        use FileMessage::*;
        let page = vec![
            Entry {
                name: "库".into(),
                size: None,
            },
            Entry {
                name: "empty".into(),
                size: Some(0),
            },
            Entry {
                name: "large".into(),
                size: Some(FILE_LIMIT),
            },
        ];
        for m in [
            Batch(Direction::Upload),
            Batch(Direction::Download),
            Enter("目录".into()),
            Leave,
            Children(page.clone(), PageEnd::Complete),
        ] {
            let p = m.clone().encode(1).unwrap();
            assert!((60..=63).contains(&p.tag));
            assert_eq!(FileMessage::decode(p, 1).unwrap(), m);
        }
        for name in ["", ".", "..", "a/b", "a\\b", "NUL", "x:"] {
            assert!(Enter(name.into()).encode(1).is_err());
        }
        assert!(Children(page, PageEnd::More).encode(1).is_err());
        let mut bad = Batch(Direction::Upload).encode(1).unwrap();
        bad.stamp.frame = 2;
        assert!(FileMessage::decode(bad, 1).is_err());
    }

    #[test]
    fn file_pages_bound_the_count_names_and_terminal_marker() {
        use FileMessage::*;
        let full: Vec<_> = (0..ENTRIES).map(|i| format!("{i:03}")).collect();
        for msg in [
            List,
            ListPages,
            Names(full.clone()),
            Page(full.clone(), PageEnd::More),
            Page(vec![], PageEnd::Complete),
            Page(full, PageEnd::Truncated),
        ] {
            let packet = msg.clone().encode(42).unwrap();
            assert_eq!(msg, FileMessage::decode(packet, 42).unwrap());
        }
        assert!(Page(vec![], PageEnd::More).encode(42).is_err());
        assert!(
            Page(vec!["x".into(); ENTRIES + 1], PageEnd::Complete)
                .encode(42)
                .is_err()
        );
        assert!(
            Page(vec!["bad/name".into()], PageEnd::Complete)
                .encode(42)
                .is_err()
        );
        let mut bad = Page(vec![], PageEnd::Complete).encode(42).unwrap();
        bad.stamp.frame = 3;
        assert!(FileMessage::decode(bad.clone(), 42).is_err());
        bad.stamp.frame = 0;
        assert!(FileMessage::decode(bad, 42).is_err());
    }
}
