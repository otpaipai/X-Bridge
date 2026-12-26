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
use xb_capture::{Capture, FORCED, HEADER_SIZE, IMAGE_OFFSET, OP_SIZE, PIXELS, scene::MAX_TREE};
use xb_protocol::{MAX_OPS, Size};

pub(super) struct Slot {
    pub(super) wake: Option<Wake>,
    file: File,
    channel: UnixStream,
    sequence: u32,
    pub(super) size: Size,
    tree_capacity: usize,
    pub(super) mask_capacity: usize,
    stats_bytes: usize,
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
        let extensions = tree_capacity + mask_capacity + stats_bytes;
        file.set_len((IMAGE_OFFSET + config.capacity.pixels()? * 4 + extensions) as u64)?;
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
            size,
            tree_capacity,
            mask_capacity,
            stats_bytes,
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
        Ok(())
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
        let mut data = vec![0; HEADER_SIZE];
        self.file.read_exact_at(&mut data, 0)?;
        ensure!(data[..4] == ack, "mismatched shared memory publication");
        let count = u32::from_le_bytes(data[32..36].try_into()?) as usize;
        let bytes = u32::from_le_bytes(data[36..40].try_into()?) as usize;
        let tree = u32::from_le_bytes(data[68..72].try_into()?) as usize;
        let masks = u32::from_le_bytes(data[84..88].try_into()?) as usize;
        ensure!(
            count <= MAX_OPS
                && bytes <= self.size.pixels()? * 4
                && tree <= self.tree_capacity
                && masks <= self.mask_capacity,
            "slot overrun"
        );
        ensure!(
            u32::from_le_bytes(data[92..96].try_into()?) as usize == self.stats_bytes,
            "unexpected capture metrics size"
        );
        let records = HEADER_SIZE + count * OP_SIZE;
        data.resize(records + bytes + tree + masks + self.stats_bytes, 0);
        self.file
            .read_exact_at(&mut data[HEADER_SIZE..records], HEADER_SIZE as u64)?;
        self.file
            .read_exact_at(&mut data[records..], IMAGE_OFFSET as u64)?;
        self.file.write_all_at(&[0; 4], 0)?;
        self.sequence = id;
        let mut cap = xb_capture::parse(&data, epoch)?;
        cap.validate_live(self.pixmaps, self.raster, self.mask_capacity != 0)
            .context("unexpected live resource")?;
        if self.mask_capacity != 0 {
            xb_capture::masks::patterns(&mut cap.frame)?;
        }
        ensure!(
            cap.frame.size == self.size && (!reset || cap.frame.base == 0),
            "invalid capture reset"
        );
        Ok(cap)
    }
}
