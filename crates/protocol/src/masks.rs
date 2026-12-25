//! A frame reads one immutable snapshot of the previous masks. Applying
//! definitions at the end keeps earlier slots readable even on eviction.
use super::{Bitmap, MAX_MASK_ROWS, MAX_MASKS, Result};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

/// FIFO order and slot assignment are identical at both ends. The reverse
/// index compares the full width and rows, independent of colors and origin.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MaskHistory {
    entries: VecDeque<Arc<Bitmap>>,
    indices: BTreeMap<Arc<Bitmap>, u32>,
    first: usize,
    rows: usize,
}

impl MaskHistory {
    pub fn index(&self, bitmap: &Bitmap) -> Option<u32> {
        self.indices.get(bitmap).copied()
    }

    pub fn resolve<'a>(&'a self, local: &[&'a Bitmap], index: u32) -> Option<&'a Bitmap> {
        let Some(slot) = (index as usize).checked_sub(MAX_MASKS) else {
            return local.get(index as usize).copied();
        };
        if slot >= MAX_MASKS {
            return None;
        }
        let offset = (slot + MAX_MASKS - self.first) % MAX_MASKS;
        self.entries.get(offset).map(AsRef::as_ref)
    }

    /// Only validated definitions from a committed delta enter the FIFO.
    /// Repeated definitions do not change slot numbers or eviction order.
    pub fn remember(&mut self, bitmap: &Bitmap) -> Result<()> {
        bitmap.check()?;
        if self.indices.contains_key(bitmap) {
            return Ok(());
        }
        while self.entries.len() == MAX_MASKS || self.rows + bitmap.rows.len() > MAX_MASK_ROWS {
            let old = self.entries.pop_front().unwrap();
            self.indices.remove(&old);
            self.rows -= old.rows.len();
            self.first = (self.first + 1) % MAX_MASKS;
        }
        let slot = (self.first + self.entries.len()) % MAX_MASKS;
        let entry = Arc::new(bitmap.clone());
        self.rows += entry.rows.len();
        self.indices
            .insert(entry.clone(), (MAX_MASKS + slot) as u32);
        self.entries.push_back(entry);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bitmap(n: usize, height: usize) -> Bitmap {
        Bitmap {
            width: 16,
            rows: vec![n as u32; height],
        }
    }

    #[test]
    fn full_slots_wrap_without_aliasing_a_surviving_entry() {
        let mut history = MaskHistory::default();
        for i in 0..MAX_MASKS {
            history.remember(&bitmap(i, 1)).unwrap();
        }
        let first = history.index(&bitmap(0, 1)).unwrap();
        let last = history.index(&bitmap(MAX_MASKS - 1, 1)).unwrap();
        history.remember(&bitmap(0, 1)).unwrap();
        history.remember(&bitmap(MAX_MASKS, 1)).unwrap();
        assert_eq!(history.entries.len(), MAX_MASKS);
        assert_eq!(history.index(&bitmap(0, 1)), None);
        assert_eq!(history.resolve(&[], first), Some(&bitmap(MAX_MASKS, 1)));
        assert_eq!(history.resolve(&[], last), Some(&bitmap(MAX_MASKS - 1, 1)));
        assert_eq!(history.resolve(&[], u32::MAX), None);
    }

    #[test]
    fn a_tall_mask_can_evict_several_short_masks() {
        let mut history = MaskHistory::default();
        for i in 0..64 {
            history.remember(&bitmap(i, 1)).unwrap();
        }
        for i in 1..MAX_MASK_ROWS / 64 {
            history.remember(&bitmap(i, 64)).unwrap();
        }
        assert_eq!(history.rows, MAX_MASK_ROWS);
        let survivor = history.index(&bitmap(1, 64)).unwrap();
        history.remember(&bitmap(0, 64)).unwrap();
        assert_eq!(history.rows, MAX_MASK_ROWS);
        assert_eq!(history.entries.len(), MAX_MASK_ROWS / 64);
        for i in 0..64 {
            assert_eq!(history.index(&bitmap(i, 1)), None);
            assert_eq!(history.resolve(&[], (MAX_MASKS + i) as u32), None);
        }
        assert_eq!(history.resolve(&[], survivor), Some(&bitmap(1, 64)));
    }
}
