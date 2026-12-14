use super::{
    AtomicUsize, ByteArena, CancellationToken, DataFusionError, DataFusionResult, DedupContext,
    DistinctPair, DistinctValue, FlatTagTable, LocalByteHasher, MergeGroupKey, OWNER_CHILDREN,
    Ordering, PairSource, SubSplitFilter, TrackedReservation,
    collect_worker_results_prefer_root_cause, estimate_flat_tag_table_bytes,
    flat_tag_table_insert_headroom, flat_tag_table_next_growth_peak,
    owner_region_partial_leaf_retained_bytes_for_sizes, schedule_vec, table_hash,
};
#[cfg(test)]
use super::{
    OWNER_REGION_DISTINCT_FOLDS, OWNER_REGION_DISTINCT_SOURCE_VISITS,
    OWNER_REGION_DISTINCT_SUBDIVISIONS, OWNER_TABLE_GROWTH_EVENTS, SCRATCH_BUILDS,
    observe_source_run,
};

/// Outcome of attempting to insert one pair into a bounded
/// [`DistinctDedupScratch`] without exceeding its owner-region pair cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundedPairInsert {
    /// Pair was already present in the active dedup table.
    Duplicate,
    /// Pair was newly inserted within the bounded capacity.
    Inserted,
    /// Pair was not present and inserting it would exceed `max_pairs`.
    Overflow,
}

/// Immutable configuration shared across recursive bounded owner-region
/// distinct fold calls.
pub(super) struct OwnerFoldConfig<'a> {
    /// Shared byte arena backing string/binary keys and values.
    pub(super) arena: &'a ByteArena,
    /// Fixed-seed byte hasher used when filtering by group hash.
    pub(super) hasher: &'a LocalByteHasher,
    /// Optional cancellation token polled every 4,096 source pairs.
    pub(super) cancel: Option<&'a CancellationToken>,
    /// Maximum distinct pairs retained in the bounded pair table before
    /// triggering 8-way split refinement.
    pub(super) max_pair_slots: usize,
    /// When `true`, filter source pairs by `entry.key.hash_key(...)`; when
    /// `false`, filter by carried `entry.pair_hash`.
    pub(super) filter_by_group_hash: bool,
    /// Optional total byte ceiling for `Partial` leaves carrying variable-length
    /// owned scalar payloads (e.g. `DistinctScalar::Bytes`), triggering 8-way
    /// subdivision before pair storage + nested `Vec<DistinctScalar>` + payload
    /// bytes exceed this bound.
    pub(super) partial_region_bytes: Option<usize>,
}

/// Maximum entry count using the compact 128-slot `u16` open-addressed index
/// (`256` bytes, 87.5% load factor) before switching to [`FlatTagTable<u32>`].
const COMPACT_DEDUP_MAX_ENTRIES: usize = 112;

/// Sentinel value marking an empty slot in [`CompactU16Index`].
const COMPACT_EMPTY: u16 = u16::MAX;

/// Backing hash index for [`DistinctDedupScratch`]: uses a 16..=128-slot `u16`
/// linear-probing array (`<= 256` bytes) for small bounded tables (`<= 112`
/// entries) and [`FlatTagTable<u32>`] for larger tables.
enum DedupIndex {
    /// Compact power-of-two `u16` slot array (`slots.len() <= 128`, 7/8 load).
    Compact {
        /// Open-addressed slot indices into `seen` (`COMPACT_EMPTY` = vacant).
        slots: Vec<u16>,
        /// Maximum entries before promoting to [`Self::Flat`].
        limit: usize,
    },
    /// SIMD open-addressed tag table for tables above [`COMPACT_DEDUP_MAX_ENTRIES`].
    Flat(FlatTagTable<u32>),
}

impl DedupIndex {
    /// Computes the exact heap bytes for an initial index sized for `init_cap`.
    #[inline]
    const fn estimate_bytes(init_cap: usize) -> usize {
        if init_cap == 0 {
            return 0;
        }
        if init_cap <= COMPACT_DEDUP_MAX_ENTRIES {
            let scaled = init_cap.saturating_mul(8).div_ceil(7);
            let min_slots = if scaled < 16 { 16 } else { scaled };
            let slots = min_slots.next_power_of_two();
            return slots * size_of::<u16>();
        }
        estimate_flat_tag_table_bytes(init_cap)
    }

    /// Creates a new index pre-sized for `init_cap` distinct entries.
    fn with_capacity(init_cap: usize) -> Self {
        if init_cap == 0 {
            return Self::Flat(FlatTagTable::new());
        }
        if init_cap <= COMPACT_DEDUP_MAX_ENTRIES {
            let scaled = init_cap.saturating_mul(8).div_ceil(7);
            let slots_len = scaled.max(16).next_power_of_two();
            let limit = slots_len - (slots_len >> 3);
            return Self::Compact {
                slots: vec![COMPACT_EMPTY; slots_len],
                limit,
            };
        }
        Self::Flat(FlatTagTable::with_capacity(init_cap))
    }

