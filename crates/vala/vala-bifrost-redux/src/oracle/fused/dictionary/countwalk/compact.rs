use super::{
    AggLaneSlot, Arc, ArrayRef, AtomicOrdering, AtomicU64, BYTE_HASHER_SEED, BinaryBuilder,
    BinaryHeap, BinaryViewBuilder, CancellationToken, DataFusionError, DataFusionResult, DataType,
    DictGroupAccumulator, DictGroupAggKind, DictRegistry, DictTopKSpec, DictValuesSlice,
    FusedReservation, GroupKey, HashMap, HashSet, INLINE_STR_MAX, Int64Builder, LargeBinaryBuilder,
    LargeStringBuilder, Mask, MemoryPool, Mutex, Ordering, RADIX_CANCEL_POLL_MASK, RecordBatch,
    RegionDepot, SchemaRef, SliceCodeCounter, StringBuilder, StringViewBuilder,
    oracle_region_depot, prefetch_slice_element,
};
#[cfg(test)]
use super::{AtomicUsize, DictHavingCountFloor, EmitBatchOpts, LengthMetric};

mod table;
#[cfg(test)]
mod tests;
pub(crate) use table::CompactCandidateExtractCtx;

/// Sentinel [`CompactHashRecord::dict_slot`] value indicating that
/// [`CompactHashRecord::code`] indexes a non-dictionary fallback group inside
/// [`CompactWorkerRegistry::fallback_acc`].
pub(crate) const COMPACT_FALLBACK_DICT_SLOT: u32 = u32::MAX;

/// Compact 24-byte fingerprint-count record emitted per positive-count
/// dictionary code without reading string bytes during scan or scatter.
///
/// Partitioned across `P` owner radix partitions by top bits of [`Self::hash`]
/// so equal strings from any worker or dictionary slice always land in the same
/// owner partition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub(crate) struct CompactHashRecord {
    /// Cached 64-bit string fingerprint (`LocalByteHasher` with `BYTE_HASHER_SEED`).
    pub(crate) hash: u64,
    /// Positive row count for `(dict_slot, code)` in this slice (`>= 1`).
    pub(crate) count: u64,
    /// Local slot index in the emitting worker's [`DictRegistry`], or
    /// [`COMPACT_FALLBACK_DICT_SLOT`] for a non-dictionary fallback group.
    pub(crate) dict_slot: u32,
    /// Dictionary code within `registry.get(dict_slot)`, or fallback group
    /// index when `dict_slot == COMPACT_FALLBACK_DICT_SLOT`.
    pub(crate) code: u32,
}

const _: () = {
    assert!(size_of::<CompactHashRecord>() == 24);
};

/// Minimum element count requested from [`oracle_region_depot`] for one
/// fixed-size 64 KiB partition block of 24-byte [`CompactHashRecord`]s
/// (`2,730 * 24 = 65,520 <= 65,536`, mapping to the 64 KiB typed depot class
/// whose exact allocated capacity is `2,731` elements = `65,544` bytes).
const COMPACT_PARTITION_BLOCK_MIN_ELEMS: usize = 65_536 / size_of::<CompactHashRecord>();

/// Exact byte footprint of one 64 KiB [`CompactHashRecord`] block leased from
/// [`oracle_region_depot`].
const COMPACT_PARTITION_BLOCK_BYTES: usize =
    RegionDepot::pooled_vec_capacity_bytes::<CompactHashRecord>(COMPACT_PARTITION_BLOCK_MIN_ELEMS);

const _: () = {
    assert!(COMPACT_PARTITION_BLOCK_MIN_ELEMS == 2_730);
    assert!(COMPACT_PARTITION_BLOCK_BYTES == 2_731 * size_of::<CompactHashRecord>());
};

/// Chain of fixed-size 64 KiB [`oracle_region_depot`]-backed
/// [`CompactHashRecord`] blocks for one compact radix partition.
///
/// Appending never reallocates or copies previously written records: when the
/// tail block fills, a new fixed-size block is leased from
/// [`oracle_region_depot`]. Dropping returns every block back to
/// [`oracle_region_depot`] via [`RegionDepot::put_vec`] for resident page reuse
/// across partitions and queries.
#[derive(Default)]
pub(crate) struct CompactPartitionBlocks {
    /// Fixed-size depot-leased blocks in append order. Every block except
    /// possibly the last is full (`len == capacity`).
    blocks: Vec<Vec<CompactHashRecord>>,
    /// Total number of records stored across all blocks.
    len: usize,
    /// Running exact heap byte footprint (block spine capacity plus sum of all
    /// block capacities) maintained incrementally in `O(1)`.
    allocated_bytes: usize,
}

impl CompactPartitionBlocks {
    /// Creates an empty block chain with zero initial heap allocation.
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            blocks: Vec::new(),
            len: 0,
            allocated_bytes: 0,
        }
    }

    /// Returns the total number of [`CompactHashRecord`]s stored across all
    /// blocks.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when this partition contains zero records.
    #[inline]
    #[must_use]
    pub(crate) const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Borrows the slice of fixed-size record blocks in append order.
    #[inline]
    #[must_use]
    pub(crate) fn blocks(&self) -> &[Vec<CompactHashRecord>] {
        &self.blocks
    }

    /// Returns exact heap bytes currently owned by this partition's block spine
    /// and all leased blocks in `O(1)`.
    #[inline]
    #[must_use]
    pub(crate) const fn allocated_bytes(&self) -> usize {
        self.allocated_bytes
    }
}

impl Drop for CompactPartitionBlocks {
    /// Returns every leased 64 KiB block back to [`oracle_region_depot`] via
    /// [`RegionDepot::put_vec`] for resident page reuse across partitions and
    /// queries.
    ///
    /// Callers must settle or release the owning [`FusedReservation`] before
    /// dropping this value so parked blocks are never counted against an active
    /// query memory reservation while sitting in the depot.
    fn drop(&mut self) {
        if self.blocks.is_empty() {
            return;
        }
        let depot = oracle_region_depot();
        for block in self.blocks.drain(..) {
            depot.put_vec(block);
        }
        self.len = 0;
        self.allocated_bytes = 0;
    }
}

#[cfg(test)]
impl From<Vec<CompactHashRecord>> for CompactPartitionBlocks {
    /// Wraps a test `Vec<CompactHashRecord>` as a single-block
    /// [`CompactPartitionBlocks`] with exact byte-footprint accounting.
    fn from(records: Vec<CompactHashRecord>) -> Self {
        if records.is_empty() {
            return Self::new();
        }
        let len = records.len();
        let rec_bytes = records
            .capacity()
            .saturating_mul(size_of::<CompactHashRecord>());
        let blocks = vec![records];
        let spine_bytes = blocks
            .capacity()
            .saturating_mul(size_of::<Vec<CompactHashRecord>>());
        Self {
            blocks,
            len,
            allocated_bytes: spine_bytes.saturating_add(rec_bytes),
        }
    }
}

/// Maps a 64-bit string `hash` to its owner radix partition index in
/// `0..num_parts` (`num_parts` must be a non-zero power of two) using the top
/// bits of `hash`, keeping low bits unconstrained for per-partition open
/// addressing.
#[inline]
#[must_use]
pub(crate) fn compact_partition_index(hash: u64, num_parts: usize) -> usize {
    if num_parts <= 1 {
        return 0;
    }
    debug_assert!(num_parts.is_power_of_two());
    let shift = 64 - num_parts.trailing_zeros();
    usize::try_from(hash >> shift).unwrap_or(0)
}

/// Read-only dictionary and fallback key registry retained per scan worker so
/// parallel compact merge workers can resolve candidate `(worker_idx, dict_slot, code)`
/// contributions to exact byte slices during Top-K verification.
pub(crate) struct CompactWorkerRegistry {
    /// Pinned dictionary slices observed by this scan worker.
    registry: DictRegistry,
    /// Optional non-dictionary fallback accumulator populated only when a
    /// worker encountered flat-string or Arrow fallback spans.
    fallback_acc: Option<DictGroupAccumulator>,
}

impl CompactWorkerRegistry {
    /// Resolves `(dict_slot, code)` to its exact byte slice, borrowing directly
    /// from a pinned `Flat` / `VarBinView` dictionary or `fallback_acc` string
    /// arena (using `inline_buf` for `<= 12`-byte inline keys), or decoding
    /// ONLY the enclosing `<= 32`-entry restart block into reusable governed
    /// `block_buf` for [`DictValuesSlice::FrontCodedFingerprints`].
    ///
    /// Calls `admit_scratch(needed_len)` BEFORE growing `block_buf`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `admit_scratch`
    /// rejects scratch growth, [`DataFusionError::Internal`] if a dictionary
    /// code or fallback group index is out of bounds or unexpectedly `NULL`,
    /// or [`DataFusionError::External`] if front-coded block decoding fails.
    pub(crate) fn resolve_bytes_into<'a>(
        &'a self,
        dict_slot: u32,
        code: u32,
        inline_buf: &'a mut [u8; INLINE_STR_MAX],
        block_buf: &'a mut Vec<u8>,
        exec_ctx: Option<&mut vortex::array::ExecutionCtx>,
        admit_scratch: &mut impl FnMut(usize) -> DataFusionResult<()>,
    ) -> DataFusionResult<&'a [u8]> {
        if dict_slot == COMPACT_FALLBACK_DICT_SLOT {
            let acc = self.fallback_acc.as_ref().ok_or_else(|| {
                DataFusionError::Internal("missing fallback accumulator for compact record".into())
            })?;
            let grp = code as usize;
            let key = *acc.keys().keys().get(grp).ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "fallback group index {grp} out of bounds for len={}",
                    acc.keys().len()
                ))
            })?;
            let bytes = key
                .str_bytes(acc.keys().arena(), acc.registry(), inline_buf)
                .ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "fallback compact record at group {grp} is not a valid string key"
                    ))
                })?;
            return Ok(bytes);
        }
        let dict = self
            .registry
            .dicts()
            .get(dict_slot as usize)
            .ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "compact dict_slot {dict_slot} out of bounds for len={}",
                    self.registry.dicts().len()
                ))
            })?;
        match dict {
            DictValuesSlice::FrontCodedFingerprints(entry) => {
                use vortex::array::VortexSessionExecute as _;
                let mut fallback_ctx = if exec_ctx.is_none() {
                    Some(crate::oracle::vortex_scan::oracle_vortex_session().create_execution_ctx())
                } else {
                    None
                };
                let ctx = match exec_ctx {
                    Some(c) => c,
                    None => fallback_ctx.as_mut().expect("fallback ctx"),
                };
                let mut admit_err: Option<DataFusionError> = None;
                let resolved =
                    entry.resolve_entry_bytes_into(code, block_buf, ctx, &mut |needed_len| {
                        if let Err(err) = admit_scratch(needed_len) {
                            admit_err = Some(err);
                            return Err(vortex::error::vortex_err!(
                                "query memory pool exhausted growing front-coded block scratch"
                            ));
                        }
                        Ok(())
                    });
                if let Some(err) = admit_err {
                    return Err(err);
                }
                let ok = resolved.map_err(|e| DataFusionError::External(Box::new(e)))?;
                if !ok {
                    return Err(DataFusionError::Internal(format!(
                        "compact front-coded fingerprint record ({dict_slot}, {code}) resolved to NULL or OOB"
                    )));
                }
                Ok(block_buf.as_slice())
            }
            DictValuesSlice::Flat(_) | DictValuesSlice::VarBinView { .. } => {
                dict.get_opt_bytes(code)?.ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "compact dict record ({dict_slot}, {code}) resolved to NULL"
                    ))
                })
            }
        }
    }

    /// Constructs a [`CompactWorkerRegistry`] directly from a [`DictRegistry`]
    /// for unit tests exercising exact collision resolution.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn from_registry_for_test(registry: DictRegistry) -> Self {
        Self {
            registry,
            fallback_acc: None,
        }
    }
}

