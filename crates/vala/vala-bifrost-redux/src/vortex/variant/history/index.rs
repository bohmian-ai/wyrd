//! Open-addressing lookup from a content hash to a region-local id.
//!
//! The index stores ids only; the caller owns the entries, their stored hashes and the equality
//! test, so a hash match is never taken as identity. Ids are assigned in insertion order, which
//! lets a rollback remove the newest ids in reverse without breaking any older probe chain, and
//! lets growth reinsert in id order so that property survives a rehash.

use super::work::{Charge, Refused, TrackedVec};

/// Marks an unoccupied slot.
const EMPTY: u32 = u32::MAX;

/// Smallest table, in slots.
const MIN_SLOTS: usize = 8;

/// Linear-probing slots kept at most half full.
#[derive(Debug, Default)]
pub(super) struct Index {
    /// A power-of-two table of ids, or empty before the first insertion.
    slots: TrackedVec<u32>,
}

impl Index {
    /// Make room for one more id beside the `existing` ids `0..existing`, at most half full.
    ///
    /// Growth reinserts the existing ids in id order; `hash_of` returns the stored hash of one.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] when the larger table cannot be admitted; the index is unchanged.
    pub(super) fn ensure(
        &mut self,
        charge: &mut Charge,
        existing: usize,
        hash_of: impl Fn(u32) -> u64,
    ) -> Result<(), Refused> {
        let wanted = existing.saturating_add(1).saturating_mul(2).max(MIN_SLOTS);
        if self.slots.len() >= wanted {
            return Ok(());
        }
        let size = wanted.next_power_of_two();
        let mut table = TrackedVec::new();
        table.reserve_total(charge, size)?;
        table.extend_filled(charge, size, EMPTY)?;
        let mut grown = Self { slots: table };
        for id in 0..existing {
            let id = u32::try_from(id).map_err(|_| Refused { requested: size })?;
            grown.insert(hash_of(id), id);
        }
        std::mem::replace(self, grown).slots.release(charge);
        Ok(())
    }

    /// The id under `hash` whose entry `matches`.
    pub(super) fn find(&self, hash: u64, mut matches: impl FnMut(u32) -> bool) -> Option<u32> {
        self.probe(hash)
            .map(|slot| self.slots[slot])
            .find(|id| matches(*id))
    }

    /// Store the new `id` under `hash`; [`Self::ensure`] must have made room for it.
    pub(super) fn insert(&mut self, hash: u64, id: u32) {
        if self.slots.is_empty() {
            return;
        }
        let mask = self.slots.len() - 1;
        let slot = (home(hash, mask) + self.probe(hash).count()) & mask;
        self.slots[slot] = id;
    }

    /// Remove the newest `id`, stored under `hash`; older chains never pass through it.
    pub(super) fn remove(&mut self, hash: u64, id: u32) {
        let found = self.probe(hash).find(|slot| self.slots[*slot] == id);
        if let Some(slot) = found {
            self.slots[slot] = EMPTY;
        }
    }

    /// The occupied slots of the probe chain of `hash`, in probe order.
    fn probe(&self, hash: u64) -> impl Iterator<Item = usize> + '_ {
        let mask = self.slots.len().wrapping_sub(1);
        let start = if self.slots.is_empty() {
            None
        } else {
            Some(home(hash, mask))
        };
        std::iter::successors(start, move |slot| Some((slot + 1) & mask))
            .take_while(|slot| self.slots[*slot] != EMPTY)
    }

    /// Free the table, returning its bytes to `charge`.
    pub(super) fn release(self, charge: &mut Charge) {
        self.slots.release(charge);
    }
}

/// First probe slot of `hash` in a table of `mask + 1` slots.
fn home(hash: u64, mask: usize) -> usize {
    // Only the low bits select a slot, so dropping the high bits is the intended reduction.
    let low = usize::from_le_bytes(
        hash.to_le_bytes()[..size_of::<usize>()]
            .try_into()
            .unwrap_or([0; size_of::<usize>()]),
    );
    low & mask
}

#[cfg(test)]
mod tests {
    use super::Index;
    use crate::vortex::variant::history::work::HistoryWork;

    /// Colliding ids stay distinct and the newest can be rolled back without hiding older ones.
    #[test]
    fn colliding_ids_roll_back_newest_first() {
        let work = HistoryWork::observed(1 << 20);
        let mut charge = work.charge("index test");
        let mut index = Index::default();
        let insert = |index: &mut Index, charge: &mut _, id: u32| {
            index.ensure(charge, id as usize, |_| 0).expect("grant");
            assert_eq!(index.find(0, |candidate| candidate == id), None);
            index.insert(0, id);
        };
        for id in 0..5 {
            insert(&mut index, &mut charge, id);
        }
        index.remove(0, 4);
        index.remove(0, 3);
        assert_eq!(index.find(0, |candidate| candidate == 3), None);
        for id in 3..20 {
            insert(&mut index, &mut charge, id);
        }
        for id in 0..20 {
            assert_eq!(index.find(0, |candidate| candidate == id), Some(id));
        }
        index.release(&mut charge);
        drop(charge);
        assert_eq!(work.held_bytes(), 0);
        assert_eq!(work.observations().expect("observed").unadmitted_growths, 0);
    }
}
