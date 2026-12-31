//! Independently implemented, lossless XEDA v3 tile codec.
//! Uses 64x64 tiles with alpha-free opaque/constant-alpha paths, stamped
//! 256-color hash palettes, `u64` 8-px batch bit-packing/unpacking,
//! `PLANAR_RCT` (Y=G, U=B-G, V=R-G) with None/Left/Up row prediction, and
//! deterministic `std::thread::scope` super-tiles for frames >= 512x512.
//! Frame-level compression, if any, is applied once by the caller.
#![forbid(unsafe_code)]

mod decode;
mod encode;

pub use decode::{
    DecodeStats, DecoderScratch, decode, decode_into, decode_into_with_scratch, decode_with_scratch,
};
pub use encode::{
    EncodeAppend, EncoderScratch, encode, encode_append, encode_into, encode_with_scratch,
};

const TILE: usize = 64;
const HEADER_LEN: usize = 14;
const MAGIC: &[u8] = b"XEDA\x03\x00";
const PARALLEL_PIXELS: usize = 512 * 512;
const MAX_THREADS: usize = 8;
const MIN_PARALLEL_TILES: usize = 16;
const MAX_DECODE_THREADS: usize = 6;
const DECODE_TILES_PER_THREAD: usize = 56;

const SOLID: u8 = 0;
const MONO: u8 = 1;
const BYTE: u8 = 2;
const RAW: u8 = 4;
const TWO: u8 = 5;
const FOUR: u8 = 6;
const PLANAR_RCT: u8 = 7;

const ALPHA_NONE: u8 = 0x00;
const ALPHA_CONST: u8 = 0x40;
const ALPHA_PLANE: u8 = 0x80;
const ALPHA_MASK: u8 = 0xC0;
const KIND_MASK: u8 = 0x3F;

const FILTER_NONE: u8 = 0;
const FILTER_LEFT: u8 = 1;
const FILTER_UP: u8 = 2;

const MIN_TILE_BYTES: usize = 4;

type Color = [u8; 4];

/// Require opaque BGRA throughout a patch. 16-pixel (64-byte) chunks with
/// two independent `u32` AND-accumulators exit early on the first transparent block.
#[inline]
pub fn is_opaque(pixels: &[[u8; 4]]) -> bool {
    let (chunks, tail) = pixels.as_chunks::<16>();
    for chunk in chunks {
        let mut m0 = u32::MAX;
        let mut m1 = u32::MAX;
        for i in 0..8 {
            m0 &= u32::from_le_bytes(chunk[i]);
            m1 &= u32::from_le_bytes(chunk[i + 8]);
        }
        if (m0 & m1) >> 24 != 255 {
            return false;
        }
    }
    tail.iter()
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
    tiles_x: usize,
    tiles_y: usize,
}

impl Geometry {
    fn new(width: u32, height: u32) -> Result<Self> {
        if !(1..=8192).contains(&width)
            || !(1..=8192).contains(&height)
            || width * height > 7680 * 2160
        {
            return Err(Error::Geometry);
        }
        let width = width as usize;
        let height = height as usize;
        Ok(Self {
            width,
            height,
            tiles_x: width.div_ceil(TILE),
            tiles_y: height.div_ceil(TILE),
        })
    }

    #[inline]
    fn count(self) -> usize {
        self.width * self.height
    }

    #[inline]
    fn tile_count(self) -> usize {
        self.tiles_x * self.tiles_y
    }

    fn header(self) -> [u8; HEADER_LEN] {
        let mut b = [0; HEADER_LEN];
        b[..6].copy_from_slice(MAGIC);
        for (pair, v) in b[6..].as_chunks_mut::<2>().0.iter_mut().zip([
            self.width,
            self.height,
            self.tiles_x,
            self.tiles_y,
        ]) {
            *pair = (v as u16).to_le_bytes();
        }
        b
    }

    #[inline]
    fn tile_at(self, tx: usize, ty: usize) -> Tile {
        let x = tx * TILE;
        let y = ty * TILE;
        Tile {
            first: y * self.width + x,
            stride: self.width,
            w: TILE.min(self.width - x),
            h: TILE.min(self.height - y),
        }
    }

    #[inline]
    fn tile_in_band(self, tx: usize, local_ty: usize, band_h: usize) -> Tile {
        let x = tx * TILE;
        let y = local_ty * TILE;
        Tile {
            first: y * self.width + x,
            stride: self.width,
            w: TILE.min(self.width - x),
            h: TILE.min(band_h - y),
        }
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
    #[inline]
    fn rows(self) -> impl Iterator<Item = std::ops::Range<usize>> {
        (0..self.h).map(move |dy| {
            let begin = self.first + dy * self.stride;
            begin..begin + self.w
        })
    }
}

#[inline]
fn swar_add_u8(a: u64, b: u64) -> u64 {
    let low = (a & 0x7f7f_7f7f_7f7f_7f7f) + (b & 0x7f7f_7f7f_7f7f_7f7f);
    low ^ ((a ^ b) & 0x8080_8080_8080_8080)
}

#[inline]
fn swar_sub_u8(a: u64, b: u64) -> u64 {
    let low = (a | 0x8080_8080_8080_8080) - (b & 0x7f7f_7f7f_7f7f_7f7f);
    low ^ ((a ^ !b) & 0x8080_8080_8080_8080)
}
