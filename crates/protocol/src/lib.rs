//! The same bounded byte stream is used for files, SSH stdio and TLS.
#![forbid(unsafe_code)]

mod codec;
mod scroll;
pub use scroll::Scroll;
pub use xb_image_codec::is_opaque;
pub mod control;
pub mod exchange;
pub mod live;
mod masks;
pub use masks::MaskHistory;
pub mod window;
pub use codec::{
    APPLIED, FRAME, FRAME_SLICE, HEADER, INVALIDATE, MAGIC, MAX_BODY, MICRO_HEADER, MICRO_MAGIC,
    OP_ALPHA_GLYPH_DEF, OP_COPY_LAYER, OP_CREATE_LAYER, OP_DROP_LAYER, OP_GLYPH_RUN,
    OP_INTERACTIVE_MOVE, OP_PREVIEW_PATCH, OP_SET_SCENE, OP_UPDATE_LAYER, PREVIEW_FRAME, Packet,
    Reader, applied, check_frame_body_limit, decode_frame, encode_frame, estimate_frame_body_bytes,
    estimate_op_body_bytes, parse_applied,
};

pub const MAX_SIDE: u32 = 8192;
pub const MAX_PIXELS: usize = 7680 * 2160;
pub const MAX_OPS: usize = 4096;
pub const MAX_CAPTURE_SURFACES: usize = 129;
pub const MAX_SURFACES: usize = 193;
pub const MAX_CAPTURE_RESOURCES: usize = 256 * 1024 * 1024;
pub const MAX_CACHE_RESOURCES: usize = 16 * 1024 * 1024;
pub const MAX_RESOURCES: usize = MAX_CAPTURE_RESOURCES + MAX_CACHE_RESOURCES;
pub const MAX_WORK: usize = MAX_PIXELS * 16;
pub const MAX_MASKS: usize = 1024;
pub const MAX_MASK_ROWS: usize = 16 * 1024;
pub const MAX_ALPHA_GLYPHS: usize = 4096;
pub const MAX_ALPHA_GLYPH_SIDE: u8 = 64;
pub const MAX_GLYPH_RUN: usize = 4096;
pub const MAX_LAYERS: usize = 32;
pub const MAX_SCENE_CLIPS: usize = 64;
/// Wire handle ID base keeping Composite layers strictly disjoint from
/// `ROOT` (0), capture surfaces (`1..129`), and cache slots (`129..193`).
pub const LAYER_ID_BASE: u32 = MAX_SURFACES as u32;
pub const TRANSPARENT: u32 = u32::MAX;
pub const ROOT: Handle = Handle {
    id: 0,
    generation: 1,
};
pub const VERSION: u16 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("unknown version, tag or unsupported flags")]
    Unsupported,
    #[error("truncated or inconsistent length")]
    Length,
    #[error("resource or work budget exceeded")]
    Limit,
    #[error("invalid geometry or out-of-bounds operation")]
    Bounds,
    #[error("missing resource")]
    Missing,
    #[error("stale or reused object generation")]
    Generation,
    #[error("wrong epoch or frame dependency")]
    Sequence,
    #[error("expected a complete reset")]
    Reset,
    #[error("invalid pixel data")]
    Pixels,
    #[error("unexpected acknowledgement")]
    Ack,
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handle {
    pub id: u32,
    pub generation: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub w: u32,
    pub h: u32,
}

