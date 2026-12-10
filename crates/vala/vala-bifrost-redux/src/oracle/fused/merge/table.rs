//! Reusable merge hash table with fixed-size prefetch-ring probing and full
//! [`super::TrackedReservation`] accounting for fused `COUNT(DISTINCT)` +
//! ordinary rider aggregation.

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::Result as DataFusionResult;
use datafusion::physical_expr_common::binary_view_map::{FlatTagTable, prefetch_slice_element};

use crate::oracle::fused::distinct::DistinctScalar;

use super::{
    ByteArena, MergeGroupKey, MergedGroup, PartitionMergeContext, RiderChunk, RiderKind,
    RiderState, TrackedReservation, table_hash,
};

/// Software prefetch lookahead distance for merge hash probes.
const PREFETCH_DIST: usize = 8;

/// Reusable merge hash table mapping group keys to dense per-group rider
/// accumulators and `COUNT(DISTINCT)` states.
pub(crate) struct MergeTable<K: MergeGroupKey> {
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
}

impl<K: MergeGroupKey> MergeTable<K> {
    /// Creates an empty reusable [`MergeTable`].
    #[must_use]
    pub(crate) fn new(
        rider_kinds: &[RiderKind],
        num_distincts: usize,
        collect_distinct_values: bool,
    ) -> Self {
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            hashes: Vec::new(),
            riders: Vec::new(),
            distinct_counts: Vec::new(),
            distinct_values: Vec::new(),
            num_riders: rider_kinds.len(),
            num_distincts,
            collect_distinct_values,
            distinct_val_bytes: 0,
        }
    }

    /// Estimates heap bytes required by [`Self::with_capacity`] so callers can
    /// reserve memory against the query pool before allocating.
    #[must_use]
    pub(crate) fn estimate_capacity_bytes(
        cap: usize,
        num_riders: usize,
        num_distincts: usize,
        collect_distinct_values: bool,
    ) -> usize {
        // Approximate FlatTagTable control+slot overhead (~8 bytes/slot) plus
        // dense key, hash, rider, and distinct vectors.
        let table_est = cap.saturating_mul(8);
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

    /// Creates a [`MergeTable`] pre-allocated for `cap` groups.
    #[must_use]
    pub(crate) fn with_capacity(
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
        }
    }

    /// Clears all entries while retaining heap allocations for reuse across
    /// radix sub-buckets.
    pub(crate) fn clear(&mut self) {
        self.table.clear();
        self.keys.clear();
        self.hashes.clear();
        self.riders.clear();
        self.distinct_counts.clear();
        self.distinct_values.clear();
        self.distinct_val_bytes = 0;
    }

    /// Estimates heap bytes currently retained by this table and its key,
    /// rider, and distinct storage vectors in `O(1)`.
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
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
    }

    /// Probes or inserts `(key, hash)`, initializing empty rider and distinct
    /// slots for newly inserted groups and returning `(slot_index, inserted)`.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in a single partition exceeds
    /// `u32::MAX`.
    #[inline]
    pub(crate) fn probe_or_insert(
        &mut self,
        key: K,
        hash: u64,
        rider_kinds: &[RiderKind],
        arena: &ByteArena,
        hasher: &LocalByteHasher,
    ) -> (usize, bool) {
        let th = table_hash(hash);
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
            for kind in rider_kinds {
                self.riders.push(RiderState::for_kind(kind));
            }
            for _ in 0..self.num_distincts {
                self.distinct_counts.push(0);
                if self.collect_distinct_values {
                    self.distinct_values.push(Vec::new());
                }
            }
        }
        (idx as usize, inserted)
    }

    /// Merges one [`RiderChunk`] into `self` using a zero-allocation
    /// `[u64; PREFETCH_DIST]` hash ring buffer and incremental
    /// [`TrackedReservation`] syncing.
    ///
    /// Every row in `chunk` creates its group if absent and updates every rider
    /// accumulator, preserving exact rider multiplicity even when the row's
    /// distinct key is repeated or `NULL`.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// memory reservation hits the query pool limit.
    pub(crate) fn merge_rider_chunk(
        &mut self,
        chunk: &RiderChunk<K>,
        ctx: &PartitionMergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        prev_alloc: &mut usize,
    ) -> DataFusionResult<()> {
        let rider_kinds = ctx.rider_kinds;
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
            let h = ring[i % PREFETCH_DIST];
            let ahead = i + PREFETCH_DIST;
            if ahead < len {
                let ah = keys[ahead].hash_key(arena, hasher);
                ring[ahead % PREFETCH_DIST] = ah;
                self.table.prefetch(table_hash(ah));
                prefetch_slice_element(keys, ahead);
            }
            let (slot, inserted) = self.probe_or_insert(keys[i], h, rider_kinds, arena, hasher);
            if num_riders > 0 {
                let dst_base = slot * num_riders;
                let src_base = i * num_riders;
                for ri in 0..num_riders {
                    self.riders[dst_base + ri].merge_from(&chunk.riders[src_base + ri]);
                }
            }
            if inserted && self.keys.len().is_multiple_of(1024) {
                let cur_alloc = self.allocated_bytes();
                if cur_alloc > *prev_alloc {
                    *prev_alloc = cur_alloc;
                    tracked.sync(base_bytes.saturating_add(cur_alloc))?;
                }
            }
        }

        let cur_alloc = self.allocated_bytes();
        if cur_alloc > *prev_alloc {
            *prev_alloc = cur_alloc;
            tracked.sync(base_bytes.saturating_add(cur_alloc))?;
        }
        Ok(())
    }

    /// Adds `delta` unique distinct values for `(slot, distinct_idx)` in
    /// `Single` or `Final` mode.
    #[inline]
    pub(crate) fn add_distinct_count(&mut self, slot: usize, distinct_idx: usize, delta: u64) {
        let idx = slot * self.num_distincts + distinct_idx;
        self.distinct_counts[idx] = self.distinct_counts[idx].saturating_add(delta);
    }

    /// Records one deduplicated distinct value for `(slot, distinct_idx)` in
    /// `Partial` mode.
    #[inline]
    pub(crate) fn add_distinct_value(
        &mut self,
        slot: usize,
        distinct_idx: usize,
        val: DistinctScalar,
    ) {
        let idx = slot * self.num_distincts + distinct_idx;
        let payload = val.extra_heap_bytes();
        let vals = &mut self.distinct_values[idx];
        let cap_before = vals.capacity();
        vals.push(val);
        let cap_growth = vals.capacity().saturating_sub(cap_before);
        self.distinct_val_bytes = self
            .distinct_val_bytes
            .saturating_add(cap_growth.saturating_mul(size_of::<DistinctScalar>()))
            .saturating_add(payload);
        self.distinct_counts[idx] = self.distinct_counts[idx].saturating_add(1);
    }

    /// Drains all merged groups from `self` while retaining table capacity for
    /// subsequent radix sub-buckets.
    pub(crate) fn drain_groups(&mut self) -> Vec<MergedGroup<K>> {
        let n = self.keys.len();
        let mut out = Vec::with_capacity(n);
        let num_riders = self.num_riders;
        let num_distincts = self.num_distincts;
        for slot in 0..n {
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
        out
    }
}
