//! Scribe lifecycle memory categories and the governor's point-in-time
//! memory snapshot.
//!
//! The resource root charges every Scribe lease to one [`MemoryCategory`] and
//! reports totals as a [`MemorySnapshot`]; Scribe's pressure sealing decides
//! from that snapshot.

/// Number of bounded lifecycle memory categories.
pub const MEMORY_CATEGORY_COUNT: usize = 8;

/// Memory categories charged by the Scribe lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum MemoryCategory {
    /// Raw bytes retained from the transport.
    Raw = 0,
    /// Decoded Arrow memory.
    Decode = 1,
    /// Prepared and serialized slices.
    Prepared = 2,
    /// Bytes waiting in bounded queues.
    Queued = 3,
    /// Writable active buckets.
    Active = 4,
    /// Frozen immutable buckets.
    Immutable = 5,
    /// Bounded Parquet/object-store persistence workspace.
    Persistence = 6,
    /// Metadata and bookkeeping.
    Metadata = 7,
}

/// Point-in-time category totals for all memory roles in the governor.
///
/// The three-way reconciliation identity holds at every consistent snapshot:
/// `bifrost_total_bytes == scribe_total_bytes + oracle_total_bytes +
/// parent_only_bytes`, where `parent_only_bytes` is derived as the difference
/// and is not stored directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemorySnapshot {
    /// Total pod memory budget.
    pub pod_limit_bytes: usize,
    /// Exact managed-memory ceiling supplied by the root resource owner.
    pub bifrost_limit_bytes: usize,
    /// Parent Bifrost bytes currently charged.
    pub bifrost_total_bytes: usize,
    /// Scribe child bytes currently charged.
    pub scribe_total_bytes: usize,
    /// Scribe soft reservation limit.
    pub scribe_limit_bytes: usize,
    /// Oracle child bytes currently charged.
    pub oracle_total_bytes: usize,
    /// Legacy Oracle process-reservation limit used outside query envelopes.
    pub oracle_limit_bytes: usize,
    /// Total charged bytes by category in enum order.
    pub categories: [usize; MEMORY_CATEGORY_COUNT],
    /// Process memory ledger bytes promised to every capability, Bifrost's
    /// governed total included.
    pub process_used_bytes: usize,
    /// Process memory ledger budget shared with non-Bifrost capabilities.
    pub process_limit_bytes: usize,
    /// Current ingress bytes charged (the value ingress admission counts).
    ///
    /// This equals `scribe_total_bytes`: ingress admission charges the whole
    /// Scribe child total against the ingress ceiling, so the pressure-seal
    /// watermark decision keys on this value rather than
    /// [`MemorySnapshot::effective_pressure_percent`] (D83).
    pub ingress_occupancy_bytes: usize,
    /// Ingress reservation ceiling (`limit_bytes() - persistence_headroom`).
    ///
    /// This is the denominator the watermark decision divides by; it is smaller
    /// than `scribe_limit_bytes`, so a run pinned at the ingress ceiling can sit
    /// below the effective-pressure threshold yet be at 100% ingress occupancy.
    pub ingress_limit_bytes: usize,
    /// High-water byte threshold = `ingress_limit_bytes * high_water / 100`.
    ///
    /// Populated by [`MemorySnapshot::with_ingress_watermarks`] from the
    /// runtime `ScribePressureConfig`; a bare governor snapshot leaves it `0`.
    pub ingress_high_water_bytes: usize,
    /// Low-water byte target = `ingress_limit_bytes * low_water / 100`.
    ///
    /// The release target pressure sealing drains toward. Populated by
    /// [`MemorySnapshot::with_ingress_watermarks`]; `0` on a bare snapshot.
    pub ingress_low_water_bytes: usize,
}

impl MemorySnapshot {
    /// Return the sum of all category totals.
    #[must_use]
    pub fn total_bytes(self) -> usize {
        self.scribe_total_bytes
    }