/// Worker-local compact fingerprint-count collector for single-dictionary
/// `COUNT(*)` / `COUNT(col)` Top-K queries.
///
/// Bypasses worker-local generic `GroupKeyTable` interning completely on
/// dictionary spans: for each positive-count code, emits a 24-byte
/// [`CompactHashRecord`] directly into `num_parts` radix partitions using
/// cached [`DictValuesSlice::entry_hashes`] with zero string-byte reads.
pub(crate) struct CompactFingerprintCollector {
    /// Pinned dictionary slices referenced by emitted [`CompactHashRecord`]s.
    registry: DictRegistry,
    /// `num_parts` radix-partitioned block chains (length is a non-zero power
    /// of two), each backed by fixed-size 64 KiB [`oracle_region_depot`] blocks.
    partitions: Vec<CompactPartitionBlocks>,
    /// Running sum of [`CompactPartitionBlocks::allocated_bytes`] across all
    /// partitions, maintained incrementally in `O(1)`.
    partition_allocated_bytes: usize,
    /// Total `NULL` rows observed by this worker across dictionary and fallback
    /// spans.
    null_count: u64,
    /// Whether at least one SQL `NULL` key was observed by this worker
    /// (tracked independently of [`Self::null_count`] so `COUNT(key)` with
    /// no `COUNT(*)` still emits `(NULL, 0)` on fallback inputs).
    has_null_group: bool,
    /// Total non-null records emitted across all partitions.
    total_records: usize,
    /// Deterministic 64-bit byte hasher matching `FlatDict::compute_entry_hashes`
    /// (used only for non-`FlatDict` `VarBinView` dictionaries lacking cached
    /// hashes).
    hasher: datafusion::common::hash_utils::LocalByteHasher,
    /// Lazily allocated fallback accumulator used ONLY when a scan batch
    /// contains non-dictionary flat-string spans.
    fallback_acc: Option<DictGroupAccumulator>,
    /// Aggregate kinds mirrored for lazy fallback accumulator creation.
    aggs: Vec<DictGroupAggKind>,
}

impl CompactFingerprintCollector {
    /// Creates an empty collector partitioned into `num_parts` radix buckets
    /// (`num_parts` must be a non-zero power of two).
    #[must_use]
    pub(crate) fn new(aggs: &[DictGroupAggKind], num_parts: usize) -> Self {
        let parts = num_parts.max(1).next_power_of_two();
        Self {
            registry: DictRegistry::default(),
            partitions: (0..parts).map(|_| CompactPartitionBlocks::new()).collect(),
            partition_allocated_bytes: 0,
            null_count: 0,
            has_null_group: false,
            total_records: 0,
            hasher: datafusion::common::hash_utils::LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            fallback_acc: None,
            aggs: aggs.to_vec(),
        }
    }

