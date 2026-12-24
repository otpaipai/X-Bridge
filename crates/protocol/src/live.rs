//! One frame or a no-change reply per poll. Input can also flow upstream
//! while the previous image is still in transit.
use super::*;

pub const POLL: u16 = 32;
pub const IDLE: u16 = 33;
pub const INPUT: u16 = 46;
pub const MAX_INPUT: usize = 128;
const LZ4: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    Motion { x: u16, y: u16 },
    Button { button: u8, down: bool },
    Key { code: u8, down: bool },
    ReleaseAll,
}

pub fn poll(stamp: Stamp, events: &[Input]) -> Result<Packet> {
    packet(POLL, stamp, &[], events)
}

fn packet(tag: u16, stamp: Stamp, prefix: &[u8], events: &[Input]) -> Result<Packet> {
    if stamp.epoch == 0 || events.len() > MAX_INPUT {
        return Err(Error::Limit);
    }
    let mut body = Vec::with_capacity(prefix.len() + events.len() * 5);
    body.extend(prefix);
    for e in events {
        match *e {
            Input::Motion { x, y } => {
                body.push(1);
                body.extend(x.to_le_bytes());
                body.extend(y.to_le_bytes());
            }
            Input::Button { button, down } if (1..=9).contains(&button) => {
                body.extend([2, button, u8::from(down)])
            }
            Input::Key { code, down } if code >= 8 => body.extend([3, code, u8::from(down)]),
            Input::ReleaseAll => body.push(4),
            _ => return Err(Error::Bounds),
        }
    }
    Ok(Packet {
        tag,
        flags: 0,
        stamp,
        body,
    })
}

pub fn parse_poll(p: &Packet, expected: Stamp, size: Size) -> Result<Vec<Input>> {
    if p.tag != POLL || p.flags != 0 || p.stamp != expected || expected.epoch == 0 {
        return Err(Error::Sequence);
    }
    parse_events(&p.body, size)
}

/// Per-attachment input sequence, independent of frame numbers. A geometry
/// change advances the revision even when a later resize restores the same
/// dimensions. A refused resize must leave it untouched.
pub struct InputStream {
    next: Stamp,
    revision: u64,
}

impl InputStream {
    pub fn new(epoch: u64) -> Self {
        Self {
            next: Stamp { epoch, frame: 1 },
            revision: 0,
        }
    }

    pub fn resized(&mut self) -> Result<()> {
        self.revision = self.revision.checked_add(1).ok_or(Error::Sequence)?;
        Ok(())
    }

    fn advance(&mut self) -> Result<()> {
        self.next.frame = self.next.frame.checked_add(1).ok_or(Error::Sequence)?;
        Ok(())
    }

    pub fn encode(&mut self, events: &[Input]) -> Result<Packet> {
        if events.is_empty() {
            return Err(Error::Length);
        }
        let p = packet(INPUT, self.next, &self.revision.to_le_bytes(), events)?;
        self.advance()?;
        Ok(p)
    }

    pub fn decode(&mut self, p: &Packet, size: Size) -> Result<Vec<Input>> {
        if p.tag != INPUT || p.flags != 0 || p.stamp != self.next || self.next.epoch == 0 {
            return Err(Error::Sequence);
        }
        if p.body.len() <= 8 || p.body.len() > 8 + 5 * MAX_INPUT {
            return Err(Error::Length);
        }
        if p.body[..8] != self.revision.to_le_bytes() {
            return Err(Error::Sequence);
        }
        let events = parse_events(&p.body[8..], size)?;
        self.advance()?;
        Ok(events)
    }
}

fn parse_events(mut bytes: &[u8], size: Size) -> Result<Vec<Input>> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        if out.len() == MAX_INPUT {
            return Err(Error::Limit);
        }
        let (event, rest) = match bytes {
            [1, x0, x1, y0, y1, tail @ ..] => {
                let x = u16::from_le_bytes([*x0, *x1]);
                let y = u16::from_le_bytes([*y0, *y1]);
                if u32::from(x) >= size.w || u32::from(y) >= size.h {
                    return Err(Error::Bounds);
                }
                (Input::Motion { x, y }, tail)
            }
            [2, b @ 1..=9, d @ 0..=1, tail @ ..] => (
                Input::Button {
                    button: *b,
                    down: *d == 1,
                },
                tail,
            ),
            [3, c @ 8..=255, d @ 0..=1, tail @ ..] => (
                Input::Key {
                    code: *c,
                    down: *d == 1,
                },
                tail,
            ),
            [4, tail @ ..] => (Input::ReleaseAll, tail),
            _ => return Err(Error::Unsupported),
        };
        bytes = rest;
        out.push(event);
    }
    Ok(out)
}

pub fn idle(stamp: Stamp) -> Packet {
    Packet {
        tag: IDLE,
        flags: 0,
        stamp,
        body: vec![],
    }
}

pub fn encode_live(frame: &Frame) -> Result<Packet> {
    encode_live_with(frame, false)
}

