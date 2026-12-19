//! Direct-indexed dense array L2 pre-aggregation for small-range `FixedU32`
//! group keys, with fused columnar accumulation over Vortex `Primitive`,
//! `Dict`, and `Constant` aggregate columns.

use arrow::datatypes::DataType;
use std::sync::Arc;

use datafusion::error::Result as DataFusionResult;
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use num_traits::ToPrimitive as _;
use vortex::array::arrays::PrimitiveArray;
use vortex::dtype::PType;

use super::super::agg_state::{AccSlot, AggKind, ResolvedSegment, RowSelection};
use super::super::german_str::StrStore;
use super::super::vector::{DecodedSegment, VortexColumn, WorkerScratch, visit_dict_codes};
use super::worker::{FixedIntKey, WorkerKeyState};

/// Maximum dense span per observed input row before a sparse hash table is
/// preferred (`span <= rows * 64`).
pub const DENSE_SPAN_PER_ROW: u64 = 64;

/// Evaluates whether direct-indexed dense `u32` aggregation pays for a key
/// domain of `span` slots with `slot_bytes` accumulator width over `rows`
/// observed rows inside an admitted `grant_bytes` budget.
///
/// Matches the byte-governed density rule:
/// `span > 0 && span <= rows * 64 && span * (4 + slot_bytes) <= grant_bytes`.
#[inline]
#[must_use]
pub const fn dense_pays(span: u64, slot_bytes: u64, rows: u64, grant_bytes: u64) -> bool {
    span > 0
        && span <= rows.saturating_mul(DENSE_SPAN_PER_ROW)
        && span.saturating_mul(4u64.saturating_add(slot_bytes)) <= grant_bytes
}

/// Computes the exact heap byte footprint of a [`DenseU32Table`] with `cap`
/// slots and `num_aggs` accumulators (`8 * ceil(cap / 64) + cap * num_aggs * 16`).
#[inline]
#[must_use]
pub const fn dense_storage_bytes(cap: usize, num_aggs: usize) -> usize {
    cap.div_ceil(64)
        .saturating_mul(size_of::<u64>())
        .saturating_add(cap.saturating_mul(num_aggs.saturating_mul(size_of::<AccSlot>())))
}

/// Computes the maximum dense slot capacity whose concrete storage
/// ([`dense_storage_bytes`]) fits within `grant_bytes`, capped at `u32::MAX`,
/// in constant O(1) time.
#[inline]
#[must_use]
const fn max_dense_cap_for_grant(num_aggs: usize, grant_bytes: usize) -> usize {
    if grant_bytes < size_of::<u64>() {
        return 0;
    }
    let slot_bytes = num_aggs.saturating_mul(size_of::<AccSlot>());
    let block_bytes = size_of::<u64>().saturating_add(64usize.saturating_mul(slot_bytes));
    let full_blocks = grant_bytes / block_bytes;
    let rem = grant_bytes - full_blocks.saturating_mul(block_bytes);
    let extra = if rem >= size_of::<u64>() {
        let payload = rem - size_of::<u64>();
        let slots = match payload.checked_div(slot_bytes) {
            Some(q) => q,
            None => 63,
        };
        if slots > 63 { 63 } else { slots }
    } else {
        0
    };
    let cap = full_blocks.saturating_mul(64).saturating_add(extra);
    if cap > u32::MAX as usize {
        u32::MAX as usize
    } else {
        cap
    }
}

/// Lifecycle state of the `FixedU32` direct-indexed dense L2 pre-aggregator.
pub(crate) enum DenseU32Mode {
    /// Awaiting the first non-empty segment to inspect key span.
    Pending,
    /// Direct-indexed dense array active for `[base_key, base_key + cap)`.
    Active(DenseU32Table),
    /// Permanently fallen back to `WorkerKeyState<u32>` hash/scatter mode.
    Hash,
}

impl DenseU32Mode {
    /// Returns heap bytes currently retained by the active dense table, or `0`
    /// when pending or in hash mode.
    #[inline]
    pub(crate) fn allocated_bytes(&self) -> usize {
        match self {
            Self::Active(tbl) => tbl.allocated_bytes(),
            Self::Pending | Self::Hash => 0,
        }
    }
}

/// Direct-indexed L2 accumulator array for dense `FixedU32` keys.
///
/// Maps each key `k: u32` in `[base_key, base_key + cap)` (under wrapping
/// `u32` arithmetic, supporting both unsigned and negative signed `i32`
/// ranges) directly to slot `idx = k.wrapping_sub(base_key) as usize`,
/// eliminating `FlatTagTable` hash probes and per-row key hashing.
pub struct DenseU32Table {
    /// Base `u32` key mapped to dense slot `0`.
    base_key: u32,
    /// Currently allocated dense slot count (`<= max_cap`).
    cap: usize,
    /// Maximum dense slot count permitted by the admitted grant before falling
    /// back to hash mode.
    max_cap: usize,
    /// Admitted byte budget governing both initial sizing and subsequent growth.
    grant_bytes: usize,
    /// Total rows observed so far for density-eligibility checks on growth.
    rows_seen: u64,
    /// Compact single-allocation `COUNT(*)` storage (`0` = unoccupied; non-zero
    /// = count), used when `aggs == [AggKind::CountStar]` until any count
    /// would overflow `u32::MAX`.
    counts_u32: Vec<u32>,
    /// Occupancy bitset (`cap.div_ceil(64)` words; bit `i` marks slot `i` touched).
    occupied: Vec<u64>,
    /// Flat row-major accumulator slots (`cap * num_aggs`).
    accs: Vec<AccSlot>,
    /// Number of aggregate expressions per group (`aggs.len()`).
    num_aggs: usize,
    /// `true` when any aggregate is `MinBytes`/`MaxBytes` (non-zero init state).
    has_bytes_minmax: bool,
    /// Optional memory-pool reservation continuously covering all live backing
    /// allocations (and reallocation/promotion overlaps) of this table.
    reservation: Option<MemoryReservation>,
}

impl DenseU32Table {
    /// Attempts to initialize a [`DenseU32Table`] from the first observed key
    /// slice `keys` and aggregate plan `aggs` using the default fallback grant
    /// budget, returning `None` if `keys` is empty or fails [`dense_pays`].
    #[cfg(test)]
    #[must_use]
    pub fn try_init(keys: &[u32], aggs: &[AggKind]) -> Option<Self> {
        Self::try_init_with_grant(
            keys,
            aggs,
            crate::resources::memory::UNKNOWN_POOL_FALLBACK_GRANT_BYTES,
        )
    }

    /// Attempts to initialize a [`DenseU32Table`] from `keys`, `aggs`, and an
    /// explicit admitted `grant_bytes` budget without a backing [`MemoryPool`].
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn try_init_with_grant(keys: &[u32], aggs: &[AggKind], grant_bytes: usize) -> Option<Self> {
        Self::try_init_with_grant_and_pool(keys, aggs, grant_bytes, None)
    }

    /// Chooses the dense base key and rounded slot capacity (`<= max_cap`) for
    /// `keys`, returning `None` if the key span fails [`dense_pays`] or exceeds
    /// `grant_bytes`.
    fn choose_base_and_cap(
        keys: &[u32],
        num_aggs: usize,
        grant_bytes: usize,
        max_cap: usize,
    ) -> Option<(u32, usize)> {
        let slot_bytes = num_aggs.saturating_mul(size_of::<AccSlot>());
        let mut min_u = u32::MAX;
        let mut max_u = 0u32;
        let mut min_i = i32::MAX;
        let mut max_i = i32::MIN;
        for &k in keys {
            min_u = min_u.min(k);
            max_u = max_u.max(k);
            let ki = k.cast_signed();
            min_i = min_i.min(ki);
            max_i = max_i.max(ki);
        }

        let rows = keys.len() as u64;
        let slot_bytes_u64 = slot_bytes as u64;
        let grant_u64 = grant_bytes as u64;
        let zero_span = u64::from(max_u) + 1;
        let (base_key, span) = if dense_pays(zero_span, slot_bytes_u64, rows, grant_u64) {
            // Anchor at 0 when the 0-based span pays so smaller keys in later
            // segments (e.g. RegionID = 0) never trigger a fallback.
            (0u32, zero_span)
        } else {
            let span_u = (u64::from(max_u) - u64::from(min_u)) + 1;
            let span_i = (i64::from(max_i) - i64::from(min_i)).cast_unsigned() + 1;
            let (base, span) = if span_i < span_u {
                (min_i.cast_unsigned(), span_i)
            } else {
                (min_u, span_u)
            };
            if !dense_pays(span, slot_bytes_u64, rows, grant_u64) {
                return None;
            }
            (base, span)
        };

        let needed = usize::try_from(span).ok()?;
        if needed > max_cap {
            return None;
        }
        let cap = needed
            .checked_next_power_of_two()
            .filter(|&p| p <= max_cap && dense_storage_bytes(p, num_aggs) <= grant_bytes)
            .unwrap_or(needed);
        if dense_storage_bytes(cap, num_aggs) > grant_bytes {
            return None;
        }
        Some((base_key, cap))
    }