    /// Returns `true` when this collector has observed zero records and zero
    /// `NULL` rows.
    #[inline]
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.total_records == 0
            && self.null_count == 0
            && !self.has_null_group
            && self
                .fallback_acc
                .as_ref()
                .is_none_or(DictGroupAccumulator::is_empty)
    }

    /// Returns a conservative upper bound on additional registry bytes needed
    /// to pin `additional_dicts` new dictionary slices.
    #[inline]
    #[must_use]
    pub(crate) fn registry_growth_bytes(&self, additional_dicts: usize) -> usize {
        self.registry.worst_case_growth_bytes(additional_dicts)
    }

    /// Returns exact heap bytes currently allocated by this collector's
    /// partition block chains, pinned dictionary registry, and optional
    /// fallback accumulator in `O(1)`.
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let part_headers = self
            .partitions
            .capacity()
            .saturating_mul(size_of::<CompactPartitionBlocks>());
        part_headers
            .saturating_add(self.partition_allocated_bytes)
            .saturating_add(self.registry.allocated_bytes())
            .saturating_add(
                self.fallback_acc
                    .as_ref()
                    .map_or(0, DictGroupAccumulator::allocated_bytes),
            )
    }

    /// Cold path for [`Self::push_record_reserved`] that pre-admits a new
    /// fixed-size 64 KiB [`oracle_region_depot`] block (plus the transient
    /// overlap peak of old + new outer block spine during reallocation) on
    /// `pre_admit` BEFORE acquiring the block, updates incremental byte
    /// accounting in `O(1)`, and reconciles down to the post-reallocation
    /// footprint when the spine reallocated.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
    /// or fallible spine allocation rejects the new block.
    #[cold]
    #[inline(never)]
    fn push_record_new_block_reserved(
        &mut self,
        part_idx: usize,
        record: CompactHashRecord,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        let old_spine_cap = self.partitions[part_idx].blocks.capacity();
        let need_spine_grow = self.partitions[part_idx].blocks.len() == old_spine_cap;
        let new_spine_cap = if old_spine_cap == 0 {
            4
        } else {
            old_spine_cap.saturating_mul(2)
        };
        // During spine reallocation both old and new spine buffers coexist in
        // memory; `old_spine_cap` is already counted in `self.allocated_bytes()`,
        // so adding `new_spine_cap` bytes admits the exact `(old + new)` peak.
        let spine_peak_add_bytes = if need_spine_grow {
            new_spine_cap.saturating_mul(size_of::<Vec<CompactHashRecord>>())
        } else {
            0
        };
        let peak_add_bytes = spine_peak_add_bytes.saturating_add(COMPACT_PARTITION_BLOCK_BYTES);
        if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
            let peak_target = external_bytes
                .saturating_add(self.allocated_bytes())
                .saturating_add(peak_add_bytes);
            reservation.sync(peak_target)?;
        }
        let part = &mut self.partitions[part_idx];
        if need_spine_grow {
            part.blocks
                .try_reserve_exact(new_spine_cap - old_spine_cap)
                .map_err(|e| {
                    DataFusionError::ResourcesExhausted(format!(
                        "compact partition block spine allocation failed: {e}"
                    ))
                })?;
        }
        let actual_spine_grow_bytes = part
            .blocks
            .capacity()
            .saturating_sub(old_spine_cap)
            .saturating_mul(size_of::<Vec<CompactHashRecord>>());
        let mut block =
            oracle_region_depot().take_vec::<CompactHashRecord>(COMPACT_PARTITION_BLOCK_MIN_ELEMS);
        let actual_block_bytes = block
            .capacity()
            .saturating_mul(size_of::<CompactHashRecord>());
        block.push(record);
        part.blocks.push(block);
        part.len = part.len.saturating_add(1);
        let net_added_bytes = actual_spine_grow_bytes.saturating_add(actual_block_bytes);
        part.allocated_bytes = part.allocated_bytes.saturating_add(net_added_bytes);
        self.partition_allocated_bytes = self
            .partition_allocated_bytes
            .saturating_add(net_added_bytes);
        if need_spine_grow
            && old_spine_cap > 0
            && let Some((reservation, external_bytes)) = pre_admit.as_mut()
        {
            reservation.sync_exact(external_bytes.saturating_add(self.allocated_bytes()))?;
        }
        Ok(())
    }

    /// Pushes `record` into radix partition `part_idx` without updating
    /// [`Self::total_records`], allowing tight per-chunk loops to accumulate
    /// record counts in a local register and flush once per chunk.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
    /// rejects a new partition block.
    #[inline]
    fn push_into_part_reserved(
        &mut self,
        part_idx: usize,
        record: CompactHashRecord,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        let part = &mut self.partitions[part_idx];
        if let Some(tail) = part.blocks.last_mut()
            && tail.len() < tail.capacity()
        {
            tail.push(record);
            part.len = part.len.saturating_add(1);
            return Ok(());
        }
        self.push_record_new_block_reserved(part_idx, record, pre_admit)
    }

    /// Pushes `record` into radix partition `part_idx` without reallocating or
    /// copying existing records, leasing a new fixed-size 64 KiB block from
    /// [`oracle_region_depot`] under `pre_admit` only when the tail block is
    /// full.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
    /// rejects a new partition block.
    #[inline]
    fn push_record_reserved(
        &mut self,
        part_idx: usize,
        record: CompactHashRecord,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        self.push_into_part_reserved(part_idx, record, pre_admit)?;
        self.total_records = self.total_records.saturating_add(1);
        Ok(())
    }

    /// Emits one [`CompactHashRecord`] per positive-count dictionary code in
    /// `counter` directly into `self.partitions` without interning into a
    /// worker-local hash table or reading string bytes when `dict_slice` has
    /// cached [`DictValuesSlice::entry_hashes`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation,
    /// [`DataFusionError::ResourcesExhausted`] on memory-pool refusal, or
    /// [`DataFusionError::Internal`] if a dictionary code is out of bounds.
    pub(crate) fn consume_live_codes_with_reservation(
        &mut self,
        dict_slice: DictValuesSlice,
        counter: &SliceCodeCounter,
        cancel: Option<&CancellationToken>,
        mut pre_admit: Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        /// Lookahead distance (in touched codes) for software-pipelined L2/L3
        /// prefetching of cached dictionary entry hashes during sparse flushes.
        const SPARSE_HASH_PREFETCH_DIST: usize = 8;

        let mut total_null_count = counter.null_count();
        let live_count = counter.live_code_count();
        if live_count > 0 {
            let dict_slot = if let Some(existing) = self.registry.slot_of(&dict_slice) {
                existing
            } else {
                self.registry.register(dict_slice.clone())
            };
            let cached_hashes = dict_slice.entry_hashes();
            let num_parts = self.partitions.len();
            debug_assert!(num_parts.is_power_of_two());
            let part_shift: u32 = if num_parts <= 1 {
                0
            } else {
                64 - num_parts.trailing_zeros()
            };
            let part_mask = num_parts.saturating_sub(1);
            let poll_chunk = RADIX_CANCEL_POLL_MASK.saturating_add(1);
            let dense = counter.is_dense();

            if let DictValuesSlice::FrontCodedFingerprints(ref fp_entry) = dict_slice {
                let fps = fp_entry.table.fingerprints();
                let validity = fp_entry.table.validity.as_ref();
                if dense {
                    let counts = counter.counts();
                    let valid_len = counts.len().min(fps.len());
                    if u32::try_from(valid_len.saturating_sub(1)).is_err() {
                        return Err(DataFusionError::Internal(format!(
                            "dictionary length {valid_len} exceeds u32 code range"
                        )));
                    }
                    let mut base = 0_usize;
                    while base < valid_len {
                        if cancel.is_some_and(CancellationToken::is_cancelled) {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        let end = base.saturating_add(poll_chunk).min(valid_len);
                        let cnt_chunk = &counts[base..end];
                        let fp_chunk = &fps[base..end];
                        let mut code = u32::try_from(base).unwrap_or(0);
                        let mut chunk_added = 0_usize;
                        for i in 0..cnt_chunk.len() {
                            let cnt = cnt_chunk[i];
                            if cnt != 0 {
                                let count = u64::from(cnt);
                                if validity.is_some_and(|bits| !bits.value(base + i)) {
                                    total_null_count = total_null_count.saturating_add(count);
                                } else {
                                    let hash = fp_chunk[i][0];
                                    let part_idx = usize::try_from(hash >> part_shift).unwrap_or(0)
                                        & part_mask;
                                    self.push_into_part_reserved(
                                        part_idx,
                                        CompactHashRecord {
                                            hash,
                                            count,
                                            dict_slot,
                                            code,
                                        },
                                        &mut pre_admit,
                                    )?;
                                    chunk_added = chunk_added.saturating_add(1);
                                }
                            }
                            code = code.wrapping_add(1);
                        }
                        self.total_records = self.total_records.saturating_add(chunk_added);
                        base = end;
                    }
                    if counts.len() > fps.len() {
                        for (offset, &cnt) in counts[fps.len()..].iter().enumerate() {
                            if cnt != 0 {
                                let code = fps.len().saturating_add(offset);
                                return Err(DataFusionError::Internal(format!(
                                    "dictionary code {code} out of bounds for dict_len={}",
                                    fps.len()
                                )));
                            }
                        }
                    }
                } else {
                    let fps_len = fps.len();
                    for code_chunk in counter.touched().chunks(poll_chunk) {
                        if cancel.is_some_and(CancellationToken::is_cancelled) {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        let chunk_len = code_chunk.len();
                        let mut chunk_added = 0_usize;
                        for i in 0..chunk_len {
                            let pf_i = i + SPARSE_HASH_PREFETCH_DIST;
                            if pf_i < chunk_len {
                                let next_code = code_chunk[pf_i] as usize;
                                if next_code < fps_len {
                                    prefetch_slice_element(fps, next_code);
                                }
                            }
                            let code = code_chunk[i];
                            let count = counter.count_of(code);
                            if count == 0 {
                                continue;
                            }
                            let code_idx = code as usize;
                            let fp = *fps.get(code_idx).ok_or_else(|| {
                                DataFusionError::Internal(format!(
                                    "dictionary code {code} out of bounds for dict_len={fps_len}"
                                ))
                            })?;
                            if validity.is_some_and(|bits| !bits.value(code_idx)) {
                                total_null_count = total_null_count.saturating_add(count);
                                continue;
                            }
                            let hash = fp[0];
                            let part_idx =
                                usize::try_from(hash >> part_shift).unwrap_or(0) & part_mask;
                            self.push_into_part_reserved(
                                part_idx,
                                CompactHashRecord {
                                    hash,
                                    count,
                                    dict_slot,
                                    code,
                                },
                                &mut pre_admit,
                            )?;
                            chunk_added = chunk_added.saturating_add(1);
                        }
                        self.total_records = self.total_records.saturating_add(chunk_added);
                    }
                }
            } else if dense {
                let counts = counter.counts();
                if let Some(hashes) = cached_hashes {
                    let valid_len = counts.len().min(hashes.len());
                    if u32::try_from(valid_len.saturating_sub(1)).is_err() {
                        return Err(DataFusionError::Internal(format!(
                            "dictionary length {valid_len} exceeds u32 code range"
                        )));
                    }
                    let mut base = 0_usize;
                    while base < valid_len {
                        if cancel.is_some_and(CancellationToken::is_cancelled) {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        let end = base.saturating_add(poll_chunk).min(valid_len);
                        let cnt_chunk = &counts[base..end];
                        let hash_chunk = &hashes[base..end];
                        let mut code = u32::try_from(base).unwrap_or(0);
                        let mut chunk_added = 0_usize;
                        for i in 0..cnt_chunk.len() {
                            let cnt = cnt_chunk[i];
                            if cnt != 0 {
                                let hash = hash_chunk[i];
                                let part_idx =
                                    usize::try_from(hash >> part_shift).unwrap_or(0) & part_mask;
                                self.push_into_part_reserved(
                                    part_idx,
                                    CompactHashRecord {
                                        hash,
                                        count: u64::from(cnt),
                                        dict_slot,
                                        code,
                                    },
                                    &mut pre_admit,
                                )?;
                                chunk_added = chunk_added.saturating_add(1);
                            }
                            code = code.wrapping_add(1);
                        }
                        self.total_records = self.total_records.saturating_add(chunk_added);
                        base = end;
                    }
                    if counts.len() > hashes.len() {
                        for (offset, &cnt) in counts[hashes.len()..].iter().enumerate() {
                            if cnt != 0 {
                                let code = hashes.len().saturating_add(offset);
                                return Err(DataFusionError::Internal(format!(
                                    "dictionary code {code} out of bounds for dict_len={}",
                                    hashes.len()
                                )));
                            }
                        }
                    }
                } else {
                    if u32::try_from(counts.len().saturating_sub(1)).is_err() {
                        return Err(DataFusionError::Internal(format!(
                            "dictionary length {} exceeds u32 code range",
                            counts.len()
                        )));
                    }
                    let mut base = 0_usize;
                    while base < counts.len() {
                        if cancel.is_some_and(CancellationToken::is_cancelled) {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        let end = base.saturating_add(poll_chunk).min(counts.len());
                        let cnt_chunk = &counts[base..end];
                        let mut code = u32::try_from(base).unwrap_or(0);
                        let mut chunk_added = 0_usize;
                        for &cnt in cnt_chunk {
                            if cnt != 0 {
                                let count = u64::from(cnt);
                                if let Some(bytes) = dict_slice.get_opt_bytes(code)? {
                                    let hash = self.hasher.hash_bytes(bytes);
                                    let part_idx = usize::try_from(hash >> part_shift).unwrap_or(0)
                                        & part_mask;
                                    self.push_into_part_reserved(
                                        part_idx,
                                        CompactHashRecord {
                                            hash,
                                            count,
                                            dict_slot,
                                            code,
                                        },
                                        &mut pre_admit,
                                    )?;
                                    chunk_added = chunk_added.saturating_add(1);
                                } else {
                                    total_null_count = total_null_count.saturating_add(count);
                                }
                            }
                            code = code.wrapping_add(1);
                        }
                        self.total_records = self.total_records.saturating_add(chunk_added);
                        base = end;
                    }
                }
            } else if let Some(hashes) = cached_hashes {
                let hashes_len = hashes.len();
                for code_chunk in counter.touched().chunks(poll_chunk) {
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    let chunk_len = code_chunk.len();
                    let mut chunk_added = 0_usize;
                    for i in 0..chunk_len {
                        let pf_i = i + SPARSE_HASH_PREFETCH_DIST;
                        if pf_i < chunk_len {
                            let next_code = code_chunk[pf_i] as usize;
                            if next_code < hashes_len {
                                prefetch_slice_element(hashes, next_code);
                            }
                        }
                        let code = code_chunk[i];
                        let count = counter.count_of(code);
                        if count == 0 {
                            continue;
                        }
                        let hash = *hashes.get(code as usize).ok_or_else(|| {
                            DataFusionError::Internal(format!(
                                "dictionary code {code} out of bounds for dict_len={hashes_len}"
                            ))
                        })?;
                        let part_idx = usize::try_from(hash >> part_shift).unwrap_or(0) & part_mask;
                        self.push_into_part_reserved(
                            part_idx,
                            CompactHashRecord {
                                hash,
                                count,
                                dict_slot,
                                code,
                            },
                            &mut pre_admit,
                        )?;
                        chunk_added = chunk_added.saturating_add(1);
                    }
                    self.total_records = self.total_records.saturating_add(chunk_added);
                }
            } else {
                for code_chunk in counter.touched().chunks(poll_chunk) {
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    let mut chunk_added = 0_usize;
                    for &code in code_chunk {
                        let count = counter.count_of(code);
                        if count == 0 {
                            continue;
                        }
                        let Some(bytes) = dict_slice.get_opt_bytes(code)? else {
                            total_null_count = total_null_count.saturating_add(count);
                            continue;
                        };
                        let hash = self.hasher.hash_bytes(bytes);
                        let part_idx = usize::try_from(hash >> part_shift).unwrap_or(0) & part_mask;
                        self.push_into_part_reserved(
                            part_idx,
                            CompactHashRecord {
                                hash,
                                count,
                                dict_slot,
                                code,
                            },
                            &mut pre_admit,
                        )?;
                        chunk_added = chunk_added.saturating_add(1);
                    }
                    self.total_records = self.total_records.saturating_add(chunk_added);
                }
            }
        }
        if total_null_count > 0 {
            self.has_null_group = true;
            self.null_count = self.null_count.saturating_add(total_null_count);
        }
        Ok(())
    }

    /// Consumes a non-dictionary Arrow fallback array into the lazily created
    /// [`Self::fallback_acc`], preserving exactness on mixed dict + flat files.
    ///
    /// # Errors
    ///
    /// Propagates memory-pool exhaustion, cancellation, or decoding errors from
    /// [`DictGroupAccumulator::consume_fallback_arrow_with_reservation`].
    pub(crate) fn consume_fallback_arrow_with_reservation(
        &mut self,
        col: &ArrayRef,
        ancestor_mask: Option<&Mask>,
        ctx: &super::super::DictFlushCtx<'_>,
        pre_admit: Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        let non_fallback_bytes = self.allocated_bytes().saturating_sub(
            self.fallback_acc
                .as_ref()
                .map_or(0, DictGroupAccumulator::allocated_bytes),
        );
        let acc = self
            .fallback_acc
            .get_or_insert_with(|| DictGroupAccumulator::new(&self.aggs));
        let mapped_pre_admit =
            pre_admit.map(|(res, ext)| (res, ext.saturating_add(non_fallback_bytes)));
        acc.consume_fallback_arrow_with_reservation(col, ancestor_mask, ctx, mapped_pre_admit)
    }

    /// Estimates worst-case growth for consuming a fallback Arrow column.
    #[must_use]
    pub(crate) fn estimate_arrow_growth(&self, col: &ArrayRef) -> usize {
        if let Some(acc) = &self.fallback_acc {
            acc.estimate_arrow_growth(col)
        } else {
            DictGroupAccumulator::new(&self.aggs).estimate_arrow_growth(col)
        }
    }

    /// Emits any groups accumulated in [`Self::fallback_acc`] into
    /// [`Self::partitions`] using [`COMPACT_FALLBACK_DICT_SLOT`] without an
    /// intermediate staging vector, and records any fallback `NULL` group
    /// independently of its aggregate count (preserving `(NULL, 0)` for
    /// `COUNT(key)` queries without `COUNT(*)`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if partition growth
    /// exceeds the query memory pool.
    pub(crate) fn finalize_fallback_into_partitions(
        &mut self,
        reservation: &mut FusedReservation,
    ) -> DataFusionResult<()> {
        if self
            .fallback_acc
            .as_ref()
            .is_none_or(DictGroupAccumulator::is_empty)
        {
            self.fallback_acc = None;
            return Ok(());
        }
        let count_lane_idx = self
            .aggs
            .iter()
            .position(|a| matches!(a, DictGroupAggKind::CountStar))
            .unwrap_or(0);
        let fallback_is_count_star = matches!(
            self.aggs.get(count_lane_idx),
            Some(DictGroupAggKind::CountStar)
        );
        let Some(acc) = self.fallback_acc.take() else {
            return Ok(());
        };
        let fallback_bytes = acc.allocated_bytes();
        let num_parts = self.partitions.len();
        let fallback_count_lane = match acc.agg_slots.get(count_lane_idx) {
            Some(AggLaneSlot::Count(idx)) => *idx,
            _ => 0,
        };
        let mut emit_res: DataFusionResult<()> = Ok(());
        for grp_idx in 0..acc.keys.len() {
            let key = acc.keys.keys()[grp_idx];
            let count = acc.count_lanes[fallback_count_lane][grp_idx];
            if matches!(key, GroupKey::Null) {
                self.has_null_group = true;
                if fallback_is_count_star {
                    self.null_count = self.null_count.saturating_add(count);
                }
                continue;
            }
            if count == 0 {
                continue;
            }
            let hash = acc.keys.hashes()[grp_idx];
            let part_idx = compact_partition_index(hash, num_parts);
            let code = u32::try_from(grp_idx).expect("fallback group index fits in u32");
            let mut pre_admit = Some((&mut *reservation, fallback_bytes));
            if let Err(err) = self.push_record_reserved(
                part_idx,
                CompactHashRecord {
                    hash,
                    count,
                    dict_slot: COMPACT_FALLBACK_DICT_SLOT,
                    code,
                },
                &mut pre_admit,
            ) {
                emit_res = Err(err);
                break;
            }
        }
        self.fallback_acc = Some(acc);
        emit_res
    }

    /// Consumes this collector into
    /// `(worker_registry, partitions, null_count, has_null_group)`.
    #[must_use]
    pub(crate) fn into_parts(
        self,
    ) -> (
        CompactWorkerRegistry,
        Vec<CompactPartitionBlocks>,
        u64,
        bool,
    ) {
        (
            CompactWorkerRegistry {
                registry: self.registry,
                fallback_acc: self.fallback_acc,
            },
            self.partitions,
            self.null_count,
            self.has_null_group,
        )
    }
}

/// Exact verified winner `(key_bytes, count)` rendered by
/// [`reduce_and_emit_compact_top_k_candidates`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CompactConfirmedWinner {
    /// Exact non-null UTF-8/binary key bytes.
    pub(crate) key_bytes: Vec<u8>,
    /// Exact summed row count across all workers and dictionary slices.
    pub(crate) count: u64,
}

/// Returns the exact heap byte footprint (vector capacity plus owned key
/// payload capacities) retained by a slice/vector of [`CompactConfirmedWinner`].
#[inline]
#[must_use]
pub(crate) fn compact_winners_allocated_bytes(winners: &Vec<CompactConfirmedWinner>) -> usize {
    let vec_bytes = winners
        .capacity()
        .saturating_mul(size_of::<CompactConfirmedWinner>());
    let payload_bytes: usize = winners.iter().map(|w| w.key_bytes.capacity()).sum();
    vec_bytes.saturating_add(payload_bytes)
}

/// Lightweight unrendered Top-K candidate referencing an exact representative
/// `(worker_idx, dict_slot, code)` in [`CompactWorkerRegistry`] plus its exact
/// summed `count`.
///
/// Carried across owner radix partitions into global count reduction with zero
/// owned output string allocations. Candidates strictly below the global
/// `K`-th count threshold are eliminated before output rendering; per-partition
/// tie tails remain strictly `O(K)`-bounded via worst-first binary-heap
/// compaction once a partition's tie tail exceeds `max(2 * K, 64)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CompactTopKCandidate {
    /// Exact summed row count across all workers and dictionary slices.
    pub(crate) count: u64,
    /// Index into the worker registry slice (`workers: &[CompactWorkerRegistry]`).
    pub(crate) worker_idx: u32,
    /// Dictionary slot (`COMPACT_FALLBACK_DICT_SLOT` for fallback accumulator).
    pub(crate) dict_slot: u32,
    /// Dictionary code (or fallback group index).
    pub(crate) code: u32,
}

/// Returns the exact heap byte footprint retained by a vector of
/// [`CompactTopKCandidate`].
#[inline]
#[must_use]
pub(crate) fn compact_candidates_allocated_bytes(candidates: &Vec<CompactTopKCandidate>) -> usize {
    candidates
        .capacity()
        .saturating_mul(size_of::<CompactTopKCandidate>())
}

/// Test-only execution counters tracking late Top-K candidate reduction and
/// string rendering work separately from boundary tie-comparison decoding.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct CompactTopKRenderMetrics {
    /// Number of owner radix partitions created for this execution.
    pub(crate) radix_partitions: AtomicUsize,
    /// Number of candidates eliminated by global count reduction (`count < T`)
    /// before any string rendering.
    pub(crate) globally_eliminated_candidates: AtomicUsize,
    /// Number of output-payload string renderings performed for candidates
    /// eliminated by global count reduction (must remain `0`).
    pub(crate) eliminated_output_renderings: AtomicUsize,
    /// Number of output-payload string renderings performed for final global
    /// surviving rows (bounded by `<= K` before `OFFSET`).
    pub(crate) output_payload_renderings: AtomicUsize,
    /// Number of string decodes performed specifically for lexical tie-break
    /// comparison on the `K`-th count boundary (tracked separately from output
    /// rendering).
    pub(crate) tie_comparison_decodes: AtomicUsize,
    /// Maximum compressed entries decoded in any single front-coded restart
    /// block call touched during tie-breaking or output rendering.
    pub(crate) max_compressed_restart_entries: AtomicUsize,
}

