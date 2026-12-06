//! Shared DataFusion memory-pool reservation and accounting owners for the
//! Vortex aggregation engine.

use std::sync::{Arc, Mutex};

use datafusion::error::Result as DataFusionResult;
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};

/// Memory reservation sync granularity (`1 MiB`) to avoid global pool lock
/// contention while still catching tight OOM limits immediately on first growth.
pub(crate) const MEMORY_SYNC_GRANULARITY: usize = 1024 * 1024;

/// Tracks worker/partition heap usage and syncs against a DataFusion [`MemoryReservation`]
/// at [`MEMORY_SYNC_GRANULARITY`].
pub(crate) struct TrackedReservation {
    /// Underlying DataFusion pool reservation.
    reservation: MemoryReservation,
    /// Bytes currently reserved against [`Self::reservation`].
    reserved: usize,
}

impl TrackedReservation {
    /// Creates a new [`TrackedReservation`] registered with `pool`.
    pub(crate) fn new(name: impl Into<String>, pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            reservation: MemoryConsumer::new(name.into()).register(pool),
            reserved: 0,
        }
    }

    /// Syncs `current_bytes` against the pool whenever the delta reaches
    /// [`MEMORY_SYNC_GRANULARITY`] or on the first non-zero allocation.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] on OOM.
    pub(crate) fn sync(&mut self, current_bytes: usize) -> DataFusionResult<()> {
        if current_bytes > self.reserved {
            let delta = current_bytes - self.reserved;
            if self.reserved == 0 || delta >= MEMORY_SYNC_GRANULARITY {
                self.reservation.try_grow(delta)?;
                self.reserved = current_bytes;
            }
        } else if self.reserved - current_bytes >= MEMORY_SYNC_GRANULARITY {
            let delta = self.reserved - current_bytes;
            self.reservation.shrink(delta);
            self.reserved = current_bytes;
        }
        Ok(())
    }

    /// Forces an exact sync to `current_bytes` (used at stage boundaries).
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] on OOM.
    pub(crate) fn sync_exact(&mut self, current_bytes: usize) -> DataFusionResult<()> {
        if current_bytes > self.reserved {
            self.reservation.try_grow(current_bytes - self.reserved)?;
            self.reserved = current_bytes;
        } else if current_bytes < self.reserved {
            self.reservation.shrink(self.reserved - current_bytes);
            self.reserved = current_bytes;
        }
        Ok(())
    }

    /// Shrinks up to `bytes` from this reservation, returning the actual number
    /// of bytes shrunk.
    pub(crate) fn shrink_up_to(&mut self, bytes: usize) -> usize {
        let delta = self.reserved.min(bytes);
        if delta > 0 {
            self.reservation.shrink(delta);
            self.reserved -= delta;
        }
        delta
    }
}

/// Thread-safe holder for ingest worker [`TrackedReservation`]s that shrinks
/// incrementally as output-partition merging drains and drops ingest chunks.
///
/// If the internal mutex is ever poisoned, [`Self::release`] conservatively
/// leaves the charges intact until the pool drops rather than under-accounting.
pub(crate) struct IngestReservationPool {
    /// Per-worker ingest reservations awaiting release.
    reservations: Mutex<Vec<TrackedReservation>>,
}

impl IngestReservationPool {
    /// Creates a new [`IngestReservationPool`] owning all workers' ingest reservations.
    #[must_use]
    pub(crate) fn new(reservations: Vec<TrackedReservation>) -> Self {
        Self {
            reservations: Mutex::new(reservations),
        }
    }

    /// Releases up to `bytes` from the remaining ingest reservations as the
    /// merge stage stream-frees drained worker chunks.
    pub(crate) fn release(&self, mut bytes: usize) {
        if bytes == 0 {
            return;
        }
        if let Ok(mut guard) = self.reservations.lock() {
            for res in guard.iter_mut() {
                if bytes == 0 {
                    break;
                }
                bytes -= res.shrink_up_to(bytes);
            }
        }
    }
}

/// Borrowed reservation provenance for radix repartitioning.
///
/// Distinguishes releasing drained ingest chunks against [`IngestReservationPool`]
/// from subtracting local retained bytes from [`Self::base_bytes`] when
/// repartitioning merge-owned sub-buckets.
pub(crate) struct ScatterAccounting<'a> {
    /// Live merge-stage reservation receiving bucket growth/shrink syncs.
    pub(crate) tracked: &'a mut TrackedReservation,
    /// Retained local bytes held outside the destination buckets being built.
    pub(crate) base_bytes: usize,
    /// Optional ingest reservation pool drained as ingest chunks are freed.
    pub(crate) ingest_res: Option<&'a IngestReservationPool>,
}

impl ScatterAccounting<'_> {
    /// Accounts for `freed` bytes from a drained input chunk by either releasing
    /// from [`Self::ingest_res`] or subtracting from [`Self::base_bytes`].
    #[inline]
    pub(crate) fn release_drained(&mut self, freed: usize) {
        if let Some(ingest) = self.ingest_res {
            ingest.release(freed);
        } else {
            self.base_bytes = self.base_bytes.saturating_sub(freed);
        }
    }

    /// Syncs `self.base_bytes + active_bytes` against [`Self::tracked`].
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    pub(crate) fn sync_with(&mut self, active_bytes: usize) -> DataFusionResult<()> {
        self.tracked
            .sync(self.base_bytes.saturating_add(active_bytes))
    }
}