    /// Allocates compact `u32` count storage for `COUNT(*)`-only plans after
    /// admitting exact bytes against `pool`.
    fn init_count_star_storage(
        base_key: u32,
        cap: usize,
        max_cap: usize,
        grant_bytes: usize,
        num_aggs: usize,
        pool: Option<&Arc<dyn MemoryPool>>,
    ) -> Option<Self> {
        let need_bytes = cap.saturating_mul(size_of::<u32>());
        let mut reservation =
            pool.map(|p| MemoryConsumer::new("VortexAggregateExec[dense_u32]").register(p));
        if let Some(res) = reservation.as_mut()
            && res.try_grow(need_bytes).is_err()
        {
            return None;
        }
        let mut counts_u32 = Vec::new();
        counts_u32.try_reserve_exact(cap).ok()?;
        counts_u32.resize(cap, 0);
        let actual = counts_u32.capacity().saturating_mul(size_of::<u32>());
        if let Some(res) = reservation.as_mut() {
            if actual > need_bytes && res.try_grow(actual - need_bytes).is_err() {
                return None;
            } else if actual < need_bytes {
                res.shrink(need_bytes - actual);
            }
        }
        Some(Self {
            base_key,
            cap,
            max_cap,
            grant_bytes,
            rows_seen: 0,
            counts_u32,
            occupied: Vec::new(),
            accs: Vec::new(),
            num_aggs,
            has_bytes_minmax: false,
            reservation,
        })
    }

    /// Allocates general `(occupied, accs)` storage after admitting exact
    /// bitmap and accumulator bytes against `pool`.
    fn init_general_storage(
        base_key: u32,
        cap: usize,
        max_cap: usize,
        grant_bytes: usize,
        aggs: &[AggKind],
        pool: Option<&Arc<dyn MemoryPool>>,
    ) -> Option<Self> {
        let has_bytes_minmax = aggs
            .iter()
            .any(|a| matches!(a, AggKind::MinBytes { .. } | AggKind::MaxBytes { .. }));
        let words = cap.div_ceil(64);
        let acc_len = cap.saturating_mul(aggs.len());
        let need_bytes = words
            .saturating_mul(size_of::<u64>())
            .saturating_add(acc_len.saturating_mul(size_of::<AccSlot>()));
        let mut reservation =
            pool.map(|p| MemoryConsumer::new("VortexAggregateExec[dense_u32]").register(p));
        if let Some(res) = reservation.as_mut()
            && res.try_grow(need_bytes).is_err()
        {
            return None;
        }
        let mut occupied = Vec::new();
        occupied.try_reserve_exact(words).ok()?;
        occupied.resize(words, 0);
        let mut accs = Vec::new();
        accs.try_reserve_exact(acc_len).ok()?;
        accs.resize(acc_len, AccSlot::default());
        let actual = occupied
            .capacity()
            .saturating_mul(size_of::<u64>())
            .saturating_add(accs.capacity().saturating_mul(size_of::<AccSlot>()));
        if let Some(res) = reservation.as_mut() {
            if actual > need_bytes && res.try_grow(actual - need_bytes).is_err() {
                return None;
            } else if actual < need_bytes {
                res.shrink(need_bytes - actual);
            }
        }
        Some(Self {
            base_key,
            cap,
            max_cap,
            grant_bytes,
            rows_seen: 0,
            counts_u32: Vec::new(),
            occupied,
            accs,
            num_aggs: aggs.len(),
            has_bytes_minmax,
            reservation,
        })
    }

    /// Attempts to initialize a [`DenseU32Table`] from `keys`, `aggs`, an
    /// explicit admitted `grant_bytes` budget, and an optional [`MemoryPool`].
    ///
    /// Admits exact bitmap + accumulator (or compact `u32` count) bytes against
    /// `pool` BEFORE allocating any backing vector, returning `None` with zero
    /// allocations if the pool refuses.
    #[must_use]
    pub fn try_init_with_grant_and_pool(
        keys: &[u32],
        aggs: &[AggKind],
        grant_bytes: usize,
        pool: Option<&Arc<dyn MemoryPool>>,
    ) -> Option<Self> {
        if keys.is_empty() || grant_bytes == 0 {
            return None;
        }
        let max_cap = max_dense_cap_for_grant(aggs.len(), grant_bytes);
        if max_cap == 0 {
            return None;
        }
        let (base_key, cap) = Self::choose_base_and_cap(keys, aggs.len(), grant_bytes, max_cap)?;
        if aggs.len() == 1 && matches!(aggs[0], AggKind::CountStar) {
            Self::init_count_star_storage(base_key, cap, max_cap, grant_bytes, aggs.len(), pool)
        } else {
            Self::init_general_storage(base_key, cap, max_cap, grant_bytes, aggs, pool)
        }
    }

    /// Returns bytes currently charged in this table's memory reservation.
    #[inline]
    #[must_use]
    pub(crate) fn reserved_bytes(&self) -> usize {
        self.reservation.as_ref().map_or(0, MemoryReservation::size)
    }

    /// Test hook exercising compact `counts_u32` -> `(occupied, accs)`
    /// promotion directly so stepped-OOM tests can verify simultaneous
    /// old + replacement pre-admission.
    #[cfg(test)]
    pub(crate) fn force_promote_counts_to_accs(&mut self) -> bool {
        self.promote_counts_to_accs()
    }