impl Size {
    pub fn pixels(self) -> Result<usize> {
        if self.w == 0 || self.h == 0 || self.w > MAX_SIDE || self.h > MAX_SIDE {
            return Err(Error::Bounds);
        }
        Ok(self.w as usize * self.h as usize)
    }
    pub fn full(self) -> Rect {
        Rect {
            x: 0,
            y: 0,
            size: self,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub size: Size,
}

impl Rect {
    pub fn checked(self, canvas: Size) -> Result<usize> {
        let pixels = self.size.pixels()?;
        if self.x < 0
            || self.y < 0
            || self.x as u32 + self.size.w > canvas.w
            || self.y as u32 + self.size.h > canvas.h
        {
            return Err(Error::Bounds);
        }
        Ok(pixels)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Blit {
    pub sx: i32,
    pub sy: i32,
    pub to: Rect,
}

/// X11's reduced raster operation after combining the foreground, function
/// and plane mask. The high byte never participates in X11 depth-24 logic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Logic {
    pub and: u32,
    pub xor: u32,
}

impl Logic {
    pub fn checked(self) -> Result<Self> {
        if (self.and | self.xor) > 0xff_ffff {
            return Err(Error::Pixels);
        }
        Ok(self)
    }

    pub fn transform(self, pixel: u32) -> u32 {
        ((pixel & self.and) ^ self.xor) | 0xff00_0000
    }
}

/// A clipped run of an X11 zero-width solid segment. Retain the original
/// slope and the error accumulator at the first visible point. Restarting
/// with only two clipped endpoints can change the tie-breaking of a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub x: i32,
    pub y: i32,
    pub dx: i32,
    pub dy: i32,
    pub error: i32,
    pub count: u32,
}

impl Segment {
    /// No x/y position is materialized before bounding the whole run.
    /// With 16-bit X11 endpoint deltas, error stays in [-2*major,-1].
    pub fn points(self, size: Size) -> Result<impl ExactSizeIterator<Item = (i32, i32)>> {
        size.pixels()?;
        let Self {
            mut x,
            mut y,
            dx,
            dy,
            mut error,
            count,
        } = self;
        if dx.unsigned_abs() > 65535
            || dy.unsigned_abs() > 65535
            || x < 0
            || y < 0
            || x as u32 >= size.w
            || y as u32 >= size.h
            || count > MAX_SIDE
        {
            return Err(Error::Bounds);
        }
        let (ax, ay) = (dx.abs(), dy.abs());
        let (major, minor) = (ax.max(ay), ax.min(ay));
        if count > major as u32 + 1
            || (major == 0 && !(-1..=0).contains(&error))
            || (major != 0 && !(-2 * major..0).contains(&error))
        {
            return Err(Error::Bounds);
        }
        // Both axes are monotone. How many minor-axis steps are needed
        // before the final point? All multiplications fit even at MAX_SIDE.
        let steps = (count as i32 - 1).max(0);
        let advance = if major == 0 {
            0
        } else {
            (error + 2 * major + 2 * minor * steps) / (2 * major)
        };
        let last_x = x + dx.signum() * if ax >= ay { steps } else { advance };
        let last_y = y + dy.signum() * if ay > ax { steps } else { advance };
        if last_x < 0 || last_y < 0 || last_x as u32 >= size.w || last_y as u32 >= size.h {
            return Err(Error::Bounds);
        }
        Ok((0..count as usize).map(move |_| {
            let point = (x, y);
            error += minor * 2;
            let step = error >= 0;
            if step {
                error -= major * 2;
            }
            if ax >= ay || step {
                x += dx.signum();
            }
            if ay > ax || step {
                y += dy.signum();
            }
            point
        }))
    }
}

/// The first bit in each row is the leftmost pixel. Padding must be zero.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Bitmap {
    pub width: u32,
    pub rows: Vec<u32>,
}

impl Bitmap {
    pub fn check(&self) -> Result<()> {
        if !(1..=32).contains(&self.width) || !(1..=64).contains(&self.rows.len()) {
            return Err(Error::Bounds);
        }
        if self.width < 32 && self.rows.iter().any(|row| row >> self.width != 0) {
            return Err(Error::Pixels);
        }
        Ok(())
    }
}

/// A8 coverage or subpixel LCD component-alpha glyph mask.
///
/// Row-major layout:
/// - `subpixel == false`: A8 coverage (`0` = transparent, `255` = full foreground),
///   `alpha.len() == usize::from(width) * usize::from(height)`.
/// - `subpixel == true`: BGRA component coverage `(cb, cg, cr, ca)` per pixel,
///   `alpha.len() == usize::from(width) * usize::from(height) * 4`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlphaGlyph {
    pub index: u16,
    pub width: u8,
    pub height: u8,
    pub subpixel: bool,
    pub alpha: Vec<u8>,
}

