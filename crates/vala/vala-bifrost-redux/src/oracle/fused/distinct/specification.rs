use super::{
    AggregateOutputMode, Arc, ArenaStr, ByteArena, CachedDecodedVarBinView, DataFusionError,
    DataFusionResult, DataType, DictDistinctPair, DictTileRef, DistinctPair,
    DistinctPartitionChunks, DistinctValKind, DistinctWorkerStream, FlatDict, FusedGroupKey,
    GlobalDictEntry, IngestBudget, Int64GroupKey, LocalByteHasher, MergeGroupKey, PartitionPlan,
    RetainedDict, RetainedFlatDict, RiderKind, WorkerGroupTable, is_str_group_type,
    try_intern_bytes, try_intern_bytes_with_hash,
};

/// Column binding for one `COUNT(DISTINCT col)` aggregate in [`FusedDistinctSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DistinctColSpec {
    /// Column index in the input [`RecordBatch`].
    pub(crate) col_idx: usize,
    /// Input Arrow type, preserving dictionary encoding for stream planning.
    pub(crate) data_type: DataType,
    /// Native physical value representation.
    pub(crate) val_kind: DistinctValKind,
}

/// Column binding for one ordinary rider aggregate in [`FusedDistinctSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RiderColSpec {
    /// Input column index in the [`RecordBatch`], or `None` for `COUNT(*)`.
    pub(crate) col_idx: Option<usize>,
    /// Ordinary rider aggregate kind (`SUM`, `COUNT(*)`, `COUNT(col)`, `AVG`, `MIN`, `MAX`).
    pub(crate) kind: RiderKind,
}

/// Immutable specification for a fused `COUNT(DISTINCT)` + ordinary rider
/// aggregation over Arrow [`RecordBatch`]es.
#[derive(Debug, Clone)]
pub(crate) struct FusedDistinctSpec {
    /// Ordered group key column indices and logical Arrow data types (empty = global).
    pub(crate) group_cols: Vec<(usize, DataType)>,
    /// Ordered `COUNT(DISTINCT)` column specifications.
    pub(crate) distincts: Vec<DistinctColSpec>,
    /// Ordered ordinary rider specifications.
    pub(crate) riders: Vec<RiderColSpec>,
    /// Emission mode (`Single`, `Partial`, or `Final`).
    pub(crate) output_mode: AggregateOutputMode,
}

/// Initial physical streams shared by partition sizing and ingest.
pub(super) enum DistinctLayout {
    /// Ungrouped values, including global dictionary entries.
    Global,
    /// Narrow integer keys stored inline as 32-bit [`Int32GroupKey`].
    Integer32,
    /// Wide integer/temporal keys stored inline as 64-bit [`Int64GroupKey`].
    Integer,
    /// String or binary keys represented by dictionary codes.
    Dictionary,
    /// Two-column composite group keys backed by compact registry handles.
    Composite,
    /// Remaining group types stored as general keys.
    General,
}

impl FusedDistinctSpec {
    /// Returns the number of grouping columns (`0` for global, `1` for single-key,
    /// `2` for composite).
    #[inline]
    #[must_use]
    pub(crate) fn group_width(&self) -> usize {
        self.group_cols.len()
    }

    /// Returns `true` when this specification is a global (zero-group-column) aggregate.
    #[inline]
    #[must_use]
    pub(crate) fn is_global(&self) -> bool {
        self.group_cols.is_empty()
    }

    /// Selects a physical layout from the logical group types, including encoded columns.
    pub(super) fn layout(&self) -> DistinctLayout {
        match self.group_cols.as_slice() {
            [] => DistinctLayout::Global,
            [(_, ty)] if is_int32_group_type(ty) => DistinctLayout::Integer32,
            [(_, ty)] if is_int64_group_type(ty) => DistinctLayout::Integer,
            [(_, ty)] if is_str_group_type(ty) => DistinctLayout::Dictionary,
            [_, _] => DistinctLayout::Composite,
            _ => DistinctLayout::General,
        }
    }

    /// Returns the concrete per-record byte width for runtime
    /// [`PartitionPlan::for_estimate`] sizing based on this specification's
    /// group-key and distinct-value physical representations:
    /// - Ordinary global bytes always use arena handles.
    /// - String and binary group streams: `size_of::<DictDistinctPair<V>>()` (24 B for fixed values)
    /// - Typed grouped/global distinct pairs: `size_of::<DistinctPair<K, V>>()`
    #[must_use]
    pub(crate) fn planned_record_width_bytes(&self) -> u64 {
        self.record_width_for(self.layout())
    }