    /// Clears all entries while retaining backing storage.
    #[inline]
    fn clear(&mut self) {
        match self {
            Self::Compact { slots, .. } => slots.fill(COMPACT_EMPTY),
            Self::Flat(t) => t.clear(),
        }
    }

    /// Returns exact heap bytes currently owned by this index.
    #[inline]
    fn allocation_size(&self) -> usize {
        match self {
            Self::Compact { slots, .. } => slots.capacity() * size_of::<u16>(),
            Self::Flat(t) => t.allocation_size(),
        }
    }

    /// Returns remaining insert headroom before the next growth/promotion.
    #[inline]
    fn headroom(&self, cur_len: usize) -> usize {
        match self {
            Self::Compact { limit, .. } => limit.saturating_sub(cur_len),
            Self::Flat(t) => flat_tag_table_insert_headroom(t),
        }
    }

    /// Estimates simultaneous incoming allocation bytes if the next insert
    /// requires growing or promoting this index.
    #[inline]
    fn next_growth_peak(&self, cur_len: usize) -> usize {
        match self {
            Self::Compact { limit, .. } => {
                if cur_len < *limit {
                    0
                } else {
                    estimate_flat_tag_table_bytes(cur_len.saturating_mul(2).max(16))
                }
            }
            Self::Flat(t) => flat_tag_table_next_growth_peak(t),
        }
    }

    /// Finds an existing entry index matching `eq`.
    #[inline]
    fn find(&self, th: u64, mut eq: impl FnMut(&u32) -> bool) -> Option<u32> {
        match self {
            Self::Compact { slots, .. } => {
                let mask = slots.len() - 1;
                let mut pos = usize::try_from(th & (mask as u64)).unwrap_or(0);
                loop {
                    let s = slots[pos];
                    if s == COMPACT_EMPTY {
                        return None;
                    }
                    let idx = u32::from(s);
                    if eq(&idx) {
                        return Some(idx);
                    }
                    pos = (pos + 1) & mask;
                }
            }
            Self::Flat(t) => t.find(th, eq).copied(),
        }
    }

    /// Inserts `next_idx` if absent, promoting from [`Self::Compact`] to
    /// [`Self::Flat`] when `cur_len >= limit`. Returns `true` if newly inserted.
    #[inline]
    fn get_or_insert_with(
        &mut self,
        th: u64,
        cur_len: usize,
        mut eq: impl FnMut(&u32) -> bool,
        hasher: impl Fn(&u32) -> u64,
        next_idx: u32,
    ) -> bool {
        if let Self::Compact { slots, limit } = self {
            if cur_len < *limit {
                let mask = slots.len() - 1;
                let mut pos = usize::try_from(th & (mask as u64)).unwrap_or(0);
                loop {
                    let s = slots[pos];
                    if s == COMPACT_EMPTY {
                        slots[pos] = u16::try_from(next_idx).expect("compact index fits u16");
                        return true;
                    }
                    let idx = u32::from(s);
                    if eq(&idx) {
                        return false;
                    }
                    pos = (pos + 1) & mask;
                }
            }
            // Promote compact index to FlatTagTable before inserting.
            let mut flat = FlatTagTable::with_capacity(cur_len.saturating_mul(2).max(16));
            for i in 0..cur_len {
                let idx = u32::try_from(i).expect("compact index fits u32");
                let h = hasher(&idx);
                let _ = flat.get_or_insert_with(h, |_| false, &hasher, || idx);
            }
            *self = Self::Flat(flat);
        }
        let Self::Flat(t) = self else {
            unreachable!("compact index promoted above");
        };
        let (_, inserted) = t.get_or_insert_with(th, eq, hasher, || next_idx);
        inserted
    }
}

/// Reusable deduplication scratch owning the open-addressed pair table and
/// distinct-pair vector with carried 64-bit pair hashes.
pub struct DistinctDedupScratch<K: MergeGroupKey, V: DistinctValue> {
    /// Open-addressed hash index mapping `table_hash(pair_hash)` to index in `seen`.
    table: DedupIndex,
    /// Distinct [`DistinctPair<K, V>`] entries observed in the active bucket.
    pub seen: Vec<DistinctPair<K, V>>,
    /// Inserts remaining before the table's next growth; `0` forces the
    /// admission-checked slow path in `try_insert_pair`.
    headroom: usize,
    /// Peak distinct-pair occupancy observed across completed leaves.
    pub(super) peak_occupancy: usize,
    /// Count of bounded pair-insertion overflows triggering refinement.
    pub(super) bounded_insert_failures: u64,
    /// Count of disjoint-routing-bit subdivision retries executed.
    pub(super) subdivision_retries: u64,
    /// Count of index growth / promotion rehashes performed.
    pub(super) rehashes: u64,
    /// Count of pairs physically written to merge-side destination buffers.
    pub(super) rescattered_pairs: u64,
}