    /// Returns heap bytes currently retained by this dense table.
    #[inline]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.counts_u32
            .capacity()
            .saturating_mul(size_of::<u32>())
            .saturating_add(self.occupied.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.accs.capacity().saturating_mul(size_of::<AccSlot>()))
    }

    /// Promotes compact `counts_u32` storage into full `(occupied, accs)` slots
    /// if a single key's count would overflow `u32::MAX`.
    ///
    /// Admits BOTH the live `counts_u32` vector and the replacement
    /// `(occupied, accs)` vectors simultaneously BEFORE allocating, and shrinks
    /// the reservation only after dropping `counts_u32`.
    fn promote_counts_to_accs(&mut self) -> bool {
        let words = self.cap.div_ceil(64);
        let old_bytes = self.counts_u32.capacity().saturating_mul(size_of::<u32>());
        let new_bytes = words
            .saturating_mul(size_of::<u64>())
            .saturating_add(self.cap.saturating_mul(size_of::<AccSlot>()));
        let peak_bytes = old_bytes.saturating_add(new_bytes);
        if let Some(res) = self.reservation.as_mut() {
            let delta = peak_bytes.saturating_sub(res.size());
            if delta > 0 && res.try_grow(delta).is_err() {
                return false;
            }
        }
        let mut occupied = Vec::new();
        if occupied.try_reserve_exact(words).is_err() {
            if let Some(res) = self.reservation.as_mut() {
                let excess = res.size().saturating_sub(old_bytes);
                if excess > 0 {
                    res.shrink(excess);
                }
            }
            return false;
        }
        occupied.resize(words, 0);
        let mut accs = Vec::new();
        if accs.try_reserve_exact(self.cap).is_err() {
            drop(occupied);
            if let Some(res) = self.reservation.as_mut() {
                let excess = res.size().saturating_sub(old_bytes);
                if excess > 0 {
                    res.shrink(excess);
                }
            }
            return false;
        }
        accs.resize(self.cap, AccSlot::default());
        for (i, &c) in self.counts_u32.iter().enumerate() {
            if c != 0 {
                occupied[i >> 6] |= 1u64 << (i & 63);
                accs[i].lo = u64::from(c);
            }
        }
        // Drop the old compact count vector BEFORE shrinking the reservation.
        self.counts_u32 = Vec::new();
        self.occupied = occupied;
        self.accs = accs;
        let live = self.allocated_bytes();
        if let Some(res) = self.reservation.as_mut() {
            let excess = res.size().saturating_sub(live);
            if excess > 0 {
                res.shrink(excess);
            }
        }
        true
    }

    /// Shrinks the live memory reservation back down to [`Self::allocated_bytes`].
    fn shrink_reservation_to_live(&mut self) {
        let live = self.allocated_bytes();
        if let Some(res) = self.reservation.as_mut() {
            let excess = res.size().saturating_sub(live);
            if excess > 0 {
                res.shrink(excess);
            }
        }
    }

    /// Grows compact `counts_u32` storage to `candidate_cap`, admitting peak
    /// reallocation bytes before growing and reconciling afterwards.
    fn grow_counts_u32(&mut self, candidate_cap: usize) -> bool {
        let old_bytes = self.counts_u32.capacity().saturating_mul(size_of::<u32>());
        let new_bytes = candidate_cap.saturating_mul(size_of::<u32>());
        let peak_bytes = old_bytes.saturating_add(new_bytes);
        if let Some(res) = self.reservation.as_mut() {
            let delta = peak_bytes.saturating_sub(res.size());
            if delta > 0 && res.try_grow(delta).is_err() {
                return false;
            }
        }
        let add = candidate_cap.saturating_sub(self.counts_u32.len());
        if self.counts_u32.try_reserve_exact(add).is_err() {
            self.shrink_reservation_to_live();
            return false;
        }
        self.counts_u32.resize(candidate_cap, 0);
        self.cap = candidate_cap;
        self.shrink_reservation_to_live();
        true
    }

    /// Grows general `(occupied, accs)` storage to `candidate_cap`, admitting
    /// peak reallocation bytes before growing and reconciling afterwards.
    fn grow_occupied_and_accs(&mut self, candidate_cap: usize) -> bool {
        let new_words = candidate_cap.div_ceil(64);
        let new_acc_len = candidate_cap.saturating_mul(self.num_aggs);
        let old_occ = self.occupied.capacity().saturating_mul(size_of::<u64>());
        let old_acc = self.accs.capacity().saturating_mul(size_of::<AccSlot>());
        let new_occ = new_words.saturating_mul(size_of::<u64>());
        let new_acc = new_acc_len.saturating_mul(size_of::<AccSlot>());
        let peak_bytes = old_occ
            .saturating_add(new_occ)
            .saturating_add(old_acc)
            .max(new_occ.saturating_add(old_acc).saturating_add(new_acc));
        if let Some(res) = self.reservation.as_mut() {
            let delta = peak_bytes.saturating_sub(res.size());
            if delta > 0 && res.try_grow(delta).is_err() {
                return false;
            }
        }
        let add_words = new_words.saturating_sub(self.occupied.len());
        let add_accs = new_acc_len.saturating_sub(self.accs.len());
        if self.occupied.try_reserve_exact(add_words).is_err()
            || self.accs.try_reserve_exact(add_accs).is_err()
        {
            self.shrink_reservation_to_live();
            return false;
        }
        self.occupied.resize(new_words, 0);
        self.accs.resize(new_acc_len, AccSlot::default());
        self.cap = candidate_cap;
        self.shrink_reservation_to_live();
        true
    }

    /// Grows dense storage to at least `needed` slots (`<= max_cap`) using exact
    /// capacity reservation only when [`dense_pays`] still holds for the widened
    /// span and total observed rows. Admits reallocation peak bytes BEFORE
    /// growing any backing vector and reconciles afterward. Returns `false` if
    /// growth would fail density eligibility, exceed `grant_bytes`, or fail
    /// pool admission / exact allocation.
    fn grow_to(&mut self, needed: usize, rows_in_batch: u64) -> bool {
        if needed > self.max_cap {
            return false;
        }
        let slot_bytes = self.num_aggs.saturating_mul(size_of::<AccSlot>());
        let total_rows = self.rows_seen.saturating_add(rows_in_batch).max(1);
        let candidate_cap = needed
            .checked_next_power_of_two()
            .filter(|&p| {
                p <= self.max_cap
                    && dense_storage_bytes(p, self.num_aggs) <= self.grant_bytes
                    && dense_pays(
                        p as u64,
                        slot_bytes as u64,
                        total_rows,
                        self.grant_bytes as u64,
                    )
            })
            .unwrap_or(needed);
        if candidate_cap > self.max_cap
            || dense_storage_bytes(candidate_cap, self.num_aggs) > self.grant_bytes
            || !dense_pays(
                candidate_cap as u64,
                slot_bytes as u64,
                total_rows,
                self.grant_bytes as u64,
            )
        {
            return false;
        }
        if self.counts_u32.is_empty() {
            self.grow_occupied_and_accs(candidate_cap)
        } else {
            self.grow_counts_u32(candidate_cap)
        }
    }

    /// Single-pass direct accumulation for `COUNT(*)`-only plans
    /// (`aggs.len() == 1 && matches!(aggs[0], AggKind::CountStar)`), collapsing
    /// consecutive identical keys in registers before updating the dense slot.
    ///
    /// Returns the number of leading keys consumed (`keys.len()` on success, or
    /// the first index `pos` whose key fell outside the grant-governed dense
    /// domain).
    ///
    /// # Panics
    ///
    /// Panics if called on a table initialized with `num_aggs == 0`.
    pub fn ingest_count_star(&mut self, keys: &[u32]) -> usize {
        let batch_rows = keys.len() as u64;
        let mut pos = 0usize;
        while pos < keys.len() {
            let k = keys[pos];
            let off = k.wrapping_sub(self.base_key) as usize;
            if off >= self.cap && !self.grow_to(off + 1, batch_rows) {
                self.rows_seen = self.rows_seen.saturating_add(pos as u64);
                return pos;
            }
            let start = pos;
            pos += 1;
            while pos < keys.len() && keys[pos] == k {
                pos += 1;
            }
            let run = (pos - start) as u64;
            if !self.counts_u32.is_empty() {
                if let Some(next) = u32::try_from(run)
                    .ok()
                    .and_then(|r| self.counts_u32[off].checked_add(r))
                {
                    self.counts_u32[off] = next;
                    continue;
                }
                if !self.promote_counts_to_accs() {
                    self.rows_seen = self.rows_seen.saturating_add(start as u64);
                    return start;
                }
            }
            self.occupied[off >> 6] |= 1u64 << (off & 63);
            self.accs[off].lo = self.accs[off].lo.wrapping_add(run);
        }
        self.rows_seen = self.rows_seen.saturating_add(keys.len() as u64);
        keys.len()
    }

    /// Returns the total `COUNT(*)` sum accumulated across all occupied slots.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn count_star_total(&self) -> u64 {
        if self.counts_u32.is_empty() {
            self.occupied_keys()
                .map(|(idx, _)| self.accs[idx * self.num_aggs].lo)
                .sum()
        } else {
            self.counts_u32.iter().map(|&c| u64::from(c)).sum()
        }
    }

    /// Maps leading in-range `keys` to dense slot indices in `slot_indices`,
    /// marking occupancy bits (and lazily initializing `MinBytes`/`MaxBytes`
    /// slots on first touch) while bypassing range/bitset work for consecutive
    /// identical keys.
    ///
    /// Returns the number of leading keys mapped (`keys.len()` on success, or
    /// the first index `pos` whose key fell outside the grant-governed dense
    /// domain).
    ///
    /// # Panics
    ///
    /// Panics if a dense slot index exceeds `u32::MAX` or `aggs.len()` differs
    /// from `self.num_aggs`.
    pub(crate) fn prepare_slots(
        &mut self,
        keys: &[u32],
        aggs: &[AggKind],
        slot_indices: &mut Vec<u32>,
    ) -> usize {
        if !self.counts_u32.is_empty() && !self.promote_counts_to_accs() {
            return 0;
        }
        let batch_rows = keys.len() as u64;
        slot_indices.clear();
        slot_indices.reserve(keys.len());
        let mut prev: Option<(u32, u32)> = None;
        if !self.has_bytes_minmax {
            for (pos, &k) in keys.iter().enumerate() {
                if let Some((prev_k, prev_slot)) = prev
                    && prev_k == k
                {
                    slot_indices.push(prev_slot);
                    continue;
                }
                let off = k.wrapping_sub(self.base_key) as usize;
                if off >= self.cap && !self.grow_to(off + 1, batch_rows) {
                    self.rows_seen = self.rows_seen.saturating_add(pos as u64);
                    return pos;
                }
                self.occupied[off >> 6] |= 1u64 << (off & 63);
                let slot = u32::try_from(off).expect("dense slot fits in u32");
                slot_indices.push(slot);
                prev = Some((k, slot));
            }
            self.rows_seen = self.rows_seen.saturating_add(keys.len() as u64);
            return keys.len();
        }
        for (pos, &k) in keys.iter().enumerate() {
            if let Some((prev_k, prev_slot)) = prev
                && prev_k == k
            {
                slot_indices.push(prev_slot);
                continue;
            }
            let off = k.wrapping_sub(self.base_key) as usize;
            if off >= self.cap && !self.grow_to(off + 1, batch_rows) {
                self.rows_seen = self.rows_seen.saturating_add(pos as u64);
                return pos;
            }
            let word = off >> 6;
            let bit = 1u64 << (off & 63);
            if (self.occupied[word] & bit) == 0 {
                self.occupied[word] |= bit;
                let base = off * self.num_aggs;
                for (ai, kind) in aggs.iter().enumerate() {
                    if matches!(kind, AggKind::MinBytes { .. } | AggKind::MaxBytes { .. }) {
                        self.accs[base + ai] = AccSlot::init(kind);
                    }
                }
            }
            let slot = u32::try_from(off).expect("dense slot fits in u32");
            slot_indices.push(slot);
            prev = Some((k, slot));
        }
        self.rows_seen = self.rows_seen.saturating_add(keys.len() as u64);
        keys.len()
    }

    /// Accumulates all non-distinct aggregates in `aggs` for `slot_indices`
    /// directly from Vortex `Primitive`, `Dict`, and `Constant` columns where
    /// possible, returning a `Vec<usize>` of any aggregate indices that require
    /// fallback via [`ResolvedSegment`].
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if primitive dictionary
    /// decoding or FastLanes code unpacking fails.
    ///
    /// # Panics
    ///
    /// Panics if any slot index in `slot_indices` is out of bounds for
    /// `self.accs` or if any selected row index is out of bounds for `seg`.
    pub(crate) fn update_direct_aggs(
        &mut self,
        aggs: &[AggKind],
        seg: &DecodedSegment,
        slot_indices: &[u32],
        selection: RowSelection<'_>,
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<Vec<usize>> {
        update_direct_aggs_slice(
            &mut self.accs,
            self.num_aggs,
            aggs,
            seg,
            slot_indices,
            selection,
            scratch,
        )
    }

    /// Updates fallback aggregates `fallback_aggs` from an already-resolved
    /// [`ResolvedSegment`] view.
    pub(crate) fn update_fallback_aggs(
        &mut self,
        fallback_aggs: &[usize],
        aggs: &[AggKind],
        resolved: ResolvedSegment<'_>,
        slot_indices: &[u32],
        selection: RowSelection<'_>,
        store: &StrStore<'_>,
    ) {
        let num_aggs = self.num_aggs;
        let row_indices = selection.prefix_slice(slot_indices.len());
        for &agg_idx in fallback_aggs {
            let kind = &aggs[agg_idx];
            let col = resolved.col_for_agg(agg_idx);
            AccSlot::update_l2_single_agg_from_resolved(
                &mut self.accs,
                (num_aggs, agg_idx, kind),
                col,
                slot_indices,
                row_indices,
                store,
            );
        }
    }

    /// Visits occupied slots in key order for both admission and publication.
    fn occupied_keys(&self) -> impl Iterator<Item = (usize, u32)> + '_ {
        self.occupied
            .iter()
            .enumerate()
            .flat_map(move |(word_idx, &word)| {
                let mut bits = word;
                std::iter::from_fn(move || {
                    if bits == 0 {
                        return None;
                    }
                    let idx = (word_idx << 6) | bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    Some((
                        idx,
                        self.base_key
                            .wrapping_add(u32::try_from(idx).expect("dense index fits in u32")),
                    ))
                })
            })
    }

    /// Borrows the dense source until every destination has been admitted.
    pub(crate) fn flush_into_parts(&self, state: &mut WorkerKeyState<u32>) {
        let plan = state.partition_plan();
        if !self.counts_u32.is_empty() {
            let Some((_charge, mut by_part)) = state.flush_directory(
                self.counts_u32
                    .iter()
                    .enumerate()
                    .filter(|&(_, &c)| c != 0)
                    .map(|(idx, _)| {
                        self.base_key
                            .wrapping_add(u32::try_from(idx).expect("dense index fits in u32"))
                            .hash_fixed()
                    }),
            ) else {
                return;
            };
            for (idx, &c) in self.counts_u32.iter().enumerate() {
                if c != 0 {
                    let key = self
                        .base_key
                        .wrapping_add(u32::try_from(idx).expect("dense index fits in u32"));
                    let part = &mut by_part[plan.partition_for_hash(key.hash_fixed())];
                    part.keys.push(key);
                    part.accs.push(AccSlot {
                        lo: u64::from(c),
                        hi: 0,
                    });
                }
            }
            state.push_flushed_parts(by_part);
            return;
        }
        let Some((_charge, mut by_part)) =
            state.flush_directory(self.occupied_keys().map(|(_, key)| key.hash_fixed()))
        else {
            return;
        };
        for (idx, key) in self.occupied_keys() {
            let part = &mut by_part[plan.partition_for_hash(key.hash_fixed())];
            part.keys.push(key);
            let base = idx * self.num_aggs;
            part.accs
                .extend_from_slice(&self.accs[base..base + self.num_aggs]);
        }
        state.push_flushed_parts(by_part);
    }
}