    /// Sizes the actual pair representation, including decoded string groups.
    pub(super) fn record_width_for(&self, layout: DistinctLayout) -> u64 {
        let width = match layout {
            DistinctLayout::Global => self
                .distincts
                .iter()
                .map(|d| match d.val_kind {
                    DistinctValKind::I32 => size_of::<DistinctPair<(), i32>>(),
                    DistinctValKind::I64 => size_of::<DistinctPair<(), i64>>(),
                    DistinctValKind::U64 => size_of::<DistinctPair<(), u64>>(),
                    DistinctValKind::Bytes => size_of::<DistinctPair<(), ArenaStr>>(),
                })
                .max()
                .unwrap_or(size_of::<GlobalDictEntry>()),
            DistinctLayout::Dictionary | DistinctLayout::Composite => self
                .distincts
                .iter()
                .map(|d| match d.val_kind {
                    DistinctValKind::I32 => size_of::<DictDistinctPair<i32>>(),
                    DistinctValKind::I64 => size_of::<DictDistinctPair<i64>>(),
                    DistinctValKind::U64 => size_of::<DictDistinctPair<u64>>(),
                    DistinctValKind::Bytes => size_of::<DictDistinctPair<ArenaStr>>(),
                })
                .max()
                .unwrap_or(size_of::<DictDistinctPair<i64>>()),
            DistinctLayout::Integer32 => self
                .distincts
                .iter()
                .map(|d| match d.val_kind {
                    DistinctValKind::I32 => size_of::<DistinctPair<super::Int32GroupKey, i32>>(),
                    DistinctValKind::I64 => size_of::<DistinctPair<super::Int32GroupKey, i64>>(),
                    DistinctValKind::U64 => size_of::<DistinctPair<super::Int32GroupKey, u64>>(),
                    DistinctValKind::Bytes => {
                        size_of::<DistinctPair<super::Int32GroupKey, ArenaStr>>()
                    }
                })
                .max()
                .unwrap_or(size_of::<DistinctPair<super::Int32GroupKey, i32>>()),
            DistinctLayout::Integer => self
                .distincts
                .iter()
                .map(|d| match d.val_kind {
                    DistinctValKind::I32 => size_of::<DistinctPair<Int64GroupKey, i32>>(),
                    DistinctValKind::I64 => size_of::<DistinctPair<Int64GroupKey, i64>>(),
                    DistinctValKind::U64 => size_of::<DistinctPair<Int64GroupKey, u64>>(),
                    DistinctValKind::Bytes => size_of::<DistinctPair<Int64GroupKey, ArenaStr>>(),
                })
                .max()
                .unwrap_or(size_of::<DistinctPair<Int64GroupKey, i64>>()),
            DistinctLayout::General => self
                .distincts
                .iter()
                .map(|d| match d.val_kind {
                    DistinctValKind::I32 => size_of::<DistinctPair<FusedGroupKey, i32>>(),
                    DistinctValKind::I64 => size_of::<DistinctPair<FusedGroupKey, i64>>(),
                    DistinctValKind::U64 => size_of::<DistinctPair<FusedGroupKey, u64>>(),
                    DistinctValKind::Bytes => size_of::<DistinctPair<FusedGroupKey, ArenaStr>>(),
                })
                .max()
                .unwrap_or(size_of::<DistinctPair<FusedGroupKey, i64>>()),
        };
        u64::try_from(width.max(1)).unwrap_or(u64::MAX)
    }
}

/// Returns `true` when a group column of Arrow type `dt` fits losslessly in
/// compact 32-bit [`super::Int32GroupKey`].
#[inline]
fn is_int32_group_type(dt: &DataType) -> bool {
    let logical = match dt {
        DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
        other => other,
    };
    matches!(
        logical,
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::UInt8
            | DataType::UInt16
            | DataType::Date32
    )
}

/// Returns `true` when a group column of Arrow type `dt` maps to compact
/// [`Int64GroupKey`] without string/binary or `UInt64` storage.
#[inline]
fn is_int64_group_type(dt: &DataType) -> bool {
    let logical = match dt {
        DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
        other => other,
    };
    matches!(
        logical,
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _)
    )
}