/// Shared monotonic lower bound on the global `K`-th largest count across
/// key-disjoint owner radix partitions.
///
/// Because owner radix partitions are strictly key-disjoint, every exact
/// candidate count observed from a completed partition (plus the optional
/// global `NULL` group) represents a distinct key. Once `limit` distinct counts
/// have been observed, the smallest of those top `limit` counts is a sound
/// global lower bound: any bucket or candidate with `count < floor()` is
/// mathematically eliminated from the global Top-`K`.
pub(crate) struct CompactGlobalCountFloor {
    /// Current confirmed global `K`-th largest count (`0` until `limit`
    /// distinct counts have been observed).
    floor: AtomicU64,
    /// Min-heap retaining the top `limit` observed counts across completed
    /// partitions.
    top_counts: Mutex<BinaryHeap<std::cmp::Reverse<u64>>>,
    /// Target Top-K bound (`limit + offset`).
    limit: usize,
}

impl CompactGlobalCountFloor {
    /// Creates a new shared global count floor for `limit`, pre-admitting its
    /// `limit`-entry count heap on `reservation`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `reservation` rejects
    /// the count heap backing bytes or allocation fails.
    pub(crate) fn try_new_reserved(
        limit: usize,
        reservation: &mut FusedReservation,
    ) -> DataFusionResult<Self> {
        let bytes = limit
            .checked_mul(size_of::<std::cmp::Reverse<u64>>())
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted(format!(
                    "compact global count floor heap byte overflow for limit={limit}"
                ))
            })?;
        reservation.sync_exact(bytes)?;
        let mut buf: Vec<std::cmp::Reverse<u64>> = Vec::new();
        buf.try_reserve_exact(limit).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!(
                "compact global count floor heap allocation failed: {e}"
            ))
        })?;
        Ok(Self {
            floor: AtomicU64::new(0),
            top_counts: Mutex::new(BinaryHeap::from(buf)),
            limit,
        })
    }

    /// Returns the current confirmed global `K`-th count lower bound.
    #[inline]
    #[must_use]
    pub(crate) fn floor(&self) -> u64 {
        self.floor.load(AtomicOrdering::Relaxed)
    }

    /// Records one exact distinct-key count (such as the optional global `NULL`
    /// group) and advances [`Self::floor`] if the `limit`-th largest count rises.
    pub(crate) fn observe_count(&self, count: u64) {
        if self.limit == 0 || count <= self.floor() {
            return;
        }
        let Ok(mut heap) = self.top_counts.lock() else {
            return;
        };
        if heap.len() < self.limit {
            heap.push(std::cmp::Reverse(count));
            if heap.len() == self.limit
                && let Some(&std::cmp::Reverse(min_top)) = heap.peek()
            {
                self.floor.fetch_max(min_top, AtomicOrdering::Relaxed);
            }
        } else if heap
            .peek()
            .is_some_and(|&std::cmp::Reverse(min_top)| count > min_top)
        {
            let _ = heap.pop();
            heap.push(std::cmp::Reverse(count));
            if let Some(&std::cmp::Reverse(min_top)) = heap.peek() {
                self.floor.fetch_max(min_top, AtomicOrdering::Relaxed);
            }
        }
    }

    /// Records all exact distinct-key counts from one completed radix partition
    /// and advances [`Self::floor`] when the global `K`-th count increases.
    pub(crate) fn observe_candidates(&self, candidates: &[CompactTopKCandidate]) {
        if self.limit == 0 || candidates.is_empty() {
            return;
        }
        let Ok(mut heap) = self.top_counts.lock() else {
            return;
        };
        let mut cur_floor = self.floor.load(AtomicOrdering::Relaxed);
        for cand in candidates {
            let c = cand.count;
            if heap.len() < self.limit {
                heap.push(std::cmp::Reverse(c));
                if heap.len() == self.limit
                    && let Some(&std::cmp::Reverse(min_top)) = heap.peek()
                {
                    cur_floor = cur_floor.max(min_top);
                }
            } else if c > cur_floor
                && heap
                    .peek()
                    .is_some_and(|&std::cmp::Reverse(min_top)| c > min_top)
            {
                let _ = heap.pop();
                heap.push(std::cmp::Reverse(c));
                if let Some(&std::cmp::Reverse(min_top)) = heap.peek() {
                    cur_floor = cur_floor.max(min_top);
                }
            }
        }
        if cur_floor > 0 {
            self.floor.fetch_max(cur_floor, AtomicOrdering::Relaxed);
        }
    }
}

/// Min-heap wrapper over [`CompactTopKCandidate`] ordered by ascending `count`
/// so `BinaryHeap::peek` returns the smallest retained count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReverseCountCandidate(CompactTopKCandidate);

impl PartialOrd for ReverseCountCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ReverseCountCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        other.0.count.cmp(&self.0.count)
    }
}

/// Bounded max-heap wrapper over [`CompactConfirmedWinner`] ordered so the
/// **worst** retained winner sits at the root (`BinaryHeap::peek`).
#[derive(Clone, Debug)]
struct CompactWinnerHeapEntry {
    /// Exact verified non-null winner.
    winner: CompactConfirmedWinner,
    /// Secondary key sort direction (`true` = `DESC`, `false` = `ASC`).
    key_descending: bool,
}

impl CompactWinnerHeapEntry {
    /// Compares two non-null winners in desired output order (`count DESC`,
    /// then `key_bytes` in `key_descending` order).
    #[inline]
    fn cmp_best_first(&self, other: &Self) -> Ordering {
        other.winner.count.cmp(&self.winner.count).then_with(|| {
            if self.key_descending {
                other.winner.key_bytes.cmp(&self.winner.key_bytes)
            } else {
                self.winner.key_bytes.cmp(&other.winner.key_bytes)
            }
        })
    }
}