/// Accumulates all non-distinct aggregates in `aggs` for `slot_indices` into
/// any row-major [`AccSlot`] slice `accs` (shared by [`DenseU32Table`] and
/// [`WorkerKeyState`]'s bounded L2 hash table) directly from Vortex
/// `Primitive`, `Dict`, and `Constant` columns where possible.
///
/// Returns the indices of any aggregates in `aggs` that require fallback via
/// [`ResolvedSegment`].
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if primitive dictionary
/// decoding or FastLanes code unpacking fails.
///
/// # Panics
///
/// Panics if any slot index `s` in `slot_indices` satisfies
/// `(s as usize + 1) * num_aggs > accs.len()`, or if any selected row index in
/// `selection` is out of bounds for `seg`.
pub(crate) fn update_direct_aggs_slice(
    accs: &mut [AccSlot],
    num_aggs: usize,
    aggs: &[AggKind],
    seg: &DecodedSegment,
    slot_indices: &[u32],
    selection: RowSelection<'_>,
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<Vec<usize>> {
    let row_indices = selection.prefix_slice(slot_indices.len());
    if row_indices.is_none()
        && let Some((
            count_idx,
            avg_idx,
            VortexColumn::Dict {
                codes,
                codes_validity,
                values,
                offset,
                ..
            },
        )) = fused_count_avg_dict_pair(aggs, seg)
    {
        let cached = scratch.dict_cache.get_or_decode_prim(values, scratch.ctx)?;
        if update_count_avg_dict_fused(
            accs,
            (num_aggs, count_idx, avg_idx),
            (
                codes,
                codes_validity,
                *offset,
                &cached.values,
                &cached.validity,
            ),
            slot_indices,
            scratch.ctx,
        )? {
            return Ok(Vec::new());
        }
    }
    let mut fallback_aggs = Vec::new();
    for (agg_idx, kind) in aggs.iter().enumerate() {
        let handled = update_single_agg_direct(
            accs,
            (num_aggs, agg_idx, kind),
            seg,
            slot_indices,
            row_indices,
            scratch,
        )?;
        if !handled {
            fallback_aggs.push(agg_idx);
        }
    }
    Ok(fallback_aggs)
}

/// Recognizes the two-aggregate shape `{COUNT(*), AVG(dict)}` (either order)
/// whose `AVG` argument is an uncompacted [`VortexColumn::Dict`], returning
/// `(count_idx, avg_idx, dict_column)` so both can be folded in one traversal.
///
/// # Panics
///
/// Panics if an `AVG` `proj_col` is out of bounds for `seg.columns`.
fn fused_count_avg_dict_pair<'a>(
    aggs: &[AggKind],
    seg: &'a DecodedSegment,
) -> Option<(usize, usize, &'a VortexColumn)> {
    let [a, b] = aggs else {
        return None;
    };
    let (count_idx, avg_idx, proj_col) = match (a, b) {
        (AggKind::CountStar, AggKind::Avg { proj_col, .. }) => (0, 1, *proj_col),
        (AggKind::Avg { proj_col, .. }, AggKind::CountStar) => (1, 0, *proj_col),
        _ => return None,
    };
    let col = &seg.columns[proj_col];
    matches!(
        col,
        VortexColumn::Dict {
            compacted: None,
            ..
        }
    )
    .then_some((count_idx, avg_idx, col))
}

/// Largest integer magnitude below which `f64` addition of integral values is
/// exact (`2^53`).
const F64_EXACT_INT_LIMIT: f64 = 9_007_199_254_740_992.0;

/// Folds `run_len` identical samples `f` into an `AVG` slot, multiplying once
/// when every partial sum is an exactly representable integer and otherwise
/// replaying the samples one by one so the result is bit-identical to
/// sequential accumulation.
#[inline]
fn update_avg_run(slot: &mut AccSlot, f: f64, run_len: u64) {
    if run_len == 1 {
        slot.update_avg_f64(f);
        return;
    }
    let prev = if slot.hi == 0 {
        0.0
    } else {
        f64::from_bits(slot.lo)
    };
    let add = f * run_len as f64;
    if f.fract() == 0.0 && prev.fract() == 0.0 && prev.abs() + add.abs() <= F64_EXACT_INT_LIMIT {
        slot.lo = (prev + add).to_bits();
        slot.hi = slot.hi.wrapping_add(run_len);
    } else {
        for _ in 0..run_len {
            slot.update_avg_f64(f);
        }
    }
}

/// Single-pass `COUNT(*)` + `AVG(dict)` accumulation state: tracks the current
/// slot's `COUNT(*)` and `AVG` accumulators in registers and coalesces
/// consecutive identical non-null dictionary codes into one run.
struct CountAvgFold {
    /// Slot index currently held in registers.
    cur_s: u32,
    /// Flat `accs` index of the current slot's `COUNT(*)` accumulator.
    count_idx: usize,
    /// Flat `accs` index of the current slot's `AVG` accumulator.
    avg_idx: usize,
    /// Rows seen for the current slot not yet written to `accs`.
    count: u64,
    /// Register copy of the current slot's `AVG` accumulator.
    avg: AccSlot,
    /// Pending coalesced `(code, value, run_len)` not yet folded into `avg`.
    pending: Option<(usize, f64, u64)>,
}

impl CountAvgFold {
    /// Starts a fold positioned on `first_s`.
    ///
    /// # Panics
    ///
    /// Panics if `first_s` addresses beyond `accs`.
    fn new(accs: &[AccSlot], layout: (usize, usize, usize), first_s: u32) -> Self {
        let (num_aggs, count_idx, avg_idx) = layout;
        let base = (first_s as usize) * num_aggs;
        Self {
            cur_s: first_s,
            count_idx: base + count_idx,
            avg_idx: base + avg_idx,
            count: 0,
            avg: accs[base + avg_idx],
            pending: None,
        }
    }

    /// Applies the pending coalesced `AVG` run to the register accumulator.
    #[inline]
    fn flush_run(&mut self) {
        if let Some((_, f, run)) = self.pending.take() {
            update_avg_run(&mut self.avg, f, run);
        }
    }

    /// Writes the register state of the current slot back into `accs`.
    ///
    /// # Panics
    ///
    /// Panics if the current slot addresses beyond `accs`.
    #[inline]
    fn write_back(&mut self, accs: &mut [AccSlot]) {
        self.flush_run();
        accs[self.count_idx].lo = accs[self.count_idx].lo.wrapping_add(self.count);
        accs[self.avg_idx] = self.avg;
        self.count = 0;
    }