/// Typed per-distinct-aggregate stream wrapper generic over [`MergeGroupKey`]
/// (`()`, [`Int64GroupKey`], or [`FusedGroupKey`]).
pub(super) enum TypedDistinctStream<K: MergeGroupKey> {
    /// 32-bit signed integer distinct stream.
    I32(DistinctWorkerStream<K, i32>),
    /// 64-bit signed integer distinct stream.
    I64(DistinctWorkerStream<K, i64>),
    /// 64-bit unsigned integer distinct stream.
    U64(DistinctWorkerStream<K, u64>),
    /// Arena-backed byte-slice distinct stream.
    Bytes(DistinctWorkerStream<K, ArenaStr>),
}

impl<K: MergeGroupKey> TypedDistinctStream<K> {
    /// Creates an empty typed distinct stream for `val_kind` and `plan`.
    pub(super) fn new(val_kind: DistinctValKind, plan: PartitionPlan, is_global: bool) -> Self {
        match val_kind {
            DistinctValKind::I32 => Self::I32(DistinctWorkerStream::new(plan, is_global)),
            DistinctValKind::I64 => Self::I64(DistinctWorkerStream::new(plan, is_global)),
            DistinctValKind::U64 => Self::U64(DistinctWorkerStream::new(plan, is_global)),
            DistinctValKind::Bytes => Self::Bytes(DistinctWorkerStream::new(plan, is_global)),
        }
    }

    /// Releases the worker-local [`LocalDedupFront`] buffers before merge.
    pub(super) fn release_dedup_front(&mut self) {
        match self {
            Self::I32(s) => s.release_dedup_front(),
            Self::I64(s) => s.release_dedup_front(),
            Self::U64(s) => s.release_dedup_front(),
            Self::Bytes(s) => s.release_dedup_front(),
        }
    }

    /// Returns `true` when this stream's consecutive-run register (`last`) is `None`.
    #[cfg(test)]
    pub(super) fn last_is_none(&self) -> bool {
        match self {
            Self::I32(s) => s.last.is_none(),
            Self::I64(s) => s.last.is_none(),
            Self::U64(s) => s.last.is_none(),
            Self::Bytes(s) => s.last.is_none(),
        }
    }

    /// Returns total pairs actually scattered into partition blocks after the
    /// consecutive-run register and [`LocalDedupFront`].
    #[cfg(test)]
    pub(super) fn scattered_pairs(&self) -> usize {
        match self {
            Self::I32(s) => s.scattered_pairs,
            Self::I64(s) => s.scattered_pairs,
            Self::U64(s) => s.scattered_pairs,
            Self::Bytes(s) => s.scattered_pairs,
        }
    }

    /// Returns total non-adjacent duplicates absorbed by [`LocalDedupFront`].
    #[cfg(test)]
    pub(super) fn dedup_front_hits(&self) -> usize {
        match self {
            Self::I32(s) => s.dedup_front.hits,
            Self::I64(s) => s.dedup_front.hits,
            Self::U64(s) => s.dedup_front.hits,
            Self::Bytes(s) => s.dedup_front.hits,
        }
    }

    /// Returns total pairs that bypassed [`LocalDedupFront`] hashing and probing.
    #[cfg(test)]
    pub(super) fn dedup_front_probes_skipped(&self) -> usize {
        match self {
            Self::I32(s) => s.dedup_front.probes_skipped,
            Self::I64(s) => s.dedup_front.probes_skipped,
            Self::U64(s) => s.dedup_front.probes_skipped,
            Self::Bytes(s) => s.dedup_front.probes_skipped,
        }
    }

    /// Returns total direct-mapped slot evictions on collision in [`LocalDedupFront`].
    #[cfg(test)]
    pub(super) fn dedup_front_evictions(&self) -> usize {
        match self {
            Self::I32(s) => s.dedup_front.evictions,
            Self::I64(s) => s.dedup_front.evictions,
            Self::U64(s) => s.dedup_front.evictions,
            Self::Bytes(s) => s.dedup_front.evictions,
        }
    }

    /// Returns the number of populated slots currently stored in [`LocalDedupFront`].
    #[cfg(test)]
    pub(super) fn dedup_front_len(&self) -> usize {
        match self {
            Self::I32(s) => s.dedup_front.occupied,
            Self::I64(s) => s.dedup_front.occupied,
            Self::U64(s) => s.dedup_front.occupied,
            Self::Bytes(s) => s.dedup_front.occupied,
        }
    }

    /// Returns the slot capacity currently allocated in [`LocalDedupFront`].
    #[cfg(test)]
    pub(super) fn dedup_front_capacity(&self) -> usize {
        match self {
            Self::I32(s) => s.dedup_front.slots.capacity(),
            Self::I64(s) => s.dedup_front.slots.capacity(),
            Self::U64(s) => s.dedup_front.slots.capacity(),
            Self::Bytes(s) => s.dedup_front.slots.capacity(),
        }
    }

