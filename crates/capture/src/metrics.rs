//! XBC1's counters and the optional XBD1 diagnostic suffix.
//! These describe server-side attempts, including rejected and overwritten
//! writes. Never use them as a source of pixels or as proof of a valid copy.
use xb_protocol::{Error, Reader, Result};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Coverage {
    pub examined: u32,
    pub accepted: u32,
    pub rejected: u32,
    pub accepted_area: u32,
    pub rejected_area: u32,
}

impl Coverage {
    pub(super) fn read(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self {
            examined: r.u32()?,
            accepted: r.u32()?,
            rejected: r.u32()?,
            accepted_area: r.u32()?,
            rejected_area: r.u32()?,
        })
    }
}

// Must match enum Metric in xserver/xb_capture.c. Units are accumulated
// pixels except the three CLOCK_MONOTONIC timestamps, copy_calls and
// the last three fields describing the single largest residual root write.
pub const KEYS: [&str; 33] = [
    "first_damage_us",
    "publish_us",
    "readback_end_us",
    "copy_calls",
    "from_root",
    "from_pixmap",
    "from_move",
    "used",
    "no_source",
    "bad_gc",
    "cold",
    "invalidated",
    "outside_source",
    "learn_queued",
    "cancel_root",
    "cancel_pixmap",
    "learn_saved",
    "damage_copy",
    "damage_put",
    "damage_extension",
    "damage_clear",
    "damage_draw",
    "damage_text",
    "damage_window",
    "damage_internal",
    "damage_other",
    "damage_pixmap",
    "fill_root",
    "fill_rejected",
    "composite_auto",
    "max_damage_area",
    "max_damage_opcode",
    "max_damage_minor",
];
pub const BYTES: usize = KEYS.len() * 8;
pub const TAG: u32 = u32::from_le_bytes(*b"XBD1");
pub type Metrics = [u64; KEYS.len()];

pub(super) fn read(r: &mut Reader<'_>, tag: u32, size: usize) -> Result<Option<Metrics>> {
    match (tag, size) {
        (0, 0) => Ok(None),
        (TAG, BYTES) => {
            let mut values = [0; KEYS.len()];
            for value in &mut values {
                *value = r.u64()?;
            }
            Ok(Some(values))
        }
        _ => Err(Error::Unsupported),
    }
}
