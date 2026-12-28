//! CPU replay of a complete transaction. No UI or transport is required.
#![forbid(unsafe_code)]
use std::collections::BTreeMap;
use xb_protocol::*;
mod delta;
pub use delta::DeltaStats;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Info {
    id: Handle,
    size: Size,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Surface {
    info: Info,
    data: Vec<u8>,
}

/// A Copy group reads from a single pre-operation snapshot. After validation
/// its rectangles can be applied directly if no earlier destination touches
/// any later source. Each individual move handles self-overlap. Bound the
/// quadratic check even for a maximally fragmented peer-supplied group.
fn copy_in_order(rects: &[Blit]) -> bool {
    if rects.len() > 96 {
        return false;
    }
    for (i, item) in rects.iter().enumerate() {
        let d = item.to;
        for b in &rects[i + 1..] {
            if d.x < b.sx + b.to.size.w as i32
                && b.sx < d.x + d.size.w as i32
                && d.y < b.sy + b.to.size.h as i32
                && b.sy < d.y + d.size.h as i32
            {
                return false;
            }
        }
    }
    true
}

impl Surface {
    fn new(info: Info) -> Result<Self> {
        let n = info.size.pixels()? * 4;
        let mut data = Vec::new();
        data.try_reserve_exact(n).map_err(|_| Error::Limit)?;
        data.resize(n, 0);
        for p in data.as_chunks_mut::<4>().0 {
            p[3] = 255;
        }
        Ok(Self { info, data })
    }

    fn at(&self, x: i32, y: i32) -> usize {
        (y as usize * self.info.size.w as usize + x as usize) * 4
    }

    fn stride(&self) -> usize {
        self.info.size.w as usize * 4
    }

    fn put(&mut self, rect: Rect, src: &[u8]) {
        let first = self.at(rect.x, rect.y);
        let stride = self.stride();
        let width = rect.size.w as usize * 4;
        for (i, line) in src.chunks_exact(width).enumerate() {
            let offset = first + i * stride;
            self.data[offset..offset + width].copy_from_slice(line);
        }
    }

    fn fill(&mut self, rect: Rect, rgb: u32) {
        let pixel = (rgb | 0xff000000).to_le_bytes();
        for row in 0..rect.size.h {
            let first = self.at(rect.x, rect.y + row as i32);
            for p in self.data[first..first + rect.size.w as usize * 4]
                .as_chunks_mut::<4>()
                .0
            {
                p.copy_from_slice(&pixel);
            }
        }
    }

    fn logic(&mut self, rect: Rect, logic: Logic) {
        for row in 0..rect.size.h {
            let first = self.at(rect.x, rect.y + row as i32);
            let end = first + rect.size.w as usize * 4;
            for p in self.data[first..end].as_chunks_mut::<4>().0 {
                *p = logic.transform(u32::from_le_bytes(*p)).to_le_bytes();
            }
        }
    }

    fn mask(&mut self, rect: Rect, bitmap: &Bitmap, fg: u32, bg: Option<u32>) {
        let fg = (fg | 0xff000000).to_le_bytes();
        let bg = bg.map(|v| (v | 0xff000000).to_le_bytes());
        for y in 0..rect.size.h {
            let bits = bitmap.rows[y as usize % bitmap.rows.len()];
            let start = self.at(rect.x, rect.y + y as i32);
            let end = start + rect.size.w as usize * 4;
            let mut flag = 1u32;
            let last = 1u32 << (bitmap.width - 1);
            for pixel in self.data[start..end].as_chunks_mut::<4>().0 {
                if bits & flag != 0 {
                    *pixel = fg;
                } else if let Some(color) = bg {
                    *pixel = color;
                }
                flag = if flag == last { 1 } else { flag << 1 };
            }
        }
    }

    fn line(&mut self, segment: Segment, logic: Logic) {
        for (x, y) in segment.points(self.info.size).expect("validated endpoints") {
            let offset = self.at(x, y);
            let p: &mut [u8; 4] = (&mut self.data[offset..offset + 4]).try_into().unwrap();
            *p = logic.transform(u32::from_le_bytes(*p)).to_le_bytes();
        }
    }

    // Horizontal overlap is handled by memmove. Vertical overlap determines
    // row order. No temporary image is needed for a single translation.
    fn scroll(&mut self, b: Blit) {
        let src = self.at(b.sx, b.sy);
        let dst = self.at(b.to.x, b.to.y);
        let w = b.to.size.w as usize * 4;
        let h = b.to.size.h as usize;
        let stride = self.stride();
        for i in 0..h {
            let y = if b.to.y > b.sy { h - 1 - i } else { i };
            let offset = y * stride;
            self.data
                .copy_within(src + offset..src + offset + w, dst + offset);
        }
    }

    // Preserve one source row before touching its destination. For
    // vertical motion the traversal order also protects all later rows.
    // The exposed edge has no predecessor, even for a literal key color.
    fn scroll_patch(&mut self, patch: &Scroll, scratch: &mut Vec<u8>) {
        let rect = patch.rect();
        let (dx, dy) = patch.offset();
        let code = (patch.key() | 0xff00_0000).to_le_bytes();
        let width = rect.size.w as usize;
        let height = rect.size.h as usize;
        let left = (-dx).max(0) as usize;
        let right = width - dx.max(0) as usize;
        for row in 0..height {
            let y = if dy < 0 { height - 1 - row } else { row };
            let target = self.at(rect.x, rect.y + y as i32);
            let input = &patch.data()[y * width * 4..][..width * 4];
            let from = y as i32 + dy;
            if !(0..height as i32).contains(&from) {
                self.data[target..][..width * 4].copy_from_slice(input);
                continue;
            }
            let source = self.at(rect.x + left as i32 + dx, rect.y + from);
            scratch.clear();
            scratch.extend_from_slice(&self.data[source..][..(right - left) * 4]);
            let dest = &mut self.data[target..][..width * 4];
            dest[..left * 4].copy_from_slice(&input[..left * 4]);
            dest[right * 4..].copy_from_slice(&input[right * 4..]);
            let middle = left * 4..right * 4;
            for ((out, color), prior) in dest[middle.clone()]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(input[middle].as_chunks::<4>().0)
                .zip(scratch.as_chunks::<4>().0)
            {
                *out = if *color == code { *prior } else { *color };
            }
        }
    }

    fn snapshot(&self, b: Blit, scratch: &mut Vec<u8>) {
        let width = b.to.size.w as usize * 4;
        for i in 0..b.to.size.h {
            let first = self.at(b.sx, b.sy + i as i32);
            scratch.extend_from_slice(&self.data[first..first + width]);
        }
    }
}

#[derive(Debug, Clone)]
pub struct Desktop {
    stamp: Stamp,
    max_generation: u32,
    surfaces: BTreeMap<u32, Surface>,
    masks: MaskHistory,
    needs_reset: bool,
    /// Sender-only displacement hint from recent root moves; excluded from state equality.
    last_shift: Option<(i32, i32)>,
}

impl PartialEq for Desktop {
    fn eq(&self, other: &Self) -> bool {
        self.stamp == other.stamp
            && self.max_generation == other.max_generation
            && self.surfaces == other.surfaces
            && self.masks == other.masks
            && self.needs_reset == other.needs_reset
    }
}

impl Eq for Desktop {}

struct Prepared<'a> {
    catalog: BTreeMap<u32, Info>,
    generation: u32,
    new: Vec<Surface>,
    scratch: Vec<u8>,
    masks: Vec<&'a Bitmap>,
}

