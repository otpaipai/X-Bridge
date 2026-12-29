//! One frame or a no-change reply per poll. Input can also flow upstream
//! while the previous image is still in transit.
use super::*;

pub const POLL: u16 = 32;
pub const IDLE: u16 = 33;
pub const INPUT: u16 = 46;
pub const ASSIST: u16 = 92;
pub const MAX_INPUT: usize = 128;
pub const MAX_ASSISTANTS: usize = 16;
const LZ4: u32 = 1;
const ZSTD: u32 = 2;
const CODEC_MASK: u32 = 0b11;
const ROW_DELTA: u32 = 4;
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// Frame-level lossless compression tier. `Zstd1` and `Zstd4` also enable
/// reversible per-row horizontal channel differencing on continuous-tone or
/// anti-aliased raw BGRA patches when a fast scanline sample predicts gain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Compression {
    #[default]
    Lz4,
    Zstd1,
    Zstd4,
}

/// Effective link rate estimator over acknowledged frames (16-slot trimmed
/// mean after subtracting observed minimum path RTT), driving automatic
/// lossless tier selection (`>= 20 MB/s -> Lz4`, `5..20 MB/s -> Zstd1`,
/// `< 5 MB/s -> Zstd4`).
#[derive(Debug, Clone)]
pub struct RateEstimator {
    min_rtt_us: u64,
    min_owd_us: Option<i64>,
    forward_jump_streak: u8,
    forward_jump_min_owd: i64,
    ring: [u64; 16],
    count: usize,
    cursor: usize,
}

impl Default for RateEstimator {
    fn default() -> Self {
        Self {
            min_rtt_us: u64::MAX,
            min_owd_us: None,
            forward_jump_streak: 0,
            forward_jump_min_owd: 0,
            ring: [0; 16],
            count: 0,
            cursor: 0,
        }
    }
}

impl RateEstimator {
    fn record_bps(&mut self, write_bytes: usize, transfer_us: u64) {
        let bps = (write_bytes as u128 * 1_000_000 / u128::from(transfer_us.max(250)))
            .min(u128::from(u64::MAX)) as u64;
        self.ring[self.cursor] = bps;
        self.cursor = (self.cursor + 1) % self.ring.len();
        self.count = (self.count + 1).min(self.ring.len());
    }

    pub fn observe(&mut self, write_bytes: usize, rtt_us: u64) {
        if rtt_us == 0 || rtt_us >= 5_000_000 {
            return;
        }
        // Small control/idle replies calibrate the unloaded path RTT floor.
        if write_bytes <= 1024 {
            self.min_rtt_us = self.min_rtt_us.min(rtt_us);
            return;
        }
        let base = if self.min_rtt_us == u64::MAX {
            0
        } else {
            self.min_rtt_us
        };
        // If a large reply arrives even faster than the prior floor, update floor.
        if rtt_us < self.min_rtt_us {
            self.min_rtt_us = rtt_us / 2;
        }
        let transfer_us = rtt_us.saturating_sub(base).max(250);
        if write_bytes >= 32 * 1024 {
            self.record_bps(write_bytes, transfer_us);
        }
    }

    /// Observe one-way server-to-client delivery using microsecond timestamps
    /// from `window::Receipt`. Constant clock offset, negative skew, `u64`
    /// wrap-around, and non-monotonic backward jumps are handled safely with
    /// pure integer arithmetic (never panics or produces NaN).
    pub fn observe_one_way(
        &mut self,
        write_bytes: usize,
        server_send_us: u64,
        client_recv_us: u64,
    ) {
        if write_bytes == 0 || server_send_us == 0 || client_recv_us == 0 {
            return;
        }
        let owd_us = client_recv_us.wrapping_sub(server_send_us) as i64;
        let Some(base) = self.min_owd_us else {
            // First sample calibrates the unknown clock offset + unloaded OWD floor.
            self.min_owd_us = Some(owd_us);
            return;
        };
        let delta = i128::from(owd_us) - i128::from(base);
        if delta < 0 {
            // Lower delay or backward clock jump: refresh floor without emitting a bogus sample.
            self.min_owd_us = Some(owd_us);
            self.forward_jump_streak = 0;
            return;
        }
        if delta >= 5_000_000 {
            // Ignore isolated outliers, but recalibrate if a forward wall-clock
            // step persists across consecutive observations so rate recovery
            // never gets permanently wedged.
            if self.forward_jump_streak == 0 {
                self.forward_jump_min_owd = owd_us;
                self.forward_jump_streak = 1;
            } else {
                self.forward_jump_min_owd = self.forward_jump_min_owd.min(owd_us);
                self.forward_jump_streak = self.forward_jump_streak.saturating_add(1);
            }
            if self.forward_jump_streak >= 4 {
                self.min_owd_us = Some(self.forward_jump_min_owd);
                self.forward_jump_streak = 0;
            }
            return;
        }
        self.forward_jump_streak = 0;
        if write_bytes <= 1024 {
            return;
        }
        if write_bytes >= 32 * 1024 {
            self.record_bps(write_bytes, delta as u64);
        }
    }

