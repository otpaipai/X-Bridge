//! `XBC1` `memfd` + `SOCK_SEQPACKET` capture slot reader.
use super::{catalog::Launch, supervisor::WAIT, wake::Wake};
use anyhow::{Context, Result, ensure};
use rustix::{
    fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create},
    net::{AddressFamily, SocketFlags, SocketType, socketpair},
};
use std::{
    fs::File,
    io::{Read, Write},
    os::unix::{fs::FileExt, net::UnixStream},
    process::{Command, Stdio},
};
use xb_capture::{
    Capture, FORCED, HEADER_SIZE, IMAGE_OFFSET, OP_SIZE, PIXELS,
    alpha::MAX_ALPHA_GLYPH_BYTES,
    composite::{LAYER_FLAG_ACTIVE, LAYER_FLAG_FALLBACK, MAX_LAYER_SECTION_BYTES},
    scene::MAX_TREE,
};
use xb_protocol::{Handle, MAX_CAPTURE_SURFACES, MAX_OPS, Op, ROOT, Size};

const ALPHA_BYTES_OFFSET: usize = 25 * 4;
const LAYERS_BYTES_OFFSET: usize = 28 * 4;

pub(crate) fn env_flag_enabled(name: &str, default_on: bool) -> bool {
    match std::env::var(name) {
        Ok(v) => match v.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "on" | "yes" => true,
            "0" | "false" | "off" | "no" => false,
            _ => default_on,
        },
        Err(_) => default_on,
    }
}

pub(super) fn slot_capacities(alpha: bool, layers: bool) -> (usize, usize) {
    (
        if alpha { MAX_ALPHA_GLYPH_BYTES } else { 0 },
        if layers { MAX_LAYER_SECTION_BYTES } else { 0 },
    )
}

pub(super) fn slot_file_len(
    capacity: Size,
    tree_capacity: usize,
    mask_capacity: usize,
    stats_bytes: usize,
    alpha_capacity: usize,
    layer_capacity: usize,
) -> Result<u64> {
    let pixels = capacity
        .pixels()?
        .checked_mul(4)
        .context("slot pixel capacity overflow")?;
    let extensions = tree_capacity
        .checked_add(mask_capacity)
        .and_then(|n| n.checked_add(stats_bytes))
        .and_then(|n| n.checked_add(alpha_capacity))
        .and_then(|n| n.checked_add(layer_capacity))
        .context("slot extension capacity overflow")?;
    let total = IMAGE_OFFSET
        .checked_add(pixels)
        .and_then(|n| n.checked_add(extensions))
        .context("slot size overflow")?;
    Ok(total as u64)
}

fn validate_live_ops(cap: &Capture, pixmaps: bool, raster: bool, masks: bool) -> Result<()> {
    let has_tree = cap.scene.is_some() || cap.stopped_after != 0;
    let replica = |h: Handle| {
        pixmaps
            && h.id > 0
            && (h.id as usize) < MAX_CAPTURE_SURFACES
            && h.generation > ROOT.generation
            && (!has_tree || ((h.id as usize) != MAX_CAPTURE_SURFACES - 1 && h.generation > 2))
    };
    let valid = |h| h == ROOT || replica(h);
    ensure!(
        cap.frame.ops.iter().all(|op| match *op {
            Op::Fill { dst, .. } | Op::Patch { dst, .. } => dst == ROOT,
            Op::Logic { dst, .. } | Op::Line { dst, .. } => raster && dst == ROOT,
            Op::Scroll(_) | Op::CopyLayer { .. } => false,
            Op::DefineMask(_) => masks,
            Op::Mask { dst, .. } => masks && dst == ROOT,
            Op::Copy { dst, src, .. } => valid(src) && valid(dst),
            Op::Create { dst, .. } | Op::Drop(dst) => replica(dst),
            Op::DefineAlphaGlyph(_)
            | Op::GlyphRun { .. }
            | Op::CreateLayer { .. }
            | Op::UpdateLayer { .. }
            | Op::DropLayer(_)
            | Op::SetScene(_)
            | Op::PreviewPatch { .. } => false,
        }),
        "unexpected live resource"
    );
    Ok(())
}