impl PartialEq for CompactWinnerHeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_best_first(other) == Ordering::Equal
    }
}

impl Eq for CompactWinnerHeapEntry {}

impl PartialOrd for CompactWinnerHeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CompactWinnerHeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_best_first(other)
    }
}

/// 32-byte generation-stamped open-addressed hash-count bucket inside
/// [`CompactHashBucketTable`].
///
/// `generation != table.current_gen` unambiguously marks an empty/stale slot
/// (since freshly zeroed slots have `generation == 0` and `current_gen` is
/// always `>= 1`), enabling `O(1)` partition clears with zero `memset` while
/// still allowing `hash == 0` without a separate occupied bitmap.
///
/// Each bucket also records the first contributing `(worker_idx, dict_slot,
/// code)` and `contrib_count`. When `contrib_count == 1`, all rows in the
/// bucket came from a single exact dictionary entry, so
/// [`CompactHashBucketTable::extract_top_k_candidates_with_ctx`] extracts it
/// directly from the bucket without rescanning partition records. If
/// `worker_idx > u16::MAX`,
/// `contrib_count` is set to `2` so Phase B resolves exact provenance using the
/// full `u32` worker index from `part_chunks`.
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct CompactHashBucket {
    /// 64-bit string hash.
    hash: u64,
    /// Exact upper bound on any single string's count in this hash bucket.
    total_count: u64,
    /// Dictionary slot (or `COMPACT_FALLBACK_DICT_SLOT`) of the first
    /// contribution inserted into this bucket.
    first_dict_slot: u32,
    /// Dictionary code (or fallback group index) of the first contribution
    /// inserted into this bucket.
    first_code: u32,
    /// Generation stamp matching [`CompactHashBucketTable::current_gen`] for
    /// live slots (`0` or any prior generation = empty slot).
    generation: u32,
    /// Worker index of the first contribution inserted into this bucket (valid
    /// when `contrib_count == 1`).
    first_worker_idx: u16,
    /// Distinct-source counter (`0` = empty, `1` = single exact source stored
    /// inline, `>= 2` = multiple sources requiring exact-equality collection
    /// only if selected as a Top-K candidate).
    contrib_count: u16,
}

const _: () = {
    assert!(size_of::<CompactHashBucket>() == 32);
};

/// Estimates conservative physical SwissTable heap bytes for a `HashMap` or
/// `HashSet` with logical capacity `cap` and `entry_bytes`-wide entries.
#[inline]
#[must_use]
fn estimate_compact_hash_table_bytes(cap: usize, entry_bytes: usize) -> usize {
    if cap == 0 {
        return 0;
    }
    let buckets = cap
        .saturating_mul(8)
        .div_ceil(7)
        .max(16)
        .next_power_of_two();
    buckets
        .saturating_mul(entry_bytes.saturating_add(1))
        .saturating_add(16)
}

/// Reusable, memory-reserved scratch state owned by [`CompactHashBucketTable`]
/// and reused across resolution rounds and across radix partitions on one merge
/// worker.
///
/// Field declaration order drops all owned heap containers BEFORE dropping
/// [`Self::reservation`], ensuring heap memory is freed before the
/// corresponding `MemoryPool` charge is released.
#[derive(Default)]
struct CompactResolveScratch {
    /// Reusable min-heap buffer for Round 1 top-`batch_size` candidate
    /// selection (`Reverse((total_count, hash, slot_idx))`).
    cand_heap: BinaryHeap<std::cmp::Reverse<(u64, u64, usize)>>,
    /// Reusable sorted candidate batch `(total_count, hash, slot_idx)` for
    /// Round 1.
    batch: Vec<(u64, u64, usize)>,
    /// Reusable sorted list of remaining unresolved candidates
    /// `(total_count, hash, slot_idx)` populated at most once per partition
    /// when Round 1 does not prove completion, eliminating full-table slot
    /// rescans on Rounds 2..N.
    remaining: Vec<(u64, u64, usize)>,
    /// Boundary hashes (`total_count == max_remaining_unresolved`) resolved in
    /// Round 1, consulted only once during the Round 2 filtered scan.
    round1_boundary_hashes: HashSet<u64>,
    /// Reusable `hash -> multi_contribs index` lookup table for Phase B
    /// multi-source candidate collection.
    multi_map: HashMap<u64, usize>,
    /// Reusable per-candidate contribution lists for Phase B (inner `Vec`
    /// capacities are retained across rounds and partitions).
    multi_contribs: Vec<Vec<(u32, u32, u32, u64)>>,
    /// Incremental sum of `v.capacity() * size_of::<(u32, u32, u32, u64)>()`
    /// across all inner vectors in [`Self::multi_contribs`].
    multi_contrib_cap_bytes: usize,
    /// Reusable governed byte buffer for deferred single-block front-coded
    /// dictionary resolution via `resolve_entry_bytes_into`.
    block_buf: Vec<u8>,
    /// Pool identity to which [`Self::reservation`] is currently bound.
    pool: Option<Arc<dyn MemoryPool>>,
    /// Continuous memory reservation covering all heap buffers in this struct.
    reservation: Option<FusedReservation>,
    /// Diagnostic count of backing-capacity growths for `cand_heap` / `batch`
    /// (for verifying cross-round and cross-partition scratch reuse in tests).
    #[cfg(test)]
    alloc_count: usize,
}

impl CompactResolveScratch {
    /// Releases all retained scratch buffers and drops the bound
    /// [`FusedReservation`], immediately returning all reserved bytes to the
    /// memory pool.
    fn release(&mut self) {
        self.cand_heap = BinaryHeap::new();
        self.batch = Vec::new();
        self.remaining = Vec::new();
        self.round1_boundary_hashes = HashSet::new();
        self.multi_map = HashMap::new();
        self.multi_contribs = Vec::new();
        self.multi_contrib_cap_bytes = 0;
        self.block_buf = Vec::new();
        self.reservation = None;
        self.pool = None;
    }

    /// Returns exact heap bytes currently retained by the non-Phase-B scratch
    /// buffers (`cand_heap`, `batch`, `remaining`, `round1_boundary_hashes`).
    #[inline]
    #[must_use]
    fn base_allocated_bytes(&self) -> usize {
        self.cand_heap
            .capacity()
            .saturating_mul(size_of::<std::cmp::Reverse<(u64, u64, usize)>>())
            .saturating_add(
                self.batch
                    .capacity()
                    .saturating_mul(size_of::<(u64, u64, usize)>()),
            )
            .saturating_add(
                self.remaining
                    .capacity()
                    .saturating_mul(size_of::<(u64, u64, usize)>()),
            )
            .saturating_add(estimate_compact_hash_table_bytes(
                self.round1_boundary_hashes.capacity(),
                size_of::<u64>(),
            ))
    }

    /// Returns exact heap bytes currently retained by Phase B multi-source
    /// scratch buffers (`multi_map`, outer `multi_contribs`, and inner
    /// contribution vectors).
    #[inline]
    #[must_use]
    fn multi_allocated_bytes(&self) -> usize {
        estimate_compact_hash_table_bytes(self.multi_map.capacity(), size_of::<(u64, usize)>())
            .saturating_add(
                self.multi_contribs
                    .capacity()
                    .saturating_mul(size_of::<Vec<(u32, u32, u32, u64)>>()),
            )
            .saturating_add(self.multi_contrib_cap_bytes)
    }

    /// Returns total heap bytes currently retained by all scratch buffers.
    #[inline]
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        self.base_allocated_bytes()
            .saturating_add(self.multi_allocated_bytes())
            .saturating_add(self.block_buf.capacity())
    }

    /// Prepares this scratch state for a new resolution call on `pool`,
    /// clearing logical contents while retaining backing capacities whenever
    /// `pool` matches the previously bound pool.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if syncing the retained
    /// reservation against `pool` fails.
    fn prepare_for_pool(&mut self, pool: &Arc<dyn MemoryPool>) -> DataFusionResult<()> {
        if self.pool.as_ref().is_none_or(|p| !Arc::ptr_eq(p, pool)) {
            self.release();
            self.pool = Some(Arc::clone(pool));
            self.reservation = Some(FusedReservation::new(
                "FusedDictGroupExec[compact_resolve]",
                pool,
            ));
        } else {
            self.cand_heap.clear();
            self.batch.clear();
            self.remaining.clear();
            self.round1_boundary_hashes.clear();
            self.multi_map.clear();
            for v in &mut self.multi_contribs {
                v.clear();
            }
            self.block_buf.clear();
        }
        let cur = self.allocated_bytes();
        if let Some(res) = self.reservation.as_mut() {
            res.sync_exact(cur)?;
        }
        Ok(())
    }

    /// Ensures [`Self::cand_heap`] and [`Self::batch`] have capacity for at
    /// least `cand_heap_cap` and `batch_cap` elements respectively,
    /// pre-admitting reallocation peak bytes BEFORE allocating.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory admission or
    /// fallible allocation fails.
    fn ensure_round1_capacity(
        &mut self,
        cand_heap_cap: usize,
        batch_cap: usize,
    ) -> DataFusionResult<()> {
        if self.cand_heap.capacity() < cand_heap_cap {
            let add_peak =
                cand_heap_cap.saturating_mul(size_of::<std::cmp::Reverse<(u64, u64, usize)>>());
            let cur = self.allocated_bytes();
            if let Some(res) = self.reservation.as_mut() {
                res.sync_exact(cur.saturating_add(add_peak))?;
            }
            let mut buf = std::mem::take(&mut self.cand_heap).into_vec();
            buf.clear();
            buf.try_reserve_exact(cand_heap_cap).map_err(|e| {
                DataFusionError::ResourcesExhausted(format!(
                    "compact candidate heap allocation failed: {e}"
                ))
            })?;
            self.cand_heap = BinaryHeap::from(buf);
            #[cfg(test)]
            {
                self.alloc_count = self.alloc_count.saturating_add(1);
            }
            let after = self.allocated_bytes();
            if let Some(res) = self.reservation.as_mut() {
                res.sync_exact(after)?;
            }
        }
        if self.batch.capacity() < batch_cap {
            let add_peak = batch_cap.saturating_mul(size_of::<(u64, u64, usize)>());
            let cur = self.allocated_bytes();
            if let Some(res) = self.reservation.as_mut() {
                res.sync_exact(cur.saturating_add(add_peak))?;
            }
            self.batch.clear();
            self.batch.try_reserve_exact(batch_cap).map_err(|e| {
                DataFusionError::ResourcesExhausted(format!(
                    "compact candidate batch allocation failed: {e}"
                ))
            })?;
            #[cfg(test)]
            {
                self.alloc_count = self.alloc_count.saturating_add(1);
            }
            let after = self.allocated_bytes();
            if let Some(res) = self.reservation.as_mut() {
                res.sync_exact(after)?;
            }
        }
        Ok(())
    }

    /// Ensures [`Self::round1_boundary_hashes`] can hold at least `needed`
    /// hashes without rehashing, pre-admitting peak bytes BEFORE growing.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory admission
    /// fails.
    fn ensure_boundary_hashes_capacity(&mut self, needed: usize) -> DataFusionResult<()> {
        if needed <= self.round1_boundary_hashes.capacity() {
            return Ok(());
        }
        let target_cap = needed.max(16).next_power_of_two();
        let add_peak = estimate_compact_hash_table_bytes(target_cap, size_of::<u64>());
        let cur = self.allocated_bytes();
        if let Some(res) = self.reservation.as_mut() {
            res.sync_exact(cur.saturating_add(add_peak))?;
        }
        self.round1_boundary_hashes
            .reserve(target_cap.saturating_sub(self.round1_boundary_hashes.len()));
        let after = self.allocated_bytes();
        if let Some(res) = self.reservation.as_mut() {
            res.sync_exact(after)?;
        }
        Ok(())
    }

    /// Appends `entry` to [`Self::remaining`], pre-admitting geometric growth
    /// peak bytes BEFORE reallocating.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory admission or
    /// fallible allocation fails.
    #[inline]
    fn push_remaining(&mut self, entry: (u64, u64, usize)) -> DataFusionResult<()> {
        if self.remaining.len() == self.remaining.capacity() {
            self.grow_remaining()?;
        }
        self.remaining.push(entry);
        Ok(())
    }

    /// Cold path that doubles [`Self::remaining`] capacity after pre-admitting
    /// old + new buffer overlap on [`Self::reservation`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory admission or
    /// fallible allocation fails.
    #[cold]
    #[inline(never)]
    fn grow_remaining(&mut self) -> DataFusionResult<()> {
        let old_cap = self.remaining.capacity();
        let new_cap = if old_cap == 0 {
            64
        } else {
            old_cap.saturating_mul(2)
        };
        let add_peak = new_cap.saturating_mul(size_of::<(u64, u64, usize)>());
        let cur = self.allocated_bytes();
        if let Some(res) = self.reservation.as_mut() {
            res.sync_exact(cur.saturating_add(add_peak))?;
        }
        self.remaining
            .try_reserve_exact(new_cap - old_cap)
            .map_err(|e| {
                DataFusionError::ResourcesExhausted(format!(
                    "compact remaining-candidate allocation failed: {e}"
                ))
            })?;
        let after = self.allocated_bytes();
        if let Some(res) = self.reservation.as_mut() {
            res.sync_exact(after)?;
        }
        Ok(())
    }
}