    /// Returns total pairs scattered into partition blocks by this stream.
    pub(super) fn emitted_pairs(&self) -> usize {
        match self {
            Self::I32(s) => s.scattered_pairs,
            Self::I64(s) => s.scattered_pairs,
            Self::U64(s) => s.scattered_pairs,
            Self::Bytes(s) => s.scattered_pairs,
        }
    }

    /// Returns total local duplicate hits (consecutive-run + `LocalDedupFront`)
    /// absorbed by this stream before scatter.
    pub(super) fn local_duplicate_hits(&self) -> usize {
        match self {
            Self::I32(s) => s.local_duplicate_hits(),
            Self::I64(s) => s.local_duplicate_hits(),
            Self::U64(s) => s.local_duplicate_hits(),
            Self::Bytes(s) => s.local_duplicate_hits(),
        }
    }

    /// Estimates heap bytes currently reserved by this stream.
    pub(super) fn allocated_bytes(&self) -> usize {
        match self {
            Self::I32(s) => s.allocated_bytes(),
            Self::I64(s) => s.allocated_bytes(),
            Self::U64(s) => s.allocated_bytes(),
            Self::Bytes(s) => s.allocated_bytes(),
        }
    }

    /// Finalizes this stream into per-partition [`DistinctPartitionChunks<K>`].
    ///
    /// # Errors
    /// Propagates destination admission failures without collecting a temporary directory.
    pub(super) fn visit_parts(
        self,
        mut visit: impl FnMut(usize, DistinctPartitionChunks<K>) -> DataFusionResult<()>,
    ) -> DataFusionResult<usize> {
        let mut count = 0;
        let mut consume = |(p, chunk)| {
            count += 1;
            visit(p, chunk)
        };
        match self {
            Self::I32(s) => s
                .finish()
                .into_iter()
                .map(DistinctPartitionChunks::I32)
                .enumerate()
                .try_for_each(&mut consume)?,
            Self::I64(s) => s
                .finish()
                .into_iter()
                .map(DistinctPartitionChunks::I64)
                .enumerate()
                .try_for_each(&mut consume)?,
            Self::U64(s) => s
                .finish()
                .into_iter()
                .map(DistinctPartitionChunks::U64)
                .enumerate()
                .try_for_each(&mut consume)?,
            Self::Bytes(s) => s
                .finish()
                .into_iter()
                .map(DistinctPartitionChunks::Bytes)
                .enumerate()
                .try_for_each(&mut consume)?,
        }
        Ok(count)
    }
}

/// Per-worker generation-based dictionary-code deduplication, `(ArenaStr, hash)`
/// cache, optional per-code `WorkerGroupTable` slot memoization, and compact
/// 1-bit `u64` bitmap for global `COUNT(DISTINCT)` over dictionary-encoded
/// string/binary columns.
///
/// Retains the currently bound [`RetainedFlatDict`] so its `FlatDict` address
/// cannot be reused (ABA-free) while active. Repeated codes within the same
/// dictionary skip byte resolution, arena copy, hashing, and group-table probes
/// in `O(1)`.
#[derive(Default)]
pub(super) struct DictCodeCache {
    /// Currently bound dictionary owner preventing pointer reuse while cached.
    bound: Option<RetainedDict>,
    /// Active generation tag (`>= 1` once bound for `seen_gen`).
    cur_gen: u32,
    /// Per-code last-seen generation (`seen_gen[code] == cur_gen` means cached).
    seen_gen: Vec<u32>,
    /// Cached `(ArenaStr, hash)` per code (valid when `seen_gen[code] == cur_gen`).
    cached: Vec<ArenaStr>,
    /// Optional per-code [`WorkerGroupTable`] slot (`u32::MAX` = unresolved,
    /// valid when `seen_gen[code] == cur_gen` and `cached_slot.len() > code`).
    cached_slot: Vec<u32>,
    /// Compact 1-bit-per-code bitmap used by global `COUNT(DISTINCT)` to mark
    /// observed dictionary codes in L1 cache without allocating `cached`.
    pub(super) seen_bits: Vec<u64>,
    /// `true` once every entry `0..dict.len()` of [`Self::bound`] has been
    /// emitted (via the unfiltered full-dictionary fast path).
    all_emitted: bool,
    /// Number of distinct dictionary slices bound/materialized by this cache.
    pub(super) dict_binds: usize,
    /// Number of dictionary-entry hashes actually computed on cache miss.
    pub(super) hashes_computed: usize,
    /// Number of repeated dictionary-code lookups served in `O(1)` without
    /// byte resolution, arena copy, or hashing.
    #[cfg(test)]
    pub(super) dedup_skips: usize,
}