    /// Records one row in slot `s`; `sample` is `Some((code, value))` when the
    /// row contributes a non-null `AVG` sample.
    ///
    /// # Panics
    ///
    /// Panics if `s` addresses beyond `accs`.
    #[inline]
    fn push(
        &mut self,
        accs: &mut [AccSlot],
        layout: (usize, usize, usize),
        s: u32,
        sample: Option<(usize, f64)>,
    ) {
        if s != self.cur_s {
            self.write_back(accs);
            let (num_aggs, count_idx, avg_idx) = layout;
            let base = (s as usize) * num_aggs;
            self.cur_s = s;
            self.count_idx = base + count_idx;
            self.avg_idx = base + avg_idx;
            self.avg = accs[self.avg_idx];
        }
        self.count += 1;
        if let Some((code, f)) = sample {
            match &mut self.pending {
                Some((c, _, run)) if *c == code => *run += 1,
                _ => {
                    self.flush_run();
                    self.pending = Some((code, f, 1));
                }
            }
        }
    }
}

/// Fused `COUNT(*)` + `AVG(dict)` accumulation: walks `(slot, dict code)` once,
/// updating both aggregates per `AccSlot` touch and coalescing consecutive
/// identical `(slot, code)` runs, while keeping `COUNT(*)` over all rows
/// separate from the non-null `AVG` denominator.
///
/// Returns `Ok(false)` (touching nothing) when the dictionary value type is
/// not numeric.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if FastLanes dictionary
/// code unpacking fails.
///
/// # Panics
///
/// Panics if any slot index is out of bounds for `accs`, or if a decoded
/// dictionary code is out of bounds for `dict_vals`.
fn update_count_avg_dict_fused(
    accs: &mut [AccSlot],
    layout: (usize, usize, usize),
    dict: (
        &super::super::vector::DictCodes,
        &vortex::mask::Mask,
        usize,
        &PrimitiveArray,
        &vortex::mask::Mask,
    ),
    slot_indices: &[u32],
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<bool> {
    let (codes, codes_validity, offset, dict_vals, vals_validity) = dict;
    let Some(&first_s) = slot_indices.first() else {
        return Ok(true);
    };
    let codes_all_valid = codes_validity.all_true();
    let vals_all_valid = vals_validity.all_true();
    macro_rules! fold {
        ($dv:expr, $to_f64:expr) => {{
            let dv = $dv;
            let mut fold = CountAvgFold::new(accs, layout, first_s);
            visit_dict_codes(codes, offset, slot_indices.len(), ctx, |r, code| {
                let sample = if (codes_all_valid || codes_validity.value(offset + r))
                    && (vals_all_valid || vals_validity.value(code))
                {
                    ($to_f64)(dv[code]).map(|f| (code, f))
                } else {
                    None
                };
                fold.push(accs, layout, slot_indices[r], sample);
            })?;
            fold.write_back(accs);
            Ok(true)
        }};
    }
    match dict_vals.ptype() {
        PType::I16 => fold!(dict_vals.as_slice::<i16>(), |v| Some(f64::from(v))),
        PType::I32 => fold!(dict_vals.as_slice::<i32>(), |v| Some(f64::from(v))),
        PType::I64 => fold!(dict_vals.as_slice::<i64>(), |v: i64| v.to_f64()),
        PType::U16 => fold!(dict_vals.as_slice::<u16>(), |v| Some(f64::from(v))),
        PType::U32 => fold!(dict_vals.as_slice::<u32>(), |v| Some(f64::from(v))),
        PType::U64 => fold!(dict_vals.as_slice::<u64>(), |v: u64| v.to_f64()),
        PType::F32 => fold!(dict_vals.as_slice::<f32>(), |v| Some(f64::from(v))),
        PType::F64 => fold!(dict_vals.as_slice::<f64>(), Some),
        _ => Ok(false),
    }
}

/// Accumulates one non-null count run across `slot_indices`, folding
/// consecutive identical slot indices in a register before writing once per run.
///
/// # Panics
///
/// Panics if any slot index `s` in `slot_indices` satisfies
/// `(s as usize) * num_aggs + agg_idx >= accs.len()`.
#[inline]
fn update_count_runs(accs: &mut [AccSlot], num_aggs: usize, agg_idx: usize, slot_indices: &[u32]) {
    let Some(&first_s) = slot_indices.first() else {
        return;
    };
    let mut cur_s = first_s;
    let mut run_len = 1u64;
    for &s in &slot_indices[1..] {
        if s == cur_s {
            run_len += 1;
        } else {
            let idx = (cur_s as usize) * num_aggs + agg_idx;
            accs[idx].lo = accs[idx].lo.wrapping_add(run_len);
            cur_s = s;
            run_len = 1;
        }
    }
    let idx = (cur_s as usize) * num_aggs + agg_idx;
    accs[idx].lo = accs[idx].lo.wrapping_add(run_len);
}

/// Dispatches direct `SUM` accumulation over `col` (`Primitive` or `Dict`),
/// returning `Ok(false)` when `col` must fall back to [`ResolvedSegment`].
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if primitive dictionary
/// decoding or FastLanes code unpacking fails.
fn update_sum_direct(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    output_type: &DataType,
    col_len: (&VortexColumn, usize),
    rows: (&[u32], Option<&[u32]>),
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<bool> {
    let (col, seg_len) = col_len;
    let (slot_indices, row_indices) = rows;
    match col {
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            ..
        } if validity.all_true() => Ok(update_sum_prim(
            accs,
            agg_pos,
            output_type,
            (array, *offset, seg_len),
            rows,
        )),
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            compacted: None,
            offset,
            ..
        } if row_indices.is_none() => {
            let cached = scratch.dict_cache.get_or_decode_prim(values, scratch.ctx)?;
            update_sum_dict(
                accs,
                agg_pos,
                output_type,
                (
                    codes,
                    codes_validity,
                    *offset,
                    &cached.values,
                    &cached.validity,
                ),
                slot_indices,
                scratch.ctx,
            )
        }
        _ => Ok(false),
    }
}

/// Dispatches direct `AVG` accumulation over `col` (`Primitive` or `Dict`),
/// returning `Ok(false)` when `col` must fall back to [`ResolvedSegment`].
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if primitive dictionary
/// decoding or FastLanes code unpacking fails.
fn update_avg_direct(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    col_len: (&VortexColumn, usize),
    rows: (&[u32], Option<&[u32]>),
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<bool> {
    let (col, seg_len) = col_len;
    let (slot_indices, row_indices) = rows;
    match col {
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            ..
        } if validity.all_true() => Ok(update_avg_prim(
            accs,
            agg_pos,
            (array, *offset, seg_len),
            rows,
        )),
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            compacted: None,
            offset,
            ..
        } => {
            let cached = scratch.dict_cache.get_or_decode_prim(values, scratch.ctx)?;
            update_avg_dict(
                accs,
                agg_pos,
                (
                    codes,
                    codes_validity,
                    *offset,
                    &cached.values,
                    &cached.validity,
                ),
                slot_indices,
                row_indices,
                scratch.ctx,
            )
        }
        _ => Ok(false),
    }
}

