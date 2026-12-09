//! Query-owned DataFusion memory-pool reservation helpers for `oracle/fused/`.
//!
//! Every reusable tile scratch buffer, auxiliary preparation allocation, and
//! accumulator state owned by a fused execution reserves its memory through
//! [`FusedReservation`] against the query's `MemoryPool`. Dropping the
//! execution stream or task immediately drops the underlying
//! [`MemoryReservation`], settling all governed bytes back to zero.

use std::sync::Arc;

use datafusion::error::Result as DataFusionResult;
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};

/// Sync granularity (`1 MiB`) used for steady-state growth/shrink updates so
/// hot loops avoid global pool lock contention while still catching tight OOM
/// limits on first allocation.
pub(crate) const MEMORY_SYNC_GRANULARITY: usize = 1024 * 1024;

/// Query-owned memory reservation tracking scratch and accumulator bytes for
/// one fused operator execution.
pub(crate) struct FusedReservation {
    /// Underlying DataFusion pool reservation released automatically on drop.
    reservation: MemoryReservation,
    /// Bytes currently reserved against [`Self::reservation`].
    reserved: usize,
}

impl FusedReservation {
    /// Registers a new zero-byte reservation named `name` against `pool`.
    #[must_use]
    pub(crate) fn new(name: impl Into<String>, pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            reservation: MemoryConsumer::new(name.into()).register(pool),
            reserved: 0,
        }
    }

    /// Reserves an exact initial byte budget (such as reusable tile scratch)
    /// before scanning starts so tight OOM limits fail immediately and in-flight
    /// reads retain governed memory charges.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the query memory pool cannot admit `bytes`.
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

    /// Returns the number of bytes currently reserved against the pool.
    #[inline]
    #[must_use]
    pub(crate) const fn reserved(&self) -> usize {
        self.reserved
    }

    /// Admits any positive growth above [`Self::reserved`] immediately against
    /// the memory pool, and shrinks when freed bytes reach
    /// [`MEMORY_SYNC_GRANULARITY`].
    ///
    /// Positive growth is never deferred so retained operator state cannot
    /// exceed admitted memory before reconciliation.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the query memory pool cannot admit the growth delta.
    pub(crate) fn sync(&mut self, current_bytes: usize) -> DataFusionResult<()> {
        if current_bytes > self.reserved {
            let delta = current_bytes - self.reserved;
            self.reservation.try_grow(delta)?;
            self.reserved = current_bytes;
        } else if self.reserved - current_bytes >= MEMORY_SYNC_GRANULARITY {
            let delta = self.reserved - current_bytes;
            self.reservation.shrink(delta);
            self.reserved = current_bytes;
        }
        Ok(())
    }
}