impl AlphaGlyph {
    pub fn check(&self) -> Result<()> {
        if usize::from(self.index) >= MAX_ALPHA_GLYPHS {
            return Err(Error::Bounds);
        }
        if !(1..=MAX_ALPHA_GLYPH_SIDE).contains(&self.width)
            || !(1..=MAX_ALPHA_GLYPH_SIDE).contains(&self.height)
        {
            return Err(Error::Bounds);
        }
        let pixels = usize::from(self.width) * usize::from(self.height);
        let expected = if self.subpixel { pixels * 4 } else { pixels };
        if self.alpha.len() != expected {
            return Err(Error::Length);
        }
        Ok(())
    }
}

/// One positioned A8 glyph within an [`Op::GlyphRun`]. Coordinates are in the
/// destination surface space and may be negative for partially clipped glyphs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlyphPlacement {
    pub index: u16,
    pub x: i16,
    pub y: i16,
}

/// Bottom-to-top placement of a live compositing layer over `ROOT`.
/// `x` and `y` are offsets in `ROOT` coordinates (may be negative for partially
/// off-screen layers). `clip` rectangles are in `ROOT` coordinates; an empty
/// `clip` leaves the layer unclipped (restricted only to `ROOT` bounds).
/// Overlapping clip rects are unioned without double-blending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerPlacement {
    pub layer: Handle,
    pub x: i16,
    pub y: i16,
    pub clip: Vec<Rect>,
    pub opacity: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    Create {
        dst: Handle,
        size: Size,
    },
    Drop(Handle),
    Fill {
        dst: Handle,
        rect: Rect,
        rgb: u32,
    },
    Logic {
        dst: Handle,
        rect: Rect,
        logic: Logic,
    },
    Line {
        dst: Handle,
        segment: Segment,
        logic: Logic,
    },
    DefineMask(Bitmap),
    /// Repeat from the upper-left corner. Indices below MAX_MASKS refer to
    /// earlier definitions in this frame. The next MAX_MASKS indices read
    /// the immutable history at the frame's base.
    Mask {
        dst: Handle,
        rect: Rect,
        index: u32,
        fg: u32,
        bg: Option<u32>,
    },
    /// All source rectangles within one operation refer to its initial state.
    Copy {
        src: Handle,
        dst: Handle,
        rects: Vec<Blit>,
    },
    /// References and literal colors are committed in one transaction.
    Scroll(Scroll),
    Patch {
        dst: Handle,
        rect: Rect,
        bgra: Vec<u8>,
    },
    /// Define or replace an A8 coverage glyph in the 4096-entry glyph table.
    DefineAlphaGlyph(AlphaGlyph),
    /// Composite solid `fg` (`0x00RRGGBB`) modulated by cached A8 glyph masks
    /// onto `dst` with exact XRender/Pixman premultiplied `PictOpOver`.
    GlyphRun {
        dst: Handle,
        clip: Rect,
        fg: u32,
        glyphs: Vec<GlyphPlacement>,
    },
    /// Create a non-ROOT compositing layer surface with nonzero generation.
    CreateLayer {
        layer: Handle,
        size: Size,
        opaque: bool,
    },
    /// Upload premultiplied BGRA pixels to a live layer rectangle. Encoded
    /// with XEDA v3 in live mode whenever strictly smaller, preserving alpha.
    UpdateLayer {
        layer: Handle,
        rect: Rect,
        data: Vec<u8>,
    },
    /// Move a rectangle within a live layer. A single operation reads its
    /// own pre-image, including for overlapping source and destination.
    CopyLayer {
        layer: Handle,
        blit: Blit,
    },
    /// Destroy a live compositing layer surface.
    DropLayer(Handle),
    /// Replace the bottom-to-top compositing scene stack over `ROOT` without
    /// modifying the `ROOT` surface pixels.
    SetScene(Vec<LayerPlacement>),
    /// Presentation-only hint. Never changes authoritative geometry.
    InteractiveMove(Handle),
    /// Half-resolution (2x2 box-filtered) progressive preview patch for a
    /// dirty region of `ROOT` or a live compositing layer. `sample_size` must
    /// equal `(rect.size.w.div_ceil(2), rect.size.h.div_ceil(2))`, and `data`
    /// holds `sample_size.pixels() * 4` BGRA bytes (XEDA v3 encoded in live
    /// mode whenever strictly smaller).
    PreviewPatch {
        dst: Handle,
        rect: Rect,
        sample_size: Size,
        data: Vec<u8>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub epoch: u64,
    pub frame: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub stamp: Stamp,
    /// Zero denotes an independent full reset.
    pub base: u64,
    pub size: Size,
    pub ops: Vec<Op>,
}