/// Attempts direct zero-copy columnar accumulation of one aggregate into `accs`,
/// returning `Ok(true)` when handled directly or `Ok(false)` when caller should
/// fall back to [`ResolvedSegment`].
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if primitive dictionary
/// decoding or FastLanes code unpacking fails.
///
/// # Panics
///
/// Panics if any slot index `s` in `slot_indices` satisfies
/// `(s as usize) * num_aggs + agg_idx >= accs.len()`, or if `proj_col` / row
/// indices are out of bounds for `seg`.
fn update_single_agg_direct(
    accs: &mut [AccSlot],
    agg_layout: (usize, usize, &AggKind),
    seg: &DecodedSegment,
    slot_indices: &[u32],
    row_indices: Option<&[u32]>,
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<bool> {
    let (num_aggs, agg_idx, kind) = agg_layout;
    match kind {
        AggKind::CountStar => {
            update_count_runs(accs, num_aggs, agg_idx, slot_indices);
            Ok(true)
        }
        AggKind::Count { proj_col, .. } => match &seg.columns[*proj_col] {
            VortexColumn::Primitive { validity, .. }
            | VortexColumn::PackedPrimitive { validity, .. }
                if validity.all_true() =>
            {
                update_count_runs(accs, num_aggs, agg_idx, slot_indices);
                Ok(true)
            }
            VortexColumn::Constant { scalar, .. } => {
                if !scalar.is_null() {
                    update_count_runs(accs, num_aggs, agg_idx, slot_indices);
                }
                Ok(true)
            }
            _ => Ok(false),
        },
        AggKind::Sum {
            proj_col,
            output_type,
            ..
        } => update_sum_direct(
            accs,
            (num_aggs, agg_idx),
            output_type,
            (&seg.columns[*proj_col], seg.len),
            (slot_indices, row_indices),
            scratch,
        ),
        AggKind::Avg { proj_col, .. } => update_avg_direct(
            accs,
            (num_aggs, agg_idx),
            (&seg.columns[*proj_col], seg.len),
            (slot_indices, row_indices),
            scratch,
        ),
        AggKind::Min {
            proj_col,
            data_type,
            ..
        }
        | AggKind::Max {
            proj_col,
            data_type,
            ..
        } => {
            let is_min = matches!(kind, AggKind::Min { .. });
            match &seg.columns[*proj_col] {
                VortexColumn::Primitive {
                    array,
                    validity,
                    offset,
                    ..
                } if validity.all_true() => Ok(update_minmax_prim(
                    accs,
                    (num_aggs, agg_idx),
                    (data_type, is_min),
                    (array, *offset, seg.len),
                    (slot_indices, row_indices),
                )),
                _ => Ok(false),
            }
        }
        AggKind::MinBytes { .. } | AggKind::MaxBytes { .. } => Ok(false),
    }
}

/// Applies `update` to each `(acc_slot, raw_val)` over a non-null primitive
/// slice `vals` for either dense (`0..slot_indices.len()`) or selected rows,
/// caching the active [`AccSlot`] in registers across consecutive identical
/// slot indices to avoid repeated memory traffic on sorted/clustered runs.
#[inline]
fn apply_prim_slice<T: Copy>(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    rows: (&[u32], Option<&[u32]>),
    vals: &[T],
    mut update: impl FnMut(&mut AccSlot, T),
) {
    let (num_aggs, agg_idx) = agg_pos;
    let (slot_indices, row_indices) = rows;
    let Some(&first_s) = slot_indices.first() else {
        return;
    };
    let mut cur_s = first_s;
    let mut cur_idx = (cur_s as usize) * num_aggs + agg_idx;
    let mut local_slot = accs[cur_idx];
    if let Some(selected) = row_indices {
        for (&s, &r) in slot_indices.iter().zip(selected.iter()) {
            if s != cur_s {
                accs[cur_idx] = local_slot;
                cur_s = s;
                cur_idx = (s as usize) * num_aggs + agg_idx;
                local_slot = accs[cur_idx];
            }
            update(&mut local_slot, vals[r as usize]);
        }
    } else {
        for (&s, &v) in slot_indices.iter().zip(vals.iter()) {
            if s != cur_s {
                accs[cur_idx] = local_slot;
                cur_s = s;
                cur_idx = (s as usize) * num_aggs + agg_idx;
                local_slot = accs[cur_idx];
            }
            update(&mut local_slot, v);
        }
    }
    accs[cur_idx] = local_slot;
}

/// Direct signed `SUM` accumulation over a non-null integer [`PrimitiveArray`]
/// slice, widening values to `i64`.
fn update_sum_prim_i64(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    prim: (&PrimitiveArray, usize, usize),
    rows: (&[u32], Option<&[u32]>),
) -> bool {
    let (array, offset, len) = prim;
    let end = offset + len;
    match array.ptype() {
        PType::I8 => {
            let vals = &array.as_slice::<i8>()[offset..end];
            apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                s.update_sum_i64(i64::from(v));
            });
            true
        }
        PType::I16 => {
            let vals = &array.as_slice::<i16>()[offset..end];
            apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                s.update_sum_i64(i64::from(v));
            });
            true
        }
        PType::I32 => {
            let vals = &array.as_slice::<i32>()[offset..end];
            apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                s.update_sum_i64(i64::from(v));
            });
            true
        }
        PType::I64 => {
            let vals = &array.as_slice::<i64>()[offset..end];
            apply_prim_slice(accs, agg_pos, rows, vals, AccSlot::update_sum_i64);
            true
        }
        PType::U8 => {
            let vals = &array.as_slice::<u8>()[offset..end];
            apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                s.update_sum_i64(i64::from(v));
            });
            true
        }
        PType::U16 => {
            let vals = &array.as_slice::<u16>()[offset..end];
            apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                s.update_sum_i64(i64::from(v));
            });
            true
        }
        PType::U32 => {
            let vals = &array.as_slice::<u32>()[offset..end];
            apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                s.update_sum_i64(i64::from(v));
            });
            true
        }
        _ => false,
    }
}

/// Direct `SUM` accumulation over a non-null [`PrimitiveArray`] slice.
///
/// # Panics
///
/// Panics if any slot index in `rows.0` is out of bounds for `accs` or if any
/// row index in `rows.1` (or `offset..offset + len`) is out of bounds for `prim`.
fn update_sum_prim(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    output_type: &DataType,
    prim: (&PrimitiveArray, usize, usize),
    rows: (&[u32], Option<&[u32]>),
) -> bool {
    let (array, offset, len) = prim;
    let end = offset + len;
    match output_type {
        DataType::Float32 | DataType::Float64 => match array.ptype() {
            PType::F64 => {
                let vals = &array.as_slice::<f64>()[offset..end];
                apply_prim_slice(accs, agg_pos, rows, vals, AccSlot::update_sum_f64);
                true
            }
            PType::F32 => {
                let vals = &array.as_slice::<f32>()[offset..end];
                apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                    s.update_sum_f64(f64::from(v));
                });
                true
            }
            _ => false,
        },
        DataType::UInt64 => match array.ptype() {
            PType::U8 => {
                let vals = &array.as_slice::<u8>()[offset..end];
                apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                    s.update_sum_u64(u64::from(v));
                });
                true
            }
            PType::U16 => {
                let vals = &array.as_slice::<u16>()[offset..end];
                apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                    s.update_sum_u64(u64::from(v));
                });
                true
            }
            PType::U32 => {
                let vals = &array.as_slice::<u32>()[offset..end];
                apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                    s.update_sum_u64(u64::from(v));
                });
                true
            }
            PType::U64 => {
                let vals = &array.as_slice::<u64>()[offset..end];
                apply_prim_slice(accs, agg_pos, rows, vals, AccSlot::update_sum_u64);
                true
            }
            _ => false,
        },
        _ => update_sum_prim_i64(accs, agg_pos, prim, rows),
    }
}

/// Folds a typed dictionary-values slice through `codes` into `accs` for `SUM`
/// accumulation, caching the active [`AccSlot`] across consecutive identical
/// slot indices.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if FastLanes dictionary
/// code unpacking fails.
fn fold_sum_dict_typed<V: Copy>(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    dict: (
        &super::super::vector::DictCodes,
        &vortex::mask::Mask,
        usize,
        &[V],
        &vortex::mask::Mask,
    ),
    slot_indices: &[u32],
    ctx: &mut vortex::array::ExecutionCtx,
    mut apply: impl FnMut(&mut AccSlot, V),
) -> DataFusionResult<bool> {
    let (num_aggs, agg_idx) = agg_pos;
    let (codes, codes_validity, offset, dv, vals_validity) = dict;
    let Some(&first_s) = slot_indices.first() else {
        return Ok(true);
    };
    let count = slot_indices.len();
    let codes_all_valid = codes_validity.all_true();
    let vals_all_valid = vals_validity.all_true();
    let mut cur_s = first_s;
    let mut cur_idx = (cur_s as usize) * num_aggs + agg_idx;
    let mut local_slot = accs[cur_idx];
    if codes_all_valid && vals_all_valid {
        visit_dict_codes(codes, offset, count, ctx, |r, code| {
            let s = slot_indices[r];
            if s != cur_s {
                accs[cur_idx] = local_slot;
                cur_s = s;
                cur_idx = (s as usize) * num_aggs + agg_idx;
                local_slot = accs[cur_idx];
            }
            apply(&mut local_slot, dv[code]);
        })?;
    } else {
        visit_dict_codes(codes, offset, count, ctx, |r, code| {
            if (codes_all_valid || codes_validity.value(offset + r))
                && (vals_all_valid || vals_validity.value(code))
            {
                let s = slot_indices[r];
                if s != cur_s {
                    accs[cur_idx] = local_slot;
                    cur_s = s;
                    cur_idx = (s as usize) * num_aggs + agg_idx;
                    local_slot = accs[cur_idx];
                }
                apply(&mut local_slot, dv[code]);
            }
        })?;
    }
    accs[cur_idx] = local_slot;
    Ok(true)
}

