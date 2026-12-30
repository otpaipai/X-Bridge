//! Host-only XBL1 Composite top-level window layer section parser.
//! Maps 1:1 onto `DropLayer` / `CreateLayer` / `UpdateLayer` / `SetScene`
//! without modifying `xb_protocol::Op`.
use std::collections::{BTreeMap, BTreeSet};
use xb_protocol::{
    Error, Handle, MAX_CAPTURE_RESOURCES, MAX_LAYERS, MAX_OPS, Reader, Rect, Result, Size,
};

pub const TAG: u32 = u32::from_le_bytes(*b"XBL1");
pub const MAX_COMPOSITE_LAYERS: usize = MAX_LAYERS;
pub const MAX_LAYER_META_BYTES: usize = 256 * 1024;
pub const MAX_LAYER_SECTION_BYTES: usize = MAX_CAPTURE_RESOURCES + MAX_LAYER_META_BYTES;
pub const MAX_LAYER_DROPS: usize = 128;
pub const MAX_LAYER_CLIPS: usize = 256;
pub const MAX_TOTAL_LAYER_CLIPS: usize = 4096;
pub const LAYER_FLAG_FALLBACK: u32 = 1;
pub const LAYER_FLAG_ACTIVE: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayerDrop {
    pub layer: Handle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayerDef {
    pub layer: Handle,
    pub size: Size,
    pub opaque: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayerPatch {
    pub layer: Handle,
    pub rect: Rect,
    pub bgra: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayerPlacement {
    pub layer: Handle,
    pub x: i16,
    pub y: i16,
    pub size: Size,
    pub opacity: u8,
    pub opaque: bool,
    pub clip: Vec<Rect>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayerFrame {
    pub drops: Vec<LayerDrop>,
    pub defs: Vec<LayerDef>,
    pub patches: Vec<LayerPatch>,
    /// Bottom-to-top painter's order over `ROOT`.
    pub scene: Vec<LayerPlacement>,
}

impl LayerFrame {
    pub(crate) fn find(&self, handle: Handle) -> Option<(Size, bool)> {
        self.scene
            .iter()
            .find(|p| p.layer == handle)
            .map(|p| (p.size, p.opaque))
    }
}

pub(crate) fn check_layer_handle(h: Handle) -> Result<()> {
    if h.id == 0 || h.id as usize > MAX_COMPOSITE_LAYERS || h.generation < 2 {
        return Err(Error::Generation);
    }
    Ok(())
}

pub(crate) fn parse_section(
    bytes: &[u8],
    scene_count_hdr: usize,
    root_size: Size,
) -> Result<LayerFrame> {
    if bytes.len() > MAX_LAYER_SECTION_BYTES {
        return Err(Error::Limit);
    }
    let mut r = Reader::new(bytes);
    let drop_count = r.u32()? as usize;
    let def_count = r.u32()? as usize;
    let patch_count = r.u32()? as usize;
    let scene_count = r.u32()? as usize;
    if drop_count > MAX_LAYER_DROPS
        || def_count > MAX_COMPOSITE_LAYERS
        || patch_count > MAX_OPS
        || scene_count > MAX_COMPOSITE_LAYERS
        || scene_count != scene_count_hdr
    {
        return Err(Error::Limit);
    }

    let mut dropped = BTreeSet::new();
    let mut drops = Vec::with_capacity(drop_count);
    for _ in 0..drop_count {
        let layer = r.handle()?;
        check_layer_handle(layer)?;
        if !dropped.insert((layer.id, layer.generation)) {
            return Err(Error::Generation);
        }
        drops.push(LayerDrop { layer });
    }

    let mut def_map: BTreeMap<u32, LayerDef> = BTreeMap::new();
    let mut defs = Vec::with_capacity(def_count);
    let mut def_bytes: usize = 0;
    for _ in 0..def_count {
        let layer = r.handle()?;
        check_layer_handle(layer)?;
        if dropped.contains(&(layer.id, layer.generation)) {
            return Err(Error::Generation);
        }
        let size = r.size()?;
        let pixels = size.pixels()?;
        let opaque_raw = r.u32()?;
        if opaque_raw > 1 {
            return Err(Error::Unsupported);
        }
        let opaque = opaque_raw == 1;
        let alloc = pixels.checked_mul(4).ok_or(Error::Limit)?;
        def_bytes = def_bytes.checked_add(alloc).ok_or(Error::Limit)?;
        if def_bytes > MAX_CAPTURE_RESOURCES {
            return Err(Error::Limit);
        }
        let def = LayerDef {
            layer,
            size,
            opaque,
        };
        if def_map.insert(layer.id, def).is_some() {
            return Err(Error::Generation);
        }
        defs.push(def);
    }

    let mut scene_map: BTreeMap<u32, (Handle, Size, bool)> = BTreeMap::new();
    let mut scene = Vec::with_capacity(scene_count);
    let mut scene_bytes: usize = 0;
    let mut total_clips: usize = 0;
    for _ in 0..scene_count {
        let layer = r.handle()?;
        check_layer_handle(layer)?;
        if dropped.contains(&(layer.id, layer.generation)) {
            return Err(Error::Generation);
        }
        let x = i16::try_from(r.u32()? as i32).map_err(|_| Error::Bounds)?;
        let y = i16::try_from(r.u32()? as i32).map_err(|_| Error::Bounds)?;
        let size = r.size()?;
        let pixels = size.pixels()?;
        let opacity_raw = r.u32()?;
        if opacity_raw > 255 {
            return Err(Error::Unsupported);
        }
        let opaque_raw = r.u32()?;
        if opaque_raw > 1 {
            return Err(Error::Unsupported);
        }
        let opaque = opaque_raw == 1;
        if let Some(def) = def_map.get(&layer.id)
            && (def.layer != layer || def.size != size || def.opaque != opaque)
        {
            return Err(Error::Sequence);
        }
        let alloc = pixels.checked_mul(4).ok_or(Error::Limit)?;
        scene_bytes = scene_bytes.checked_add(alloc).ok_or(Error::Limit)?;
        if scene_bytes > MAX_CAPTURE_RESOURCES {
            return Err(Error::Limit);
        }
        let clip_count = r.u32()? as usize;
        if clip_count == 0 {
            return Err(Error::Bounds);
        }
        if clip_count > MAX_LAYER_CLIPS {
            return Err(Error::Limit);
        }
        total_clips = total_clips.checked_add(clip_count).ok_or(Error::Limit)?;
        if total_clips > MAX_TOTAL_LAYER_CLIPS {
            return Err(Error::Limit);
        }
        let mut clip = Vec::with_capacity(clip_count);
        for _ in 0..clip_count {
            let rect = crate::read_rect(&mut r)?;
            rect.checked(root_size)?;
            clip.push(rect);
        }
        if scene_map.insert(layer.id, (layer, size, opaque)).is_some() {
            return Err(Error::Generation);
        }
        scene.push(LayerPlacement {
            layer,
            x,
            y,
            size,
            opacity: opacity_raw as u8,
            opaque,
            clip,
        });
    }

    // Every newly defined layer must appear in `scene` so sizes/generations stay consistent.
    for def in &defs {
        if !scene_map.contains_key(&def.layer.id) {
            return Err(Error::Sequence);
        }
    }

    let mut patches = Vec::with_capacity(patch_count);
    for _ in 0..patch_count {
        let layer = r.handle()?;
        check_layer_handle(layer)?;
        let Some(&(live_handle, layer_size, opaque)) = scene_map.get(&layer.id) else {
            return Err(Error::Missing);
        };
        if live_handle != layer {
            return Err(Error::Generation);
        }
        let rect = crate::read_rect(&mut r)?;
        let pixels = rect.checked(layer_size)?;
        let byte_len = pixels.checked_mul(4).ok_or(Error::Limit)?;
        let mut bgra = r.take(byte_len)?.to_vec();
        if opaque && !xb_protocol::is_opaque(bgra.as_chunks::<4>().0) {
            for p in bgra.as_chunks_mut::<4>().0 {
                p[3] = 255;
            }
        }
        patches.push(LayerPatch { layer, rect, bgra });
    }

    r.end()?;
    Ok(LayerFrame {
        drops,
        defs,
        patches,
        scene,
    })
}