impl Prepared<'_> {
    fn lookup(&self, id: Handle) -> Result<Size> {
        let info = self.catalog.get(&id.id).ok_or(Error::Missing)?;
        if info.id != id {
            return Err(Error::Generation);
        }
        Ok(info.size)
    }
}

impl Desktop {
    pub fn new(epoch: u64) -> Result<Self> {
        if epoch == 0 {
            return Err(Error::Sequence);
        }
        Ok(Self {
            stamp: Stamp { epoch, frame: 0 },
            max_generation: 1,
            surfaces: BTreeMap::new(),
            masks: MaskHistory::default(),
            needs_reset: true,
            last_shift: None,
        })
    }
    pub fn stamp(&self) -> Stamp {
        self.stamp
    }
    pub fn needs_reset(&self) -> bool {
        self.needs_reset
    }
    pub fn mask_history(&self) -> &MaskHistory {
        &self.masks
    }
    pub fn image(&self) -> Option<(Size, &[u8])> {
        self.surfaces
            .get(&0)
            .map(|s| (s.info.size, s.data.as_slice()))
    }
    /// A diagnostic trace may restore only data previously delivered by this
    /// protocol. Never read an X server's uninitialized or unrelated pixmaps.
    pub fn resource_prefix(&self, budget: usize) -> Option<Vec<Op>> {
        let mut objects: Vec<_> = self
            .surfaces
            .values()
            .filter(|s| s.info.id != ROOT)
            .collect();
        if objects.iter().map(|s| s.data.len()).sum::<usize>() > budget {
            return None;
        }
        objects.sort_unstable_by_key(|s| s.info.id.generation);
        let mut ops = Vec::with_capacity(objects.len() * 2);
        for s in objects {
            let dst = s.info.id;
            let size = s.info.size;
            ops.push(Op::Create { dst, size });
            ops.push(Op::Patch {
                dst,
                rect: size.full(),
                bgra: s.data.clone(),
            });
        }
        Some(ops)
    }