/// Direct signed `SUM` accumulation over a dictionary-encoded integer column.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if FastLanes dictionary
/// code unpacking fails.
fn update_sum_dict_signed(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    dict: (
        &super::super::vector::DictCodes,
        &vortex::mask::Mask,
        usize,
        &PrimitiveArray,
        &vortex::mask::Mask,
    ),
    slot_indices: &[u32],
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<bool> {
    let (codes, cv, off, dict_vals, vv) = dict;
    match dict_vals.ptype() {
        PType::I16 => fold_sum_dict_typed(
            accs,
            agg_pos,
            (codes, cv, off, dict_vals.as_slice::<i16>(), vv),
            slot_indices,
            ctx,
            |s, v| s.update_sum_i64(i64::from(v)),
        ),
        PType::I32 => fold_sum_dict_typed(
            accs,
            agg_pos,
            (codes, cv, off, dict_vals.as_slice::<i32>(), vv),
            slot_indices,
            ctx,
            |s, v| s.update_sum_i64(i64::from(v)),
        ),
        PType::I64 => fold_sum_dict_typed(
            accs,
            agg_pos,
            (codes, cv, off, dict_vals.as_slice::<i64>(), vv),
            slot_indices,
            ctx,
            AccSlot::update_sum_i64,
        ),
        _ => Ok(false),
    }
}

/// Direct `SUM` accumulation over a dictionary-encoded primitive column
/// (including nullable codes or nullable dictionary values), preserving
/// per-code folding without expanding a row-level primitive lane.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if FastLanes dictionary
/// code unpacking fails.
///
/// # Panics
///
/// Panics if any slot index in `slot_indices` is out of bounds for `accs` or if
/// a decoded dictionary code is out of bounds for `dict_vals`.
fn update_sum_dict(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    output_type: &DataType,
    dict: (
        &super::super::vector::DictCodes,
        &vortex::mask::Mask,
        usize,
        &PrimitiveArray,
        &vortex::mask::Mask,
    ),
    slot_indices: &[u32],
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<bool> {
    let (codes, cv, off, dict_vals, vv) = dict;
    match output_type {
        DataType::Float32 | DataType::Float64 => match dict_vals.ptype() {
            PType::F64 => fold_sum_dict_typed(
                accs,
                agg_pos,
                (codes, cv, off, dict_vals.as_slice::<f64>(), vv),
                slot_indices,
                ctx,
                AccSlot::update_sum_f64,
            ),
            PType::F32 => fold_sum_dict_typed(
                accs,
                agg_pos,
                (codes, cv, off, dict_vals.as_slice::<f32>(), vv),
                slot_indices,
                ctx,
                |s, v| s.update_sum_f64(f64::from(v)),
            ),
            _ => Ok(false),
        },
        DataType::UInt64 => match dict_vals.ptype() {
            PType::U32 => fold_sum_dict_typed(
                accs,
                agg_pos,
                (codes, cv, off, dict_vals.as_slice::<u32>(), vv),
                slot_indices,
                ctx,
                |s, v| s.update_sum_u64(u64::from(v)),
            ),
            PType::U64 => fold_sum_dict_typed(
                accs,
                agg_pos,
                (codes, cv, off, dict_vals.as_slice::<u64>(), vv),
                slot_indices,
                ctx,
                AccSlot::update_sum_u64,
            ),
            _ => Ok(false),
        },
        _ => update_sum_dict_signed(accs, agg_pos, dict, slot_indices, ctx),
    }
}

/// Direct `AVG` accumulation over a non-null [`PrimitiveArray`] slice.
///
/// # Panics
///
/// Panics if any slot index in `rows.0` is out of bounds for `accs` or if any
/// row index in `rows.1` (or `offset..offset + len`) is out of bounds for `prim`.
fn update_avg_prim(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    prim: (&PrimitiveArray, usize, usize),
    rows: (&[u32], Option<&[u32]>),
) -> bool {
    let (array, offset, len) = prim;
    let end = offset + len;
    match array.ptype() {
        PType::I8 => {
            let vals = &array.as_slice::<i8>()[offset..end];
            apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                s.update_avg_f64(f64::from(v));
            });
            true
        }
        PType::I16 => {
            let vals = &array.as_slice::<i16>()[offset..end];
            apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                s.update_avg_f64(f64::from(v));
            });
            true
        }
        PType::I32 => {
            let vals = &array.as_slice::<i32>()[offset..end];
            apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                s.update_avg_f64(f64::from(v));
            });
            true
        }
        PType::I64 => {
            let vals = &array.as_slice::<i64>()[offset..end];
            apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                if let Some(f) = v.to_f64() {
                    s.update_avg_f64(f);
                }
            });
            true
        }
        PType::U8 => {
            let vals = &array.as_slice::<u8>()[offset..end];
            apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                s.update_avg_f64(f64::from(v));
            });
            true
        }
        PType::U16 => {
            let vals = &array.as_slice::<u16>()[offset..end];
            apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                s.update_avg_f64(f64::from(v));
            });
            true
        }
        PType::U32 => {
            let vals = &array.as_slice::<u32>()[offset..end];
            apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                s.update_avg_f64(f64::from(v));
            });
            true
        }
        PType::U64 => {
            let vals = &array.as_slice::<u64>()[offset..end];
            apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                if let Some(f) = v.to_f64() {
                    s.update_avg_f64(f);
                }
            });
            true
        }
        PType::F32 => {
            let vals = &array.as_slice::<f32>()[offset..end];
            apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                s.update_avg_f64(f64::from(v));
            });
            true
        }
        PType::F64 => {
            let vals = &array.as_slice::<f64>()[offset..end];
            apply_prim_slice(accs, agg_pos, rows, vals, AccSlot::update_avg_f64);
            true
        }
        PType::F16 => false,
    }
}

/// Folds selected rows of a typed dictionary code/value pair into `AVG`
/// accumulator slots, caching the active [`AccSlot`] across identical slots.
#[inline]
fn fold_avg_dict_selected_codes<V: Copy, C: Copy>(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    dict_slice: (&[V], &vortex::mask::Mask),
    code_slice: (&[C], &vortex::mask::Mask, usize),
    rows: (&[u32], &[u32]),
    as_usize: impl Fn(C) -> usize,
    to_f64: impl Fn(V) -> Option<f64>,
) {
    let (num_aggs, agg_idx) = agg_pos;
    let (dv, vals_validity) = dict_slice;
    let (cs, codes_validity, offset) = code_slice;
    let (slot_indices, selected) = rows;
    let Some(&first_s) = slot_indices.first() else {
        return;
    };
    let codes_all_valid = codes_validity.all_true();
    let vals_all_valid = vals_validity.all_true();
    let mut cur_s = first_s;
    let mut cur_idx = (cur_s as usize) * num_aggs + agg_idx;
    let mut local_slot = accs[cur_idx];
    if codes_all_valid && vals_all_valid {
        for (&s, &r) in slot_indices.iter().zip(selected.iter()) {
            if s != cur_s {
                accs[cur_idx] = local_slot;
                cur_s = s;
                cur_idx = (s as usize) * num_aggs + agg_idx;
                local_slot = accs[cur_idx];
            }
            let code = as_usize(cs[offset + r as usize]);
            if let Some(f) = to_f64(dv[code]) {
                local_slot.update_avg_f64(f);
            }
        }
    } else {
        for (&s, &r) in slot_indices.iter().zip(selected.iter()) {
            let row_idx = offset + r as usize;
            if !codes_all_valid && !codes_validity.value(row_idx) {
                continue;
            }
            let code = as_usize(cs[row_idx]);
            if !vals_all_valid && !vals_validity.value(code) {
                continue;
            }
            if let Some(f) = to_f64(dv[code]) {
                if s != cur_s {
                    accs[cur_idx] = local_slot;
                    cur_s = s;
                    cur_idx = (s as usize) * num_aggs + agg_idx;
                    local_slot = accs[cur_idx];
                }
                local_slot.update_avg_f64(f);
            }
        }
    }
    accs[cur_idx] = local_slot;
}

/// Dispatches selected-row dictionary `AVG` folding over primitive `u8`/`u16`/`u32`
/// dictionary codes.
fn fold_avg_dict_selected<V: Copy>(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    dict_slice: (&[V], &vortex::mask::Mask),
    code_prim: (&PrimitiveArray, &vortex::mask::Mask, usize),
    rows: (&[u32], &[u32]),
    to_f64: impl Fn(V) -> Option<f64>,
) -> bool {
    let (prim, codes_validity, offset) = code_prim;
    match prim.ptype() {
        PType::U8 => {
            fold_avg_dict_selected_codes(
                accs,
                agg_pos,
                dict_slice,
                (prim.as_slice::<u8>(), codes_validity, offset),
                rows,
                usize::from,
                to_f64,
            );
            true
        }
        PType::U16 => {
            fold_avg_dict_selected_codes(
                accs,
                agg_pos,
                dict_slice,
                (prim.as_slice::<u16>(), codes_validity, offset),
                rows,
                usize::from,
                to_f64,
            );
            true
        }
        PType::U32 => {
            fold_avg_dict_selected_codes(
                accs,
                agg_pos,
                dict_slice,
                (prim.as_slice::<u32>(), codes_validity, offset),
                rows,
                |c| c as usize,
                to_f64,
            );
            true
        }
        _ => false,
    }
}

/// Selected-row `AVG` accumulation over a primitive-coded dictionary column.
fn update_avg_dict_selected(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    dict: (
        &PrimitiveArray,
        &vortex::mask::Mask,
        usize,
        &PrimitiveArray,
        &vortex::mask::Mask,
    ),
    rows: (&[u32], &[u32]),
) -> bool {
    let (code_prim, codes_validity, offset, dict_vals, vals_validity) = dict;
    let code_spec = (code_prim, codes_validity, offset);
    match dict_vals.ptype() {
        PType::I16 => fold_avg_dict_selected(
            accs,
            agg_pos,
            (dict_vals.as_slice::<i16>(), vals_validity),
            code_spec,
            rows,
            |v| Some(f64::from(v)),
        ),
        PType::I32 => fold_avg_dict_selected(
            accs,
            agg_pos,
            (dict_vals.as_slice::<i32>(), vals_validity),
            code_spec,
            rows,
            |v| Some(f64::from(v)),
        ),
        PType::I64 => fold_avg_dict_selected(
            accs,
            agg_pos,
            (dict_vals.as_slice::<i64>(), vals_validity),
            code_spec,
            rows,
            |v| v.to_f64(),
        ),
        PType::U16 => fold_avg_dict_selected(
            accs,
            agg_pos,
            (dict_vals.as_slice::<u16>(), vals_validity),
            code_spec,
            rows,
            |v| Some(f64::from(v)),
        ),
        PType::U32 => fold_avg_dict_selected(
            accs,
            agg_pos,
            (dict_vals.as_slice::<u32>(), vals_validity),
            code_spec,
            rows,
            |v| Some(f64::from(v)),
        ),
        PType::U64 => fold_avg_dict_selected(
            accs,
            agg_pos,
            (dict_vals.as_slice::<u64>(), vals_validity),
            code_spec,
            rows,
            |v| v.to_f64(),
        ),
        PType::F32 => fold_avg_dict_selected(
            accs,
            agg_pos,
            (dict_vals.as_slice::<f32>(), vals_validity),
            code_spec,
            rows,
            |v| Some(f64::from(v)),
        ),
        PType::F64 => fold_avg_dict_selected(
            accs,
            agg_pos,
            (dict_vals.as_slice::<f64>(), vals_validity),
            code_spec,
            rows,
            Some,
        ),
        _ => false,
    }
}

