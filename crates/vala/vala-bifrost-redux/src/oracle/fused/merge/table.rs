//! Reusable merge hash table with fixed-size prefetch-ring probing and full
//! [`super::TrackedReservation`] accounting for fused `COUNT(DISTINCT)` +
//! ordinary rider aggregation.

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::physical_expr_common::binary_view_map::{FlatTagTable, prefetch_slice_element};
use tokio_util::sync::CancellationToken;

use crate::oracle::fused::distinct::{
    DistinctScalar, DistinctValue, accumulate_vec_realloc_peak, push_admitted_vec_with,
};
use crate::oracle::fused::memory::estimate_flat_tag_table_bytes;

use super::{
    ByteArena, MergeGroupKey, MergedGroup, PartitionMergeContext, RiderChunk, RiderKind,
    RiderState, SubSplitFilter, TrackedReservation, flat_tag_table_next_growth_peak, table_hash,
};

/// Software prefetch lookahead distance for merge hash probes.
const PREFETCH_DIST: usize = 8;

/// Maximum non-negative `i64` group key indexed directly by
/// [`MergeTable::dense_int_slots`] during integrated owner folding (`64 KiB`,
/// L2-resident).
const MERGE_DENSE_INT_LIMIT: usize = 16_384;

/// Sentinel stored in [`MergeTable::dense_int_slots`] for unresolved slots.
const MERGE_DENSE_UNRESOLVED: u32 = u32::MAX;

/// Extracts a small non-negative integer group index (`0..MERGE_DENSE_INT_LIMIT`)
/// from a monomorphized [`MergeGroupKey`] with zero runtime overhead for
/// non-integer key types.
#[inline]
fn small_nonneg_int_key<K: MergeGroupKey>(key: K) -> Option<usize> {
    let any = &key as &dyn std::any::Any;
    let val = if let Some(&super::Int32GroupKey(v)) = any.downcast_ref::<super::Int32GroupKey>() {
        i64::from(v?)
    } else if let Some(&super::Int64GroupKey(v)) = any.downcast_ref::<super::Int64GroupKey>() {
        v?
    } else if let Some(&super::FusedGroupKey::Int64(v)) = any.downcast_ref::<super::FusedGroupKey>()
    {
        v?
    } else {
        return None;
    };
    let idx = usize::try_from(val).ok()?;
    (idx < MERGE_DENSE_INT_LIMIT).then_some(idx)
}

/// Reusable merge hash table mapping group keys to dense per-group rider
/// accumulators and `COUNT(DISTINCT)` states.
pub struct MergeTable<K: MergeGroupKey> {
    /// Open-addressed 1-hop tag table mapping rotated key hashes to dense slots.
    table: FlatTagTable<u32>,
    /// Dense group keys indexed by group slot.
    keys: Vec<K>,
    /// Cached 64-bit hashes indexed by group slot (populated when `K::STORES_HASH`).
    hashes: Vec<u64>,
    /// Flat row-major rider states (`keys.len() * num_riders`).
    riders: Vec<RiderState>,
    /// Flat row-major distinct counts (`keys.len() * num_distincts`).
    distinct_counts: Vec<u64>,
    /// Flat row-major deduplicated distinct value lists (`keys.len() * num_distincts`)
    /// populated only in `Partial` mode.
    distinct_values: Vec<Vec<DistinctScalar>>,
    /// Number of ordinary rider aggregates per group.
    num_riders: usize,
    /// Number of `COUNT(DISTINCT)` aggregates per group.
    num_distincts: usize,
    /// Whether this table collects per-group deduplicated value lists (`Partial` mode).
    collect_distinct_values: bool,
    /// Incremental heap byte total for inner `distinct_values` vectors and
    /// their [`DistinctScalar`] payloads, keeping [`Self::allocated_bytes`]
    /// `O(1)`.
    distinct_val_bytes: usize,
    /// One-slot MRU cache `(key, slot)` avoiding repeated probes for
    /// consecutive surviving pairs belonging to the same group.
    last_slot: Option<(K, usize)>,
    /// Lazily pre-admitted dense direct-index lookup for small non-negative
    /// integer group keys (`0..MERGE_DENSE_INT_LIMIT`), eliminating hash
    /// probes during integrated owner folding.
    dense_int_slots: Vec<u32>,
    /// Sticky flag preventing repeated reservation attempts if the pool refuses
    /// lazy `dense_int_slots` admission.
    dense_int_failed: bool,
    /// Count of post-dedup group re-probes (always `0` on direct/serial
    /// integrated owner folding; incremented only by parallel sub-bucket merge).
    #[cfg(test)]
    post_dedup_group_reprobes: usize,
    /// Count of actual post-dedup group-table lookups executed against this
    /// table across [`Self::find_slot`], [`Self::try_fold_distinct_one`],
    /// [`Self::try_fold_distinct_value`], and [`Self::record_post_dedup_probe`].
    #[cfg(test)]
    group_table_lookups: AtomicUsize,
    /// Number of times retained [`FlatTagTable`] control storage was actually
    /// cleared on a non-empty table (tests only).
    #[cfg(test)]
    control_clears: usize,
}