/// Bijective 64-bit avalanche mixer used to derive uniformly distributed
/// overflow-subdivision route bits from any 64-bit bucket hash.
///
/// Because this mixer is deterministic and bijective on `u64`, identical hashes
/// always map to the same sub-partition while sequential or fixed-prefix hashes
/// split evenly across binary subdivision branches.
#[inline]
#[must_use]
const fn compact_overflow_route_hash(mut h: u64) -> u64 {
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// Hash-space sub-partition filter used for bounded-table overflow routing in
/// [`CompactHashBucketTable`].
///
/// At `depth == 0`, every hash matches without extra bit mixing. When a bounded
/// ingest overflows, the active split forks into two disjoint child splits
/// fixing the next bit of [`compact_overflow_route_hash`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CompactHashSubSplit {
    /// Number of route bits currently fixed (`0` = full unfiltered partition).
    pub(crate) depth: u8,
    /// Required low-`depth` bit pattern of [`compact_overflow_route_hash`].
    pub(crate) branch: u64,
}

impl CompactHashSubSplit {
    /// Returns `true` when `hash` belongs to this hash-space sub-partition.
    #[inline]
    #[must_use]
    pub(crate) const fn matches(self, hash: u64) -> bool {
        if self.depth == 0 {
            return true;
        }
        let mask = if self.depth >= 64 {
            u64::MAX
        } else {
            (1_u64 << self.depth) - 1
        };
        (compact_overflow_route_hash(hash) & mask) == self.branch
    }

    /// Splits this sub-partition into two disjoint child sub-partitions on the
    /// next route bit, or returns `None` when maximum route depth (`63`) has
    /// already been reached.
    #[inline]
    #[must_use]
    pub(crate) const fn split_children(self) -> Option<[Self; 2]> {
        if self.depth >= 63 {
            return None;
        }
        let bit = 1_u64 << self.depth;
        let next_depth = self.depth + 1;
        Some([
            Self {
                depth: next_depth,
                branch: self.branch,
            },
            Self {
                depth: next_depth,
                branch: self.branch | bit,
            },
        ])
    }
}

/// Outcome of one bounded partition ingest attempt in
/// [`CompactHashBucketTable::try_ingest_partition_bounded`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CompactBoundedIngestStatus {
    /// All matching non-zero records fit within the bounded load-factor limit
    /// without mid-ingest growth or bucket relocation.
    Complete {
        /// Number of non-zero matching records folded into the table.
        folded_records: usize,
    },
    /// A new distinct hash could not be inserted without exceeding the bounded
    /// table's load-factor limit; the caller must subdivide the hash space
    /// instead of reallocating and relocating live buckets in-place.
    Overflowed {
        /// Number of non-zero matching records folded prior to exhaustion.
        folded_records: usize,
        /// Number of occupied buckets in the table when exhaustion occurred.
        occupied: usize,
    },
}

/// Snapshot of diagnostic and storage counters on [`CompactHashBucketTable`].
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CompactHashBucketTableCounters {
    /// Number of mid-ingest table reallocations/growths (`grow_to` calls).
    pub(crate) ingest_table_growths: usize,
    /// Number of live 32-byte buckets copied/relocated during table growths.
    pub(crate) relocated_live_buckets: usize,
    /// Number of bucket slots written during partition clears (`0` for O(1)
    /// generation-stamped clears; `slots.len()` on `u32::MAX` wraparound).
    pub(crate) partition_clear_slot_writes: usize,
    /// Number of bounded-table overflow subdivisions triggered during ingest.
    pub(crate) overflow_subdivisions: usize,
    /// Current power-of-two bucket slot count.
    pub(crate) bucket_capacity: usize,
    /// Current bucket slot array storage in bytes (`32 * bucket_capacity`).
    pub(crate) bucket_storage_bytes: usize,
    /// Cumulative newly allocated bucket-storage bytes since construction or
    /// the last [`CompactHashBucketTable::reset_counters`] call.
    pub(crate) table_allocation_bytes: usize,
}

/// Tight, memory-reserved open-addressed `(hash -> total_count)` aggregation
/// table reused across owner radix partitions on one merge worker.
pub(crate) struct CompactHashBucketTable {
    /// Power-of-two slot array (`len == 0` until pre-sized or first insert).
    slots: Vec<CompactHashBucket>,
    /// Number of occupied slots (`slot.generation == self.current_gen`).
    occupied: usize,
    /// Maximum occupied count before the next insert would exceed the 70% load
    /// factor (`floor(slots.len() * 7 / 10)`, or `0` when empty).
    growth_limit: usize,
    /// Active non-zero generation stamp (`1..=u32::MAX`) distinguishing live
    /// slots from stale slots left by earlier partitions without zero-filling.
    current_gen: u32,
    /// When `true`, the caller explicitly pinned a bounded capacity via
    /// [`Self::reserve_bounded`], so [`Self::ingest_partition`] never replaces
    /// the table with a larger capacity.
    explicit_bounded: bool,
    /// Set to `true` when [`Self::ingest_partition`] encountered bounded-table
    /// overflow so [`Self::extract_top_k_candidates_with_ctx`] resolves the
    /// partition via [`Self::fold_partition_bounded`] leaf subdivision instead
    /// of in-place table growth.
    overflowed: bool,
    /// Reusable, memory-reserved candidate resolution scratch retained across
    /// resolution rounds and across radix partitions on one merge worker.
    resolve_scratch: CompactResolveScratch,
    /// Number of mid-ingest `grow_to` reallocations since construction or the
    /// last [`Self::reset_counters`].
    #[cfg(test)]
    ingest_table_growths: usize,
    /// Number of live 32-byte buckets copied/relocated during mid-ingest
    /// `grow_to` reallocations since construction or [`Self::reset_counters`].
    #[cfg(test)]
    relocated_live_buckets: usize,
    /// Number of bucket slots overwritten by [`Self::clear_retain_capacity`]
    /// (`0` for O(1) generation bumps; `slots.len()` on `u32::MAX` wraparound).
    #[cfg(test)]
    partition_clear_slot_writes: usize,
    /// Number of bounded-table overflow subdivisions performed by
    /// [`Self::fold_partition_bounded`] since construction or
    /// [`Self::reset_counters`].
    #[cfg(test)]
    overflow_subdivisions: usize,
    /// Cumulative newly allocated bucket-storage bytes since construction or
    /// the last [`Self::reset_counters`].
    #[cfg(test)]
    table_allocation_bytes: usize,
    /// Diagnostic count of `grow_to` rehashes during inserts (for verifying
    /// zero-rehash partition pre-sizing in unit tests).
    #[cfg(test)]
    grow_count: usize,
    /// Diagnostic count of full `self.slots.fill(...)` clears performed by
    /// [`Self::clear_retain_capacity`] (only expected on `u32::MAX -> 1`
    /// generation wraparound).
    #[cfg(test)]
    clear_full_fills: usize,
    /// Diagnostic count of full `self.slots` scans performed by the most recent
    /// [`Self::extract_top_k_candidates_with_ctx`] call.
    #[cfg(test)]
    resolve_slot_scans: usize,
    /// Diagnostic count of candidate extraction rounds executed by the most
    /// recent [`Self::extract_top_k_candidates_with_ctx`] call.
    #[cfg(test)]
    resolve_rounds: usize,
    /// Diagnostic count of mid-merge byte-equality comparisons executed by the
    /// most recent [`Self::extract_top_k_candidates_with_ctx`] call (`0` under
    /// the unified 128-bit `Fp128` merge path).
    #[cfg(test)]
    mid_merge_byte_eq_comparisons: usize,
}

/// Records the maximum compressed restart-block entries decoded for a touched
/// [`DictValuesSlice::FrontCodedFingerprints`] dictionary in test metrics.
#[cfg(test)]
fn record_front_coded_restart_metric(
    workers: &[CompactWorkerRegistry],
    worker_idx: u32,
    dict_slot: u32,
    metrics: &CompactTopKRenderMetrics,
) {
    if dict_slot == COMPACT_FALLBACK_DICT_SLOT {
        return;
    }
    if let Some(DictValuesSlice::FrontCodedFingerprints(entry)) = workers
        .get(worker_idx as usize)
        .and_then(|w| w.registry.dicts().get(dict_slot as usize))
    {
        metrics.max_compressed_restart_entries.fetch_max(
            entry.max_decoded_compressed_views_per_call(),
            AtomicOrdering::Relaxed,
        );
    }
}

/// Borrowed execution context for [`reduce_and_emit_compact_top_k_candidates`].
pub(crate) struct CompactLateReduceCtx<'a> {
    /// Per-worker dictionary/fallback registries kept alive until after global
    /// survivor rendering completes.
    pub(crate) workers: &'a [CompactWorkerRegistry],
    /// Output emission options (null counts, aggregates, Top-K spec, schema).
    pub(crate) opts: &'a CompactEmitOpts<'a>,
    /// Optional caller-owned Vortex execution context for deferred single-block
    /// front-coded dictionary decoding.
    pub(crate) exec_ctx: Option<&'a mut vortex::array::ExecutionCtx>,
    /// Optional cooperative cancellation token.
    pub(crate) cancel: Option<&'a CancellationToken>,
    /// Query memory pool.
    pub(crate) pool: &'a Arc<dyn MemoryPool>,
    /// Optional test-only render and tie-decoding metrics.
    #[cfg(test)]
    pub(crate) render_metrics: Option<&'a CompactTopKRenderMetrics>,
}