/// Folds dense rows of a typed dictionary slice into `AVG` accumulator slots.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if FastLanes dictionary
/// code unpacking fails.
fn fold_avg_dict_dense<V: Copy>(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    dict: (
        &super::super::vector::DictCodes,
        &vortex::mask::Mask,
        usize,
        &[V],
        &vortex::mask::Mask,
    ),
    slot_indices: &[u32],
    ctx: &mut vortex::array::ExecutionCtx,
    to_f64: impl Fn(V) -> Option<f64>,
) -> DataFusionResult<bool> {
    let (num_aggs, agg_idx) = agg_pos;
    let (codes, codes_validity, offset, dv, vals_validity) = dict;
    let Some(&first_s) = slot_indices.first() else {
        return Ok(true);
    };
    let count = slot_indices.len();
    let codes_all_valid = codes_validity.all_true();
    let vals_all_valid = vals_validity.all_true();
    let mut cur_s = first_s;
    let mut cur_idx = (cur_s as usize) * num_aggs + agg_idx;
    let mut local_slot = accs[cur_idx];
    if codes_all_valid && vals_all_valid {
        visit_dict_codes(codes, offset, count, ctx, |r, code| {
            let s = slot_indices[r];
            if s != cur_s {
                accs[cur_idx] = local_slot;
                cur_s = s;
                cur_idx = (s as usize) * num_aggs + agg_idx;
                local_slot = accs[cur_idx];
            }
            if let Some(f) = to_f64(dv[code]) {
                local_slot.update_avg_f64(f);
            }
        })?;
    } else {
        visit_dict_codes(codes, offset, count, ctx, |r, code| {
            if (codes_all_valid || codes_validity.value(offset + r))
                && (vals_all_valid || vals_validity.value(code))
                && let Some(f) = to_f64(dv[code])
            {
                let s = slot_indices[r];
                if s != cur_s {
                    accs[cur_idx] = local_slot;
                    cur_s = s;
                    cur_idx = (s as usize) * num_aggs + agg_idx;
                    local_slot = accs[cur_idx];
                }
                local_slot.update_avg_f64(f);
            }
        })?;
    }
    accs[cur_idx] = local_slot;
    Ok(true)
}

/// Dense-row `AVG` accumulation over unsigned/float dictionary value types.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if FastLanes dictionary
/// code unpacking fails.
fn update_avg_dict_dense_unsigned_or_float(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    dict: (
        &super::super::vector::DictCodes,
        &vortex::mask::Mask,
        usize,
        &PrimitiveArray,
        &vortex::mask::Mask,
    ),
    slot_indices: &[u32],
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<bool> {
    let (codes, cv, off, dict_vals, vv) = dict;
    match dict_vals.ptype() {
        PType::U16 => fold_avg_dict_dense(
            accs,
            agg_pos,
            (codes, cv, off, dict_vals.as_slice::<u16>(), vv),
            slot_indices,
            ctx,
            |v| Some(f64::from(v)),
        ),
        PType::U32 => fold_avg_dict_dense(
            accs,
            agg_pos,
            (codes, cv, off, dict_vals.as_slice::<u32>(), vv),
            slot_indices,
            ctx,
            |v| Some(f64::from(v)),
        ),
        PType::U64 => fold_avg_dict_dense(
            accs,
            agg_pos,
            (codes, cv, off, dict_vals.as_slice::<u64>(), vv),
            slot_indices,
            ctx,
            |v| v.to_f64(),
        ),
        PType::F32 => fold_avg_dict_dense(
            accs,
            agg_pos,
            (codes, cv, off, dict_vals.as_slice::<f32>(), vv),
            slot_indices,
            ctx,
            |v| Some(f64::from(v)),
        ),
        PType::F64 => fold_avg_dict_dense(
            accs,
            agg_pos,
            (codes, cv, off, dict_vals.as_slice::<f64>(), vv),
            slot_indices,
            ctx,
            Some,
        ),
        _ => Ok(false),
    }
}

/// Direct `AVG` accumulation over a dictionary-encoded primitive column
/// (such as dictionary-evaluated `character_length(URL)` / `octet_length(URL)`),
/// preserving per-code folding (including nullable codes or nullable dictionary
/// values) without expanding a row-level `f64` lane.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if FastLanes dictionary
/// code unpacking fails.
///
/// # Panics
///
/// Panics if any slot index in `slot_indices` is out of bounds for `accs`, if
/// any selected row index is out of bounds for `codes`, or if a decoded
/// dictionary code is out of bounds for `dict_vals`.
fn update_avg_dict(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    dict: (
        &super::super::vector::DictCodes,
        &vortex::mask::Mask,
        usize,
        &PrimitiveArray,
        &vortex::mask::Mask,
    ),
    slot_indices: &[u32],
    row_indices: Option<&[u32]>,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<bool> {
    let (codes, cv, off, dict_vals, vv) = dict;
    if let Some(rows) = row_indices {
        let super::super::vector::DictCodes::Primitive(code_prim) = codes.as_unwrapped() else {
            return Ok(false);
        };
        return Ok(update_avg_dict_selected(
            accs,
            agg_pos,
            (code_prim, cv, off, dict_vals, vv),
            (slot_indices, rows),
        ));
    }
    match dict_vals.ptype() {
        PType::I16 => fold_avg_dict_dense(
            accs,
            agg_pos,
            (codes, cv, off, dict_vals.as_slice::<i16>(), vv),
            slot_indices,
            ctx,
            |v| Some(f64::from(v)),
        ),
        PType::I32 => fold_avg_dict_dense(
            accs,
            agg_pos,
            (codes, cv, off, dict_vals.as_slice::<i32>(), vv),
            slot_indices,
            ctx,
            |v| Some(f64::from(v)),
        ),
        PType::I64 => fold_avg_dict_dense(
            accs,
            agg_pos,
            (codes, cv, off, dict_vals.as_slice::<i64>(), vv),
            slot_indices,
            ctx,
            |v| v.to_f64(),
        ),
        _ => update_avg_dict_dense_unsigned_or_float(accs, agg_pos, dict, slot_indices, ctx),
    }
}

/// Direct `MIN`/`MAX` accumulation over a non-null [`PrimitiveArray`] slice.
///
/// # Panics
///
/// Panics if any slot index in `rows.0` is out of bounds for `accs` or if any
/// row index in `rows.1` (or `offset..offset + len`) is out of bounds for `prim`.
fn update_minmax_prim(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    minmax: (&DataType, bool),
    prim: (&PrimitiveArray, usize, usize),
    rows: (&[u32], Option<&[u32]>),
) -> bool {
    let (data_type, is_min) = minmax;
    let (array, offset, len) = prim;
    let end = offset + len;
    match data_type {
        DataType::Float32 | DataType::Float64 => match array.ptype() {
            PType::F64 => {
                let vals = &array.as_slice::<f64>()[offset..end];
                apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                    s.update_minmax_f64(v, is_min);
                });
                true
            }
            PType::F32 => {
                let vals = &array.as_slice::<f32>()[offset..end];
                apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                    s.update_minmax_f64(f64::from(v), is_min);
                });
                true
            }
            _ => false,
        },
        DataType::UInt64 => match array.ptype() {
            PType::U64 => {
                let vals = &array.as_slice::<u64>()[offset..end];
                apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                    s.update_minmax_u64(v, is_min);
                });
                true
            }
            _ => false,
        },
        _ => match array.ptype() {
            PType::I16 => {
                let vals = &array.as_slice::<i16>()[offset..end];
                apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                    s.update_minmax_i64(i64::from(v), is_min);
                });
                true
            }
            PType::I32 => {
                let vals = &array.as_slice::<i32>()[offset..end];
                apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                    s.update_minmax_i64(i64::from(v), is_min);
                });
                true
            }
            PType::I64 => {
                let vals = &array.as_slice::<i64>()[offset..end];
                apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                    s.update_minmax_i64(v, is_min);
                });
                true
            }
            PType::U32 => {
                let vals = &array.as_slice::<u32>()[offset..end];
                apply_prim_slice(accs, agg_pos, rows, vals, |s, v| {
                    s.update_minmax_i64(i64::from(v), is_min);
                });
                true
            }
            _ => false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::DenseU32Table;
    use crate::oracle::vortex_engine::agg_state::AggKind;

    #[test]
    fn dense_u32_eligibility_uses_span_rows_and_grant() {
        let aggs = [AggKind::CountStar];
        let sparse = [0u32, 5_000_000];
        assert!(
            DenseU32Table::try_init_with_grant(&sparse, &aggs, 2 << 20).is_none(),
            "sparse wide span must reject dense u32 table"
        );
        let dense: Vec<u32> = (100..2_148u32).collect();
        let mut table = DenseU32Table::try_init_with_grant(&dense, &aggs, 2 << 20)
            .expect("dense span within grant must be accepted");
        assert_eq!(table.ingest_count_star(&dense), dense.len());
    }
}