impl DictCodeCache {
    /// Sentinel value in [`Self::cached_slot`] indicating that the dictionary
    /// code has not yet been probed into [`WorkerGroupTable`].
    const UNRESOLVED_SLOT: u32 = u32::MAX;

    /// Binds `dict_ref` (either [`RetainedFlatDict`] or
    /// [`CachedDecodedVarBinView`]) to this cache for `(ArenaStr, hash)`
    /// resolution (and optional `WorkerGroupTable` slot memoization when
    /// `need_slots` is `true`), preserving cached entries across tiles/spans
    /// sharing the exact same dictionary identity and pre-admitting any table
    /// growth through `budget` BEFORE resizing.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if growing the code
    /// cache exceeds the query memory pool; `self` remains unchanged on refusal.
    pub(super) fn try_bind_ref_with_slots(
        &mut self,
        dict_ref: DictTileRef<'_>,
        need_slots: bool,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        let dict_len = dict_ref.len();
        let same_dict = self
            .bound
            .as_ref()
            .is_some_and(|cur| dict_ref.matches_retained(cur));
        if same_dict
            && self.seen_gen.len() >= dict_len
            && (!need_slots || self.cached_slot.len() >= dict_len)
        {
            return Ok(());
        }

        let add_seen = dict_len
            .saturating_sub(self.seen_gen.capacity())
            .saturating_mul(size_of::<u32>());
        let add_cached = dict_len
            .saturating_sub(self.cached.capacity())
            .saturating_mul(size_of::<ArenaStr>());
        let add_slots = if need_slots {
            dict_len
                .saturating_sub(self.cached_slot.capacity())
                .saturating_mul(size_of::<u32>())
        } else {
            0
        };
        let extra = add_seen
            .saturating_add(add_cached)
            .saturating_add(add_slots);
        if extra > 0 {
            budget.pre_admit(extra)?;
        }

        if !same_dict {
            self.cur_gen = self.cur_gen.wrapping_add(1);
            if self.cur_gen == 0 {
                self.seen_gen.fill(0);
                self.cur_gen = 1;
            }
            self.all_emitted = false;
            self.dict_binds = self.dict_binds.saturating_add(1);
            self.bound = Some(dict_ref.to_retained());
        } else if self.cur_gen == 0 {
            self.cur_gen = 1;
        }
        if self.seen_gen.len() < dict_len {
            let add = dict_len.saturating_sub(self.seen_gen.len());
            self.seen_gen.reserve_exact(add);
            self.seen_gen.resize(dict_len, 0);
        }
        if self.cached.len() < dict_len {
            let add = dict_len.saturating_sub(self.cached.len());
            self.cached.reserve_exact(add);
            self.cached.resize(dict_len, ArenaStr::ZERO);
        }
        if need_slots && self.cached_slot.len() < dict_len {
            let add = dict_len.saturating_sub(self.cached_slot.len());
            self.cached_slot.reserve_exact(add);
            self.cached_slot.resize(dict_len, Self::UNRESOLVED_SLOT);
        }
        Ok(())
    }

    /// Binds `dict` to this cache for `(ArenaStr, hash)` resolution (and
    /// optional `WorkerGroupTable` slot memoization when `need_slots` is
    /// `true`), preserving cached entries across tiles/spans sharing the exact
    /// same [`FlatDict`] identity and pre-admitting any table growth through
    /// `budget` BEFORE resizing.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if growing the code
    /// cache exceeds the query memory pool; `self` remains unchanged on refusal.
    pub(super) fn try_bind_with_slots(
        &mut self,
        dict: &RetainedFlatDict,
        need_slots: bool,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        self.try_bind_ref_with_slots(DictTileRef::Flat(dict), need_slots, budget)
    }

    /// Binds `dict` to this cache without allocating per-code group-slot storage.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if growing the code
    /// cache exceeds the query memory pool; `self` remains unchanged on refusal.
    pub(super) fn try_bind(
        &mut self,
        dict: &RetainedFlatDict,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        self.try_bind_with_slots(dict, false, budget)
    }