pub(super) struct Slot {
    pub(super) wake: Option<Wake>,
    file: File,
    channel: UnixStream,
    sequence: u32,
    scratch: Vec<u8>,
    pool: xb_capture::ImagePool,
    use_pool: bool,
    pub(super) size: Size,
    tree_capacity: usize,
    pub(super) mask_capacity: usize,
    stats_bytes: usize,
    pub(super) alpha_capacity: usize,
    pub(super) layer_capacity: usize,
    pixmaps: bool,
    raster: bool,
}

impl Slot {
    pub(super) fn new(size: Size, cmd: &mut Command, config: &Launch) -> Result<Self> {
        let file = File::from(memfd_create(
            "xbridge-live",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?);
        if config.pixmaps {
            cmd.env("XB_VISIBLE_PIXMAPS", "1");
        }
        if config.raster {
            cmd.env("XB_RASTER", "1");
        }
        let tree_capacity = if config.layers {
            cmd.env("XB_SCENE", "1");
            MAX_TREE
        } else {
            0
        };
        let mask_capacity = if config.masks {
            cmd.env("XB_MASKS", "1");
            xb_protocol::MAX_MASK_ROWS * 4
        } else {
            0
        };
        let stats_bytes = if config.capture_stats {
            cmd.env("XB_CAPTURE_METRICS", "1");
            xb_capture::metrics::BYTES
        } else {
            0
        };
        // Xvfb checks `getenv("XB_ALPHA_GLYPHS") != NULL` / `getenv("XB_LAYERS") != NULL`,
        // so omit the env var completely when disabled via config or opt-out env.
        let alpha_on = !config.pixels && env_flag_enabled("XB_ALPHA_GLYPHS", true);
        let layers_on = !config.pixels && config.composite && env_flag_enabled("XB_LAYERS", true);
        let (alpha_capacity, layer_capacity) = slot_capacities(alpha_on, layers_on);
        if alpha_on {
            cmd.env("XB_ALPHA_GLYPHS", "1");
        }
        cmd.env_remove("XB_FAST_LAYER_READ");
        if layers_on {
            cmd.env("XB_LAYERS", "1");
            let fast_read = env_flag_enabled("XB_FAST_LAYER_READ", true);
            cmd.env("XB_FAST_LAYER_READ", if fast_read { "1" } else { "0" });
        }
        file.set_len(slot_file_len(
            config.capacity,
            tree_capacity,
            mask_capacity,
            stats_bytes,
            alpha_capacity,
            layer_capacity,
        )?)?;
        fcntl_add_seals(&file, SealFlags::GROW | SealFlags::SHRINK | SealFlags::SEAL)?;
        let (ours, theirs) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )?;
        let channel = UnixStream::from(ours);
        channel.set_read_timeout(Some(WAIT))?;
        channel.set_write_timeout(Some(WAIT))?;
        let wake = if config.idle_wake {
            cmd.env("XB_IDLE_WAKE", "1");
            Some(Wake::new(&channel)?)
        } else {
            None
        };
        cmd.env("XB_LIVE_CAPTURE", "1")
            .stdin(Stdio::from(file.try_clone()?))
            .stdout(Stdio::from(theirs));
        Ok(Self {
            wake,
            file,
            channel,
            sequence: 0,
            scratch: vec![0; HEADER_SIZE],
            pool: xb_capture::ImagePool::new(),
            use_pool: layers_on && env_flag_enabled("XB_CAPTURE_POOL", true),
            size,
            tree_capacity,
            mask_capacity,
            stats_bytes,
            alpha_capacity,
            layer_capacity,
            pixmaps: config.pixmaps,
            raster: config.raster,
        })
    }

    pub(super) fn resize(&mut self, size: Size) -> Result<()> {
        xb_protocol::control::desktop_size(size)?;
        // Request 0 is reserved for a geometry change between publications.
        let geometry = size.w | (size.h << 16);
        let mut request = [0u8; 8];
        request[4..].copy_from_slice(&geometry.to_le_bytes());
        self.channel.write_all(&request)?;
        let mut ack = [0; 4];
        self.channel.read_exact(&mut ack)?;
        ensure!(
            u32::from_le_bytes(ack) == geometry,
            "Xvfb rejected geometry"
        );
        self.size = size;
        self.pool.clear();
        Ok(())
    }