impl<K: MergeGroupKey, V: DistinctValue> DistinctDedupScratch<K, V> {
    /// Creates an empty [`DistinctDedupScratch`].
    #[cfg(test)]
    pub(super) fn new() -> Self {
        Self {
            table: DedupIndex::Flat(FlatTagTable::new()),
            seen: Vec::new(),
            headroom: 0,
            peak_occupancy: 0,
            bounded_insert_failures: 0,
            subdivision_retries: 0,
            rehashes: 0,
            rescattered_pairs: 0,
        }
    }

    /// Estimates heap bytes required by [`Self::with_capacity`] so callers can
    /// reserve memory against the query pool before allocating.
    pub fn estimate_capacity_bytes(init_cap: usize) -> usize {
        let table_est = DedupIndex::estimate_bytes(init_cap);
        let seen_bytes = init_cap.saturating_mul(size_of::<DistinctPair<K, V>>());
        table_est.saturating_add(seen_bytes)
    }

    /// Computes the largest distinct-pair capacity whose total table and pair
    /// backing ([`Self::estimate_capacity_bytes`]) fits within `budget_bytes`
    /// using actual physical [`DistinctPair<K, V>`] width.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn max_entries_for_bytes(budget_bytes: usize) -> usize {
        let pair_w = size_of::<DistinctPair<K, V>>().max(1);
        let mut lo = 0usize;
        let mut hi = budget_bytes / pair_w;
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            if Self::estimate_capacity_bytes(mid) <= budget_bytes {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        lo
    }