    /// Binds `dict_ref` for compact 1-bit `u64` bitmap deduplication in global
    /// `COUNT(DISTINCT)` (avoiding `seen_gen` / `cached` allocations),
    /// pre-admitting any bitmap growth through `budget` BEFORE resizing.
    ///
    /// Returns `Ok(true)` when every non-null code in `dict_ref` was already
    /// emitted via [`Self::mark_full_dict_emitted`] or
    /// [`Self::mark_full_dict_emitted_vbv`] so the caller can skip the tile.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if growing the bitmap
    /// exceeds the query memory pool; `self` remains unchanged on refusal.
    pub(super) fn try_bind_bitmap_ref(
        &mut self,
        dict_ref: DictTileRef<'_>,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<bool> {
        let num_words = dict_ref.len().div_ceil(64);
        let same_dict = self
            .bound
            .as_ref()
            .is_some_and(|cur| dict_ref.matches_retained(cur));
        if same_dict {
            if self.all_emitted {
                return Ok(true);
            }
            if self.seen_bits.len() >= num_words {
                return Ok(false);
            }
        }
        if num_words > self.seen_bits.capacity() {
            let add_bytes = num_words
                .saturating_sub(self.seen_bits.capacity())
                .saturating_mul(size_of::<u64>());
            budget.pre_admit(add_bytes)?;
        }
        if self.seen_bits.len() < num_words {
            let add = num_words.saturating_sub(self.seen_bits.len());
            self.seen_bits.reserve_exact(add);
            self.seen_bits.resize(num_words, 0);
        }
        if !same_dict {
            self.seen_bits[..num_words].fill(0);
            self.all_emitted = false;
            self.dict_binds = self.dict_binds.saturating_add(1);
            self.bound = Some(dict_ref.to_retained());
        }
        Ok(false)
    }

    /// Returns `true` if `dict` is already bound and all of its entries have
    /// been emitted.
    #[inline]
    #[must_use]
    pub(super) fn is_full_dict_emitted(&self, dict: &RetainedFlatDict) -> bool {
        self.all_emitted
            && self
                .bound
                .as_ref()
                .is_some_and(|cur| cur.ptr_eq_flat(dict.flat()))
    }

    /// Returns `true` if `cached` is already bound and all of its non-null
    /// entries have been emitted.
    #[inline]
    #[must_use]
    pub(super) fn is_full_dict_emitted_vbv(&self, cached: &Arc<CachedDecodedVarBinView>) -> bool {
        self.all_emitted
            && self
                .bound
                .as_ref()
                .is_some_and(|cur| cur.ptr_eq_cached(cached))
    }

    /// Returns `true` if `code` was already marked in [`Self::seen_bits`] for
    /// `dict` (when `dict` was previously bound via
    /// [`Self::try_bind_bitmap_ref`]).
    #[inline]
    #[must_use]
    pub(super) fn is_bitmap_code_seen(&self, dict: &RetainedFlatDict, code: usize) -> bool {
        if !self
            .bound
            .as_ref()
            .is_some_and(|cur| cur.ptr_eq_flat(dict.flat()))
        {
            return false;
        }
        if self.all_emitted {
            return true;
        }
        let word = code >> 6;
        word < self.seen_bits.len() && (self.seen_bits[word] & (1u64 << (code & 63))) != 0
    }

    /// Returns `true` if `code` was already marked in [`Self::seen_bits`] for
    /// `cached` (when `cached` was previously bound via
    /// [`Self::try_bind_bitmap_ref`]).
    #[inline]
    #[must_use]
    pub(super) fn is_bitmap_code_seen_vbv(
        &self,
        cached: &Arc<CachedDecodedVarBinView>,
        code: usize,
    ) -> bool {
        if !self
            .bound
            .as_ref()
            .is_some_and(|cur| cur.ptr_eq_cached(cached))
        {
            return false;
        }
        if self.all_emitted {
            return true;
        }
        let word = code >> 6;
        word < self.seen_bits.len() && (self.seen_bits[word] & (1u64 << (code & 63))) != 0
    }

    /// Marks `dict` as bound with all entries `0..dict.flat().len()` emitted.
    #[inline]
    pub(super) fn mark_full_dict_emitted(&mut self, dict: &RetainedFlatDict) {
        let same_dict = self
            .bound
            .as_ref()
            .is_some_and(|cur| cur.ptr_eq_flat(dict.flat()));
        if !same_dict {
            self.dict_binds = self.dict_binds.saturating_add(1);
        }
        self.bound = Some(RetainedDict::Flat(dict.clone()));
        self.all_emitted = true;
    }

