//! `XBC1` `memfd` + `SOCK_SEQPACKET` capture slot reader.
use super::{catalog::Launch, supervisor::WAIT, wake::Wake};
use anyhow::{Context, Result, bail, ensure};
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
            | Op::InteractiveMove(_)
            | Op::PreviewPatch { .. } => false,
        }),
        "unexpected live resource"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingRequest {
    Resize(Size),
    RestoreResize(Size),
    Capture(u32),
}

fn encode_geometry(size: Size) -> u32 {
    size.w | (size.h << 16)
}

pub(super) struct Slot {
    pub(super) wake: Option<Wake>,
    file: File,
    channel: UnixStream,
    sequence: u32,
    pending: Option<PendingRequest>,
    needs_restore: Option<Size>,
    unverified_ack: Option<u32>,
    need_release: Option<u32>,
    force_reset: bool,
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
        cmd.env_remove("XB_ALPHA_GLYPHS");
        if alpha_on {
            cmd.env("XB_ALPHA_GLYPHS", "1");
        }
        cmd.env_remove("XB_LAYERS");
        cmd.env_remove("XB_FAST_LAYER_READ");
        cmd.env_remove("XB_FIRST_PAINT");
        cmd.env_remove("XB_INTERACTIVE_MOVE");
        if layers_on {
            cmd.env("XB_LAYERS", "1");
            // GetImage in audit mode is an immediate snapshot of the full X tree.
            let gate = !config.audit && env_flag_enabled("XB_FIRST_PAINT", true);
            cmd.env("XB_FIRST_PAINT", if gate { "1" } else { "0" });
            let movable = env_flag_enabled("XB_INTERACTIVE_MOVE", true);
            cmd.env("XB_INTERACTIVE_MOVE", if movable { "1" } else { "0" });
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
            pending: None,
            needs_restore: None,
            unverified_ack: None,
            need_release: None,
            force_reset: false,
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

    pub(super) fn has_pending_recovery(&self) -> bool {
        self.pending.is_some()
            || self.needs_restore.is_some()
            || self.unverified_ack.is_some()
            || self.need_release.is_some()
    }

    /// Drain at most one in-flight response left behind by an earlier timed-out
    /// request and verify/release `slot->ready` once Xvfb is quiescent.
    fn settle_inflight(&mut self) -> Result<()> {
        if let Some(pending) = self.pending {
            let mut ack = [0u8; 4];
            self.channel.read_exact(&mut ack)?;
            self.pending = None;
            match pending {
                PendingRequest::Capture(sent_id) => {
                    self.sequence = self.sequence.max(sent_id);
                    self.force_reset = true;
                    let ack_id = u32::from_le_bytes(ack);
                    if ack_id != 0 {
                        self.sequence = self.sequence.max(ack_id);
                        self.unverified_ack = Some(ack_id);
                    }
                }
                PendingRequest::Resize(target) => {
                    if u32::from_le_bytes(ack) == encode_geometry(target) {
                        self.force_reset = true;
                        self.pool.clear();
                        if target == self.size {
                            self.needs_restore = None;
                        } else {
                            self.needs_restore = Some(target);
                        }
                    }
                }
                PendingRequest::RestoreResize(desired) => {
                    self.force_reset = true;
                    self.pool.clear();
                    if u32::from_le_bytes(ack) == encode_geometry(desired) {
                        if desired == self.size {
                            self.needs_restore = None;
                        } else {
                            self.needs_restore = Some(desired);
                        }
                    } else {
                        // Keep `self.size` and `self.needs_restore` intact so the
                        // next operation retries once instead of busy-looping or
                        // desynchronizing `Slot.size` from `Sessions`.
                        bail!("Xvfb rejected geometry");
                    }
                }
            }
        }
        if let Some(unv_id) = self.unverified_ack {
            let mut ready = [0u8; 4];
            self.file.read_exact_at(&mut ready, 0)?;
            self.unverified_ack = None;
            self.sequence = self.sequence.max(unv_id);
            if u32::from_le_bytes(ready) == unv_id {
                self.need_release = Some(unv_id);
            }
        }
        if let Some(rel_id) = self.need_release {
            self.file.write_all_at(&[0; 4], 0)?;
            self.sequence = self.sequence.max(rel_id);
            self.need_release = None;
        }
        Ok(())
    }

    /// Settle in-flight socket/shared-memory state and, if an earlier timed-out
    /// resize changed Xvfb geometry away from `self.size`, attempt at most one
    /// rollback to `self.size`.
    fn settle(&mut self) -> Result<()> {
        self.settle_inflight()?;
        if let Some(live) = self.needs_restore {
            if live == self.size {
                self.needs_restore = None;
            } else {
                let desired = self.size;
                let restore = encode_geometry(desired);
                let mut request = [0u8; 8];
                request[4..].copy_from_slice(&restore.to_le_bytes());
                self.channel.write_all(&request)?;
                self.pending = Some(PendingRequest::RestoreResize(desired));
                let mut ack = [0u8; 4];
                self.channel.read_exact(&mut ack)?;
                self.pending = None;
                self.force_reset = true;
                self.pool.clear();
                ensure!(u32::from_le_bytes(ack) == restore, "Xvfb rejected geometry");
                self.needs_restore = None;
            }
        }
        Ok(())
    }

    pub(super) fn resize(&mut self, size: Size) -> Result<()> {
        xb_protocol::control::desktop_size(size)?;
        self.settle_inflight()?;
        // Request 0 is reserved for a geometry change between publications.
        let geometry = encode_geometry(size);
        let mut request = [0u8; 8];
        request[4..].copy_from_slice(&geometry.to_le_bytes());
        self.channel.write_all(&request)?;
        self.pending = Some(PendingRequest::Resize(size));
        let mut ack = [0; 4];
        self.channel.read_exact(&mut ack)?;
        self.pending = None;
        ensure!(
            u32::from_le_bytes(ack) == geometry,
            "Xvfb rejected geometry"
        );
        self.size = size;
        self.needs_restore = None;
        self.force_reset = true;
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
        self.settle()?;
        let reset = reset || self.force_reset;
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
        self.pending = Some(PendingRequest::Capture(id));
        self.force_reset = true;
        let mut ack = [0; 4];
        self.channel.read_exact(&mut ack)?;
        self.pending = None;
        let ack_id = u32::from_le_bytes(ack);
        if ack_id != id {
            self.sequence = self.sequence.max(id).max(ack_id);
            if ack_id != 0 {
                self.unverified_ack = Some(ack_id);
                let mut ready = [0u8; 4];
                if self.file.read_exact_at(&mut ready, 0).is_ok() {
                    self.unverified_ack = None;
                    if ready == ack {
                        self.need_release = Some(ack_id);
                        if self.file.write_all_at(&[0; 4], 0).is_ok() {
                            self.need_release = None;
                        }
                    }
                }
            }
            bail!("lost live snapshot");
        }
        // Record the consumed socket `ack == id` before touching `self.file`:
        // if the header pread fails, `settle()` will still advance `sequence`
        // past `id` and release `ready == id` so a `BUSY` echo can never be
        // mistaken for a fresh publication on a reused `id`.
        self.unverified_ack = Some(id);
        // The producer cannot touch the record or pixel data until the next
        // control request. Read only the valid bytes, with no shared Rust references.
        let data = &mut self.scratch;
        self.file.read_exact_at(&mut data[..HEADER_SIZE], 0)?;
        self.unverified_ack = None;
        ensure!(data[..4] == ack, "mismatched shared memory publication");
        // Once the publication ID matches, always release `ready` back to Xvfb
        // (and advance `sequence` once clearing succeeds) even when header
        // checks, prefix reads, or XBL1 direct reads fail.
        self.need_release = Some(id);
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
            self.need_release = None;
            self.sequence = self.sequence.max(id);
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
        self.force_reset = false;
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
            pending: None,
            needs_restore: None,
            unverified_ack: None,
            need_release: None,
            force_reset: false,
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

    fn make_timed_test_slot(
        size: Size,
        layer_capacity: usize,
        timeout: std::time::Duration,
    ) -> Result<(Slot, File, UnixStream)> {
        let len = slot_file_len(size, 0, 0, 0, 0, layer_capacity)?;
        let (mut slot, peer_file, peer_chan) = make_test_slot(len, layer_capacity)?;
        slot.size = size;
        slot.channel.set_read_timeout(Some(timeout))?;
        slot.channel.set_write_timeout(Some(timeout))?;
        Ok((slot, peer_file, peer_chan))
    }

    /// Write a valid XBC1 publication into the shared memfd:
    /// - `reset = true`: full-screen `XB_PATCH` with `RESET` flag (`base == 0`);
    /// - `reset = false`: zero-op incremental frame (`flags == 0`, `base != 0`).
    fn write_mock_publication(file: &File, id: u32, size: Size, reset: bool) -> Result<()> {
        let mut header = vec![0u8; HEADER_SIZE];
        write_word(&mut header, 0, id);
        write_word(&mut header, 4, u32::from_le_bytes(*b"XBC1"));
        if reset {
            let bytes = (size.w * size.h * 4) as usize;
            write_word(&mut header, 5, 1); // RESET
            write_word(&mut header, 6, size.w);
            write_word(&mut header, 7, size.h);
            write_word(&mut header, 8, 1); // 1 full-screen patch op
            write_word(&mut header, 9, bytes as u32);
            let mut op = [0u8; OP_SIZE];
            for (idx, val) in [6u32, 0, 1, 0, 0, 0, 0, size.w, size.h, 0, 0, 0]
                .into_iter()
                .enumerate()
            {
                write_word(&mut op, idx, val);
            }
            file.write_all_at(&op, HEADER_SIZE as u64)?;
            let pixels = vec![0xffu8; bytes];
            file.write_all_at(&pixels, IMAGE_OFFSET as u64)?;
        } else {
            write_word(&mut header, 5, 0); // incremental (base != 0)
            write_word(&mut header, 6, size.w);
            write_word(&mut header, 7, size.h);
            write_word(&mut header, 8, 0);
            write_word(&mut header, 9, 0);
        }
        file.write_all_at(&header, 0)?;
        Ok(())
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

    #[test]
    fn capture_recovers_after_read_timeout_and_forces_baseline_even_for_incremental_caller()
    -> Result<()> {
        use std::time::Duration;
        let size = Size { w: 320, h: 240 };
        let (mut slot, peer_file, mut peer_chan) =
            make_timed_test_slot(size, 0, Duration::from_millis(40))?;

        let worker_file = peer_file.try_clone()?;
        let worker = std::thread::spawn(move || -> Result<UnixStream> {
            // 1. First request (incremental, reset = false): stall past read_timeout,
            // then publish ready = 1 and enqueue ack = 1 just like a busy Xvfb.
            let mut req1 = [0u8; 8];
            peer_chan.read_exact(&mut req1)?;
            let id1 = u32::from_le_bytes(req1[..4].try_into()?);
            let flags1 = u32::from_le_bytes(req1[4..].try_into()?);
            assert_eq!(id1, 1);
            assert_eq!(flags1 & FORCED, 0);
            std::thread::sleep(Duration::from_millis(90));
            assert_eq!(read_ready(&worker_file), 0);
            write_mock_publication(&worker_file, id1, size, false)?;
            peer_chan.write_all(&id1.to_le_bytes())?;

            // 2. Second request (caller passes reset = false, e.g. surviving MirrorHub viewer):
            // Slot::settle() must have drained ack = 1 and cleared ready = 0 BEFORE sending
            // id = 2, and Slot::force_reset must upgrade flags2 to FORCED so discarded damage
            // from id = 1 is never silently lost.
            let mut req2 = [0u8; 8];
            peer_chan.read_exact(&mut req2)?;
            let id2 = u32::from_le_bytes(req2[..4].try_into()?);
            let flags2 = u32::from_le_bytes(req2[4..].try_into()?);
            assert_eq!(id2, 2);
            assert_ne!(
                flags2 & FORCED,
                0,
                "post-timeout capture must request FORCED baseline"
            );
            assert_eq!(
                read_ready(&worker_file),
                0,
                "Xvfb must see ready == 0 instead of BUSY"
            );
            write_mock_publication(&worker_file, id2, size, true)?;
            peer_chan.write_all(&id2.to_le_bytes())?;

            // 3. Third request (reset = false): once baseline succeeded, normal incremental
            // capture resumes without FORCED.
            let mut req3 = [0u8; 8];
            peer_chan.read_exact(&mut req3)?;
            let id3 = u32::from_le_bytes(req3[..4].try_into()?);
            let flags3 = u32::from_le_bytes(req3[4..].try_into()?);
            assert_eq!(id3, 3);
            assert_eq!(flags3 & FORCED, 0);
            assert_eq!(read_ready(&worker_file), 0);
            write_mock_publication(&worker_file, id3, size, false)?;
            peer_chan.write_all(&id3.to_le_bytes())?;
            Ok(peer_chan)
        });

        let err = slot.capture(1, false, false, false).unwrap_err();
        let io_err = err
            .downcast_ref::<std::io::Error>()
            .expect("expected read timeout io::Error");
        assert!(
            matches!(
                io_err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
            "unexpected error kind: {:?}",
            io_err.kind()
        );

        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(read_ready(&peer_file), 1);

        // Surviving or reconnecting caller heals on the very first attempt, even with reset=false.
        let cap = slot.capture(2, false, false, false)?;
        assert_eq!(cap.frame.base, 0);
        assert_eq!(cap.frame.size, size);
        assert_eq!(slot.sequence, 2);
        assert_eq!(read_ready(&peer_file), 0);

        let inc = slot.capture(2, false, false, false)?;
        let _peer_chan = worker.join().unwrap()?;
        assert_ne!(inc.frame.base, 0);
        assert_eq!(slot.sequence, 3);
        assert_eq!(read_ready(&peer_file), 0);
        Ok(())
    }

    #[test]
    fn prolonged_stall_does_not_pile_up_duplicate_requests() -> Result<()> {
        use std::time::Duration;
        let size = Size { w: 320, h: 240 };
        let (mut slot, peer_file, mut peer_chan) =
            make_timed_test_slot(size, 0, Duration::from_millis(35))?;

        let worker_file = peer_file.try_clone()?;
        let worker = std::thread::spawn(move || -> Result<()> {
            let mut req1 = [0u8; 8];
            peer_chan.read_exact(&mut req1)?;
            assert_eq!(u32::from_le_bytes(req1[..4].try_into()?), 1);
            // Stall across two client capture timeouts before replying.
            std::thread::sleep(Duration::from_millis(120));
            write_mock_publication(&worker_file, 1, size, true)?;
            peer_chan.write_all(&1u32.to_le_bytes())?;

            let mut req2 = [0u8; 8];
            peer_chan.read_exact(&mut req2)?;
            assert_eq!(u32::from_le_bytes(req2[..4].try_into()?), 2);
            assert_eq!(read_ready(&worker_file), 0);
            write_mock_publication(&worker_file, 2, size, true)?;
            peer_chan.write_all(&2u32.to_le_bytes())?;
            Ok(())
        });

        assert!(slot.capture(1, true, false, false).is_err());
        // Second call hits settle() timeout without sending a duplicate request.
        assert!(slot.capture(2, true, false, false).is_err());

        std::thread::sleep(Duration::from_millis(80));
        let cap = slot.capture(3, true, false, false)?;
        worker.join().unwrap()?;
        assert_eq!(cap.frame.base, 0);
        assert_eq!(slot.sequence, 2);
        assert_eq!(read_ready(&peer_file), 0);
        Ok(())
    }

    #[test]
    fn resize_timeout_restores_previous_geometry_before_next_capture() -> Result<()> {
        use std::time::Duration;
        let initial = Size { w: 320, h: 240 };
        let target = Size { w: 640, h: 480 };
        let (mut slot, peer_file, mut peer_chan) =
            make_timed_test_slot(target, 0, Duration::from_millis(35))?;
        slot.size = initial;

        let worker_file = peer_file.try_clone()?;
        let worker = std::thread::spawn(move || -> Result<()> {
            // 1. Timed-out resize to `target`, applied late by Xvfb.
            let mut req1 = [0u8; 8];
            peer_chan.read_exact(&mut req1)?;
            assert_eq!(u32::from_le_bytes(req1[..4].try_into()?), 0);
            let geom1 = u32::from_le_bytes(req1[4..].try_into()?);
            assert_eq!(geom1, encode_geometry(target));
            std::thread::sleep(Duration::from_millis(80));
            peer_chan.write_all(&geom1.to_le_bytes())?;

            // 2. settle() must restore Xvfb back to `initial` before capturing.
            let mut req2 = [0u8; 8];
            peer_chan.read_exact(&mut req2)?;
            assert_eq!(u32::from_le_bytes(req2[..4].try_into()?), 0);
            let geom2 = u32::from_le_bytes(req2[4..].try_into()?);
            assert_eq!(geom2, encode_geometry(initial));
            peer_chan.write_all(&geom2.to_le_bytes())?;

            // 3. Subsequent capture at `initial` succeeds cleanly with FORCED baseline.
            let mut req3 = [0u8; 8];
            peer_chan.read_exact(&mut req3)?;
            let id3 = u32::from_le_bytes(req3[..4].try_into()?);
            let flags3 = u32::from_le_bytes(req3[4..].try_into()?);
            assert_eq!(id3, 1);
            assert_ne!(flags3 & FORCED, 0);
            write_mock_publication(&worker_file, id3, initial, true)?;
            peer_chan.write_all(&id3.to_le_bytes())?;
            Ok(())
        });

        assert!(slot.resize(target).is_err());
        assert_eq!(slot.size, initial);
        std::thread::sleep(Duration::from_millis(70));

        let cap = slot.capture(1, false, false, false)?;
        worker.join().unwrap()?;
        assert_eq!(slot.size, initial);
        assert_eq!(cap.frame.size, initial);
        assert_eq!(cap.frame.base, 0);
        assert_eq!(slot.sequence, 1);
        Ok(())
    }

    #[test]
    fn stuck_nonzero_ack_releases_slot_and_advances_sequence() -> Result<()> {
        use std::time::Duration;
        let size = Size { w: 320, h: 240 };
        let (mut slot, peer_file, mut peer_chan) =
            make_timed_test_slot(size, 1024, Duration::from_millis(200))?;

        write_mock_publication(&peer_file, 5, size, true)?;
        let worker_file = peer_file.try_clone()?;
        let t = std::thread::spawn(move || -> Result<()> {
            let mut req = [0u8; 8];
            peer_chan.read_exact(&mut req)?;
            assert_eq!(u32::from_le_bytes(req[..4].try_into()?), 1);
            // Simulate Xvfb seeing slot->ready == 5 (BUSY) and replying 5.
            peer_chan.write_all(&5u32.to_le_bytes())?;

            let mut next_req = [0u8; 8];
            peer_chan.read_exact(&mut next_req)?;
            let next_id = u32::from_le_bytes(next_req[..4].try_into()?);
            let next_flags = u32::from_le_bytes(next_req[4..].try_into()?);
            assert_eq!(next_id, 6);
            assert_ne!(next_flags & FORCED, 0);
            assert_eq!(read_ready(&worker_file), 0);
            write_mock_publication(&worker_file, next_id, size, true)?;
            peer_chan.write_all(&next_id.to_le_bytes())?;
            Ok(())
        });

        let err = slot.capture(1, false, false, false).unwrap_err();
        assert!(format!("{err:#}").contains("lost live snapshot"));
        assert_eq!(read_ready(&peer_file), 0);
        assert_eq!(slot.sequence, 5);

        let cap = slot.capture(1, false, false, false)?;
        t.join().unwrap()?;
        assert_eq!(cap.frame.base, 0);
        assert_eq!(slot.sequence, 6);
        assert_eq!(read_ready(&peer_file), 0);
        Ok(())
    }

    #[test]
    fn rollback_rejection_preserves_authoritative_size_and_recovers_on_retry() -> Result<()> {
        use std::time::Duration;
        let initial = Size { w: 800, h: 600 };
        let target = Size { w: 952, h: 704 };

        // Case A: Immediate single rejection of rollback, followed by successful retry on capture.
        {
            let (mut slot, peer_file, mut peer_chan) =
                make_timed_test_slot(target, 0, Duration::from_millis(35))?;
            slot.size = initial;
            let worker_file = peer_file.try_clone()?;
            let worker = std::thread::spawn(move || -> Result<()> {
                // 1. Timed-out resize to `target` applies late.
                let mut req1 = [0u8; 8];
                peer_chan.read_exact(&mut req1)?;
                assert_eq!(u32::from_le_bytes(req1[..4].try_into()?), 0);
                assert_eq!(
                    u32::from_le_bytes(req1[4..].try_into()?),
                    encode_geometry(target)
                );
                std::thread::sleep(Duration::from_millis(75));
                peer_chan.write_all(&encode_geometry(target).to_le_bytes())?;

                // 2. First rollback attempt to `initial` is rejected once by Xvfb.
                let mut req2 = [0u8; 8];
                peer_chan.read_exact(&mut req2)?;
                assert_eq!(u32::from_le_bytes(req2[..4].try_into()?), 0);
                assert_eq!(
                    u32::from_le_bytes(req2[4..].try_into()?),
                    encode_geometry(initial)
                );
                peer_chan.write_all(&encode_geometry(target).to_le_bytes())?;

                // 3. Second reconnect/capture retries rollback once and succeeds, then captures.
                let mut req3 = [0u8; 8];
                peer_chan.read_exact(&mut req3)?;
                assert_eq!(u32::from_le_bytes(req3[..4].try_into()?), 0);
                assert_eq!(
                    u32::from_le_bytes(req3[4..].try_into()?),
                    encode_geometry(initial)
                );
                peer_chan.write_all(&encode_geometry(initial).to_le_bytes())?;

                let mut req4 = [0u8; 8];
                peer_chan.read_exact(&mut req4)?;
                let id4 = u32::from_le_bytes(req4[..4].try_into()?);
                let flags4 = u32::from_le_bytes(req4[4..].try_into()?);
                assert_eq!(id4, 1);
                assert_ne!(flags4 & FORCED, 0);
                write_mock_publication(&worker_file, id4, initial, true)?;
                peer_chan.write_all(&id4.to_le_bytes())?;
                Ok(())
            });

            assert!(slot.resize(target).is_err());
            assert_eq!(slot.size, initial);
            std::thread::sleep(Duration::from_millis(65));

            let err = slot.capture(1, false, false, false).unwrap_err();
            assert!(format!("{err:#}").contains("Xvfb rejected geometry"));
            assert_eq!(
                slot.size, initial,
                "Slot.size must stay aligned with Sessions"
            );
            assert!(slot.has_pending_recovery());

            let cap = slot.capture(2, false, false, false)?;
            worker.join().unwrap()?;
            assert_eq!(slot.size, initial);
            assert!(!slot.has_pending_recovery());
            assert_eq!(cap.frame.size, initial);
            assert_eq!(cap.frame.base, 0);
        }

        // Case B: Delayed rollback that ALSO gets rejected once, then heals via same-size resize + capture.
        let delayed_target = Size { w: 968, h: 704 };
        {
            let (mut slot, peer_file, mut peer_chan) =
                make_timed_test_slot(delayed_target, 0, Duration::from_millis(35))?;
            slot.size = initial;
            let worker_file = peer_file.try_clone()?;
            let worker = std::thread::spawn(move || -> Result<()> {
                // 1. Timed-out resize to `delayed_target` applies late.
                let mut req1 = [0u8; 8];
                peer_chan.read_exact(&mut req1)?;
                std::thread::sleep(Duration::from_millis(75));
                peer_chan.write_all(&encode_geometry(delayed_target).to_le_bytes())?;

                // 2. First rollback attempt stalls past read_timeout AND replies with rejection.
                let mut req2 = [0u8; 8];
                peer_chan.read_exact(&mut req2)?;
                assert_eq!(
                    u32::from_le_bytes(req2[4..].try_into()?),
                    encode_geometry(initial)
                );
                std::thread::sleep(Duration::from_millis(75));
                peer_chan.write_all(&encode_geometry(delayed_target).to_le_bytes())?;

                // 3. Same-size `slot.resize(initial)` triggers pending rollback and succeeds.
                let mut req3 = [0u8; 8];
                peer_chan.read_exact(&mut req3)?;
                assert_eq!(u32::from_le_bytes(req3[..4].try_into()?), 0);
                assert_eq!(
                    u32::from_le_bytes(req3[4..].try_into()?),
                    encode_geometry(initial)
                );
                peer_chan.write_all(&encode_geometry(initial).to_le_bytes())?;

                // 4. Subsequent capture at `initial` succeeds with FORCED baseline.
                let mut req4 = [0u8; 8];
                peer_chan.read_exact(&mut req4)?;
                let id4 = u32::from_le_bytes(req4[..4].try_into()?);
                let flags4 = u32::from_le_bytes(req4[4..].try_into()?);
                assert_eq!(id4, 1);
                assert_ne!(flags4 & FORCED, 0);
                write_mock_publication(&worker_file, id4, initial, true)?;
                peer_chan.write_all(&id4.to_le_bytes())?;
                Ok(())
            });

            assert!(slot.resize(delayed_target).is_err());
            std::thread::sleep(Duration::from_millis(65));

            // Attempt 1: drains late resize, sends RestoreResize(initial), times out waiting for ack.
            assert!(slot.capture(1, false, false, false).is_err());
            assert_eq!(slot.size, initial);
            assert_eq!(slot.pending, Some(PendingRequest::RestoreResize(initial)));
            std::thread::sleep(Duration::from_millis(65));

            // Attempt 2: drains late rejected rollback ack without busy-looping; preserves target.
            let err2 = slot.capture(2, false, false, false).unwrap_err();
            assert!(format!("{err2:#}").contains("Xvfb rejected geometry"));
            assert_eq!(slot.size, initial);
            assert!(slot.pending.is_none());
            assert_eq!(slot.needs_restore, Some(delayed_target));

            // Attempt 3: same-size `resize(initial)` settles the pending rollback, then capture succeeds.
            slot.resize(initial)?;
            assert_eq!(slot.size, initial);
            assert!(!slot.has_pending_recovery());
            let cap = slot.capture(3, false, false, false)?;
            worker.join().unwrap()?;
            assert_eq!(cap.frame.size, initial);
            assert_eq!(cap.frame.base, 0);
        }
        Ok(())
    }

    #[test]
    fn unsent_rollback_wouldblock_preserves_needs_restore_and_retries() -> Result<()> {
        use std::time::Duration;
        let initial = Size { w: 320, h: 240 };
        let target = Size { w: 480, h: 320 };
        let (mut slot, _file, mut peer) =
            make_timed_test_slot(target, 0, Duration::from_millis(20))?;
        slot.size = initial;
        peer.set_read_timeout(Some(Duration::from_millis(20)))?;

        assert!(slot.resize(target).is_err());
        let mut req = [0u8; 8];
        peer.read_exact(&mut req)?;
        assert_eq!(
            u32::from_le_bytes(req[4..].try_into()?),
            encode_geometry(target)
        );
        peer.write_all(&encode_geometry(target).to_le_bytes())?;

        // Saturate the socket send buffer so the rollback write hits WouldBlock.
        slot.channel.set_nonblocking(true)?;
        let mut stuffed = 0usize;
        loop {
            match slot.channel.write_all(&[0u8; 8]) {
                Ok(()) => {
                    stuffed += 1;
                    assert!(stuffed < 100_000);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
        }
        let err = slot.settle().unwrap_err();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert!(slot.pending.is_none());
        assert_eq!(slot.needs_restore, Some(target));
        assert_eq!(slot.size, initial);

        for _ in 0..stuffed {
            peer.read_exact(&mut req)?;
        }
        slot.channel.set_nonblocking(false)?;
        let t = std::thread::spawn(move || -> Result<()> {
            let mut restore_req = [0u8; 8];
            peer.read_exact(&mut restore_req)?;
            assert_eq!(u32::from_le_bytes(restore_req[..4].try_into()?), 0);
            assert_eq!(
                u32::from_le_bytes(restore_req[4..].try_into()?),
                encode_geometry(initial)
            );
            peer.write_all(&encode_geometry(initial).to_le_bytes())?;
            Ok(())
        });
        slot.settle()?;
        t.join().unwrap()?;
        assert!(!slot.has_pending_recovery());
        assert_eq!(slot.size, initial);
        Ok(())
    }

    #[test]
    fn header_read_and_release_write_errors_advance_sequence_without_accepting_busy_echo()
    -> Result<()> {
        use std::{os::fd::AsRawFd, time::Duration};
        let size = Size { w: 320, h: 240 };

        // 1. Header pread failure after socket ack == 5 must still clear ready == 5 and
        // advance sequence to 5 on settle(), so a BUSY echo 5 is never accepted as fresh.
        {
            let (mut slot, file, mut peer) =
                make_timed_test_slot(size, 0, Duration::from_millis(30))?;
            slot.sequence = 4;
            write_mock_publication(&file, 5, size, true)?;
            let orig = std::mem::replace(&mut slot.file, File::open(".")?);
            peer.write_all(&5u32.to_le_bytes())?;
            assert!(slot.capture(1, true, false, false).is_err());
            let mut req1 = [0u8; 8];
            peer.read_exact(&mut req1)?;
            assert_eq!(u32::from_le_bytes(req1[..4].try_into()?), 5);
            assert_eq!(slot.unverified_ack, Some(5));
            assert_eq!(read_ready(&file), 5);
            slot.file = orig;

            // Even if peer erroneously echoes stale id 5, next capture sends id 6 and rejects 5.
            peer.write_all(&5u32.to_le_bytes())?;
            let err = slot.capture(2, false, false, false).unwrap_err();
            assert!(format!("{err:#}").contains("lost live snapshot"));
            let mut req2 = [0u8; 8];
            peer.read_exact(&mut req2)?;
            assert_eq!(u32::from_le_bytes(req2[..4].try_into()?), 6);
            assert_eq!(read_ready(&file), 0);
            assert_eq!(slot.sequence, 6);
        }

        // 2. Header pread failure with genuinely mismatched ready (99 != 5) must consume id 5
        // without clearing ready == 99.
        {
            let (mut slot, file, mut peer) =
                make_timed_test_slot(size, 0, Duration::from_millis(30))?;
            slot.sequence = 4;
            write_mock_publication(&file, 99, size, true)?;
            let orig = std::mem::replace(&mut slot.file, File::open(".")?);
            peer.write_all(&5u32.to_le_bytes())?;
            assert!(slot.capture(1, true, false, false).is_err());
            let mut req1 = [0u8; 8];
            peer.read_exact(&mut req1)?;
            assert_eq!(u32::from_le_bytes(req1[..4].try_into()?), 5);
            slot.file = orig;
            slot.settle()?;
            assert_eq!(read_ready(&file), 99);
            assert_eq!(slot.sequence, 5);
            assert!(!slot.has_pending_recovery());
        }

        // 3. Read-only memfd release write failure advances sequence past ack once settle() clears ready.
        for ack in [5u32, 9] {
            let (mut slot, file, mut peer) =
                make_timed_test_slot(size, 0, Duration::from_millis(30))?;
            slot.sequence = 4;
            write_mock_publication(&file, ack, size, true)?;
            let ro = File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
            let orig = std::mem::replace(&mut slot.file, ro);
            peer.write_all(&ack.to_le_bytes())?;
            assert!(slot.capture(1, false, false, false).is_err());
            let mut req = [0u8; 8];
            peer.read_exact(&mut req)?;
            assert_eq!(u32::from_le_bytes(req[..4].try_into()?), 5);
            assert_eq!(slot.need_release, Some(ack));
            assert_eq!(read_ready(&file), ack);
            slot.file = orig;
            slot.settle()?;
            assert_eq!(read_ready(&file), 0);
            assert_eq!(slot.sequence, ack.max(5));
            assert!(!slot.has_pending_recovery());
        }
        Ok(())
    }
}