impl Frame {
    pub fn valid_move_hint(&self, handle: Handle) -> bool {
        self.base != 0
            && matches!(self.ops.split_last(),Some((Op::InteractiveMove(h),ops))
            if *h == handle && move_prefix(ops,handle))
    }

    /// A newly uncovered strip can accompany SetScene. Keep the optional
    /// presentation hint confined to small, unambiguous incremental updates.
    pub fn append_move_hint(&mut self, handle: Handle) -> bool {
        if self.base == 0 || self.ops.len() >= MAX_OPS || !move_prefix(&self.ops, handle) {
            return false;
        }
        self.ops.push(Op::InteractiveMove(handle));
        true
    }
}

fn move_prefix(ops: &[Op], handle: Handle) -> bool {
    let Some((Op::SetScene(scene), updates)) = ops.split_last() else {
        return false;
    };
    let mut budget = 256usize * 1024;
    for update in updates {
        let Op::UpdateLayer { data, .. } = update else {
            return false;
        };
        let Some(left) = budget.checked_sub(data.len()) else {
            return false;
        };
        budget = left;
    }
    handle.id != 0
        && handle.generation != 0
        && scene.iter().filter(|p| p.layer == handle).count() == 1
}

/// First implementation uses exactly one in-flight frame. Only a matching
/// Applied may advance the sender's confirmed base.
#[derive(Debug)]
pub struct Sender {
    epoch: u64,
    confirmed: u64,
    sent: u64,
    waiting: bool,
}

impl Sender {
    pub fn new(epoch: u64) -> Result<Self> {
        if epoch == 0 {
            return Err(Error::Sequence);
        }
        Ok(Self {
            epoch,
            confirmed: 0,
            sent: 0,
            waiting: false,
        })
    }

    pub fn base(&self) -> u64 {
        self.confirmed
    }

    pub fn submit(&mut self, frame: &Frame) -> Result<()> {
        if self.waiting
            || frame.stamp.epoch != self.epoch
            || frame.stamp.frame <= self.sent
            || (frame.base != 0
                && (frame.base != self.confirmed
                    || frame.base.checked_add(1) != Some(frame.stamp.frame)))
        {
            return Err(Error::Sequence);
        }
        self.sent = frame.stamp.frame;
        self.waiting = true;
        Ok(())
    }

    pub fn acknowledge(&mut self, stamp: Stamp, success: bool) -> Result<()> {
        if !self.waiting || stamp.epoch != self.epoch || stamp.frame != self.sent {
            return Err(Error::Ack);
        }
        self.waiting = false;
        self.confirmed = if success { self.sent } else { 0 };
        Ok(())
    }
}
