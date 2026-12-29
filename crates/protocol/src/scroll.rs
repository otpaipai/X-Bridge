//! A lossless root patch with references into its own previous contents.
//! The code color is local to this patch. Positions outside the translated
//! overlap are always literals. No pixel outside the patch can be referenced.
use super::{Error, MAX_SIDE, Rect, Result, Size};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scroll {
    rect: Rect,
    dx: i32,
    dy: i32,
    key: u32,
    data: Vec<u8>,
    inherited: usize,
}

impl Scroll {
    /// Validate the offset before arithmetic or indexing, including i32::MIN.
    /// The frame also checks the patch against the current screen dimensions.
    pub fn new(rect: Rect, dx: i32, dy: i32, key: u32, data: Vec<u8>) -> Result<Self> {
        let n = rect.checked(Size {
            w: MAX_SIDE,
            h: MAX_SIDE,
        })?;
        if data.len() != n * 4 {
            return Err(Error::Length);
        }
        if (dx == 0) == (dy == 0)
            || dx.unsigned_abs() >= rect.size.w
            || dy.unsigned_abs() >= rect.size.h
        {
            return Err(Error::Bounds);
        }
        let pixels = data.as_chunks::<4>().0;
        if key > 0x00ff_ffff || !super::is_opaque(pixels) {
            return Err(Error::Pixels);
        }
        let code = key | 0xff00_0000;
        let w = rect.size.w as usize;
        let h = rect.size.h as usize;
        let xs = (-dx).max(0) as usize..w - dx.max(0) as usize;
        let ys = (-dy).max(0) as usize..h - dy.max(0) as usize;
        let inherited = ys
            .map(|y| {
                pixels[y * w..][xs.clone()]
                    .iter()
                    .map(|p| u32::from(u32::from_le_bytes(*p) == code))
                    .sum::<u32>() as usize
            })
            .sum();
        if inherited == 0 {
            return Err(Error::Pixels);
        }
        Ok(Self {
            rect,
            dx,
            dy,
            key,
            data,
            inherited,
        })
    }

    pub fn rect(&self) -> Rect {
        self.rect
    }
    pub fn offset(&self) -> (i32, i32) {
        (self.dx, self.dy)
    }
    pub fn key(&self) -> u32 {
        self.key
    }
    pub fn data(&self) -> &[u8] {
        &self.data
    }
    pub fn into_data(self) -> Vec<u8> {
        self.data
    }
    pub fn inherited(&self) -> usize {
        self.inherited
    }
}