    /// Marks `cached` as bound with all non-null entries `0..cached.len()`
    /// emitted.
    #[inline]
    pub(super) fn mark_full_dict_emitted_vbv(&mut self, cached: &Arc<CachedDecodedVarBinView>) {
        let same_dict = self
            .bound
            .as_ref()
            .is_some_and(|cur| cur.ptr_eq_cached(cached));
        if !same_dict {
            self.dict_binds = self.dict_binds.saturating_add(1);
        }
        self.bound = Some(RetainedDict::VarBinView(Arc::clone(cached)));
        self.all_emitted = true;
    }

    /// Resolves `code` against `dict_ref` to `Ok(None)` when the dictionary
    /// entry is NULL, or to its cached `(ArenaStr, hash)` handle in `O(1)` when
    /// already seen; otherwise pre-admits arena growth through `budget`,
    /// resolves bytes from `dict_ref`, reuses cached `entry_hashes` when
    /// available, interns once into `arena`, caches the handle, and returns it.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `code` is out of bounds, or
    /// [`DataFusionError::ResourcesExhausted`] if `budget` refuses arena growth,
    /// `arena` extent overflows `u64::MAX`, or a single slice exceeds `u32::MAX`.
    #[inline]
    pub(super) fn resolve_or_intern_ref(
        &mut self,
        dict_ref: DictTileRef<'_>,
        code: u32,
        arena: &mut ByteArena,
        hasher: &LocalByteHasher,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<Option<ArenaStr>> {
        let dict_len = dict_ref.len();
        let idx = usize::try_from(code).map_err(|_| {
            DataFusionError::Internal(format!(
                "dictionary code {code} exceeds usize for dict len={dict_len}"
            ))
        })?;
        if idx >= dict_len {
            return Err(DataFusionError::Internal(format!(
                "dictionary code {code} out of bounds for dict len={dict_len}"
            )));
        }
        if !dict_ref.is_value_valid(idx) {
            return Ok(None);
        }
        if self.seen_gen[idx] == self.cur_gen {
            #[cfg(test)]
            {
                self.dedup_skips = self.dedup_skips.saturating_add(1);
            }
            return Ok(Some(self.cached[idx]));
        }
        let bytes = dict_ref.get_bytes(code).ok_or_else(|| {
            DataFusionError::Internal(format!(
                "dictionary code {code} out of bounds for dict len={dict_len}"
            ))
        })?;
        let interned = if let Some(h) = dict_ref.entry_hashes().and_then(|hs| hs.get(idx).copied())
        {
            try_intern_bytes_with_hash(arena, bytes, h, budget)?
        } else {
            self.hashes_computed = self.hashes_computed.saturating_add(1);
            try_intern_bytes(arena, bytes, hasher, budget)?
        };
        self.cached[idx] = interned;
        if idx < self.cached_slot.len() {
            self.cached_slot[idx] = Self::UNRESOLVED_SLOT;
        }
        self.seen_gen[idx] = self.cur_gen;
        Ok(Some(interned))
    }

    /// Resolves `code` to its cached `(ArenaStr, hash)` handle in `O(1)` if
    /// already seen in the active dictionary; otherwise pre-admits arena growth
    /// through `budget`, resolves bytes from `flat`, reuses cached
    /// `entry_hashes` when available, interns once into `arena`, caches the
    /// handle, and returns it.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `code` is out of bounds, or
    /// [`DataFusionError::ResourcesExhausted`] if `budget` refuses arena growth,
    /// `arena` extent overflows `u64::MAX`, or a single slice exceeds `u32::MAX`.
    #[inline]
    pub(super) fn resolve_or_intern(
        &mut self,
        flat: &FlatDict,
        entry_hashes: Option<&[u64]>,
        code: u32,
        arena: &mut ByteArena,
        hasher: &LocalByteHasher,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<ArenaStr> {
        let idx = usize::try_from(code).map_err(|_| {
            DataFusionError::Internal(format!(
                "dictionary code {code} exceeds usize for flat dict len={}",
                flat.len()
            ))
        })?;
        if idx >= flat.len() {
            return Err(DataFusionError::Internal(format!(
                "dictionary code {code} out of bounds for flat dict len={}",
                flat.len()
            )));
        }
        if self.seen_gen[idx] == self.cur_gen {
            #[cfg(test)]
            {
                self.dedup_skips = self.dedup_skips.saturating_add(1);
            }
            return Ok(self.cached[idx]);
        }
        let bytes = flat.get_bytes(code).ok_or_else(|| {
            DataFusionError::Internal(format!(
                "dictionary code {code} out of bounds for flat dict len={}",
                flat.len()
            ))
        })?;
        let interned = if let Some(h) = entry_hashes.and_then(|hs| hs.get(idx).copied()) {
            try_intern_bytes_with_hash(arena, bytes, h, budget)?
        } else {
            self.hashes_computed = self.hashes_computed.saturating_add(1);
            try_intern_bytes(arena, bytes, hasher, budget)?
        };
        self.cached[idx] = interned;
        if idx < self.cached_slot.len() {
            self.cached_slot[idx] = Self::UNRESOLVED_SLOT;
        }
        self.seen_gen[idx] = self.cur_gen;
        Ok(interned)
    }

    /// Resolves `code` to `(ArenaStr, group_slot)` in `O(1)` using per-slice
    /// memoization, interning into `arena` and probing `groups` at most once
    /// per unique dictionary code per slice.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `code` is out of bounds, or
    /// [`DataFusionError::ResourcesExhausted`] if `budget` refuses arena or
    /// group-table growth.
    ///
    /// # Panics
    ///
    /// Panics if a worker accumulates more than `u32::MAX - 1` distinct groups.
    #[inline]
    pub(super) fn resolve_or_intern_with_slot(
        &mut self,
        dict: &RetainedFlatDict,
        code: u32,
        groups: &mut WorkerGroupTable<FusedGroupKey>,
        arena: &mut ByteArena,
        hasher: &LocalByteHasher,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<(ArenaStr, usize)> {
        let flat = dict.flat();
        let entry_hashes = dict.entry_hashes();
        let idx = usize::try_from(code).map_err(|_| {
            DataFusionError::Internal(format!(
                "dictionary code {code} exceeds usize for flat dict len={}",
                flat.len()
            ))
        })?;
        if idx >= flat.len() {
            return Err(DataFusionError::Internal(format!(
                "dictionary code {code} out of bounds for flat dict len={}",
                flat.len()
            )));
        }
        if self.seen_gen[idx] == self.cur_gen {
            let interned = self.cached[idx];
            let slot_u32 = self.cached_slot[idx];
            if slot_u32 != Self::UNRESOLVED_SLOT {
                #[cfg(test)]
                {
                    self.dedup_skips = self.dedup_skips.saturating_add(1);
                }
                return Ok((interned, slot_u32 as usize));
            }
            let slot = groups.try_probe_or_insert(
                FusedGroupKey::Str(Some(interned)),
                interned.hash,
                arena,
                budget,
            )?;
            let slot_u32 = u32::try_from(slot).expect("worker group slot fits in u32");
            self.cached_slot[idx] = slot_u32;
            #[cfg(test)]
            {
                self.dedup_skips = self.dedup_skips.saturating_add(1);
            }
            return Ok((interned, slot));
        }
        let bytes = flat.get_bytes(code).ok_or_else(|| {
            DataFusionError::Internal(format!(
                "dictionary code {code} out of bounds for flat dict len={}",
                flat.len()
            ))
        })?;
        let interned = if let Some(h) = entry_hashes.and_then(|hs| hs.get(idx).copied()) {
            try_intern_bytes_with_hash(arena, bytes, h, budget)?
        } else {
            self.hashes_computed = self.hashes_computed.saturating_add(1);
            try_intern_bytes(arena, bytes, hasher, budget)?
        };
        let slot = groups.try_probe_or_insert(
            FusedGroupKey::Str(Some(interned)),
            interned.hash,
            arena,
            budget,
        )?;
        let slot_u32 = u32::try_from(slot).expect("worker group slot fits in u32");
        self.cached[idx] = interned;
        self.cached_slot[idx] = slot_u32;
        self.seen_gen[idx] = self.cur_gen;
        Ok((interned, slot))
    }

    /// Estimates heap bytes retained by this cache's generation, handle, slot,
    /// and bitmap tables.
    #[inline]
    #[must_use]
    pub(super) fn allocated_bytes(&self) -> usize {
        self.seen_gen
            .capacity()
            .saturating_mul(size_of::<u32>())
            .saturating_add(self.cached.capacity().saturating_mul(size_of::<ArenaStr>()))
            .saturating_add(self.cached_slot.capacity().saturating_mul(size_of::<u32>()))
            .saturating_add(self.seen_bits.capacity().saturating_mul(size_of::<u64>()))
    }

    /// Drops the retained [`RetainedDict`] handle (both [`RetainedFlatDict`]
    /// and [`CachedDecodedVarBinView`]) so no uncached dictionary outlives the
    /// scan scratch reservation when ingest completes.
    pub(crate) fn unbind(&mut self) {
        self.bound = None;
        self.all_emitted = false;
    }
}