    pub fn invalidate(&mut self) {
        self.needs_reset = true;
        self.last_shift = None;
    }

    // Dry run against metadata only. Check the entire dependency chain, then
    // reserve all image/snapshot allocations before changing the first pixel.
    fn validate<'a>(&self, f: &'a Frame) -> Result<Prepared<'a>> {
        if f.stamp.epoch != self.stamp.epoch || f.stamp.frame <= self.stamp.frame {
            return Err(Error::Sequence);
        }
        if f.ops.len() > MAX_OPS || f.size.pixels()? > MAX_PIXELS {
            return Err(Error::Limit);
        }
        let mut tx = Prepared {
            catalog: BTreeMap::new(),
            generation: 1,
            new: vec![],
            scratch: vec![],
            masks: vec![],
        };
        if f.base == 0 {
            if !matches!(f.ops.as_slice(), [Op::Patch {dst: ROOT, rect, ..}] if *rect == f.size.full())
            {
                return Err(Error::Reset);
            }
            tx.catalog.insert(
                0,
                Info {
                    id: ROOT,
                    size: f.size,
                },
            );
        } else {
            if self.needs_reset {
                return Err(Error::Reset);
            }
            if self.stamp.frame != f.base
                || f.base.checked_add(1) != Some(f.stamp.frame)
                || self.image().map(|(s, _)| s) != Some(f.size)
            {
                return Err(Error::Sequence);
            }
            tx.generation = self.max_generation;
            tx.catalog = self.surfaces.iter().map(|(&k, v)| (k, v.info)).collect();
        }
        let mut used = tx
            .catalog
            .values()
            .filter(|i| i.id != ROOT)
            .try_fold(0, |n, info| info.size.pixels().map(|p| n + p * 4))?;
        let mut created = vec![];
        let mut allocated = 0;
        let mut work = 0;
        let mut scratch = 0;
        let mut ops = f.ops.len();
        let mut rows = 0;
        for op in &f.ops {
            match op {
                Op::DefineMask(bitmap) => {
                    bitmap.check()?;
                    rows += bitmap.rows.len();
                    if rows > MAX_MASK_ROWS || tx.masks.len() >= MAX_MASKS {
                        return Err(Error::Limit);
                    }
                    tx.masks.push(bitmap);
                }
                Op::Mask {
                    dst,
                    rect,
                    index,
                    fg,
                    bg,
                } => {
                    let bitmap = self
                        .masks
                        .resolve(&tx.masks, *index)
                        .ok_or(Error::Missing)?;
                    if rect.size.w < bitmap.width || (rect.size.h as usize) < bitmap.rows.len() {
                        return Err(Error::Bounds);
                    }
                    if *fg > 0xffffff || bg.is_some_and(|v| v > 0xffffff) {
                        return Err(Error::Pixels);
                    }
                    work += rect.checked(tx.lookup(*dst)?)?;
                }
                Op::Create { dst, size } => {
                    if dst.id == 0
                        || dst.generation <= tx.generation
                        || tx.catalog.contains_key(&dst.id)
                    {
                        return Err(Error::Generation);
                    }
                    let n = size.pixels()? * 4;
                    allocated += n;
                    used += n;
                    if tx.catalog.len() >= MAX_SURFACES
                        || used > MAX_RESOURCES
                        || allocated > MAX_RESOURCES
                    {
                        return Err(Error::Limit);
                    }
                    let info = Info {
                        id: *dst,
                        size: *size,
                    };
                    tx.generation = dst.generation;
                    tx.catalog.insert(dst.id, info);
                    created.push(info);
                }
                Op::Drop(h) => {
                    if h.id == 0 {
                        return Err(Error::Generation);
                    }
                    used -= tx.lookup(*h)?.pixels()? * 4;
                    tx.catalog.remove(&h.id);
                }
                Op::Fill { dst, rect, rgb } => {
                    if *rgb > 0xffffff {
                        return Err(Error::Pixels);
                    }
                    work += rect.checked(tx.lookup(*dst)?)?;
                }
                Op::Logic { dst, rect, logic } => {
                    logic.checked()?;
                    work += rect.checked(tx.lookup(*dst)?)?;
                }
                Op::Line {
                    dst,
                    segment,
                    logic,
                } => {
                    logic.checked()?;
                    if segment.count == 0 {
                        return Err(Error::Bounds);
                    }
                    work += segment.points(tx.lookup(*dst)?)?.len();
                }
                Op::Copy { src, dst, rects } => {
                    let source = tx.lookup(*src)?;
                    let dest = tx.lookup(*dst)?;
                    if rects.is_empty() || rects.len() > MAX_OPS {
                        return Err(Error::Length);
                    }
                    ops += rects.len() - 1;
                    if ops > MAX_OPS {
                        return Err(Error::Limit);
                    }
                    let mut area = 0;
                    for b in rects {
                        Rect {
                            x: b.sx,
                            y: b.sy,
                            size: b.to.size,
                        }
                        .checked(source)?;
                        let n = b.to.checked(dest)?;
                        area += n;
                        work += n;
                        if work > MAX_WORK {
                            return Err(Error::Limit);
                        }
                    }
                    if src == dst && rects.len() > 1 {
                        if area > MAX_PIXELS {
                            return Err(Error::Limit);
                        }
                        if !copy_in_order(rects) {
                            scratch = scratch.max(area * 4);
                        }
                    }
                }
                Op::Scroll(patch) => {
                    work += patch.rect().checked(tx.lookup(ROOT)?)?;
                    scratch = scratch.max(patch.rect().size.w as usize * 4);
                }
                Op::Patch { dst, rect, bgra } => {
                    let n = rect.checked(tx.lookup(*dst)?)?;
                    work += n;
                    if bgra.len() != n * 4 {
                        return Err(Error::Length);
                    }
                    if !is_opaque(bgra.as_chunks::<4>().0) {
                        return Err(Error::Pixels);
                    }
                }
            }
            if work > MAX_WORK {
                return Err(Error::Limit);
            }
        }
        tx.scratch
            .try_reserve_exact(scratch)
            .map_err(|_| Error::Limit)?;
        for info in created {
            tx.new.push(Surface::new(info)?);
        }
        Ok(tx)
    }

    pub fn apply(&mut self, f: &Frame) -> Result<Stamp> {
        self.apply_observing(f, |_, _, _, _| {})
    }

    // The hook sees the validated source exactly at this write in the
    // transaction. This includes all earlier scrolls and overlapping patches.
    fn apply_observing(
        &mut self,
        f: &Frame,
        mut before_patch: impl FnMut(usize, &Surface, Rect, &[u8]),
    ) -> Result<Stamp> {
        let mut tx = match self.validate(f) {
            Ok(tx) => tx,
            Err(e) => {
                // A late message from a revoked connection must not disturb
                // a healthy new owner. Fail closed on current-chain errors.
                if f.stamp.epoch == self.stamp.epoch && f.stamp.frame > self.stamp.frame {
                    self.invalidate();
                }
                return Err(e);
            }
        };
        if f.base == 0 {
            let mut root = Surface::new(tx.catalog[&0])?;
            if let Op::Patch { bgra, .. } = &f.ops[0] {
                root.data.copy_from_slice(bgra);
            }
            self.surfaces.clear();
            self.surfaces.insert(0, root);
            self.masks = MaskHistory::default();
            self.last_shift = None;
        } else {
            let mut created = tx.new.into_iter();
            for (position, op) in f.ops.iter().enumerate() {
                match op {
                    Op::DefineMask(_) => {}
                    Op::Mask {
                        dst,
                        rect,
                        index,
                        fg,
                        bg,
                    } => {
                        let bitmap = self.masks.resolve(&tx.masks, *index).unwrap();
                        self.surfaces
                            .get_mut(&dst.id)
                            .unwrap()
                            .mask(*rect, bitmap, *fg, *bg);
                    }
                    Op::Create { dst, .. } => {
                        self.surfaces.insert(dst.id, created.next().unwrap());
                    }
                    Op::Drop(h) => {
                        self.surfaces.remove(&h.id);
                    }
                    Op::Fill { dst, rect, rgb } => {
                        self.surfaces.get_mut(&dst.id).unwrap().fill(*rect, *rgb)
                    }
                    Op::Logic { dst, rect, logic } => {
                        self.surfaces.get_mut(&dst.id).unwrap().logic(*rect, *logic)
                    }
                    Op::Line {
                        dst,
                        segment,
                        logic,
                    } => self
                        .surfaces
                        .get_mut(&dst.id)
                        .unwrap()
                        .line(*segment, *logic),
                    Op::Scroll(patch) => self
                        .surfaces
                        .get_mut(&ROOT.id)
                        .unwrap()
                        .scroll_patch(patch, &mut tx.scratch),
                    Op::Patch { dst, rect, bgra } => {
                        let surface = self.surfaces.get_mut(&dst.id).unwrap();
                        if *dst == ROOT {
                            before_patch(position, surface, *rect, bgra);
                        }
                        surface.put(*rect, bgra)
                    }
                    Op::Copy { src, dst, rects } => {
                        if src != dst {
                            let mut target = self.surfaces.remove(&dst.id).unwrap();
                            let source = &self.surfaces[&src.id];
                            for b in rects {
                                let w = b.to.size.w as usize * 4;
                                for i in 0..b.to.size.h {
                                    let s = source.at(b.sx, b.sy + i as i32);
                                    let d = target.at(b.to.x, b.to.y + i as i32);
                                    target.data[d..d + w].copy_from_slice(&source.data[s..s + w]);
                                }
                            }
                            self.surfaces.insert(dst.id, target);
                        } else {
                            let image = self.surfaces.get_mut(&dst.id).unwrap();
                            if copy_in_order(rects) {
                                for &b in rects {
                                    image.scroll(b);
                                }
                            } else {
                                tx.scratch.clear();
                                for &b in rects {
                                    image.snapshot(b, &mut tx.scratch);
                                }
                                let mut bytes = tx.scratch.as_slice();
                                for b in rects {
                                    let len = b.to.size.w as usize * b.to.size.h as usize * 4;
                                    image.put(b.to, &bytes[..len]);
                                    bytes = &bytes[len..];
                                }
                            }
                        }
                    }
                }
            }
        }
        // An old slot can still be read by the last command in this frame.
        // Validation already checked every definition and its row budget.
        for bitmap in tx.masks {
            self.masks.remember(bitmap).expect("validated bitmap");
        }
        self.max_generation = tx.generation;
        self.needs_reset = false;
        self.stamp = f.stamp;
        Ok(self.stamp)
    }
}