pub fn encode_live_with(frame: &Frame, xeda: bool) -> Result<Packet> {
    let mut p = super::codec::encode_frame_with(frame, xeda)?;
    if p.body.len() >= 1024 {
        let data = lz4_flex::block::compress_prepend_size(&p.body);
        if data.len() < p.body.len() {
            p.flags = LZ4;
            p.body = data;
        }
    }
    Ok(p)
}

pub fn decode_live(p: &Packet) -> Result<Frame> {
    if p.flags == 0 {
        return decode_frame(p);
    }
    if p.tag != 1 || p.flags != LZ4 {
        return Err(Error::Unsupported);
    }
    let mut r = Reader::new(&p.body);
    let len = r.u32()? as usize;
    if !(20..=MAX_BODY).contains(&len) || p.body.len() >= len {
        return Err(Error::Limit);
    }
    let mut body = vec![0; len];
    let expanded =
        lz4_flex::block::decompress_into(&p.body[4..], &mut body).map_err(|_| Error::Length)?;
    if expanded != len {
        return Err(Error::Length);
    }
    decode_frame(&Packet {
        tag: p.tag,
        flags: 0,
        stamp: p.stamp,
        body,
    })
}

/// At most one cursor update may precede the response to a Poll. The frame
/// header names the previously confirmed image, not a new drawing transaction.
pub const CURSOR: u16 = 34;
pub const CURSOR_LIMIT: u16 = 128;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CursorShape {
    pub width: u16,
    pub height: u16,
    pub xhot: u16,
    pub yhot: u16,
    pub argb: Vec<u32>,
}
impl CursorShape {
    pub fn check(&self) -> Result<()> {
        if self.width == 0
            && self.height == 0
            && self.xhot == 0
            && self.yhot == 0
            && self.argb.is_empty()
        {
            return Ok(());
        }
        if self.width > CURSOR_LIMIT
            || self.height > CURSOR_LIMIT
            || self.xhot >= self.width
            || self.yhot >= self.height
        {
            return Err(Error::Bounds);
        }
        if self.argb.len() != usize::from(self.width) * usize::from(self.height) {
            return Err(Error::Length);
        }
        Ok(())
    }
    pub fn packet(&self, stamp: Stamp) -> Result<Packet> {
        self.check()?;
        if stamp.epoch == 0 {
            return Err(Error::Sequence);
        }
        let mut body = Vec::with_capacity(8 + self.argb.len() * 4);
        for n in [self.width, self.height, self.xhot, self.yhot] {
            body.extend(n.to_le_bytes());
        }
        for value in &self.argb {
            body.extend(value.to_le_bytes());
        }
        Ok(Packet {
            tag: CURSOR,
            flags: 0,
            stamp,
            body,
        })
    }
    pub fn parse(p: &Packet, previous: Stamp) -> Result<Self> {
        if p.tag != CURSOR || p.stamp != previous || previous.epoch == 0 || p.flags != 0 {
            return Err(Error::Sequence);
        }
        let mut r = Reader::new(&p.body);
        let (width, height, xhot, yhot) = (r.u16()?, r.u16()?, r.u16()?, r.u16()?);
        if width > CURSOR_LIMIT || height > CURSOR_LIMIT {
            return Err(Error::Bounds);
        }
        let n = usize::from(width) * usize::from(height);
        let argb = r
            .take(4 * n)?
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&b| u32::from_le_bytes(b))
            .collect();
        r.end()?;
        let shape = Self {
            width,
            height,
            xhot,
            yhot,
            argb,
        };
        shape.check()?;
        Ok(shape)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asynchronous_input_rejects_gaps_replays_and_prior_geometry() {
        let mut tx = InputStream::new(5);
        let mut rx = InputStream::new(5);
        let size = Size { w: 600, h: 400 };
        let events = [
            Input::Motion { x: 480, y: 100 },
            Input::Button {
                button: 9,
                down: true,
            },
        ];
        assert!(tx.encode(&[]).is_err());
        assert!(tx.encode(&[Input::ReleaseAll; MAX_INPUT + 1]).is_err());
        let first = tx.encode(&events).unwrap();
        let second = tx.encode(&[Input::ReleaseAll]).unwrap();
        assert_eq!(rx.decode(&second, size), Err(Error::Sequence));
        assert_eq!(
            rx.decode(&first, Size { w: 480, h: 400 }),
            Err(Error::Bounds)
        );
        assert_eq!(rx.decode(&first, size).unwrap(), events);
        assert_eq!(rx.decode(&first, size), Err(Error::Sequence));
        assert_eq!(
            InputStream::new(6).decode(&first, size),
            Err(Error::Sequence)
        );
        assert_eq!(rx.decode(&second, size).unwrap(), [Input::ReleaseAll]);
        let mut old = tx.encode(&events).unwrap();
        rx.resized().unwrap();
        rx.resized().unwrap();
        assert_eq!(rx.decode(&old, size), Err(Error::Sequence));
        old.body[..8].copy_from_slice(&2u64.to_le_bytes());
        old.body.push(3);
        assert!(rx.decode(&old, size).is_err());
        old.body.pop();
        assert_eq!(rx.decode(&old, size).unwrap(), events);
    }
}
