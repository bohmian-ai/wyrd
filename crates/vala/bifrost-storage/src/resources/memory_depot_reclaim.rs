//! Whole-depot reclamation for [`RegionDepot`]: test clearing and owner
//! shutdown retirement.

use std::sync::atomic::Ordering as AtomicOrdering;

#[cfg(any(test, feature = "test-support"))]
use super::reservation_counters;
use super::{RegionDepot, RegionDepotState};

impl RegionDepot {
    /// Clears every parked entry from this depot in one pass without
    /// heap-allocating or incrementing [`Self::trims`] / [`Self::evictions`],
    /// freeing buffers immediately so peak live bytes stay bounded under
    /// concurrent load.
    #[cfg(any(test, feature = "test-support"))]
    pub fn clear(&self) {
        #[cfg(any(test, feature = "test-support"))]
        reservation_counters::note_lock_acquire();
        if let Ok(mut state) = self.state.lock() {
            self.clear_locked(&mut state);
        }
    }

    /// Retires this depot for its owner's shutdown and frees every parked
    /// entry, settling the depot's governed charge.
    ///
    /// Retirement and clearing share one critical section, so no buffer can
    /// park between them: every later return, including a borrower that
    /// outlives shutdown, is refused parking and frees directly under the
    /// borrower's own charge. Idempotent.
    pub fn retire(&self) {
        #[cfg(any(test, feature = "test-support"))]
        reservation_counters::note_lock_acquire();
        if let Ok(mut state) = self.state.lock() {
            state.retired = true;
            self.clear_locked(&mut state);
        }
    }

    /// Reports whether [`Self::retire`] fenced this depot; a poisoned depot
    /// lock reads as retired, since nothing can park through it.
    pub(crate) fn is_retired(&self) -> bool {
        self.state.lock().map_or(true, |state| state.retired)
    }

    /// Frees every parked entry in `state` and settles their charges.
    fn clear_locked(&self, state: &mut RegionDepotState) {
        let mut freed = 0usize;
        let mut removed = 0usize;
        let mut mask = state.byte_nonempty_mask;
        while mask != 0 {
            let k = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            let queue = &mut state.buckets[k];
            for &(_, _, charged) in queue.iter() {
                freed = freed.saturating_add(charged);
                removed += 1;
            }
            queue.clear();
        }
        state.byte_nonempty_mask = 0;
        let mut kind_mask = state.aligned_kind_mask;
        while kind_mask != 0 {
            let kind = kind_mask.trailing_zeros() as usize;
            kind_mask &= kind_mask - 1;
            let mut class_mask = state.aligned_nonempty_mask[kind];
            while class_mask != 0 {
                let k = class_mask.trailing_zeros() as usize;
                class_mask &= class_mask - 1;
                let queue = &mut state.aligned_buckets[kind][k];
                for (_, buf) in queue.iter() {
                    freed = freed.saturating_add(buf.capacity_bytes());
                    removed += 1;
                }
                queue.clear();
            }
            state.aligned_nonempty_mask[kind] = 0;
        }
        state.aligned_kind_mask = 0;
        if !state.typed_buckets.is_empty() {
            for queue in state.typed_buckets.values_mut() {
                for (_, entry) in queue.iter() {
                    freed = freed.saturating_add(entry.bytes);
                    removed += 1;
                }
                queue.clear();
            }
        }
        let mut init_mask = state.initialized_u64_mask;
        while init_mask != 0 {
            let k = init_mask.trailing_zeros() as usize;
            init_mask &= init_mask - 1;
            let queue = &mut state.initialized_u64[k];
            for (_, buf) in queue.iter() {
                freed = freed.saturating_add(buf.capacity().saturating_mul(size_of::<u64>()));
                removed += 1;
            }
            queue.clear();
        }
        state.initialized_u64_mask = 0;
        if freed > 0 {
            self.parked_bytes.fetch_sub(freed, AtomicOrdering::Relaxed);
            state.shrink_reservation(freed);
        }
        if removed > 0 {
            self.entries.fetch_sub(removed, AtomicOrdering::Release);
        }
    }
}