#[cfg(test)]
thread_local! {
    /// Counts actual insertions requiring replacement of an owner allocation.
    pub(super) static GROUP_GROWTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl<K: MergeGroupKey> MergeTable<K> {
    /// Counts the per-group spine and copied vectors allocated when draining a leaf.
    fn output_width(num_riders: usize, num_distincts: usize, partial: bool) -> usize {
        size_of::<MergedGroup<K>>()
            .saturating_add(num_riders.saturating_mul(size_of::<RiderState>()))
            .saturating_add(num_distincts.saturating_mul(size_of::<u64>()))
            .saturating_add(if partial {
                num_distincts.saturating_mul(size_of::<Vec<DistinctScalar>>())
            } else {
                0
            })
    }

    /// Returns the peak table and drain bytes for a proposed group count.
    pub(in crate::oracle::fused) fn working_bytes(
        n: usize,
        riders: usize,
        distincts: usize,
        partial: bool,
    ) -> usize {
        Self::estimate_capacity_bytes(n, riders, distincts, partial)
            .saturating_add(n.saturating_mul(Self::output_width(riders, distincts, partial)))
    }

    /// Estimates heap bytes required by [`Self::with_capacity`] so callers can
    /// reserve memory against the query pool before allocating.
    #[must_use]
    pub fn estimate_capacity_bytes(
        cap: usize,
        num_riders: usize,
        num_distincts: usize,
        collect_distinct_values: bool,
    ) -> usize {
        let table_est = estimate_flat_tag_table_bytes(cap);
        let key_bytes = cap.saturating_mul(size_of::<K>());
        let hash_bytes = if K::STORES_HASH {
            cap.saturating_mul(size_of::<u64>())
        } else {
            0
        };
        let rider_bytes = cap
            .saturating_mul(num_riders)
            .saturating_mul(size_of::<RiderState>());
        let distinct_count_bytes = cap
            .saturating_mul(num_distincts)
            .saturating_mul(size_of::<u64>());
        let distinct_val_bytes = if collect_distinct_values {
            cap.saturating_mul(num_distincts)
                .saturating_mul(size_of::<Vec<DistinctScalar>>())
        } else {
            0
        };
        table_est
            .saturating_add(key_bytes)
            .saturating_add(hash_bytes)
            .saturating_add(rider_bytes)
            .saturating_add(distinct_count_bytes)
            .saturating_add(distinct_val_bytes)
    }

    /// Computes the largest group capacity whose total table and SoA column
    /// backing ([`Self::estimate_capacity_bytes`]) fits within `budget_bytes`
    /// using actual physical key, hash, rider, and distinct column widths.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn max_groups_for_bytes(
        budget_bytes: usize,
        num_riders: usize,
        num_distincts: usize,
        collect_distinct_values: bool,
    ) -> usize {
        let row_w = size_of::<K>()
            .saturating_add(if K::STORES_HASH { size_of::<u64>() } else { 0 })
            .saturating_add(num_riders.saturating_mul(size_of::<RiderState>()))
            .saturating_add(num_distincts.saturating_mul(size_of::<u64>()))
            .saturating_add(if collect_distinct_values {
                num_distincts.saturating_mul(size_of::<Vec<DistinctScalar>>())
            } else {
                0
            })
            .max(1);
        let mut lo = 0usize;
        let mut hi = budget_bytes / row_w;
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            if Self::estimate_capacity_bytes(
                mid,
                num_riders,
                num_distincts,
                collect_distinct_values,
            ) <= budget_bytes
            {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        lo
    }

    /// Returns a borrowed slice of all finalized group keys in dense slot order
    /// without allocating per-group output vectors.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub fn keys(&self) -> &[K] {
        &self.keys
    }

    /// Returns the `COUNT(DISTINCT)` total for `(slot, distinct_idx)` directly
    /// from the flat backing array without allocating.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub fn distinct_count(&self, slot: usize, distinct_idx: usize) -> u64 {
        self.distinct_counts[slot * self.num_distincts + distinct_idx]
    }

    /// Borrows the rider accumulator states for `slot` directly from the flat
    /// backing array without allocating.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub fn riders_for(&self, slot: usize) -> &[RiderState] {
        let start = slot * self.num_riders;
        &self.riders[start..start + self.num_riders]
    }

    /// Creates a [`MergeTable`] pre-allocated for `cap` groups.
    #[must_use]
    pub fn with_capacity(
        cap: usize,
        rider_kinds: &[RiderKind],
        num_distincts: usize,
        collect_distinct_values: bool,
    ) -> Self {
        let num_riders = rider_kinds.len();
        Self {
            table: FlatTagTable::with_capacity(cap),
            keys: Vec::with_capacity(cap),
            hashes: if K::STORES_HASH {
                Vec::with_capacity(cap)
            } else {
                Vec::new()
            },
            riders: Vec::with_capacity(cap.saturating_mul(num_riders)),
            distinct_counts: Vec::with_capacity(cap.saturating_mul(num_distincts)),
            distinct_values: if collect_distinct_values {
                Vec::with_capacity(cap.saturating_mul(num_distincts))
            } else {
                Vec::new()
            },
            num_riders,
            num_distincts,
            collect_distinct_values,
            distinct_val_bytes: 0,
            last_slot: None,
            dense_int_slots: Vec::new(),
            dense_int_failed: false,
            #[cfg(test)]
            post_dedup_group_reprobes: 0,
            #[cfg(test)]
            group_table_lookups: AtomicUsize::new(0),
            #[cfg(test)]
            control_clears: 0,
        }
    }

    /// Clears all entries while retaining heap allocations for reuse across
    /// radix sub-buckets and partitions, skipping control-byte and dense-slot
    /// clears when the table is already empty.
    pub fn clear(&mut self) {
        if self.keys.is_empty() {
            debug_assert!(self.table.is_empty());
            self.distinct_val_bytes = 0;
            self.last_slot = None;
            return;
        }
        #[cfg(test)]
        {
            self.control_clears = self.control_clears.saturating_add(1);
        }
        self.table.clear();
        self.keys.clear();
        self.hashes.clear();
        self.riders.clear();
        self.distinct_counts.clear();
        self.distinct_values.clear();
        self.distinct_val_bytes = 0;
        self.last_slot = None;
        self.dense_int_slots.fill(MERGE_DENSE_UNRESOLVED);
    }

    /// Returns the number of times retained control storage was actually
    /// cleared on a non-empty table (tests only).
    #[cfg(test)]
    #[must_use]
    pub(in crate::oracle::fused) const fn control_clears(&self) -> usize {
        self.control_clears
    }

    /// Returns the number of post-dedup group re-probes recorded on this table.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn post_dedup_group_reprobes(&self) -> usize {
        self.post_dedup_group_reprobes
    }

    /// Returns the total number of actual post-dedup group-table lookups
    /// recorded on this table across [`Self::find_slot`],
    /// [`Self::try_fold_distinct_one`], [`Self::try_fold_distinct_value`], and
    /// [`Self::record_post_dedup_probe`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn group_table_lookups(&self) -> usize {
        self.group_table_lookups.load(AtomicOrdering::Relaxed)
    }

    /// Records a post-dedup group probe outcome: increments
    /// `group_table_lookups` unconditionally for every probe, and increments
    /// `post_dedup_group_reprobes` whenever a post-dedup fold call probes an
    /// already-present group in [`MergeTable`].
    #[cfg(test)]
    #[inline]
    pub(crate) fn record_post_dedup_probe(&mut self, inserted: bool) {
        self.group_table_lookups
            .fetch_add(1, AtomicOrdering::Relaxed);
        if !inserted {
            self.post_dedup_group_reprobes = self.post_dedup_group_reprobes.saturating_add(1);
        }
    }

    /// Returns the number of groups currently in this table.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// Returns `true` when this table contains zero groups.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Resolves an existing `key` to its dense group slot without mutating
    /// `self` (`Sync`-safe for read-only parallel sub-bucket folding), checking
    /// `dense_int_slots` before probing [`FlatTagTable`] with exact equality.
    #[inline]
    #[must_use]
    pub(crate) fn find_slot(
        &self,
        key: K,
        arena: &ByteArena,
        hasher: &LocalByteHasher,
    ) -> Option<usize> {
        #[cfg(test)]
        {
            self.group_table_lookups
                .fetch_add(1, AtomicOrdering::Relaxed);
        }
        if !self.dense_int_slots.is_empty()
            && let Some(dense_idx) = small_nonneg_int_key(key)
        {
            let cached = self.dense_int_slots[dense_idx];
            if cached != MERGE_DENSE_UNRESOLVED {
                return Some(cached as usize);
            }
        }
        let hash = key.hash_key(arena, hasher);
        let th = table_hash(hash);
        let keys_ref: &[K] = &self.keys;
        let hashes_ref: &[u64] = &self.hashes;
        let found = if K::STORES_HASH {
            self.table.find(th, |&slot| {
                let s = slot as usize;
                hashes_ref[s] == hash && keys_ref[s].eq_key(key, arena)
            })
        } else {
            self.table
                .find(th, |&slot| keys_ref[slot as usize].eq_key(key, arena))
        };
        found.map(|&s| s as usize)
    }

    /// Returns `true` when this table's column layout matches the requested
    /// rider count, distinct count, and `Partial` value-collection mode.
    #[inline]
    #[must_use]
    pub(in crate::oracle::fused) const fn matches_layout(
        &self,
        num_riders: usize,
        num_distincts: usize,
        collect_distinct_values: bool,
    ) -> bool {
        self.num_riders == num_riders
            && self.num_distincts == num_distincts
            && self.collect_distinct_values == collect_distinct_values
    }

    /// Returns the allocated key-slot capacity of this table.
    #[inline]
    #[must_use]
    pub(in crate::oracle::fused) fn keys_capacity(&self) -> usize {
        self.keys.capacity()
    }

    /// Estimates heap bytes currently retained by this table and its key,
    /// rider, and distinct storage vectors in `O(1)`.
    #[inline]
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        self.table
            .allocation_size()
            .saturating_add(self.keys.capacity().saturating_mul(size_of::<K>()))
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(
                self.riders
                    .capacity()
                    .saturating_mul(size_of::<RiderState>()),
            )
            .saturating_add(
                self.distinct_counts
                    .capacity()
                    .saturating_mul(size_of::<u64>()),
            )
            .saturating_add(
                self.distinct_values
                    .capacity()
                    .saturating_mul(size_of::<Vec<DistinctScalar>>()),
            )
            .saturating_add(self.distinct_val_bytes)
            .saturating_add(
                self.dense_int_slots
                    .capacity()
                    .saturating_mul(size_of::<u32>()),
            )
    }

    /// Estimates the exact transient peak bytes above [`Self::allocated_bytes`]
    /// if inserting one new group triggers `FlatTagTable::grow` or sequential
    /// geometric resizing of any flat storage vector, capturing simultaneous
    /// `old + next` buffer overlap while each container reallocates. Returns
    /// `0` on the steady-state fast path when spare capacity exists.
    #[inline]
    pub(in crate::oracle::fused) fn next_insert_peak_growth_bytes(&self) -> usize {
        let mut running_net = 0usize;
        let mut peak_delta = 0usize;
        let table_peak = flat_tag_table_next_growth_peak(&self.table);
        if table_peak > 0 {
            let old_table = self.table.allocation_size();
            peak_delta = table_peak;
            running_net = table_peak.saturating_sub(old_table);
        }
        accumulate_vec_realloc_peak(&self.keys, 1, &mut running_net, &mut peak_delta);
        if K::STORES_HASH {
            accumulate_vec_realloc_peak(&self.hashes, 1, &mut running_net, &mut peak_delta);
        }
        accumulate_vec_realloc_peak(
            &self.riders,
            self.num_riders,
            &mut running_net,
            &mut peak_delta,
        );
        accumulate_vec_realloc_peak(
            &self.distinct_counts,
            self.num_distincts,
            &mut running_net,
            &mut peak_delta,
        );
        if self.collect_distinct_values {
            accumulate_vec_realloc_peak(
                &self.distinct_values,
                self.num_distincts,
                &mut running_net,
                &mut peak_delta,
            );
        }
        peak_delta
    }

    /// Probes or inserts `(key, hash)`, strictly pre-admitting any
    /// `FlatTagTable` replacement peak and independent vector growth against
    /// `tracked` BEFORE mutating state (and probing first at capacity
    /// boundaries so duplicate keys never trigger false OOM).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new group
    /// exceeds the query memory pool; `self` remains unchanged on refusal.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in a single partition exceeds
    /// `u32::MAX`.
    #[inline]
    pub fn try_probe_or_insert(
        &mut self,
        key: K,
        hash: u64,
        ctx: &PartitionMergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<(usize, bool)> {
        let rider_kinds = ctx.rider_kinds;
        let arena = ctx.arena;
        let hasher = ctx.hasher;
        let th = table_hash(hash);
        let total_peak = self.next_insert_peak_growth_bytes();
        if total_peak > 0 {
            let keys_ref: &[K] = &self.keys;
            let hashes_ref: &[u64] = &self.hashes;
            let found = if K::STORES_HASH {
                self.table.find(th, |&slot| {
                    let s = slot as usize;
                    hashes_ref[s] == hash && keys_ref[s].eq_key(key, arena)
                })
            } else {
                self.table
                    .find(th, |&slot| keys_ref[slot as usize].eq_key(key, arena))
            };
            if let Some(&existing) = found {
                return Ok((existing as usize, false));
            }
            #[cfg(test)]
            GROUP_GROWTH.set(GROUP_GROWTH.get() + 1);
            tracked.try_grow_to(
                base_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(total_peak),
            )?;
        }

        let next_idx = u32::try_from(self.keys.len()).expect("partition groups fit in u32");
        let keys_ref: &[K] = &self.keys;
        let hashes_ref: &[u64] = &self.hashes;
        let (&mut idx, inserted) = if K::STORES_HASH {
            self.table.get_or_insert_with(
                th,
                |&slot| {
                    let s = slot as usize;
                    hashes_ref[s] == hash && keys_ref[s].eq_key(key, arena)
                },
                |&slot| table_hash(hashes_ref[slot as usize]),
                || next_idx,
            )
        } else {
            self.table.get_or_insert_with(
                th,
                |&slot| keys_ref[slot as usize].eq_key(key, arena),
                |&slot| table_hash(keys_ref[slot as usize].hash_key(arena, hasher)),
                || next_idx,
            )
        };
        if inserted {
            self.keys.push(key);
            if K::STORES_HASH {
                self.hashes.push(hash);
            }
            if total_peak > 0 {
                if !rider_kinds.is_empty() {
                    self.riders.reserve(rider_kinds.len());
                }
                if self.num_distincts > 0 {
                    self.distinct_counts.reserve(self.num_distincts);
                }
            }
            for kind in rider_kinds {
                self.riders.push(RiderState::for_kind(kind));
            }
            self.distinct_counts
                .resize(self.distinct_counts.len() + self.num_distincts, 0);
            if self.collect_distinct_values && self.num_distincts > 0 {
                if total_peak > 0 {
                    self.distinct_values.reserve(self.num_distincts);
                }
                for _ in 0..self.num_distincts {
                    self.distinct_values.push(Vec::new());
                }
            }
            if !self.dense_int_slots.is_empty()
                && let Some(dense_idx) = small_nonneg_int_key(key)
            {
                self.dense_int_slots[dense_idx] = idx;
            }
            if total_peak > 0 {
                tracked.sync_exact(base_bytes.saturating_add(self.allocated_bytes()))?;
            }
        }
        Ok((idx as usize, inserted))
    }

    /// Folds one newly deduplicated `(key, distinct_val)` survivor directly
    /// into `self`'s group state in `Single`/`Final` mode without any
    /// intermediate group table or post-dedup group re-probing.
    ///
    /// Uses the 1-slot MRU cache and lazy `O(1)` dense integer slot index when
    /// applicable, falling back to [`Self::try_probe_or_insert`] with exact
    /// equality verification otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new group
    /// exceeds the query memory pool.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in one partition exceeds
    /// `u32::MAX`.
    #[inline]
    pub(crate) fn try_fold_distinct_one(
        &mut self,
        key: K,
        distinct_idx: usize,
        ctx: &PartitionMergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        let arena = ctx.arena;
        let hasher = ctx.hasher;
        #[cfg(test)]
        {
            self.group_table_lookups
                .fetch_add(1, AtomicOrdering::Relaxed);
        }
        if let Some((last_k, last_slot)) = self.last_slot
            && last_k.eq_key(key, arena)
        {
            self.add_distinct_count(last_slot, distinct_idx, 1);
            return Ok(());
        }

        if let Some(dense_idx) = small_nonneg_int_key(key) {
            if self.dense_int_slots.is_empty() && !self.dense_int_failed && self.keys.len() >= 64 {
                let dense_bytes = MERGE_DENSE_INT_LIMIT.saturating_mul(size_of::<u32>());
                if tracked
                    .try_grow_to(
                        base_bytes
                            .saturating_add(self.allocated_bytes())
                            .saturating_add(dense_bytes),
                    )
                    .is_ok()
                {
                    let mut dense = vec![MERGE_DENSE_UNRESOLVED; MERGE_DENSE_INT_LIMIT];
                    for (existing_slot, &existing_k) in self.keys.iter().enumerate() {
                        if let Some(ei) = small_nonneg_int_key(existing_k) {
                            dense[ei] =
                                u32::try_from(existing_slot).expect("partition groups fit in u32");
                        }
                    }
                    self.dense_int_slots = dense;
                } else {
                    self.dense_int_failed = true;
                }
            }
            if !self.dense_int_slots.is_empty() {
                let cached = self.dense_int_slots[dense_idx];
                if cached != MERGE_DENSE_UNRESOLVED {
                    let slot = cached as usize;
                    self.add_distinct_count(slot, distinct_idx, 1);
                    self.last_slot = Some((key, slot));
                    return Ok(());
                }
            }
        }

        let h = key.hash_key(arena, hasher);
        let (slot, _) = self.try_probe_or_insert(key, h, ctx, tracked, base_bytes)?;
        self.add_distinct_count(slot, distinct_idx, 1);
        self.last_slot = Some((key, slot));
        Ok(())
    }

    /// Folds one newly deduplicated `(key, scalar)` survivor directly into
    /// `self`'s group state in `Partial` mode without any intermediate group
    /// table or post-dedup group re-probing.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new group
    /// or appending `val` exceeds the query memory pool.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in one partition exceeds
    /// `u32::MAX` or `distinct_idx >= self.num_distincts`.
    #[inline]
    pub(crate) fn try_fold_distinct_value(
        &mut self,
        key: K,
        distinct_idx: usize,
        val: impl DistinctValue,
        ctx: &PartitionMergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        let arena = ctx.arena;
        let hasher = ctx.hasher;
        #[cfg(test)]
        {
            self.group_table_lookups
                .fetch_add(1, AtomicOrdering::Relaxed);
        }
        let slot = if let Some((last_k, last_slot)) = self.last_slot
            && last_k.eq_key(key, arena)
        {
            last_slot
        } else if let Some(dense_idx) = small_nonneg_int_key(key)
            && !self.dense_int_slots.is_empty()
            && self.dense_int_slots[dense_idx] != MERGE_DENSE_UNRESOLVED
        {
            let s = self.dense_int_slots[dense_idx] as usize;
            self.last_slot = Some((key, s));
            s
        } else {
            let h = key.hash_key(arena, hasher);
            let (s, _) = self.try_probe_or_insert(key, h, ctx, tracked, base_bytes)?;
            self.last_slot = Some((key, s));
            s
        };
        self.try_add_distinct_value(
            slot,
            distinct_idx,
            (val.scalar_extra_heap_bytes(arena), || val.to_scalar(arena)),
            tracked,
            base_bytes,
        )
    }

    /// Merges one [`RiderChunk`] into `self` using a zero-allocation
    /// `[u64; PREFETCH_DIST]` hash ring buffer, strict pre-admission before
    /// table/vector growth, and bounded cancellation polling every 4,096 rows.
    ///
    /// Every row in `chunk` creates its group if absent and updates every rider
    /// accumulator, preserving exact rider multiplicity even when the row's
    /// distinct key is repeated or `NULL`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation
    /// hits the query pool limit or [`DataFusionError::Execution`] on
    /// cancellation.
    pub(crate) fn merge_rider_chunk(
        &mut self,
        chunk: &RiderChunk<K>,
        ctx: &PartitionMergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        prev_alloc: &mut usize,
    ) -> DataFusionResult<()> {
        let arena = ctx.arena;
        let hasher = ctx.hasher;
        let keys = &chunk.keys;
        let len = keys.len();
        if len == 0 {
            return Ok(());
        }
        let num_riders = self.num_riders;
        let mut ring = [0u64; PREFETCH_DIST];
        let prime = len.min(PREFETCH_DIST);
        for (slot_i, &k) in keys[..prime].iter().enumerate() {
            let h = k.hash_key(arena, hasher);
            ring[slot_i] = h;
            self.table.prefetch(table_hash(h));
        }

        for i in 0..len {
            if i.is_multiple_of(4_096) && ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let h = ring[i % PREFETCH_DIST];
            let ahead = i + PREFETCH_DIST;
            if ahead < len {
                let ah = keys[ahead].hash_key(arena, hasher);
                ring[ahead % PREFETCH_DIST] = ah;
                self.table.prefetch(table_hash(ah));
                prefetch_slice_element(keys, ahead);
            }
            let (slot, _inserted) =
                self.try_probe_or_insert(keys[i], h, ctx, tracked, base_bytes)?;
            if num_riders > 0 {
                let dst_base = slot * num_riders;
                let src_base = i * num_riders;
                for ri in 0..num_riders {
                    self.riders[dst_base + ri].merge_from(&chunk.riders[src_base + ri]);
                }
            }
        }

        let cur_alloc = self.allocated_bytes();
        if cur_alloc != *prev_alloc {
            *prev_alloc = cur_alloc;
            tracked.sync(base_bytes.saturating_add(cur_alloc))?;
        }
        Ok(())
    }

    /// Folds rows from `chunk` whose group hash matches `group_filter` into
    /// this table without exceeding `max_groups`.
    ///
    /// Returns `Ok(true)` if all matching rows were folded, or `Ok(false)` if a
    /// new distinct group key would exceed `max_groups` (signaling the caller to clear the
    /// table and refine `group_filter` 8-way over the same read-only source
    /// chunks without physical redistribution).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation
    /// hits the query pool or phase grant limit, or
    /// [`DataFusionError::Execution`] on cancellation.
    pub(crate) fn try_merge_rider_chunk_filtered(
        &mut self,
        chunk: &RiderChunk<K>,
        (group_filter, max_groups): (SubSplitFilter, usize),
        ctx: &PartitionMergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        prev_alloc: &mut usize,
    ) -> DataFusionResult<bool> {
        let arena = ctx.arena;
        let hasher = ctx.hasher;
        let keys = &chunk.keys;
        let len = keys.len();
        if len == 0 {
            return Ok(true);
        }
        let num_riders = self.num_riders;
        let filter_active = group_filter.bits > 0;
        for (i, &key) in keys.iter().enumerate() {
            if i.is_multiple_of(4_096) && ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let h = key.hash_key(arena, hasher);
            if filter_active && !group_filter.matches(h) {
                continue;
            }
            let slot = if self.len() >= max_groups {
                if let Some(existing) = self.find_slot(key, arena, hasher) {
                    existing
                } else {
                    return Ok(false);
                }
            } else {
                self.try_probe_or_insert(key, h, ctx, tracked, base_bytes)?
                    .0
            };
            if num_riders > 0 {
                let dst_base = slot * num_riders;
                let src_base = i * num_riders;
                for ri in 0..num_riders {
                    self.riders[dst_base + ri].merge_from(&chunk.riders[src_base + ri]);
                }
            }
        }

        let cur_alloc = self.allocated_bytes();
        if cur_alloc != *prev_alloc {
            *prev_alloc = cur_alloc;
            tracked.sync(base_bytes.saturating_add(cur_alloc))?;
        }
        Ok(true)
    }

    /// Adds `delta` unique distinct values for `(slot, distinct_idx)` in
    /// `Single` or `Final` mode.
    #[inline]
    pub fn add_distinct_count(&mut self, slot: usize, distinct_idx: usize, delta: u64) {
        let idx = slot * self.num_distincts + distinct_idx;
        self.distinct_counts[idx] = self.distinct_counts[idx].saturating_add(delta);
    }

    /// Pre-admits inner vector growth and scalar payload bytes against
    /// `tracked` BEFORE recording one deduplicated distinct value for
    /// `(slot, distinct_idx)` in `Partial` mode.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving the value
    /// or its backing vector growth exceeds the query memory pool; `self`
    /// remains unchanged on refusal. The materializer runs only after admission.
    ///
    /// # Panics
    ///
    /// Panics for a slot or column outside the current partial table.
    #[inline]
    pub(crate) fn try_add_distinct_value(
        &mut self,
        slot: usize,
        distinct_idx: usize,
        (payload, materialize): (usize, impl FnOnce() -> DistinctScalar),
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        let idx = slot * self.num_distincts + distinct_idx;
        let base = base_bytes.saturating_add(self.allocated_bytes() - self.distinct_val_bytes);
        push_admitted_vec_with(
            &mut self.distinct_values[idx],
            payload,
            &mut self.distinct_val_bytes,
            base,
            tracked,
            materialize,
        )?;
        self.distinct_counts[idx] = self.distinct_counts[idx].saturating_add(1);
        Ok(())
    }

    /// Drains all entries from `self` into a newly allocated `Vec<MergedGroup<K>>`,
    /// polling `cancel` every 4,096 groups, and clears `self` while retaining
    /// table capacity. Callers must pre-admit output bytes before calling.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation.
    fn drain_entries_admitted(
        &mut self,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Vec<MergedGroup<K>>> {
        let n = self.keys.len();
        let num_riders = self.num_riders;
        let num_distincts = self.num_distincts;
        let mut out = Vec::with_capacity(n);
        for slot in 0..n {
            if slot.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let r_start = slot * num_riders;
            let riders = self.riders[r_start..r_start + num_riders].to_vec();
            let d_start = slot * num_distincts;
            let distinct_counts = self.distinct_counts[d_start..d_start + num_distincts].to_vec();
            let distinct_values = if self.collect_distinct_values {
                self.distinct_values[d_start..d_start + num_distincts]
                    .iter_mut()
                    .map(std::mem::take)
                    .collect()
            } else {
                Vec::new()
            };
            out.push(MergedGroup {
                key: self.keys[slot],
                distinct_counts,
                distinct_values,
                riders,
            });
        }
        self.clear();
        Ok(out)
    }

    /// Pre-admits output vector and per-group rider/count allocations against
    /// `tracked` BEFORE allocating while `self` remains live, drains all
    /// merged groups from `self` (polling `cancel` every 4,096 groups), and
    /// clears `self` while retaining table capacity for subsequent radix
    /// sub-buckets.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving the
    /// output groups exceeds the query memory pool or
    /// [`DataFusionError::Execution`] on cancellation.
    pub fn try_drain_groups(
        &mut self,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Vec<MergedGroup<K>>> {
        let drain_peak = self.keys.len().saturating_mul(Self::output_width(
            self.num_riders,
            self.num_distincts,
            self.collect_distinct_values,
        ));
        if drain_peak > 0 {
            tracked.try_grow_to(
                base_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(drain_peak),
            )?;
        }
        self.drain_entries_admitted(cancel)
    }

    /// Pre-admits output vector and per-group rider/count allocations against
    /// `out_tracked` while `self` stays charged on `table_tracked`, drains all
    /// merged groups from `self` (polling `cancel` every 4,096 groups), moves
    /// any `Partial`-mode scalar value charge off `table_tracked` via a
    /// gap-free [`TrackedReservation::split`], and clears `self` while
    /// retaining its table capacity for reuse across partitions.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving the
    /// output groups exceeds `out_tracked` or
    /// [`DataFusionError::Execution`] on cancellation.
    pub(in crate::oracle::fused) fn try_drain_groups_transfer(
        &mut self,
        table_tracked: &mut TrackedReservation,
        out_tracked: &mut TrackedReservation,
        out_base_bytes: usize,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<(Vec<MergedGroup<K>>, Option<TrackedReservation>)> {
        let drain_peak = self.keys.len().saturating_mul(Self::output_width(
            self.num_riders,
            self.num_distincts,
            self.collect_distinct_values,
        ));
        if drain_peak > 0 {
            out_tracked.try_grow_to(out_base_bytes.saturating_add(drain_peak))?;
        }
        let moved_val_bytes = self.distinct_val_bytes;
        let out = self.drain_entries_admitted(cancel)?;
        let val_res = (moved_val_bytes > 0).then(|| table_tracked.split(moved_val_bytes));
        Ok((out, val_res))
    }
}