    pub(super) fn image_pool(&self) -> Option<xb_capture::ImagePool> {
        self.use_pool.then(|| self.pool.clone())
    }

    pub(super) fn capture(
        &mut self,
        epoch: u64,
        reset: bool,
        pixels: bool,
        arm: bool,
    ) -> Result<Capture> {
        const ARM_WAKE: u32 = 64;
        let id = self
            .sequence
            .checked_add(1)
            .context("capture sequence exhausted")?;
        let flags = if reset { FORCED } else { 0 } | if pixels { PIXELS } else { 0 };
        let flags = if arm && self.wake.is_some() {
            flags | ARM_WAKE
        } else {
            flags
        };
        let mut request = [0; 8];
        request[..4].copy_from_slice(&id.to_le_bytes());
        request[4..].copy_from_slice(&flags.to_le_bytes());
        self.channel.write_all(&request)?;
        let mut ack = [0; 4];
        self.channel.read_exact(&mut ack)?;
        ensure!(u32::from_le_bytes(ack) == id, "lost live snapshot");
        // The producer cannot touch the record or pixel data until the next
        // control request. Read only the valid bytes, with no shared Rust references.
        let data = &mut self.scratch;
        self.file.read_exact_at(&mut data[..HEADER_SIZE], 0)?;
        ensure!(data[..4] == ack, "mismatched shared memory publication");
        // Once the publication ID matches, always release `ready` back to Xvfb
        // (and advance `sequence` only if clearing succeeded) even when header
        // checks, prefix reads, or XBL1 direct reads fail.
        let mut io_err: Option<std::io::Error> = None;
        let read_result: Result<Capture> = (|| {
            let count = u32::from_le_bytes(data[32..36].try_into()?) as usize;
            let bytes = u32::from_le_bytes(data[36..40].try_into()?) as usize;
            let tree = u32::from_le_bytes(data[68..72].try_into()?) as usize;
            let masks = u32::from_le_bytes(data[84..88].try_into()?) as usize;
            let alpha_bytes =
                u32::from_le_bytes(data[ALPHA_BYTES_OFFSET..ALPHA_BYTES_OFFSET + 4].try_into()?)
                    as usize;
            let layers_bytes =
                u32::from_le_bytes(data[LAYERS_BYTES_OFFSET..LAYERS_BYTES_OFFSET + 4].try_into()?)
                    as usize;
            ensure!(
                count <= MAX_OPS
                    && bytes <= self.size.pixels()? * 4
                    && tree <= self.tree_capacity
                    && masks <= self.mask_capacity
                    && alpha_bytes <= self.alpha_capacity
                    && layers_bytes <= self.layer_capacity,
                "slot overrun"
            );
            ensure!(
                u32::from_le_bytes(data[92..96].try_into()?) as usize == self.stats_bytes,
                "unexpected capture metrics size"
            );
            let records = HEADER_SIZE + count * OP_SIZE;
            let prefix_len = records + bytes + tree + masks + self.stats_bytes + alpha_bytes;
            let len = prefix_len + layers_bytes;
            // Keep a high-water buffer for one common desktop update, never pin
            // a many-layer RESET for the life of an idle desktop.
            const MAX_REUSE: usize = 32 * 1024 * 1024;
            let direct_layers = self.use_pool && layers_bytes >= 64 * 1024;
            let read_len = if direct_layers { prefix_len } else { len };
            let mut oversized;
            let data = if read_len > MAX_REUSE {
                oversized = vec![0; read_len];
                oversized[..HEADER_SIZE].copy_from_slice(&data[..HEADER_SIZE]);
                &mut oversized[..]
            } else {
                if data.len() < read_len {
                    data.reserve_exact(read_len - data.len());
                    data.resize(read_len, 0);
                }
                &mut data[..read_len]
            };
            self.file
                .read_exact_at(&mut data[HEADER_SIZE..records], HEADER_SIZE as u64)?;
            self.file
                .read_exact_at(&mut data[records..], IMAGE_OFFSET as u64)?;
            if direct_layers {
                let layers_base = (IMAGE_OFFSET + (prefix_len - records)) as u64;
                xb_capture::parse_prefix_and_layers(
                    data,
                    layers_bytes,
                    epoch,
                    Some(&self.pool),
                    |off, dst| {
                        if let Err(err) = self.file.read_exact_at(dst, layers_base + off as u64) {
                            io_err = Some(err);
                            return Err(xb_protocol::Error::Length);
                        }
                        Ok(())
                    },
                )
                .map_err(Into::into)
            } else {
                xb_capture::parse_with_pool(data, epoch, self.use_pool.then_some(&self.pool))
                    .map_err(Into::into)
            }
        })();
        let release = self.file.write_all_at(&[0; 4], 0);
        if release.is_ok() {
            self.sequence = id;
        }
        if let Some(err) = io_err {
            return Err(err.into());
        }
        let mut cap = read_result?;
        release?;
        if self.alpha_capacity == 0 && self.layer_capacity == 0 {
            cap.validate_live(self.pixmaps, self.raster, self.mask_capacity != 0)
                .context("unexpected live resource")?;
        } else {
            validate_live_ops(&cap, self.pixmaps, self.raster, self.mask_capacity != 0)?;
            ensure!(
                self.alpha_capacity != 0
                    || (cap.alpha_glyphs.is_empty() && cap.alpha_runs.is_empty()),
                "unexpected alpha glyph section"
            );
            ensure!(
                self.layer_capacity != 0 || cap.layers.is_none(),
                "unexpected layer section"
            );
            ensure!(
                (cap.layer_flags & !(LAYER_FLAG_FALLBACK | LAYER_FLAG_ACTIVE)) == 0
                    && cap.layer_flags != (LAYER_FLAG_FALLBACK | LAYER_FLAG_ACTIVE),
                "invalid layer flags"
            );
        }
        // Only run 1-bit pattern folding when no `alpha_runs` reference `frame.ops` indices.
        if self.mask_capacity != 0 && cap.alpha_runs.is_empty() {
            xb_capture::masks::patterns(&mut cap.frame)?;
        }
        ensure!(
            cap.frame.size == self.size && (!reset || cap.frame.base == 0),
            "invalid capture reset"
        );
        Ok(cap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xb_capture::alpha::TAG as XBA1;
    use xb_capture::composite::TAG as XBL1;
    use xb_protocol::MAX_CAPTURE_RESOURCES;

    fn write_word(buf: &mut [u8], word: usize, value: u32) {
        buf[word * 4..word * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn slot_sizing_matches_alpha_and_layer_capacities() -> Result<()> {
        let cap = Size { w: 1280, h: 720 };
        let base = slot_file_len(cap, 0, 0, 0, 0, 0)?;
        assert_eq!(base, (IMAGE_OFFSET + cap.pixels()? * 4) as u64);

        let (a0, l0) = slot_capacities(false, false);
        assert_eq!((a0, l0), (0, 0));

        let (a1, l0) = slot_capacities(true, false);
        assert_eq!((a1, l0), (1024 * 1024, 0));
        assert_eq!(slot_file_len(cap, 0, 0, 0, a1, l0)?, base + 1024 * 1024);

        let (a0, l1) = slot_capacities(false, true);
        assert_eq!((a0, l1), (0, MAX_CAPTURE_RESOURCES + 256 * 1024));
        assert_eq!(
            slot_file_len(cap, 0, 0, 0, a0, l1)?,
            base + (MAX_CAPTURE_RESOURCES + 256 * 1024) as u64
        );

        let (a1, l1) = slot_capacities(true, true);
        assert_eq!(
            slot_file_len(cap, MAX_TREE, 64, 128, a1, l1)?,
            base + (MAX_TREE + 64 + 128 + 1024 * 1024 + MAX_CAPTURE_RESOURCES + 256 * 1024) as u64
        );
        Ok(())
    }

    #[test]
    fn header_words_25_and_28_slice_xba1_and_xbl1_after_xbd1() -> Result<()> {
        let size = Size { w: 64, h: 64 };
        let metrics = vec![0u8; xb_capture::metrics::BYTES];
        let mut xba1 = Vec::new();
        xba1.extend(1u32.to_le_bytes()); // def_count
        xba1.extend(1u32.to_le_bytes()); // run_count
        xba1.extend(0u16.to_le_bytes()); // index
        xba1.extend([1u8, 1u8, 128u8]); // w, h, alpha
        xba1.extend(1u32.to_le_bytes()); // n
        xba1.extend(0u16.to_le_bytes()); // glyph idx
        xba1.extend(2i16.to_le_bytes()); // x
        xba1.extend(3i16.to_le_bytes()); // y

        let mut xbl1 = Vec::new();
        for v in [0u32, 1, 0, 1] {
            xbl1.extend(v.to_le_bytes());
        }
        for v in [1u32, 2, 16, 16, 0] {
            xbl1.extend(v.to_le_bytes());
        }
        for v in [1u32, 2, 4u32, 5u32, 16, 16, 255, 0, 1] {
            xbl1.extend(v.to_le_bytes());
        }
        for v in [4u32, 5u32, 16, 16] {
            xbl1.extend(v.to_le_bytes());
        }

        let mut header = vec![0u8; HEADER_SIZE];
        write_word(&mut header, 0, 2);
        write_word(&mut header, 4, u32::from_le_bytes(*b"XBC1"));
        write_word(&mut header, 6, size.w);
        write_word(&mut header, 7, size.h);
        write_word(&mut header, 8, 1); // count
        write_word(&mut header, 9, 0); // bytes
        write_word(&mut header, 22, u32::from_le_bytes(*b"XBD1"));
        write_word(&mut header, 23, metrics.len() as u32);
        write_word(&mut header, 24, XBA1);
        write_word(&mut header, 25, xba1.len() as u32);
        write_word(&mut header, 26, 1);
        write_word(&mut header, 27, XBL1);
        write_word(&mut header, 28, xbl1.len() as u32);
        write_word(&mut header, 29, 1);
        write_word(&mut header, 30, LAYER_FLAG_ACTIVE);

        let alpha_len =
            u32::from_le_bytes(header[ALPHA_BYTES_OFFSET..ALPHA_BYTES_OFFSET + 4].try_into()?)
                as usize;
        let layers_len =
            u32::from_le_bytes(header[LAYERS_BYTES_OFFSET..LAYERS_BYTES_OFFSET + 4].try_into()?)
                as usize;
        assert_eq!(alpha_len, xba1.len());
        assert_eq!(layers_len, xbl1.len());

        let mut slot = header;
        // XB_ALPHA_GLYPH = 11 targeting layer (1, 2)
        for v in [11u32, 1, 2, 0, 1, 0, 0, 16, 16, 0, 0, 0x112233] {
            slot.extend(v.to_le_bytes());
        }
        slot.extend_from_slice(&metrics);
        slot.extend_from_slice(&xba1);
        slot.extend_from_slice(&xbl1);

        let cap = xb_capture::parse(&slot, 9)?;
        validate_live_ops(&cap, false, false, false)?;
        assert_eq!(cap.alpha_glyphs.len(), 1);
        assert_eq!(cap.alpha_runs.len(), 1);
        assert_eq!(
            cap.alpha_runs[0].dst,
            Handle {
                id: 1,
                generation: 2
            }
        );
        assert!(cap.layers.is_some());
        assert_eq!(cap.layer_flags, LAYER_FLAG_ACTIVE);
        Ok(())
    }

    fn make_test_slot(file_len: u64, layer_capacity: usize) -> Result<(Slot, File, UnixStream)> {
        let file = File::from(memfd_create(
            "xb-slot-test",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?);
        file.set_len(file_len)?;
        let peer_file = file.try_clone()?;
        let (ours, theirs) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )?;
        let channel = UnixStream::from(ours);
        let peer_chan = UnixStream::from(theirs);
        let slot = Slot {
            wake: None,
            file,
            channel,
            sequence: 0,
            scratch: vec![0; HEADER_SIZE],
            pool: xb_capture::ImagePool::new(),
            use_pool: layer_capacity != 0,
            size: Size { w: 16, h: 16 },
            tree_capacity: 0,
            mask_capacity: 0,
            stats_bytes: 0,
            alpha_capacity: 0,
            layer_capacity,
            pixmaps: false,
            raster: false,
        };
        Ok((slot, peer_file, peer_chan))
    }

    fn read_ready(file: &File) -> u32 {
        let mut buf = [0u8; 4];
        file.read_exact_at(&mut buf, 0).unwrap();
        u32::from_le_bytes(buf)
    }

    fn send_ack(peer: &mut UnixStream, ack: u32) {
        let mut req = [0u8; 8];
        peer.read_exact(&mut req).unwrap();
        peer.write_all(&ack.to_le_bytes()).unwrap();
    }

    #[test]
    fn capture_releases_slot_after_matched_id_errors_but_not_mismatch() -> Result<()> {
        let (mut slot, peer_file, mut peer_chan) = make_test_slot(IMAGE_OFFSET as u64, 1024)?;

        // 1. Mismatched publication ID must NOT clear ready or advance sequence.
        let mut hdr = vec![0u8; HEADER_SIZE];
        write_word(&mut hdr, 0, 99);
        peer_file.write_all_at(&hdr, 0)?;
        let t = std::thread::spawn(move || {
            send_ack(&mut peer_chan, 1);
            peer_chan
        });
        assert!(slot.capture(1, false, false, false).is_err());
        let mut peer_chan = t.join().unwrap();
        assert_eq!(read_ready(&peer_file), 99);
        assert_eq!(slot.sequence, 0);

        // 2. Matched ID + word 28 layers overrun must clear ready and advance sequence.
        hdr.fill(0);
        write_word(&mut hdr, 0, 1);
        write_word(&mut hdr, 28, 2048);
        peer_file.write_all_at(&hdr, 0)?;
        let t = std::thread::spawn(move || {
            send_ack(&mut peer_chan, 1);
            peer_chan
        });
        assert!(slot.capture(1, false, false, false).is_err());
        let mut peer_chan = t.join().unwrap();
        assert_eq!(read_ready(&peer_file), 0);
        assert_eq!(slot.sequence, 1);

        // 3. Matched ID + word 23 stats_bytes mismatch must clear ready and advance sequence.
        hdr.fill(0);
        write_word(&mut hdr, 0, 2);
        write_word(&mut hdr, 23, 8);
        peer_file.write_all_at(&hdr, 0)?;
        let t = std::thread::spawn(move || {
            send_ack(&mut peer_chan, 2);
            peer_chan
        });
        assert!(slot.capture(1, false, false, false).is_err());
        let mut peer_chan = t.join().unwrap();
        assert_eq!(read_ready(&peer_file), 0);
        assert_eq!(slot.sequence, 2);

        // 4. Matched ID + direct XBL1 short read must preserve UnexpectedEof, clear ready, advance sequence.
        let (mut short_slot, short_file, mut short_peer) =
            make_test_slot((IMAGE_OFFSET + 32) as u64, 128 * 1024)?;
        let mut shdr = vec![0u8; HEADER_SIZE];
        write_word(&mut shdr, 0, 1);
        write_word(&mut shdr, 4, u32::from_le_bytes(*b"XBC1"));
        write_word(&mut shdr, 5, 1); // RESET
        write_word(&mut shdr, 6, 16);
        write_word(&mut shdr, 7, 16);
        write_word(&mut shdr, 27, XBL1);
        write_word(&mut shdr, 28, 70 * 1024);
        write_word(&mut shdr, 29, 0);
        write_word(&mut shdr, 30, LAYER_FLAG_ACTIVE);
        short_file.write_all_at(&shdr, 0)?;
        let t = std::thread::spawn(move || {
            send_ack(&mut short_peer, 1);
            short_peer
        });
        let err = short_slot.capture(1, false, false, false).unwrap_err();
        let _ = t.join().unwrap();
        let io_err = err
            .downcast_ref::<std::io::Error>()
            .expect("expected raw io::Error preserved");
        assert_eq!(io_err.kind(), std::io::ErrorKind::UnexpectedEof);
        assert_eq!(read_ready(&short_file), 0);
        assert_eq!(short_slot.sequence, 1);
        let _ = &mut peer_chan;
        Ok(())
    }
}