    /// Effective pressure as a percentage of the most constrained active
    /// governor, the process ledger other capabilities share included.
    #[must_use]
    pub fn effective_pressure_percent(self) -> usize {
        let managed = self
            .total_bytes()
            .saturating_mul(100)
            .checked_div(self.scribe_limit_bytes.max(1))
            .unwrap_or(100);
        let parent = self
            .bifrost_total_bytes
            .saturating_mul(100)
            .checked_div(self.bifrost_limit_bytes.max(1))
            .unwrap_or(100);
        let process = self
            .process_used_bytes
            .saturating_mul(100)
            .checked_div(self.process_limit_bytes.max(1))
            .unwrap_or(100);
        managed.max(parent).max(process)
    }

    /// Ingress occupancy as a percent of the ingress ceiling.
    ///
    /// This is `ingress_occupancy_bytes * 100 / ingress_limit_bytes` with a
    /// saturating multiply and an `ingress_limit_bytes.max(1)` denominator so a
    /// degenerate zero ceiling reports 100% rather than dividing by zero. This
    /// is the only ratio the pressure-seal watermark decision consults;
    /// [`MemorySnapshot::effective_pressure_percent`] (whose denominator is the
    /// larger `scribe_limit_bytes`) is deliberately not used for admission (D83).
    #[must_use]
    pub fn ingress_occupancy_percent(self) -> usize {
        self.ingress_occupancy_bytes
            .saturating_mul(100)
            .checked_div(self.ingress_limit_bytes.max(1))
            .unwrap_or(100)
    }

    /// Return a copy of this snapshot with the ingress watermark bytes filled
    /// from the runtime high/low-water percents.
    ///
    /// The governor snapshot populates `ingress_occupancy_bytes` and
    /// `ingress_limit_bytes` but cannot know the runtime
    /// Scribe's `ScribePressureConfig` percents, so the Scribe runtime
    /// applies them here before making a watermark decision (and before T40
    /// exports the four ingress gauges). `high_water_percent` and
    /// `low_water_percent` are percents of `ingress_limit_bytes`; the caller is
    /// responsible for the `low_water < high_water` invariant, which
    /// Scribe's `ScribePressureConfig` enforces at construction.
    #[must_use]
    pub fn with_ingress_watermarks(
        mut self,
        high_water_percent: usize,
        low_water_percent: usize,
    ) -> Self {
        self.ingress_high_water_bytes =
            self.ingress_limit_bytes.saturating_mul(high_water_percent) / 100;
        self.ingress_low_water_bytes =
            self.ingress_limit_bytes.saturating_mul(low_water_percent) / 100;
        self
    }

    /// Decide the pressure-seal release target from the ingress watermarks.
    ///
    /// This is the single, pure hysteresis decision shared by the admission
    /// path and the periodic age scanner (both call it through
    /// `ScribeImpl`), so the seal contract is defined once:
    ///
    /// * Below `high_water_percent` of the ingress ceiling, or already at/below
    ///   the low-water byte target, it returns `None` — the no-op half of the
    ///   band that keeps the decision from thrashing on every tick.
    /// * At or above the high-water mark it returns `Some(bytes_to_release)`,
    ///   where the release target is the low-water byte mark filled by
    ///   [`Self::with_ingress_watermarks`]:
    ///   `ingress_occupancy_bytes - ingress_low_water_bytes` (saturating).
    ///
    /// The comparison uses [`Self::ingress_occupancy_percent`], whose
    /// denominator is `ingress_limit_bytes`, not the larger `scribe_limit_bytes`
    /// of [`Self::effective_pressure_percent`] (D83).
    #[must_use]
    pub fn pressure_release_bytes(self, high_water_percent: usize) -> Option<usize> {
        if self.ingress_occupancy_percent() < high_water_percent {
            return None;
        }
        let to_release = self
            .ingress_occupancy_bytes
            .saturating_sub(self.ingress_low_water_bytes);
        (to_release > 0).then_some(to_release)
    }
}