    /// Creates a [`DistinctDedupScratch`] sized for a requested power-of-two
    /// bucket table (`buckets >= 16`) at its 75% load factor (`buckets * 3 / 4`
    /// entries) so `FlatTagTable` allocates `buckets` slots without doubling.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_bucket_capacity(buckets: usize) -> Self {
        let entries = if buckets >= 16 && buckets.is_power_of_two() {
            buckets - (buckets >> 2)
        } else {
            buckets
        };
        Self::with_capacity(entries)
    }

    /// Creates a [`DistinctDedupScratch`] pre-sized for `init_cap` distinct pairs.
    pub fn with_capacity(init_cap: usize) -> Self {
        #[cfg(test)]
        SCRATCH_BUILDS.with(|n| n.set(n.get() + 1));
        let table = DedupIndex::with_capacity(init_cap);
        let headroom = table.headroom(0);
        Self {
            table,
            seen: Vec::with_capacity(init_cap),
            headroom,
            peak_occupancy: 0,
            bounded_insert_failures: 0,
            subdivision_retries: 0,
            rehashes: 0,
            rescattered_pairs: 0,
        }
    }

    /// Maximum distinct pairs that fit without growing either `self.table` or
    /// `self.seen`.
    #[inline]
    #[must_use]
    pub(super) fn bounded_capacity(&self) -> usize {
        self.seen.capacity().min(self.table.headroom(0))
    }

    /// Drains accumulated telemetry counters from this dedup table into an
    /// [`super::metrics::OwnerFoldTelemetry`] delta and resets monotonic
    /// counters so repeated drains never double-count.
    pub(super) fn drain_telemetry(&mut self) -> super::metrics::OwnerFoldTelemetry {
        let delta = super::metrics::OwnerFoldTelemetry {
            scratch_capacity: self.allocated_bytes(),
            scratch_reuses: 0,
            dedup_occupancy: self.peak_occupancy,
            bounded_insert_failures: self.bounded_insert_failures,
            subdivision_retries: self.subdivision_retries,
            rehashes: self.rehashes,
            rescattered_pairs: self.rescattered_pairs,
        };
        self.bounded_insert_failures = 0;
        self.subdivision_retries = 0;
        self.rehashes = 0;
        self.rescattered_pairs = 0;
        delta
    }

    /// Clears all buffered entries while retaining capacities.
    pub fn reset(&mut self) {
        self.table.clear();
        self.seen.clear();
        self.headroom = self.table.headroom(0);
    }

    /// Estimates heap bytes currently retained by this scratch owner.
    #[inline]
    pub fn allocated_bytes(&self) -> usize {
        self.table.allocation_size().saturating_add(
            self.seen
                .capacity()
                .saturating_mul(size_of::<DistinctPair<K, V>>()),
        )
    }

    /// Estimates `(table_peak, vec_next_bytes, next_vec_cap)` if inserting one
    /// new pair triggers index growth or `self.seen` reallocation.
    #[inline]
    fn next_insert_peak_growth_bytes(&self) -> (usize, usize, usize) {
        let table_peak = self.table.next_growth_peak(self.seen.len());
        let (vec_next_bytes, next_vec_cap) = if self.seen.len() == self.seen.capacity() {
            let next_cap = self.seen.capacity().saturating_mul(2).max(4);
            (
                next_cap.saturating_mul(size_of::<DistinctPair<K, V>>()),
                next_cap,
            )
        } else {
            (0, self.seen.capacity())
        };
        (table_peak, vec_next_bytes, next_vec_cap)
    }

    /// Probes or inserts `pair` (using its carried canonical 64-bit
    /// `pair.pair_hash`) into the pair table, strictly pre-admitting the full
    /// simultaneous `old + next` reallocation overlap peak for both
    /// the hash index and `self.seen` against `tracked` BEFORE mutating
    /// state, and settling back to exact post-reallocation bytes afterward.
    ///
    /// At capacity boundaries (`total_peak > 0`), probes first so duplicate
    /// pairs never trigger false `ResourcesExhausted` errors.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new pair
    /// exceeds the query memory pool; `self` remains unchanged on refusal.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct pairs exceeds `u32::MAX`.
    #[inline]
    pub fn try_insert_pair(
        &mut self,
        pair: DistinctPair<K, V>,
        arena: &ByteArena,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<bool> {
        let h = pair.pair_hash;
        let th = table_hash(h);
        if self.headroom > 0 && self.seen.len() < self.seen.capacity() {
            let cur_len = self.seen.len();
            let next_idx = u32::try_from(cur_len).expect("distinct count fits in u32");
            let seen_ref = &self.seen;
            let inserted = self.table.get_or_insert_with(
                th,
                cur_len,
                |&idx| {
                    let existing = seen_ref[idx as usize];
                    existing.pair_hash == h
                        && existing.key.eq_key(pair.key, arena)
                        && existing.val.eq_val(pair.val, arena)
                },
                |&idx| table_hash(seen_ref[idx as usize].pair_hash),
                next_idx,
            );
            if inserted {
                self.seen.push(pair);
                self.headroom -= 1;
            }
            return Ok(inserted);
        }
        let (table_peak, vec_next_bytes, next_vec_cap) = self.next_insert_peak_growth_bytes();
        let total_peak = table_peak.saturating_add(vec_next_bytes);
        let pre_alloc = self.allocated_bytes();
        if total_peak > 0 {
            let seen_ref: &[DistinctPair<K, V>] = &self.seen;
            if self
                .table
                .find(th, |&idx| {
                    let existing = seen_ref[idx as usize];
                    existing.pair_hash == h
                        && existing.key.eq_key(pair.key, arena)
                        && existing.val.eq_val(pair.val, arena)
                })
                .is_some()
            {
                return Ok(false);
            }
            tracked.try_grow_to(
                base_bytes
                    .saturating_add(pre_alloc)
                    .saturating_add(total_peak),
            )?;
            if vec_next_bytes > 0 {
                let additional = next_vec_cap.saturating_sub(self.seen.len());
                if self.seen.try_reserve_exact(additional).is_err() {
                    let _ = tracked.sync_exact(base_bytes.saturating_add(self.allocated_bytes()));
                    return Err(DataFusionError::ResourcesExhausted(
                        "failed to allocate distinct pair storage".to_owned(),
                    ));
                }
            }
        }

        let cur_len = self.seen.len();
        let next_idx = u32::try_from(cur_len).expect("distinct count fits in u32");
        let seen_ref: &[DistinctPair<K, V>] = &self.seen;
        let inserted = self.table.get_or_insert_with(
            th,
            cur_len,
            |&idx| {
                let existing = seen_ref[idx as usize];
                existing.pair_hash == h
                    && existing.key.eq_key(pair.key, arena)
                    && existing.val.eq_val(pair.val, arena)
            },
            |&idx| table_hash(seen_ref[idx as usize].pair_hash),
            next_idx,
        );
        if inserted {
            if table_peak > 0 {
                self.rehashes = self.rehashes.saturating_add(1);
            }
            self.seen.push(pair);
            if total_peak > 0 {
                tracked.sync_exact(base_bytes.saturating_add(self.allocated_bytes()))?;
            }
            self.headroom = self.table.headroom(self.seen.len());
        }
        Ok(inserted)
    }

    /// Probes or inserts `pair` without exceeding `max_pairs` distinct entries,
    /// returning [`BoundedPairInsert::Overflow`] before allocating or mutating
    /// when a new distinct pair would exceed the bounded owner-region cap.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if admitting table or
    /// vector growth (including simultaneous `old + next` reallocation overlap)
    /// exceeds `tracked`; `self` remains unchanged on refusal.
    ///
    /// Returns `true` if `pair` is already present in this scratch table.
    #[inline]
    fn contains_pair(&self, pair: DistinctPair<K, V>, arena: &ByteArena) -> bool {
        let h = pair.pair_hash;
        let th = table_hash(h);
        let seen_ref: &[DistinctPair<K, V>] = &self.seen;
        self.table
            .find(th, |&idx| {
                let existing = seen_ref[idx as usize];
                existing.pair_hash == h
                    && existing.key.eq_key(pair.key, arena)
                    && existing.val.eq_val(pair.val, arena)
            })
            .is_some()
    }

    /// # Panics
    ///
    /// Panics if the number of distinct pairs exceeds `u32::MAX`.
    #[inline]
    pub fn try_insert_pair_bounded(
        &mut self,
        pair: DistinctPair<K, V>,
        max_pairs: usize,
        arena: &ByteArena,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<BoundedPairInsert> {
        if self.seen.len() >= max_pairs {
            let h = pair.pair_hash;
            let th = table_hash(h);
            let seen_ref: &[DistinctPair<K, V>] = &self.seen;
            if self
                .table
                .find(th, |&idx| {
                    let existing = seen_ref[idx as usize];
                    existing.pair_hash == h
                        && existing.key.eq_key(pair.key, arena)
                        && existing.val.eq_val(pair.val, arena)
                })
                .is_some()
            {
                return Ok(BoundedPairInsert::Duplicate);
            }
            return Ok(BoundedPairInsert::Overflow);
        }
        if self.try_insert_pair(pair, arena, tracked, base_bytes)? {
            Ok(BoundedPairInsert::Inserted)
        } else {
            Ok(BoundedPairInsert::Duplicate)
        }
    }
}

/// Hash-prefix filter for [`fold_owner_region_subsplit`], separating an
/// optional fixed worker-ownership group-hash prefix from the refinable
/// pair-hash split so a single high-cardinality group can still subdivide
/// cleanly under bounded pair storage.
#[derive(Clone, Copy, Debug)]
pub(super) struct DistinctOwnerFilter {
    /// Optional fixed group-hash prefix assigning disjoint groups to workers.
    pub(super) group: Option<SubSplitFilter>,
    /// Refinable pair-hash prefix subdivided on bounded pair overflow.
    pub(super) pair: SubSplitFilter,
}

impl DistinctOwnerFilter {
    /// Creates a root filter matching all groups and all pairs at `base_shift`.
    #[inline]
    pub(super) const fn root(base_shift: u32) -> Self {
        Self {
            group: None,
            pair: SubSplitFilter::root(base_shift),
        }
    }

    /// Creates a pair-hash-only filter starting at `pair`.
    #[inline]
    const fn with_pair(pair: SubSplitFilter) -> Self {
        Self { group: None, pair }
    }

    /// Creates a filter combining a fixed worker-ownership `group` split with a
    /// root `pair` split at `base_shift` so overflow refines by pair hash.
    #[inline]
    pub(super) const fn with_group_and_root_pair(group: SubSplitFilter, base_shift: u32) -> Self {
        Self {
            group: Some(group),
            pair: SubSplitFilter::root(base_shift),
        }
    }

    /// Returns `true` when the refinable pair-hash split has at least 3 bits
    /// remaining for an 8-way child refinement.
    #[inline]
    pub(super) const fn can_refine(self) -> bool {
        self.pair.can_refine()
    }

    /// Refines the pair-hash split to child `child` (`0..8`) while preserving
    /// any fixed worker-ownership `group` prefix.
    #[inline]
    pub(super) const fn refine_pair_child(self, child: u64) -> Self {
        Self {
            group: self.group,
            pair: self.pair.refine_child(child),
        }
    }
}

/// Folds source distinct `chunks` matching `filter` directly into bounded
/// `dedup` storage and invokes `on_deduped_pairs` once per non-overflowing
/// slice, recursively refining the pair-hash split into 8 finer sub-splits on
/// overflow without allocating or copying destination repartition buckets.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving bounded pair
/// or accumulator storage exceeds `tracked`, or [`DataFusionError::Execution`]
/// on cancellation.
pub(super) fn fold_owner_region_subsplit<K, V>(
    chunks: &[Vec<DistinctPair<K, V>>],
    filter: DistinctOwnerFilter,
    cfg: &OwnerFoldConfig<'_>,
    dedup: &mut DistinctDedupScratch<K, V>,
    tracked: &mut TrackedReservation,
    acc_bytes: &mut usize,
    on_deduped_pairs: &mut impl FnMut(
        &[DistinctPair<K, V>],
        &mut TrackedReservation,
        usize,
    ) -> DataFusionResult<usize>,
) -> DataFusionResult<()>
where
    K: MergeGroupKey,
    V: DistinctValue,
{
    let _ = fold_owner_region_subsplit_ctrl(
        PairSource::native(chunks),
        filter,
        cfg,
        dedup,
        tracked,
        acc_bytes,
        &mut |pairs, tr, dedup_bytes| {
            on_deduped_pairs(pairs, tr, dedup_bytes).map(std::ops::ControlFlow::Continue)
        },
    )?;
    Ok(())
}

/// Scans native and optional compact pair sources matching `filter` into
/// `dedup`, returning `Some(overflow_pair_hash)` on bounded capacity or
/// `Partial` owner-region overflow and `None` when the leaf fits.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or
/// [`DataFusionError::ResourcesExhausted`] if a single distinct value exceeds
/// the bounded `Partial` owner-region byte limit or reservation growth fails.
fn scan_owner_region_pairs<K: MergeGroupKey, V: DistinctValue>(
    chunks: PairSource<'_, K, V>,
    filter: DistinctOwnerFilter,
    cfg: &OwnerFoldConfig<'_>,
    dedup: &mut DistinctDedupScratch<K, V>,
    tracked: &mut TrackedReservation,
    acc_bytes: usize,
) -> DataFusionResult<Option<u64>> {
    let mut overflow_pair_hash: Option<u64> = None;
    let mut leaf_payload_bytes = 0usize;
    let mut seen_checked = 0usize;
    let projected = chunks.compact.into_iter().flat_map(|(blocks, resolve)| {
        blocks.iter().flatten().map(move |pair| {
            DistinctPair::new(
                resolve(cfg.arena, pair.key, cfg.hasher),
                pair.val,
                pair.pair_hash,
            )
        })
    });
    for entry in chunks.native.iter().flatten().copied().chain(projected) {
        if seen_checked.is_multiple_of(4_096)
            && cfg.cancel.is_some_and(CancellationToken::is_cancelled)
        {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        seen_checked = seen_checked.wrapping_add(1);
        if let Some(group_split) = filter.group
            && !group_split.matches(entry.key.hash_key(cfg.arena, cfg.hasher))
        {
            continue;
        }
        if !filter.pair.matches(entry.pair_hash) {
            continue;
        }
        let entry_payload = if cfg.partial_region_bytes.is_some() {
            entry.val.scalar_extra_heap_bytes(cfg.arena)
        } else {
            0
        };
        if let Some(region_limit) = cfg.partial_region_bytes {
            let next_retained = owner_region_partial_leaf_retained_bytes_for_sizes(
                dedup.seen.len().saturating_add(1),
                size_of::<DistinctPair<K, V>>(),
                size_of::<K>(),
                0,
                dedup.allocated_bytes(),
            )
            .saturating_add(leaf_payload_bytes)
            .saturating_add(entry_payload);
            if next_retained > region_limit {
                if dedup.seen.is_empty() {
                    return Err(DataFusionError::ResourcesExhausted(
                        "single distinct value exceeds bounded Partial owner-region byte limit"
                            .to_owned(),
                    ));
                }
                if dedup.contains_pair(entry, cfg.arena) {
                    continue;
                }
                overflow_pair_hash = Some(entry.pair_hash);
                break;
            }
        }
        match dedup.try_insert_pair_bounded(
            entry,
            cfg.max_pair_slots,
            cfg.arena,
            tracked,
            acc_bytes,
        )? {
            BoundedPairInsert::Duplicate => {}
            BoundedPairInsert::Inserted => {
                leaf_payload_bytes = leaf_payload_bytes.saturating_add(entry_payload);
            }
            BoundedPairInsert::Overflow => {
                overflow_pair_hash = Some(entry.pair_hash);
                break;
            }
        }
    }
    #[cfg(test)]
    OWNER_REGION_DISTINCT_SOURCE_VISITS.fetch_add(seen_checked, Ordering::Relaxed);
    Ok(overflow_pair_hash)
}

/// Scans one prefix, returning false only on refinable exhaustion. No
/// consumer sees the tentative table until the entire prefix fits.
///
/// # Errors
/// Returns cancellation, admission or unrefinable collision failures.
pub(super) fn fill_owner_region<K: MergeGroupKey, V: DistinctValue>(
    chunks: PairSource<'_, K, V>,
    filter: DistinctOwnerFilter,
    cfg: &OwnerFoldConfig<'_>,
    dedup: &mut DistinctDedupScratch<K, V>,
    tracked: &mut TrackedReservation,
    acc_bytes: usize,
) -> DataFusionResult<bool> {
    if cfg.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    #[cfg(test)]
    observe_source_run(chunks.native);
    dedup.reset();
    let overflow_pair_hash =
        scan_owner_region_pairs(chunks, filter, cfg, dedup, tracked, acc_bytes)?;

    if let Some(overflow_hash) = overflow_pair_hash {
        dedup.bounded_insert_failures = dedup.bounded_insert_failures.saturating_add(1);
        let all_same_pair_hash = !dedup.seen.is_empty()
            && dedup
                .seen
                .iter()
                .all(|pair| pair.pair_hash == overflow_hash);
        // Discard partial leaf results immediately before refining or failing.
        dedup.reset();
        if !filter.can_refine() || all_same_pair_hash {
            return Err(DataFusionError::ResourcesExhausted(
                "distinct owner-region split exhausted hash bits within bounded pair capacity"
                    .to_owned(),
            ));
        }
        dedup.subdivision_retries = dedup.subdivision_retries.saturating_add(1);
        #[cfg(test)]
        OWNER_REGION_DISTINCT_SUBDIVISIONS.fetch_add(1, Ordering::Relaxed);
        return Ok(false);
    }
    dedup.peak_occupancy = dedup.peak_occupancy.max(dedup.seen.len());
    #[cfg(test)]
    if !dedup.seen.is_empty() {
        OWNER_REGION_DISTINCT_FOLDS.fetch_add(1, Ordering::Relaxed);
    }
    Ok(true)
}

/// Core recursive owner-region fold driver supporting early termination via
/// [`std::ops::ControlFlow::Break`] (used when a bounded outer [`MergeTable`]
/// overflows its group capacity and needs to refine its group-hash split).
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving bounded pair
/// or accumulator storage exceeds `tracked`, or [`DataFusionError::Execution`]
/// on cancellation.
pub(super) fn fold_owner_region_subsplit_ctrl<K, V>(
    chunks: PairSource<'_, K, V>,
    filter: DistinctOwnerFilter,
    cfg: &OwnerFoldConfig<'_>,
    dedup: &mut DistinctDedupScratch<K, V>,
    tracked: &mut TrackedReservation,
    acc_bytes: &mut usize,
    on_deduped_pairs: &mut impl FnMut(
        &[DistinctPair<K, V>],
        &mut TrackedReservation,
        usize,
    ) -> DataFusionResult<std::ops::ControlFlow<(), usize>>,
) -> DataFusionResult<std::ops::ControlFlow<()>>
where
    K: MergeGroupKey,
    V: DistinctValue,
{
    if !fill_owner_region(chunks, filter, cfg, dedup, tracked, *acc_bytes)? {
        for sub in 0..8u64 {
            if fold_owner_region_subsplit_ctrl(
                chunks,
                filter.refine_pair_child(sub),
                cfg,
                dedup,
                tracked,
                acc_bytes,
                on_deduped_pairs,
            )?
            .is_break()
            {
                return Ok(std::ops::ControlFlow::Break(()));
            }
        }
        return Ok(std::ops::ControlFlow::Continue(()));
    }

    if !dedup.seen.is_empty() {
        let dedup_bytes = dedup.allocated_bytes();
        match on_deduped_pairs(&dedup.seen, tracked, dedup_bytes)? {
            std::ops::ControlFlow::Continue(next_acc) => {
                *acc_bytes = next_acc;
            }
            std::ops::ControlFlow::Break(()) => {
                return Ok(std::ops::ControlFlow::Break(()));
            }
        }
    }
    Ok(std::ops::ControlFlow::Continue(()))
}

/// Executes one parallel owner-region worker loop, claiming child slices from
/// `next_slice` and folding each into its bounded [`DistinctDedupScratch`].
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or
/// [`DataFusionError::ResourcesExhausted`] on OOM or hash exhaustion.
fn run_parallel_owner_region_worker<K, V, Acc, InitAcc, OnPair, OnLeaf>(
    w_idx: usize,
    chunks: &[Vec<DistinctPair<K, V>>],
    worker_cfg: &OwnerFoldConfig<'_>,
    ctx: &DedupContext<'_>,
    next_slice: &AtomicUsize,
    (init_acc, on_pair, on_leaf): (&InitAcc, &OnPair, &OnLeaf),
) -> DataFusionResult<super::metrics::OwnerFoldTelemetry>
where
    K: MergeGroupKey,
    V: DistinctValue,
    InitAcc: Fn() -> Acc,
    OnPair: Fn(&mut Acc, K, V, &mut TrackedReservation, usize) -> DataFusionResult<usize>,
    OnLeaf: Fn(Acc, &mut TrackedReservation) -> DataFusionResult<()>,
{
    if worker_cfg
        .cancel
        .is_some_and(CancellationToken::is_cancelled)
    {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let rescatter_scope = super::global_dict::MergeRescatterScope::enter();
    let init_cap = worker_cfg.max_pair_slots;
    let base_shift = ctx.partition_plan.radix_shift();
    let root = ctx.partition_plan.root_sub_split();
    let mut cur_acc_bytes = 0usize;
    let mut w_tracked = TrackedReservation::for_merge_work(
        format!("FusedDistinct::owner_fold[{w_idx}]"),
        ctx.memory_pool,
        ctx.phase_grant,
    );
    w_tracked.sync_exact(DistinctDedupScratch::<K, V>::estimate_capacity_bytes(
        init_cap,
    ))?;
    let mut dedup = DistinctDedupScratch::with_capacity(init_cap);
    let alloc_after_init = dedup.allocated_bytes();
    w_tracked.sync_exact(alloc_after_init)?;
    #[cfg(test)]
    let mut did_work = false;
    loop {
        let slice_idx = next_slice.fetch_add(1, Ordering::Relaxed);
        if slice_idx >= OWNER_CHILDREN {
            break;
        }
        let root_split = root.refine_child(slice_idx as u64);
        let filter = if worker_cfg.filter_by_group_hash {
            DistinctOwnerFilter::with_group_and_root_pair(root_split, base_shift)
        } else {
            DistinctOwnerFilter::with_pair(root_split)
        };
        fold_owner_region_subsplit(
            chunks,
            filter,
            worker_cfg,
            &mut dedup,
            &mut w_tracked,
            &mut cur_acc_bytes,
            &mut |pairs, tr, dedup_bytes| {
                #[cfg(test)]
                if !did_work {
                    did_work = true;
                    if let Some(probe) = ctx.workers_probe {
                        probe.fetch_add(1, Ordering::SeqCst);
                    }
                }
                let mut leaf_acc = init_acc();
                for &entry in pairs {
                    let _ = on_pair(&mut leaf_acc, entry.key, entry.val, tr, dedup_bytes)?;
                }
                on_leaf(leaf_acc, tr)?;
                tr.sync_exact(dedup_bytes)?;
                Ok(0)
            },
        )?;
    }
    #[cfg(test)]
    if dedup.allocated_bytes() > alloc_after_init {
        OWNER_TABLE_GROWTH_EVENTS.fetch_add(1, Ordering::Relaxed);
    }
    let mut worker_telemetry = dedup.drain_telemetry();
    worker_telemetry.rescattered_pairs = worker_telemetry
        .rescattered_pairs
        .saturating_add(rescatter_scope.drain());
    drop(dedup);
    w_tracked.sync_exact(0)?;
    Ok(worker_telemetry)
}

/// Runs parallel bounded owner-region deduplication over read-only source
/// `chunks` by distributing eight child prefixes across funded scoped
/// threads with zero destination-bucket repartition copies, emitting each
/// worker's accumulator per recursive leaf via `on_leaf` so worker memory stays
/// strictly bounded by one leaf's pair and accumulator storage.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or worker panic, and
/// [`DataFusionError::ResourcesExhausted`] on OOM.
pub(super) fn run_parallel_owner_region_dedup<K, V, Acc, InitAcc, OnPair, OnLeaf>(
    chunks: &[Vec<DistinctPair<K, V>>],
    cfg: &OwnerFoldConfig<'_>,
    ctx: &DedupContext<'_>,
    init_acc: InitAcc,
    on_pair: OnPair,
    on_leaf: OnLeaf,
) -> DataFusionResult<super::metrics::OwnerFoldTelemetry>
where
    K: MergeGroupKey,
    V: DistinctValue,
    Acc: Send,
    InitAcc: Fn() -> Acc + Sync,
    OnPair: Fn(&mut Acc, K, V, &mut TrackedReservation, usize) -> DataFusionResult<usize> + Sync,
    OnLeaf: Fn(Acc, &mut TrackedReservation) -> DataFusionResult<()> + Sync,
{
    let active_workers = ctx.child_workers();
    let total_pairs: usize = chunks.iter().map(Vec::len).sum();
    let init_cap = total_pairs.min(cfg.max_pair_slots);
    let next_slice = AtomicUsize::new(0);
    let local_cancel = match ctx.cancel {
        Some(parent) => parent.child_token(),
        None => CancellationToken::new(),
    };
    let worker_cfg = OwnerFoldConfig {
        arena: cfg.arena,
        hasher: cfg.hasher,
        cancel: Some(&local_cancel),
        max_pair_slots: init_cap,
        filter_by_group_hash: cfg.filter_by_group_hash,
        partial_region_bytes: cfg.partial_region_bytes,
    };

    let mut collected = super::metrics::OwnerFoldTelemetry::default();
    std::thread::scope(|s| {
        let mut schedule = TrackedReservation::for_merge_work(
            "FusedDistinct::owner handles",
            ctx.memory_pool,
            ctx.phase_grant,
        );
        let mut handles = schedule_vec(&mut schedule, active_workers)?;
        for w_idx in 0..active_workers {
            let init_acc = &init_acc;
            let on_pair = &on_pair;
            let on_leaf = &on_leaf;
            let local_cancel = &local_cancel;
            let next_slice = &next_slice;
            let worker_cfg = &worker_cfg;
            handles.push(s.spawn(
                move || -> DataFusionResult<super::metrics::OwnerFoldTelemetry> {
                    let res = run_parallel_owner_region_worker(
                        w_idx,
                        chunks,
                        worker_cfg,
                        ctx,
                        next_slice,
                        (init_acc, on_pair, on_leaf),
                    );
                    if res.is_err() {
                        local_cancel.cancel();
                    }
                    res
                },
            ));
        }
        collect_worker_results_prefer_root_cause(
            handles.into_iter().map(|h| {
                h.join().map_err(|_| {
                    DataFusionError::Execution("distinct owner-fold worker panicked".to_owned())
                })?
            }),
            |delta| collected.merge_from(delta),
        )
    })?;
    Ok(collected)
}

/// Joins the producer once the receiver has drained every admitted leaf.
///
/// # Errors
/// Returns a root failure from either side in preference to cancellation.
pub(super) fn join_owner_producer<T: Default>(
    producer: std::thread::ScopedJoinHandle<'_, DataFusionResult<T>>,
    emit_err: Option<DataFusionError>,
) -> DataFusionResult<T> {
    let produced = producer.join().map_err(|_| {
        DataFusionError::Execution("distinct owner-fold producer panicked".to_owned())
    })?;
    let mut out = T::default();
    let emit_result = emit_err.map_or(Ok(None), Err);
    collect_worker_results_prefer_root_cause(
        [emit_result, produced.map(Some)].into_iter(),
        |val| {
            if let Some(v) = val {
                out = v;
            }
        },
    )?;
    Ok(out)
}
