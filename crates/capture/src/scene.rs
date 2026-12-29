//! Host-only window metadata. Never serialize this structure onto XBR1.
//! Windows appear in depth-first, top-to-bottom order. A node's identity
//! comes from its X server allocation, never the title or the XID alone.
use std::collections::BTreeSet;
use xb_protocol::{Error, Reader, Rect, Result, Size};

pub const MAGIC: u32 = 0x31474258;
pub const MAX_NODES: usize = 1024;
pub const MAX_TREE: usize = 192 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Identity {
    pub xid: u32,
    pub generation: u32,
}
#[derive(Debug)]
pub struct Node {
    pub id: Identity,
    pub parent: Option<usize>,
    pub geometry: Rect,
    pub border: u16,
    pub popup: bool,
    pub shaped: bool,
    // Root clip excludes children, other border clips include their children.
    pub visible: Vec<Rect>,
}

#[derive(Debug)]
pub struct Scene {
    pub nodes: Vec<Node>,
}

impl Scene {
    pub(crate) fn parse(bytes: &[u8], count: usize, size: Size) -> Result<Self> {
        let mut r = Reader::new(bytes);
        let mut nodes = Vec::with_capacity(count);
        let mut xids = BTreeSet::new();
        let mut generations = BTreeSet::new();
        for index in 0..count {
            let id = Identity {
                xid: r.u32()?,
                generation: r.u32()?,
            };
            if id.generation == 0 || !xids.insert(id.xid) || !generations.insert(id.generation) {
                return Err(Error::Generation);
            }
            let parent = r.u32()? as usize;
            if (parent == 0) != (index == 0) || parent > index {
                return Err(Error::Sequence);
            }
            let flags = r.u32()?;
            if flags & !3 != 0 {
                return Err(Error::Unsupported);
            }
            let geometry = crate::read_rect(&mut r)?;
            let border = u16::try_from(r.u32()?).map_err(|_| Error::Bounds)?;
            if index == 0 && geometry != size.full()
                || i16::try_from(geometry.x).is_err()
                || i16::try_from(geometry.y).is_err()
                || !(1..=65535).contains(&geometry.size.w)
                || !(1..=65535).contains(&geometry.size.h)
            {
                return Err(Error::Bounds);
            }
            let clips = r.u32()? as usize;
            if clips > xb_protocol::MAX_OPS {
                return Err(Error::Limit);
            }
            let mut visible = Vec::with_capacity(clips);
            for _ in 0..clips {
                let rect = crate::read_rect(&mut r)?;
                rect.checked(size)?;
                visible.push(rect);
            }
            nodes.push(Node {
                id,
                parent: parent.checked_sub(1),
                geometry,
                border,
                popup: flags & 1 != 0,
                shaped: flags & 2 != 0,
                visible,
            });
        }
        r.end()?;
        Ok(Self { nodes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SIZE: Size = Size { w: 320, h: 240 };
    #[test]
    fn local_metadata_bounds_and_allocations() {
        let root = [1u32, 1, 0, 0, 0, 0, 320, 240, 0, 1, 0, 0, 320, 240];
        let mut words = root.to_vec();
        words.extend([
            21,
            4,
            1,
            3,
            (-47i32) as u32,
            92,
            200,
            100,
            2,
            1,
            0,
            90,
            155,
            104,
        ]);
        let raw = |words: &[u32]| {
            words
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect::<Vec<_>>()
        };
        let scene = Scene::parse(&raw(&words), 2, SIZE).unwrap();
        let child = &scene.nodes[1];
        assert_eq!(child.parent, Some(0));
        assert_eq!(child.geometry.x, -47);
        assert!(child.shaped && child.popup);
        for (k, value) in [
            (1, 0),
            (2, 1),
            (6, 319),
            (9, 4097),
            (14, 1),
            (15, 1),
            (16, 2),
            (17, 4),
            (26, 321),
        ] {
            let mut bad = words.clone();
            bad[k] = value;
            assert!(Scene::parse(&raw(&bad), 2, SIZE).is_err(), "{k}");
        }
        let bytes = raw(&words);
        for n in 0..bytes.len() {
            assert!(Scene::parse(&bytes[..n], 2, SIZE).is_err());
        }
    }
}
