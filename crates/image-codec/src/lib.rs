//! Independently implemented, opaque XEDA v2 subset for root patches.
//! Only 64x64 tiles and raw indices. Compression, if any, is applied once
//! to the entire X-Bridge frame. This is not an Xpra transport.
#![forbid(unsafe_code)]

mod decode;
mod encode;
pub use decode::decode;
pub use encode::encode;

const TILE: usize = 64;
const MAGIC: &[u8] = b"XEDA\x02\x02";
const SOLID: u8 = 0;
const MONO: u8 = 1;
const BYTE: u8 = 2;
const RAW: u8 = 4;
const TWO: u8 = 5;
const FOUR: u8 = 6;
type Color = [u8; 4];

/// Require opaque BGRA throughout a patch. An AND reduction lets the
/// compiler check several pixels at a time without skipping any channel.
#[inline]
pub fn is_opaque(pixels: &[[u8; 4]]) -> bool {
    pixels
        .iter()
        .fold(u32::MAX, |mask, pixel| mask & u32::from_le_bytes(*pixel))
        >> 24
        == 255
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("unsupported tile, compression or pixel format")]
    Format,
    #[error("invalid tile geometry")]
    Geometry,
    #[error("truncated or unexpected image data")]
    Length,
    #[error("bad color table or index")]
    Palette,
}
type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Copy)]
struct Geometry {
    width: usize,
    height: usize,
}

impl Geometry {
    fn new(width: u32, height: u32) -> Result<Self> {
        if !(1..=8192).contains(&width)
            || !(1..=8192).contains(&height)
            || width * height > 4096 * 2160
        {
            return Err(Error::Geometry);
        }
        Ok(Self {
            width: width as usize,
            height: height as usize,
        })
    }
    fn count(self) -> usize {
        self.width * self.height
    }
    fn header(self) -> [u8; 14] {
        let mut b = [0; 14];
        b[..6].copy_from_slice(MAGIC);
        for (pair, v) in b[6..].as_chunks_mut::<2>().0.iter_mut().zip([
            self.width,
            self.height,
            self.width.div_ceil(TILE),
            self.height.div_ceil(TILE),
        ]) {
            *pair = (v as u16).to_le_bytes();
        }
        b
    }
    fn tiles(self) -> impl Iterator<Item = Tile> {
        (0..self.height).step_by(TILE).flat_map(move |y| {
            (0..self.width).step_by(TILE).map(move |x| Tile {
                first: y * self.width + x,
                stride: self.width,
                w: TILE.min(self.width - x),
                h: TILE.min(self.height - y),
            })
        })
    }
}

#[derive(Clone, Copy)]
struct Tile {
    first: usize,
    stride: usize,
    w: usize,
    h: usize,
}
impl Tile {
    fn rows(self) -> impl Iterator<Item = std::ops::Range<usize>> {
        (0..self.h).map(move |dy| {
            let begin = self.first + dy * self.stride;
            begin..begin + self.w
        })
    }
}