    pub fn min_rtt_us(&self) -> Option<u64> {
        (self.min_rtt_us != u64::MAX).then_some(self.min_rtt_us)
    }

    pub fn min_owd_us(&self) -> Option<i64> {
        self.min_owd_us
    }

    pub fn estimated_bytes_per_sec(&self) -> Option<u64> {
        if self.count == 0 {
            return None;
        }
        let mut samples = [0u64; 16];
        samples[..self.count].copy_from_slice(&self.ring[..self.count]);
        let active = &mut samples[..self.count];
        active.sort_unstable();
        let slice = if active.len() >= 4 {
            &active[1..active.len() - 1]
        } else {
            active
        };
        let sum: u128 = slice.iter().map(|&v| u128::from(v)).sum();
        Some((sum / slice.len() as u128) as u64)
    }

    pub fn select(&self) -> Compression {
        match self.estimated_bytes_per_sec() {
            None => Compression::Lz4,
            Some(bps) if bps >= 20_000_000 => Compression::Lz4,
            Some(bps) if bps >= 5_000_000 => Compression::Zstd1,
            Some(_) => Compression::Zstd4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    Motion { x: u16, y: u16 },
    Button { button: u8, down: bool },
    Key { code: u8, down: bool },
    ReleaseAll,
    SyncLocks { caps: bool, num: bool },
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
            Input::SyncLocks { caps, num } => body.extend([5, u8::from(caps), u8::from(num)]),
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
            [5, c @ 0..=1, n @ 0..=1, tail @ ..] => (
                Input::SyncLocks {
                    caps: *c == 1,
                    num: *n == 1,
                },
                tail,
            ),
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

fn should_row_delta(frame: &Frame) -> bool {
    let mut sampled_channels = 0usize;
    let mut flat_channels = 0usize;
    let mut smooth_channels = 0usize;
    let mut patches = 0usize;
    for op in &frame.ops {
        let Op::Patch { rect, bgra, .. } = op else {
            continue;
        };
        let Ok(pixels) = rect.size.pixels() else {
            continue;
        };
        if bgra.len() != pixels * 4 || rect.size.w < 8 || bgra.len() < 4096 {
            continue;
        }
        patches += 1;
        let stride = rect.size.w as usize * 4;
        let rows = rect.size.h as usize;
        let probes = rows.min(8);
        let span = (rect.size.w as usize).min(64) * 4;
        for s in 0..probes {
            let y = (2 * s + 1) * rows / (2 * probes);
            let row = &bgra[y * stride..y * stride + span];
            for i in 4..span {
                if i & 3 == 3 {
                    continue; // alpha is constant 255
                }
                sampled_channels += 1;
                let diff = row[i].wrapping_sub(row[i - 4]);
                if diff == 0 {
                    flat_channels += 1;
                    smooth_channels += 1;
                } else if diff.wrapping_add(4) <= 8 {
                    smooth_channels += 1;
                }
            }
        }
        if patches >= 4 {
            break;
        }
    }
    // Enable horizontal differencing only when gradual transitions / AA edges
    // account for a clear margin beyond already-identical adjacent pixels.
    sampled_channels >= 96 && smooth_channels > flat_channels + sampled_channels / 16
}

/// Reusable buffers, image-codec scratch arenas, and Zstd contexts for live
/// frame encoding and decoding.
#[derive(Default)]
pub struct LiveCodecScratch {
    frame_buf: Vec<u8>,
    compress_buf: Vec<u8>,
    decode_buf: Vec<u8>,
    tile_buf: Vec<u8>,
    image_pool: Vec<Vec<u8>>,
    image_enc: Option<xb_image_codec::EncoderScratch>,
    image_dec: Option<xb_image_codec::DecoderScratch>,
    zstd_enc_l1: Option<zstd_native::Compressor>,
    zstd_enc_l4: Option<zstd_native::Compressor>,
    zstd_dec: Option<zstd_native::Decompressor>,
}

impl LiveCodecScratch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.frame_buf.clear();
        self.compress_buf.clear();
        self.decode_buf.clear();
        self.tile_buf.clear();
        self.image_pool.clear();
    }

    /// Return decoded patch/scroll pixel buffers from a consumed `Frame` back
    /// into this scratch arena so subsequent frames reuse allocated pages
    /// without per-frame kernel zero-page faults.
    pub fn recycle(&mut self, frame: Frame) {
        for op in frame.ops {
            if self.image_pool.len() >= 4 {
                break;
            }
            let buf = match op {
                Op::Patch { bgra, .. } => bgra,
                Op::Scroll(scroll) => scroll.into_data(),
                Op::UpdateLayer { data, .. } | Op::PreviewPatch { data, .. } => data,
                _ => continue,
            };
            if buf.len() >= 4096 {
                self.image_pool.push(buf);
            }
        }
    }
}

pub fn encode_live(frame: &Frame) -> Result<Packet> {
    encode_live_with(frame, false)
}

pub fn encode_live_with(frame: &Frame, xeda: bool) -> Result<Packet> {
    encode_live_with_compression(frame, xeda, Compression::Lz4)
}

pub fn encode_live_with_compression(
    frame: &Frame,
    xeda: bool,
    compression: Compression,
) -> Result<Packet> {
    let mut scratch = LiveCodecScratch::default();
    encode_live_with_scratch(frame, xeda, compression, &mut scratch)
}

pub fn encode_live_with_scratch(
    frame: &Frame,
    xeda: bool,
    compression: Compression,
    scratch: &mut LiveCodecScratch,
) -> Result<Packet> {
    let want_delta = compression != Compression::Lz4 && should_row_delta(frame);
    let used_delta = super::codec::encode_frame_options_into(
        frame,
        xeda,
        want_delta,
        &mut scratch.frame_buf,
        &mut scratch.image_enc,
        &mut scratch.tile_buf,
    )?;
    let raw_len = scratch.frame_buf.len();
    if raw_len < 1024 {
        if used_delta {
            super::codec::encode_frame_options_into(
                frame,
                xeda,
                false,
                &mut scratch.frame_buf,
                &mut scratch.image_enc,
                &mut scratch.tile_buf,
            )?;
        }
        return Ok(Packet {
            tag: super::codec::FRAME,
            flags: 0,
            stamp: frame.stamp,
            body: scratch.frame_buf.clone(),
        });
    }
    match compression {
        Compression::Lz4 => {
            let max_out = lz4_flex::block::get_maximum_output_size(raw_len);
            scratch.compress_buf.resize(4 + max_out, 0);
            scratch.compress_buf[..4].copy_from_slice(&(raw_len as u32).to_le_bytes());
            if let Ok(written) =
                lz4_flex::block::compress_into(&scratch.frame_buf, &mut scratch.compress_buf[4..])
                && 4 + written < raw_len
            {
                return Ok(Packet {
                    tag: super::codec::FRAME,
                    flags: LZ4,
                    stamp: frame.stamp,
                    body: scratch.compress_buf[..4 + written].to_vec(),
                });
            }
        }
        Compression::Zstd1 | Compression::Zstd4 => {
            let enc = if compression == Compression::Zstd4 {
                scratch
                    .zstd_enc_l4
                    .get_or_insert_with(|| zstd_native::Compressor::new(4))
            } else {
                scratch
                    .zstd_enc_l1
                    .get_or_insert_with(|| zstd_native::Compressor::new(1))
            };
            // Only keep compressed output when strictly smaller than raw_len.
            scratch.compress_buf.resize(raw_len - 1, 0);
            scratch.compress_buf[..4].copy_from_slice(&(raw_len as u32).to_le_bytes());
            if let Ok(written) =
                enc.compress_to_slice(&scratch.frame_buf, &mut scratch.compress_buf[4..])
                && 4 + written < raw_len
            {
                return Ok(Packet {
                    tag: super::codec::FRAME,
                    flags: ZSTD | if used_delta { ROW_DELTA } else { 0 },
                    stamp: frame.stamp,
                    body: scratch.compress_buf[..4 + written].to_vec(),
                });
            } else if used_delta {
                // Never emit ROW_DELTA without a shrinking compressed frame.
                super::codec::encode_frame_options_into(
                    frame,
                    xeda,
                    false,
                    &mut scratch.frame_buf,
                    &mut scratch.image_enc,
                    &mut scratch.tile_buf,
                )?;
            }
        }
    }
    Ok(Packet {
        tag: super::codec::FRAME,
        flags: 0,
        stamp: frame.stamp,
        body: scratch.frame_buf.clone(),
    })
}

pub fn decode_live(p: &Packet) -> Result<Frame> {
    let mut scratch = LiveCodecScratch::default();
    decode_live_with_scratch(p, &mut scratch)
}

pub fn decode_live_with_scratch(p: &Packet, scratch: &mut LiveCodecScratch) -> Result<Frame> {
    if p.flags == 0 {
        if p.tag != super::codec::FRAME {
            return Err(Error::Unsupported);
        }
        return super::codec::decode_frame_body(
            p.stamp,
            &p.body,
            false,
            &mut scratch.image_dec,
            &mut scratch.image_pool,
        );
    }
    if p.tag != super::codec::FRAME || p.flags & !(CODEC_MASK | ROW_DELTA) != 0 {
        return Err(Error::Unsupported);
    }
    let codec = p.flags & CODEC_MASK;
    let row_delta = p.flags & ROW_DELTA != 0;
    if !matches!(codec, LZ4 | ZSTD) || (row_delta && codec != ZSTD) {
        return Err(Error::Unsupported);
    }
    let mut r = Reader::new(&p.body);
    let len = r.u32()? as usize;
    if !(20..=MAX_BODY).contains(&len) || p.body.len() >= len {
        return Err(Error::Limit);
    }
    let payload = &p.body[4..];
    // Preserve high-water initialized length so repeated frames skip memset(0)
    // before the decompressor overwrites `&mut decode_buf[..len]`.
    if scratch.decode_buf.len() < len {
        scratch.decode_buf.resize(len, 0);
    }
    let out = &mut scratch.decode_buf[..len];
    match codec {
        LZ4 => {
            let expanded =
                lz4_flex::block::decompress_into(payload, out).map_err(|_| Error::Length)?;
            if expanded != len {
                return Err(Error::Length);
            }
        }
        ZSTD => {
            if !payload.starts_with(&ZSTD_MAGIC) {
                return Err(Error::Unsupported);
            }
            if zstd_native::frame_compressed_size(payload) != Ok(payload.len())
                || zstd_native::content_size(payload) != Ok(Some(len as u64))
            {
                return Err(Error::Length);
            }
            let dec = scratch
                .zstd_dec
                .get_or_insert_with(zstd_native::Decompressor::new);
            let expanded = dec
                .decompress_to_slice(payload, out)
                .map_err(|_| Error::Length)?;
            if expanded != len {
                return Err(Error::Length);
            }
        }
        _ => unreachable!(),
    }
    super::codec::decode_frame_body(
        p.stamp,
        out,
        row_delta,
        &mut scratch.image_dec,
        &mut scratch.image_pool,
    )
}

/// At most one cursor update may precede the response to a Poll. The frame
/// header names the previously confirmed image, not a new drawing transaction.
pub const CURSOR: u16 = 34;
pub const CURSOR_LIMIT: u16 = 256;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistEntry {
    pub name: String,
    pub access: control::ShadowAccess,
    pub is_admin: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AssistNotice {
    pub viewers: Vec<AssistEntry>,
}

impl AssistNotice {
    pub fn check(&self) -> Result<()> {
        if self.viewers.len() > MAX_ASSISTANTS {
            return Err(Error::Limit);
        }
        for entry in &self.viewers {
            if entry.name.is_empty()
                || entry.name.len() > 64
                || entry.name.chars().any(char::is_control)
            {
                return Err(Error::Length);
            }
        }
        Ok(())
    }

    pub fn packet(&self, stamp: Stamp) -> Result<Packet> {
        self.check()?;
        if stamp.epoch == 0 {
            return Err(Error::Sequence);
        }
        let mut body = Vec::with_capacity(1 + self.viewers.len() * 16);
        body.push(self.viewers.len() as u8);
        for v in &self.viewers {
            body.push(v.access as u8);
            body.push(u8::from(v.is_admin));
            body.push(v.name.len() as u8);
            body.extend(v.name.as_bytes());
        }
        Ok(Packet {
            tag: ASSIST,
            flags: 0,
            stamp,
            body,
        })
    }

    pub fn parse(p: &Packet, previous: Stamp) -> Result<Self> {
        if p.tag != ASSIST || p.stamp != previous || previous.epoch == 0 || p.flags != 0 {
            return Err(Error::Sequence);
        }
        let mut r = Reader::new(&p.body);
        let n = r.take(1)?[0] as usize;
        if n > MAX_ASSISTANTS {
            return Err(Error::Limit);
        }
        let mut viewers = Vec::with_capacity(n);
        for _ in 0..n {
            let access = control::ShadowAccess::read(&mut r)?;
            let admin_flag = r.take(1)?[0];
            if admin_flag > 1 {
                return Err(Error::Unsupported);
            }
            let len = r.take(1)?[0] as usize;
            if !(1..=64).contains(&len) {
                return Err(Error::Length);
            }
            let name = std::str::from_utf8(r.take(len)?)
                .map_err(|_| Error::Unsupported)?
                .to_owned();
            if name.chars().any(char::is_control) {
                return Err(Error::Unsupported);
            }
            viewers.push(AssistEntry {
                name,
                access,
                is_admin: admin_flag == 1,
            });
        }
        r.end()?;
        Ok(Self { viewers })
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