/// Computes the exact global `k`-th largest count threshold across
/// `candidates` and the optional `NULL` group (`null_sort_count`) in O(N) time
/// with zero string decoding.
fn resolve_global_threshold(
    candidates: &mut [CompactTopKCandidate],
    k: usize,
    has_null: bool,
    null_sort_count: u64,
) -> u64 {
    if !has_null {
        candidates.select_nth_unstable_by(k - 1, |a, b| b.count.cmp(&a.count));
        return candidates[k - 1].count;
    }
    if k == 1 {
        let max_non_null = candidates.iter().map(|c| c.count).max().unwrap_or(0);
        return max_non_null.max(null_sort_count);
    }
    candidates.select_nth_unstable_by(k - 1, |a, b| b.count.cmp(&a.count));
    let c_k = candidates[k - 1].count;
    let c_km1 = candidates[..k - 1]
        .iter()
        .map(|c| c.count)
        .min()
        .unwrap_or(u64::MAX);
    null_sort_count.clamp(c_k, c_km1)
}

/// Selects the lexically best `needed` candidates from `boundary_ties` (all
/// sharing `count == threshold`) using a bounded max-heap and reusable
/// `block_buf`, allocating owned `Vec<u8>` bytes only for entries that enter
/// the bounded heap.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation,
/// [`DataFusionError::ResourcesExhausted`] if memory admission fails, or
/// propagates dictionary lookup errors.
fn select_boundary_tie_winners(
    boundary_ties: &[CompactTopKCandidate],
    needed: usize,
    key_descending: bool,
    ctx: &mut CompactLateReduceCtx<'_>,
    block_buf: &mut Vec<u8>,
    render_res: &mut FusedReservation,
) -> DataFusionResult<(Vec<CompactConfirmedWinner>, usize)> {
    let heap_cap = needed.saturating_add(1);
    let heap_bytes = heap_cap.saturating_mul(size_of::<CompactWinnerHeapEntry>());
    render_res.sync_exact(heap_bytes.saturating_add(block_buf.capacity()))?;
    let mut heap_buf: Vec<CompactWinnerHeapEntry> = Vec::new();
    heap_buf.try_reserve_exact(heap_cap).map_err(|e| {
        DataFusionError::ResourcesExhausted(format!(
            "compact boundary tie heap allocation failed: {e}"
        ))
    })?;
    let mut heap: BinaryHeap<CompactWinnerHeapEntry> = BinaryHeap::from(heap_buf);
    let mut payload_bytes = 0_usize;

    for (idx, &cand) in boundary_ties.iter().enumerate() {
        if (idx & RADIX_CANCEL_POLL_MASK) == 0
            && ctx.cancel.is_some_and(CancellationToken::is_cancelled)
        {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let mut inline_buf = [0_u8; INLINE_STR_MAX];
        let old_block_cap = block_buf.capacity();
        let mut block_cap_bound = old_block_cap;
        let base_bytes = heap_bytes.saturating_add(payload_bytes);
        let bytes = ctx.workers[cand.worker_idx as usize].resolve_bytes_into(
            cand.dict_slot,
            cand.code,
            &mut inline_buf,
            block_buf,
            ctx.exec_ctx.as_deref_mut(),
            &mut |peak_block_bytes| {
                block_cap_bound = block_cap_bound.max(peak_block_bytes);
                render_res.sync_exact(base_bytes.saturating_add(peak_block_bytes))
            },
        )?;
        #[cfg(test)]
        if let Some(m) = ctx.render_metrics {
            m.tie_comparison_decodes
                .fetch_add(1, AtomicOrdering::Relaxed);
            record_front_coded_restart_metric(ctx.workers, cand.worker_idx, cand.dict_slot, m);
        }

        let should_insert = if heap.len() < needed {
            true
        } else if let Some(worst) = heap.peek() {
            if key_descending {
                bytes > worst.winner.key_bytes.as_slice()
            } else {
                bytes < worst.winner.key_bytes.as_slice()
            }
        } else {
            false
        };
        if !should_insert {
            if block_buf.capacity() != old_block_cap {
                render_res.sync_exact(base_bytes.saturating_add(block_buf.capacity()))?;
            }
            continue;
        }

        render_res.sync_exact(
            base_bytes
                .saturating_add(block_cap_bound)
                .saturating_add(bytes.len()),
        )?;
        let mut key_bytes = Vec::new();
        key_bytes.try_reserve_exact(bytes.len()).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!(
                "compact boundary winner key allocation failed: {e}"
            ))
        })?;
        key_bytes.extend_from_slice(bytes);
        let added_cap = key_bytes.capacity();
        if heap.len() == needed
            && let Some(evicted) = heap.pop()
        {
            payload_bytes = payload_bytes.saturating_sub(evicted.winner.key_bytes.capacity());
        }
        payload_bytes = payload_bytes.saturating_add(added_cap);
        heap.push(CompactWinnerHeapEntry {
            winner: CompactConfirmedWinner {
                key_bytes,
                count: cand.count,
            },
            key_descending,
        });
        render_res.sync_exact(
            heap_bytes
                .saturating_add(payload_bytes)
                .saturating_add(block_buf.capacity()),
        )?;
    }

    // Admit simultaneous overlap of `heap` and output `out` vector BEFORE
    // allocating `out`.
    let out_len = heap.len();
    let out_vec_bytes = out_len.saturating_mul(size_of::<CompactConfirmedWinner>());
    render_res.sync_exact(
        heap_bytes
            .saturating_add(payload_bytes)
            .saturating_add(block_buf.capacity())
            .saturating_add(out_vec_bytes),
    )?;
    let mut out = Vec::new();
    out.try_reserve_exact(out_len).map_err(|e| {
        DataFusionError::ResourcesExhausted(format!(
            "compact boundary winner output allocation failed: {e}"
        ))
    })?;
    for entry in heap {
        out.push(entry.winner);
    }
    render_res.sync_exact(
        out.capacity()
            .saturating_mul(size_of::<CompactConfirmedWinner>())
            .saturating_add(payload_bytes)
            .saturating_add(block_buf.capacity()),
    )?;
    Ok((out, payload_bytes))
}

/// Reduces key-disjoint [`CompactTopKCandidate`]s globally by count first,
/// eliminating every candidate strictly below the global `K`-th count
/// threshold with zero string decoding, resolves lexical ties only on the
/// `K`-th count boundary when required, renders output string payloads only
/// for the `<= K` final global survivors, and emits the final [`RecordBatch`]
/// in exact `(count DESC, key_tie_break)` order.
///
/// Consumes `all_candidates` and releases `all_candidates_res` as soon as
/// global survivor rendering completes, retaining emitted batch bytes on
/// `output_res`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation,
/// [`DataFusionError::ResourcesExhausted`] on memory-pool refusal, or
/// propagates dictionary decode / Arrow batch errors.
pub(crate) fn reduce_and_emit_compact_top_k_candidates(
    mut all_candidates: Vec<CompactTopKCandidate>,
    all_candidates_res: FusedReservation,
    mut ctx: CompactLateReduceCtx<'_>,
    output_res: &mut FusedReservation,
) -> DataFusionResult<RecordBatch> {
    let top_k = ctx.opts.top_k;
    let k = top_k.limit;
    if k == 0 {
        drop(all_candidates);
        drop(all_candidates_res);
        return Ok(RecordBatch::new_empty(Arc::clone(ctx.opts.output_schema)));
    }
    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let has_null = ctx.opts.has_null_group || ctx.opts.total_null_count > 0;
    if all_candidates.is_empty() && !has_null {
        drop(all_candidates);
        drop(all_candidates_res);
        return Ok(RecordBatch::new_empty(Arc::clone(ctx.opts.output_schema)));
    }
    let null_sort_count = if has_null {
        match ctx.opts.aggs.get(top_k.count_agg_idx) {
            Some(DictGroupAggKind::CountStar) => ctx.opts.total_null_count,
            Some(DictGroupAggKind::CountSameCol) => 0,
            _ => {
                return Err(DataFusionError::Internal(format!(
                    "compact Top-K count_agg_idx={} is not a COUNT aggregate",
                    top_k.count_agg_idx
                )));
            }
        }
    } else {
        0
    };
    let (key_descending, key_nulls_first) = top_k.key_tie_break.unwrap_or((false, false));

    // Step 1: Global count-only reduction (ZERO string resolution).
    let total_groups = all_candidates.len().saturating_add(usize::from(has_null));
    let (strict_end, boundary_non_null_needed, global_threshold) = if total_groups <= k {
        (all_candidates.len(), 0_usize, None)
    } else {
        let threshold = resolve_global_threshold(&mut all_candidates, k, has_null, null_sort_count);
        let before_len = all_candidates.len();
        all_candidates.retain(|c| c.count >= threshold);
        #[cfg(test)]
        if let Some(m) = ctx.render_metrics {
            m.globally_eliminated_candidates.fetch_add(
                before_len.saturating_sub(all_candidates.len()),
                AtomicOrdering::Relaxed,
            );
        }
        #[cfg(not(test))]
        let _ = before_len;

        // Partition remaining candidates in-place into `[0..strict_end]`
        // (`count > threshold`) and `[strict_end..]` (`count == threshold`).
        let mut strict_end = 0_usize;
        for idx in 0..all_candidates.len() {
            if all_candidates[idx].count > threshold {
                all_candidates.swap(strict_end, idx);
                strict_end += 1;
            }
        }
        let boundary_len = all_candidates.len() - strict_end;
        let null_strict = has_null && null_sort_count > threshold;
        let null_on_boundary = has_null && null_sort_count == threshold;
        let slots_left = k
            .saturating_sub(strict_end)
            .saturating_sub(usize::from(null_strict));

        let boundary_needed = if null_on_boundary {
            if key_nulls_first {
                slots_left.saturating_sub(1).min(boundary_len)
            } else {
                slots_left.min(boundary_len)
            }
        } else {
            slots_left.min(boundary_len)
        };

        if boundary_len <= boundary_needed {
            // All boundary candidates survive without lexical tie-breaking.
            (all_candidates.len(), 0_usize, Some(threshold))
        } else {
            (strict_end, boundary_needed, Some(threshold))
        }
    };
    #[cfg(not(test))]
    let _ = global_threshold;

    // Step 2: Late survivor rendering + boundary tie-breaking ONLY where needed.
    let mut render_res = FusedReservation::new("FusedDictGroupExec[compact_late_render]", ctx.pool);
    let mut block_buf: Vec<u8> = Vec::new();

    let (mut final_winners, mut winners_payload_bytes) = if boundary_non_null_needed > 0 {
        let (boundary_winners, boundary_payload) = select_boundary_tie_winners(
            &all_candidates[strict_end..],
            boundary_non_null_needed,
            key_descending,
            &mut ctx,
            &mut block_buf,
            &mut render_res,
        )?;
        #[cfg(test)]
        if let Some(m) = ctx.render_metrics {
            for w in &boundary_winners {
                m.output_payload_renderings
                    .fetch_add(1, AtomicOrdering::Relaxed);
                if global_threshold.is_some_and(|t| w.count < t) {
                    m.eliminated_output_renderings
                        .fetch_add(1, AtomicOrdering::Relaxed);
                }
            }
        }
        (boundary_winners, boundary_payload)
    } else {
        (Vec::new(), 0_usize)
    };

    let target_winners_len = final_winners.len().saturating_add(strict_end);
    if target_winners_len > final_winners.capacity() {
        let old_vec_bytes = final_winners
            .capacity()
            .saturating_mul(size_of::<CompactConfirmedWinner>());
        let next_vec_bytes = target_winners_len.saturating_mul(size_of::<CompactConfirmedWinner>());
        // Admit old + new vector overlap before reallocating `final_winners`.
        render_res.sync_exact(
            old_vec_bytes
                .saturating_add(next_vec_bytes)
                .saturating_add(winners_payload_bytes)
                .saturating_add(block_buf.capacity()),
        )?;
        final_winners
            .try_reserve_exact(target_winners_len - final_winners.len())
            .map_err(|e| {
                DataFusionError::ResourcesExhausted(format!(
                    "compact surviving winners allocation failed: {e}"
                ))
            })?;
    }
    let winners_vec_bytes = final_winners
        .capacity()
        .saturating_mul(size_of::<CompactConfirmedWinner>());
    render_res.sync_exact(
        winners_vec_bytes
            .saturating_add(winners_payload_bytes)
            .saturating_add(block_buf.capacity()),
    )?;

    for (idx, &cand) in all_candidates[..strict_end].iter().enumerate() {
        if (idx & RADIX_CANCEL_POLL_MASK) == 0
            && ctx.cancel.is_some_and(CancellationToken::is_cancelled)
        {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let mut inline_buf = [0_u8; INLINE_STR_MAX];
        let mut block_cap_bound = block_buf.capacity();
        let base_bytes = winners_vec_bytes.saturating_add(winners_payload_bytes);
        let bytes = ctx.workers[cand.worker_idx as usize].resolve_bytes_into(
            cand.dict_slot,
            cand.code,
            &mut inline_buf,
            &mut block_buf,
            ctx.exec_ctx.as_deref_mut(),
            &mut |peak_block_bytes| {
                block_cap_bound = block_cap_bound.max(peak_block_bytes);
                render_res.sync_exact(base_bytes.saturating_add(peak_block_bytes))
            },
        )?;
        #[cfg(test)]
        if let Some(m) = ctx.render_metrics {
            m.output_payload_renderings
                .fetch_add(1, AtomicOrdering::Relaxed);
            if global_threshold.is_some_and(|t| cand.count < t) {
                m.eliminated_output_renderings
                    .fetch_add(1, AtomicOrdering::Relaxed);
            }
            record_front_coded_restart_metric(ctx.workers, cand.worker_idx, cand.dict_slot, m);
        }
        render_res.sync_exact(
            base_bytes
                .saturating_add(block_cap_bound)
                .saturating_add(bytes.len()),
        )?;
        let mut key_bytes = Vec::new();
        key_bytes.try_reserve_exact(bytes.len()).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!(
                "compact surviving winner key allocation failed: {e}"
            ))
        })?;
        key_bytes.extend_from_slice(bytes);
        winners_payload_bytes = winners_payload_bytes.saturating_add(key_bytes.capacity());
        final_winners.push(CompactConfirmedWinner {
            key_bytes,
            count: cand.count,
        });
        render_res.sync_exact(
            winners_vec_bytes
                .saturating_add(winners_payload_bytes)
                .saturating_add(block_buf.capacity()),
        )?;
    }

    // Release raw candidate list and temporary block decode scratch BEFORE
    // materializing the final output Arrow RecordBatch.
    drop(all_candidates);
    drop(all_candidates_res);
    drop(block_buf);
    render_res.sync_exact(compact_winners_allocated_bytes(&final_winners))?;

    let batch = merge_and_emit_compact_top_k(final_winners, ctx.opts, output_res)?;
    drop(render_res);
    Ok(batch)
}

/// Borrowed output emission options for [`merge_and_emit_compact_top_k`].
pub(crate) struct CompactEmitOpts<'a> {
    /// Total `NULL` row count across all workers (`0` when `CountSameCol`-only
    /// or no `NULL`s).
    pub(crate) total_null_count: u64,
    /// Whether at least one SQL `NULL` key was observed (tracked independently
    /// of [`Self::total_null_count`] so `COUNT(key)` emits `(NULL, 0)`).
    pub(crate) has_null_group: bool,
    /// Ordered grouped count aggregates matching `output_schema` columns `1..`.
    pub(crate) aggs: &'a [DictGroupAggKind],
    /// Count-descending Top-K specification.
    pub(crate) top_k: DictTopKSpec,
    /// Exact Arrow output schema.
    pub(crate) output_schema: &'a SchemaRef,
    /// Exact Arrow output [`DataType`] of the group key column.
    pub(crate) key_output_type: &'a DataType,
}

/// Merges key-disjoint exact [`CompactConfirmedWinner`]s from all owner
/// partitions plus the optional global `NULL` group (`opts.has_null_group ||
/// opts.total_null_count > 0`) into the final Top-`opts.top_k.limit`
/// [`RecordBatch`] in exact `(count DESC, key_tie_break)` order, pre-admitting
/// and retaining emitted batch bytes on `output_res`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on memory-pool refusal, UTF-8 validation error,
/// unsupported key output type, or `RecordBatch::try_new` failure.
pub(crate) fn merge_and_emit_compact_top_k(
    partition_winners: Vec<CompactConfirmedWinner>,
    opts: &CompactEmitOpts<'_>,
    output_res: &mut FusedReservation,
) -> DataFusionResult<RecordBatch> {
    let top_k = opts.top_k;
    let aggs = opts.aggs;
    let output_schema = opts.output_schema;
    let key_output_type = opts.key_output_type;
    let total_null_count = opts.total_null_count;
    let has_null_group = opts.has_null_group;

    if top_k.limit == 0 {
        return Ok(RecordBatch::new_empty(Arc::clone(output_schema)));
    }
    let (key_descending, key_nulls_first) = top_k.key_tie_break.unwrap_or((false, false));

    // Pre-admit candidate sorting vector header before allocating.
    let cand_cap = partition_winners.len().saturating_add(1);
    let cand_vec_bytes = cand_cap.saturating_mul(size_of::<(Option<Vec<u8>>, u64, u64)>());
    output_res.sync_exact(cand_vec_bytes)?;

    // Represent global candidates with `Option<Vec<u8>>` (`None` = SQL NULL)
    // and primary sort count derived from `aggs[top_k.count_agg_idx]`.
    let mut candidates: Vec<(Option<Vec<u8>>, u64, u64)> = Vec::with_capacity(cand_cap);
    for w in partition_winners {
        // For any non-null key, both `CountStar` and `CountSameCol` equal `w.count`.
        candidates.push((Some(w.key_bytes), w.count, w.count));
    }
    if has_null_group || total_null_count > 0 {
        let null_sort_count = match aggs.get(top_k.count_agg_idx) {
            Some(DictGroupAggKind::CountStar) => total_null_count,
            Some(DictGroupAggKind::CountSameCol) => 0,
            _ => {
                return Err(DataFusionError::Internal(format!(
                    "compact Top-K count_agg_idx={} is not a COUNT aggregate",
                    top_k.count_agg_idx
                )));
            }
        };
        candidates.push((None, null_sort_count, total_null_count));
    }

    if candidates.is_empty() {
        return Ok(RecordBatch::new_empty(Arc::clone(output_schema)));
    }

    candidates.sort_unstable_by(|a, b| {
        b.1.cmp(&a.1).then_with(|| match (&a.0, &b.0) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => {
                if key_nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (Some(_), None) => {
                if key_nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (Some(ka), Some(kb)) => {
                if key_descending {
                    kb.cmp(ka)
                } else {
                    ka.cmp(kb)
                }
            }
        })
    });
    candidates.truncate(top_k.limit);

    let num_rows = candidates.len();
    let payload_bytes: usize = candidates
        .iter()
        .map(|(k, _, _)| k.as_ref().map_or(0, Vec::len))
        .sum();
    let est_bytes = payload_bytes
        .saturating_add(num_rows.saturating_mul(16 + aggs.len().saturating_mul(8)))
        .saturating_add(num_rows.div_ceil(8))
        .saturating_add(256);
    output_res.sync_exact(cand_vec_bytes.saturating_add(est_bytes))?;

    let key_col: ArrayRef = match key_output_type {
        DataType::Utf8 => {
            let mut builder = StringBuilder::with_capacity(num_rows, payload_bytes);
            for (k, _, _) in &candidates {
                match k {
                    Some(bytes) => {
                        let s = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        builder.append_value(s);
                    }
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::LargeUtf8 => {
            let mut builder = LargeStringBuilder::with_capacity(num_rows, payload_bytes);
            for (k, _, _) in &candidates {
                match k {
                    Some(bytes) => {
                        let s = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        builder.append_value(s);
                    }
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::Utf8View => {
            let mut builder = StringViewBuilder::with_capacity(num_rows);
            for (k, _, _) in &candidates {
                match k {
                    Some(bytes) => {
                        let s = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        builder.append_value(s);
                    }
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::Binary => {
            let mut builder = BinaryBuilder::with_capacity(num_rows, payload_bytes);
            for (k, _, _) in &candidates {
                match k {
                    Some(bytes) => builder.append_value(bytes),
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::LargeBinary => {
            let mut builder = LargeBinaryBuilder::with_capacity(num_rows, payload_bytes);
            for (k, _, _) in &candidates {
                match k {
                    Some(bytes) => builder.append_value(bytes),
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::BinaryView => {
            let mut builder = BinaryViewBuilder::with_capacity(num_rows);
            for (k, _, _) in &candidates {
                match k {
                    Some(bytes) => builder.append_value(bytes),
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        other => {
            return Err(DataFusionError::NotImplemented(format!(
                "unsupported compact Top-K key output type: {other:?}"
            )));
        }
    };

    let mut columns: Vec<ArrayRef> = Vec::with_capacity(1 + aggs.len());
    columns.push(key_col);
    for kind in aggs {
        let mut builder = Int64Builder::with_capacity(num_rows);
        for (key_opt, _, raw_count) in &candidates {
            let val = match (key_opt.is_some(), kind) {
                (true, DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol)
                | (false, DictGroupAggKind::CountStar) => *raw_count,
                (false, DictGroupAggKind::CountSameCol) => 0,
                _ => {
                    return Err(DataFusionError::Internal(
                        "non-COUNT aggregate in compact Top-K emission".to_owned(),
                    ));
                }
            };
            builder.append_value(i64::try_from(val).unwrap_or(i64::MAX));
        }
        columns.push(Arc::new(builder.finish()));
    }

    let batch = RecordBatch::try_new(Arc::clone(output_schema), columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    output_res.sync_exact(batch.get_array_memory_size())?;
    Ok(batch)
}
