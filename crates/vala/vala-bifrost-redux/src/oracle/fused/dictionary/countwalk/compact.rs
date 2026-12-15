use std::sync::Mutex;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;

use super::{
    AggLaneSlot, Arc, ArrayRef, AtomicOrdering, AtomicU64, BYTE_HASHER_SEED, BinaryBuilder,
    BinaryHeap, BinaryViewBuilder, CancellationToken, DataFusionError, DataFusionResult, DataType,
    DictGroupAccumulator, DictGroupAggKind, DictRegistry, DictTopKSpec, DictValuesSlice,
    FusedReservation, GroupKey, HashMap, HashSet, INLINE_STR_MAX, Int64Builder, LargeBinaryBuilder,
    LargeStringBuilder, Mask, MemoryPool, Ordering, RADIX_CANCEL_POLL_MASK, RecordBatch,
    RegionDepot, SchemaRef, SliceCodeCounter, StringBuilder, StringViewBuilder,
    oracle_region_depot, prefetch_slice_element,
};
#[cfg(test)]
use super::{DictHavingCountFloor, EmitBatchOpts, LengthMetric};
use crate::oracle::memory::REGION_MIN;

mod emit;
mod extract;
#[cfg(test)]
mod reuse_tests;
mod table;
#[cfg(test)]
mod tests;
#[cfg(test)]
use emit::record_front_coded_restart_metric;
pub(crate) use emit::{
    CompactEmitOpts, CompactLateReduceCtx, merge_and_emit_compact_top_k,
    reduce_and_emit_compact_top_k_candidates,
};
use extract::CompactResolveScratch;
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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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

/// Number of slots in [`CompactFingerprintCollector::front`] (`4,096`
/// 2-way cache-line sets = 256 KiB L2-resident pre-combiner).
const COMPACT_FRONT_SLOTS: usize = 8_192;

/// Bitmask selecting the even base index of a 2-way cache-line set inside
/// [`CompactFingerprintCollector::front`].
const COMPACT_FRONT_SET_MASK: usize = COMPACT_FRONT_SLOTS - 2;

/// Exact heap byte footprint of one [`CompactFingerprintCollector::front`]
/// buffer (`8,192 * 32 = 262,144` bytes).
const COMPACT_FRONT_BYTES: usize = COMPACT_FRONT_SLOTS * size_of::<CompactFrontSlot>();

/// Maximum live slot count staged on the stack (4 KiB, zero heap bytes) so
/// sparse fronts can release their 256 KiB buffer even with zero free pool
/// headroom before allocating destination partition blocks.
const COMPACT_FRONT_STACK_STAGE_CAP: usize = 128;

/// 32-byte slot in the worker-local 2-way count-aware pre-combiner.
///
/// Two adjacent slots (`base`, `base + 1`) share one 64-byte cache line.
/// `count == 0` marks an empty slot. Front-coded entries merge strictly on
/// exact provenance equality (`dict_slot`, `code`) or verified exact resolved
/// byte equality on 128-bit `Fp128` matches (never on fingerprint alone), while
/// `Flat` dictionary entries verify exact provenance or dictionary-byte
/// equality on 64-bit hash matches before merging.
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct CompactFrontSlot {
    /// 128-bit fingerprint (`[fp_lo, fp_hi]` for front-coded entries, or
    /// `[hash, 0]` for `Flat` cached-hash entries).
    fp: [u64; 2],
    /// Accumulated positive row count (`0` marks an empty slot).
    count: u64,
    /// Representative slot index in the emitting worker's [`DictRegistry`].
    dict_slot: u32,
    /// Representative dictionary code within `dict_slot`.
    code: u32,
}

const _: () = {
    assert!(size_of::<CompactFrontSlot>() == 32);
    assert!(COMPACT_FRONT_SLOTS.is_power_of_two() && COMPACT_FRONT_SLOTS >= 2);
    assert!(COMPACT_FRONT_STACK_STAGE_CAP * size_of::<(usize, CompactHashRecord)>() == 4_096);
};

impl CompactFrontSlot {
    /// Converts this occupied pre-combiner slot into a 24-byte partition record.
    #[inline]
    const fn into_record(self) -> CompactHashRecord {
        CompactHashRecord {
            hash: self.fp[0],
            count: self.count,
            dict_slot: self.dict_slot,
            code: self.code,
        }
    }
}

/// Worker-local compact fingerprint-count collector for single-dictionary
/// `COUNT(*)` / `COUNT(col)` Top-K queries.
///
/// Bypasses worker-local generic `GroupKeyTable` interning completely on
/// dictionary spans: uses a bounded 2-way count-aware L2-resident pre-combiner
/// to absorb repeated heavy-hitter keys across segments before emitting
/// 24-byte [`CompactHashRecord`]s into `num_parts` radix partitions.
pub(crate) struct CompactFingerprintCollector {
    /// Pinned dictionary slices referenced by emitted [`CompactHashRecord`]s.
    registry: DictRegistry,
    /// `num_parts` radix-partitioned block chains (length is a non-zero power
    /// of two), each backed by fixed-size 64 KiB [`oracle_region_depot`] blocks.
    partitions: Vec<CompactPartitionBlocks>,
    /// Running sum of [`CompactPartitionBlocks::allocated_bytes`] across all
    /// partitions, maintained incrementally in `O(1)`.
    partition_allocated_bytes: usize,
    /// Lazily allocated 2-way count-aware pre-combiner absorbing repeated keys
    /// across segments on multi-partition collectors (`0` bytes until admitted).
    front: Vec<CompactFrontSlot>,
    /// Number of currently occupied slots in [`Self::front`].
    front_live: usize,
    /// Set to `true` when tight pool headroom rejected [`Self::front`] so
    /// subsequent flushes skip retry overhead cleanly.
    front_disabled: bool,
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
    /// Diagnostic count of duplicate cross-segment records absorbed by
    /// [`Self::front`] without emitting a partition record.
    #[cfg(test)]
    front_absorbed: usize,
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
            front: Vec::new(),
            front_live: 0,
            front_disabled: false,
            null_count: 0,
            has_null_group: false,
            total_records: 0,
            hasher: datafusion::common::hash_utils::LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            fallback_acc: None,
            aggs: aggs.to_vec(),
            #[cfg(test)]
            front_absorbed: 0,
        }
    }

    /// Returns the diagnostic count of duplicate records absorbed by the
    /// worker-local pre-combiner without emitting partition records.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn front_absorbed(&self) -> usize {
        self.front_absorbed
    }

    /// Returns `true` when this collector has observed zero records and zero
    /// `NULL` rows.
    #[inline]
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.total_records == 0
            && self.front_live == 0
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
    /// partition block chains, optional pre-combiner front, pinned dictionary
    /// registry, and optional fallback accumulator in `O(1)`.
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let part_headers = self
            .partitions
            .capacity()
            .saturating_mul(size_of::<CompactPartitionBlocks>());
        let front_bytes = self
            .front
            .capacity()
            .saturating_mul(size_of::<CompactFrontSlot>());
        part_headers
            .saturating_add(self.partition_allocated_bytes)
            .saturating_add(front_bytes)
            .saturating_add(self.registry.allocated_bytes())
            .saturating_add(
                self.fallback_acc
                    .as_ref()
                    .map_or(0, DictGroupAccumulator::allocated_bytes),
            )
    }

    /// Returns a conservative upper bound on additional partition-block and
    /// spine bytes needed to drain `front_live` records from [`Self::front`]
    /// into [`Self::partitions`] while the front buffer is still resident.
    fn worst_case_front_drain_bytes(&self, front_live: usize) -> usize {
        if front_live == 0 {
            return 0;
        }
        let num_parts = self.partitions.len();
        let extra_blocks = front_live / COMPACT_PARTITION_BLOCK_MIN_ELEMS;
        let max_new_blocks = num_parts.min(front_live).saturating_add(extra_blocks);
        let block_bytes = max_new_blocks.saturating_mul(COMPACT_PARTITION_BLOCK_BYTES);
        let max_per_part_add = 1_usize.saturating_add(extra_blocks);
        let mut spine_bytes = 0_usize;
        for part in &self.partitions {
            let cap = part.blocks.capacity();
            let needed = part.blocks.len().saturating_add(max_per_part_add);
            if needed > cap {
                let grown_cap = needed.max(4).next_power_of_two();
                spine_bytes = spine_bytes
                    .saturating_add(grown_cap.saturating_mul(size_of::<Vec<CompactHashRecord>>()));
            }
        }
        block_bytes.saturating_add(spine_bytes)
    }

    /// Attempts to lazily admit and allocate the 256 KiB 2-way L2-resident
    /// pre-combiner on multi-partition collectors ONLY when pool headroom
    /// covers both the front buffer and worst-case destination partition-block
    /// drain capacity, degrading cleanly to direct emission otherwise.
    fn try_enable_front(&mut self, pre_admit: &mut Option<(&mut FusedReservation, usize)>) {
        if !self.front.is_empty() || self.front_disabled || self.partitions.len() < 2 {
            return;
        }
        let base = pre_admit
            .as_ref()
            .map(|(_, ext)| ext.saturating_add(self.allocated_bytes()));
        if let (Some((res, _)), Some(b)) = (pre_admit.as_mut(), base) {
            let probe = b
                .saturating_add(COMPACT_FRONT_BYTES)
                .saturating_add(self.worst_case_front_drain_bytes(COMPACT_FRONT_SLOTS));
            if res.sync(probe).is_err() {
                self.front_disabled = true;
                return;
            }
        }
        let mut front = Vec::new();
        if front.try_reserve_exact(COMPACT_FRONT_SLOTS).is_err() {
            if let (Some((res, _)), Some(b)) = (pre_admit.as_mut(), base) {
                let _ = res.sync_exact(b);
            }
            self.front_disabled = true;
            return;
        }
        front.resize(COMPACT_FRONT_SLOTS, CompactFrontSlot::default());
        self.front = front;
        self.sync_front_flush_res(pre_admit, 0);
    }

    /// Verifies that the memory pool still has headroom for `upcoming_add_bytes`
    /// plus worst-case [`Self::front`] draining while [`Self::front`] is active.
    ///
    /// When headroom tightens mid-ingest, proactively drains and releases
    /// [`Self::front`] (reclaiming 256 KiB) and disables further front use so
    /// subsequent partition allocations never suffer an avoidable OOM.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if flushing the active
    /// front itself exceeds `pre_admit`.
    fn ensure_front_drain_headroom_or_flush(
        &mut self,
        upcoming_add_bytes: usize,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        if self.front.is_empty() {
            return Ok(());
        }
        let Some((reservation, external_bytes)) = pre_admit.as_mut() else {
            return Ok(());
        };
        let cur_total = (*external_bytes).saturating_add(self.allocated_bytes());
        let drain_headroom = self.worst_case_front_drain_bytes(self.front_live);
        let probe_target = cur_total
            .saturating_add(upcoming_add_bytes)
            .saturating_add(drain_headroom);
        if reservation.sync(probe_target).is_ok() {
            let _ = reservation.sync_exact(cur_total);
            return Ok(());
        }
        self.front_disabled = true;
        self.flush_front_into_partitions(Some((&mut **reservation, *external_bytes)))
    }

    /// Returns `true` when resident slot `slot` holds an entry whose resolved
    /// exact bytes equal `(incoming_entry, incoming_code)`.
    ///
    /// Declines to combine (`Ok(false)`) if scratch admission fails under tight
    /// memory headroom so optional pre-combining never triggers avoidable OOM.
    ///
    /// # Errors
    ///
    /// Propagates non-OOM dictionary lookup or front-coded decoding errors.
    fn front_slot_matches_fp_entry(
        &self,
        slot: CompactFrontSlot,
        incoming_entry: &crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry,
        incoming_code: u32,
        incoming_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    ) -> DataFusionResult<bool> {
        let scratch_in =
            incoming_scratch.get_or_insert_with(|| incoming_entry.resolution_scratch());
        let cmp_res: DataFusionResult<bool> = match self.registry.get(slot.dict_slot) {
            DictValuesSlice::FrontCodedFingerprints(existing_entry) => {
                if std::ptr::eq(existing_entry.as_ref(), incoming_entry)
                    && slot.code == incoming_code
                {
                    return Ok(true);
                }
                let mut existing_scratch = existing_entry.resolution_scratch();
                existing_entry
                    .with_resolved_entry_bytes(slot.code, &mut existing_scratch, |existing_opt| {
                        let Some(existing_bytes) = existing_opt else {
                            return Ok(false);
                        };
                        incoming_entry.with_resolved_entry_bytes(
                            incoming_code,
                            scratch_in,
                            |incoming_opt| incoming_opt == Some(existing_bytes),
                        )
                    })
                    .and_then(|inner| inner)
            }
            DictValuesSlice::Flat(_) | DictValuesSlice::VarBinView { .. } => {
                match self.registry.get(slot.dict_slot).get_opt_bytes(slot.code) {
                    Ok(Some(existing_bytes)) => incoming_entry.with_resolved_entry_bytes(
                        incoming_code,
                        scratch_in,
                        |incoming_opt| incoming_opt == Some(existing_bytes),
                    ),
                    Ok(None) => Ok(false),
                    Err(err) => Err(err),
                }
            }
        };
        match cmp_res {
            Ok(matched) => Ok(matched),
            Err(DataFusionError::ResourcesExhausted(_)) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Absorbs `count` into resident front slot `slot_idx` and bumps test metrics.
    #[inline]
    fn absorb_front_slot(&mut self, slot_idx: usize, count: u64) {
        self.front[slot_idx].count = self.front[slot_idx].count.saturating_add(count);
        #[cfg(test)]
        {
            self.front_absorbed = self.front_absorbed.saturating_add(1);
        }
    }

    /// Attempts to absorb a front-coded `(fp, count, dict_slot, code)` entry
    /// into resident front slot `slot_idx`, matching ONLY on exact provenance
    /// equality (`dict_slot`, `code`) or verified exact resolved byte equality.
    ///
    /// # Errors
    ///
    /// Propagates non-OOM dictionary lookup or front-coded decoding errors.
    #[inline]
    fn try_combine_front_fp128_slot(
        &mut self,
        slot_idx: usize,
        fp: [u64; 2],
        count: u64,
        (dict_slot, code, fp_entry, incoming_scratch): (
            u32,
            u32,
            &crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry,
            &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
        ),
    ) -> DataFusionResult<bool> {
        let slot = self.front[slot_idx];
        if slot.count == 0 || slot.fp != fp {
            return Ok(false);
        }
        let same_prov = slot.dict_slot == dict_slot && slot.code == code;
        if !(same_prov
            || self.front_slot_matches_fp_entry(slot, fp_entry, code, incoming_scratch)?)
        {
            return Ok(false);
        }
        self.absorb_front_slot(slot_idx, count);
        Ok(true)
    }

    /// Evicts resident `cold_idx` from [`Self::front`] into `self.partitions`
    /// and either installs `incoming` in `cold_idx` (returning `Ok(1)`) or, if
    /// eviction triggered a proactive front flush, emits `incoming` directly to
    /// `self.partitions` as well (returning `Ok(2)`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if partition block
    /// emission exceeds `pre_admit`.
    fn evict_front_slot_and_install(
        &mut self,
        cold_idx: usize,
        incoming: CompactFrontSlot,
        (part_shift, part_mask): (u32, usize),
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<usize> {
        let cold = self.front[cold_idx];
        self.front[cold_idx] = CompactFrontSlot::default();
        self.front_live = self.front_live.saturating_sub(1);
        let ev_part = usize::try_from(cold.fp[0] >> part_shift).unwrap_or(0) & part_mask;
        if let Err(err) = self.push_into_part_reserved(ev_part, cold.into_record(), pre_admit) {
            if !self.front.is_empty() {
                self.front[cold_idx] = cold;
                self.front_live = self.front_live.saturating_add(1);
            }
            return Err(err);
        }
        if !self.front.is_empty() {
            self.front[cold_idx] = incoming;
            self.front_live = self.front_live.saturating_add(1);
            return Ok(1);
        }
        let in_part = usize::try_from(incoming.fp[0] >> part_shift).unwrap_or(0) & part_mask;
        self.push_into_part_reserved(in_part, incoming.into_record(), pre_admit)?;
        Ok(2)
    }

    /// Installs `slot` into the first empty way of set `base..base + 2` and
    /// increments [`Self::front_live`], returning `false` when both ways are full.
    #[inline]
    fn try_install_empty_front_slot(&mut self, base: usize, slot: CompactFrontSlot) -> bool {
        let target = if self.front[base].count == 0 {
            base
        } else if self.front[base + 1].count == 0 {
            base + 1
        } else {
            return false;
        };
        self.front[target] = slot;
        self.front_live = self.front_live.saturating_add(1);
        true
    }

    /// Absorbs or emits a front-coded `(fp128, count, dict_slot, code)` record
    /// through the 2-way count-aware pre-combiner using exact provenance or
    /// verified exact byte equality, returning the number of records emitted
    /// directly to `self.partitions` (`0`, `1`, or `2`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if emitting a record
    /// exceeds `pre_admit`, or propagates non-OOM dictionary lookup errors.
    #[inline]
    fn emit_or_combine_fp128(
        &mut self,
        fp: [u64; 2],
        count: u64,
        (dict_slot, code, fp_entry, incoming_scratch): (
            u32,
            u32,
            &crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry,
            &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
        ),
        (part_shift, part_mask): (u32, usize),
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<usize> {
        let hash = fp[0];
        if !self.front.is_empty() {
            let base = usize::try_from(hash).unwrap_or(0) & COMPACT_FRONT_SET_MASK;
            if self.try_combine_front_fp128_slot(
                base,
                fp,
                count,
                (dict_slot, code, fp_entry, &mut *incoming_scratch),
            )? || self.try_combine_front_fp128_slot(
                base + 1,
                fp,
                count,
                (dict_slot, code, fp_entry, incoming_scratch),
            )? {
                return Ok(0);
            }
            let incoming = CompactFrontSlot {
                fp,
                count,
                dict_slot,
                code,
            };
            if self.try_install_empty_front_slot(base, incoming) {
                return Ok(0);
            }
            let cold_idx = base + usize::from(self.front[base].count > self.front[base + 1].count);
            if count > self.front[cold_idx].count {
                return self.evict_front_slot_and_install(
                    cold_idx,
                    incoming,
                    (part_shift, part_mask),
                    pre_admit,
                );
            }
        }
        let part_idx = usize::try_from(hash >> part_shift).unwrap_or(0) & part_mask;
        let rec = CompactHashRecord {
            hash,
            count,
            dict_slot,
            code,
        };
        self.push_into_part_reserved(part_idx, rec, pre_admit)?;
        Ok(1)
    }

    /// Returns `true` when resident slot `slot` holds a `Flat` dictionary
    /// entry with exact bytes equal to `incoming_bytes`.
    #[inline]
    fn front_slot_matches_flat_bytes(&self, slot: CompactFrontSlot, incoming_bytes: &[u8]) -> bool {
        let DictValuesSlice::Flat(retained) = self.registry.get(slot.dict_slot) else {
            return false;
        };
        let flat = retained.flat();
        let idx = slot.code as usize;
        idx < flat.len()
            && &flat.bytes[flat.offsets[idx] as usize..flat.offsets[idx + 1] as usize]
                == incoming_bytes
    }

    /// Attempts to absorb a `Flat` cached-hash entry into resident front slot
    /// `slot_idx` using exact provenance or verified dictionary-byte equality.
    #[inline]
    fn try_combine_front_flat_slot(
        &mut self,
        slot_idx: usize,
        hash: u64,
        count: u64,
        (dict_slot, code): (u32, u32),
        flat: &crate::storage::file_cache::FlatDict,
    ) -> bool {
        let slot = self.front[slot_idx];
        if slot.count == 0 || slot.fp[0] != hash {
            return false;
        }
        let idx_c = code as usize;
        let same_prov = slot.dict_slot == dict_slot && slot.code == code;
        let matched = same_prov
            || (idx_c < flat.len()
                && self.front_slot_matches_flat_bytes(
                    slot,
                    &flat.bytes[flat.offsets[idx_c] as usize..flat.offsets[idx_c + 1] as usize],
                ));
        if !matched {
            return false;
        }
        self.absorb_front_slot(slot_idx, count);
        true
    }

    /// Absorbs or emits a `Flat` cached-hash `(hash, count, dict_slot, code)`
    /// record through the 2-way count-aware pre-combiner using exact byte
    /// verification on 64-bit hash matches, returning `0` if absorbed or `1`
    /// if emitted to `self.partitions`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if emitting a record
    /// exceeds `pre_admit`.
    #[inline]
    fn emit_or_combine_flat_hash(
        &mut self,
        hash: u64,
        count: u64,
        (dict_slot, code): (u32, u32),
        flat: &crate::storage::file_cache::FlatDict,
        (part_shift, part_mask): (u32, usize),
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<usize> {
        if !self.front.is_empty() {
            let base = usize::try_from(hash).unwrap_or(0) & COMPACT_FRONT_SET_MASK;
            if self.try_combine_front_flat_slot(base, hash, count, (dict_slot, code), flat)
                || self.try_combine_front_flat_slot(base + 1, hash, count, (dict_slot, code), flat)
            {
                return Ok(0);
            }
            let incoming = CompactFrontSlot {
                fp: [hash, 0],
                count,
                dict_slot,
                code,
            };
            if self.try_install_empty_front_slot(base, incoming) {
                return Ok(0);
            }
            let cold_idx = base + usize::from(self.front[base].count > self.front[base + 1].count);
            let cold = self.front[cold_idx];
            if count > cold.count && cold.fp[0] != hash {
                return self.evict_front_slot_and_install(
                    cold_idx,
                    incoming,
                    (part_shift, part_mask),
                    pre_admit,
                );
            }
        }
        let part_idx = usize::try_from(hash >> part_shift).unwrap_or(0) & part_mask;
        let rec = CompactHashRecord {
            hash,
            count,
            dict_slot,
            code,
        };
        self.push_into_part_reserved(part_idx, rec, pre_admit)?;
        Ok(1)
    }

    /// Syncs `pre_admit` to `ext + self.allocated_bytes() + extra` when present.
    #[inline]
    fn sync_front_flush_res(
        &self,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
        extra: usize,
    ) {
        if let Some((res, ext)) = pre_admit.as_mut() {
            let t = ext.saturating_add(self.allocated_bytes());
            let _ = res.sync_exact(t.saturating_add(extra));
        }
    }

    /// Stages occupied slots from `front` (`<= COMPACT_FRONT_STACK_STAGE_CAP`)
    /// into a 4 KiB stack array, drops `front` and releases its reservation
    /// immediately, and emits all staged records into `self.partitions`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if emitting staged
    /// records exceeds `pre_admit`.
    fn flush_front_via_stack(
        &mut self,
        front: Vec<CompactFrontSlot>,
        part_of: impl Fn(u64) -> usize,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        let mut buf = [(0_usize, CompactHashRecord::default()); COMPACT_FRONT_STACK_STAGE_CAP];
        let mut len = 0_usize;
        for s in front.iter().filter(|s| s.count != 0) {
            buf[len] = (part_of(s.fp[0]), s.into_record());
            len += 1;
        }
        drop(front);
        self.sync_front_flush_res(pre_admit, 0);
        let (mut res, mut emitted) = (Ok(()), 0_usize);
        for &(part_idx, rec) in &buf[..len] {
            if let Err(err) = self.push_into_part_reserved(part_idx, rec, pre_admit) {
                res = Err(err);
                break;
            }
            emitted += 1;
        }
        self.total_records = self.total_records.saturating_add(emitted);
        self.sync_front_flush_res(pre_admit, 0);
        res
    }

    /// Flushes all occupied slots from [`Self::front`] into `self.partitions`,
    /// releasing or shrinking the 256 KiB pre-combiner buffer in place before
    /// allocating destination partition blocks so tight shared-pool headroom
    /// never triggers an avoidable OOM.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if emitting buffered
    /// records exceeds `pre_admit`.
    fn flush_front_into_partitions(
        &mut self,
        mut pre_admit: Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        if self.front.is_empty() {
            self.front_live = 0;
            return Ok(());
        }
        let mut front = std::mem::take(&mut self.front);
        let live_count = std::mem::take(&mut self.front_live);
        let (part_shift, part_mask) = self.partition_shift_and_mask();
        let part_of = |h: u64| usize::try_from(h >> part_shift).unwrap_or(0) & part_mask;
        if live_count == 0 {
            drop(front);
            self.sync_front_flush_res(&mut pre_admit, 0);
            return Ok(());
        }
        if live_count <= COMPACT_FRONT_STACK_STAGE_CAP {
            return self.flush_front_via_stack(front, part_of, &mut pre_admit);
        }
        front.retain(|s| s.count != 0);
        front.sort_unstable_by_key(|s| part_of(s.fp[0]));
        front.shrink_to_fit();
        let mut held = front
            .capacity()
            .saturating_mul(size_of::<CompactFrontSlot>());
        let mut shrink_at = front.len() / 2;
        self.sync_front_flush_res(&mut pre_admit, held);
        let (mut res, mut emitted) = (Ok(()), 0_usize);
        while let Some(slot) = front.pop() {
            let mut mapped = pre_admit
                .as_mut()
                .map(|(r, ext)| (&mut **r, ext.saturating_add(held)));
            if let Err(err) =
                self.push_into_part_reserved(part_of(slot.fp[0]), slot.into_record(), &mut mapped)
            {
                res = Err(err);
                break;
            }
            emitted += 1;
            if front.len() <= COMPACT_FRONT_STACK_STAGE_CAP {
                self.total_records = self.total_records.saturating_add(emitted);
                return self.flush_front_via_stack(front, part_of, &mut pre_admit);
            }
            if front.len() <= shrink_at {
                front.shrink_to_fit();
                held = front
                    .capacity()
                    .saturating_mul(size_of::<CompactFrontSlot>());
                self.sync_front_flush_res(&mut pre_admit, held);
                shrink_at = front.len() / 2;
            }
        }
        self.total_records = self.total_records.saturating_add(emitted);
        drop(front);
        self.sync_front_flush_res(&mut pre_admit, 0);
        res
    }

    /// Computes `(old_spine_cap, need_spine_grow, new_spine_cap, peak_add_bytes)`
    /// for appending one new 64 KiB block to partition `part_idx`.
    #[inline]
    fn next_block_peak_bytes(&self, part_idx: usize) -> (usize, bool, usize, usize) {
        let old = self.partitions[part_idx].blocks.capacity();
        let grow = self.partitions[part_idx].blocks.len() == old;
        let new = if old == 0 { 4 } else { old.saturating_mul(2) };
        let spine = usize::from(grow) * new.saturating_mul(size_of::<Vec<CompactHashRecord>>());
        let peak = spine.saturating_add(COMPACT_PARTITION_BLOCK_BYTES);
        (old, grow, new, peak)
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
        if !self.front.is_empty() {
            let (_, _, _, peak_add_bytes) = self.next_block_peak_bytes(part_idx);
            self.ensure_front_drain_headroom_or_flush(peak_add_bytes, pre_admit)?;
            if self.front.is_empty()
                && let Some(tail) = self.partitions[part_idx].blocks.last_mut()
                && tail.len() < tail.capacity()
            {
                tail.push(record);
                self.partitions[part_idx].len = self.partitions[part_idx].len.saturating_add(1);
                return Ok(());
            }
        }
        let (old_spine_cap, need_spine_grow, new_spine_cap, peak_add_bytes) =
            self.next_block_peak_bytes(part_idx);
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

    /// Returns `(part_shift, part_mask)` mapping a 64-bit hash to its owner
    /// radix partition index in `0..self.partitions.len()`.
    #[inline]
    fn partition_shift_and_mask(&self) -> (u32, usize) {
        let num_parts = self.partitions.len();
        debug_assert!(num_parts.is_power_of_two());
        let part_shift: u32 = if num_parts <= 1 {
            0
        } else {
            64 - num_parts.trailing_zeros()
        };
        (part_shift, num_parts.saturating_sub(1))
    }

    /// Validates that no non-zero count exists at or beyond `dict_len` in
    /// `counts`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a live code index is out of
    /// bounds for `dict_len`.
    fn verify_no_oob_dense_counts(counts: &[u32], dict_len: usize) -> DataFusionResult<()> {
        if counts.len() > dict_len {
            for (offset, &cnt) in counts[dict_len..].iter().enumerate() {
                if cnt != 0 {
                    let code = dict_len.saturating_add(offset);
                    return Err(DataFusionError::Internal(format!(
                        "dictionary code {code} out of bounds for dict_len={dict_len}"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Scatters dense positive counts from a front-coded fingerprint table into
    /// owner partitions, returning the count of dictionary-`NULL` rows observed.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation,
    /// [`DataFusionError::ResourcesExhausted`] on reservation refusal, or
    /// [`DataFusionError::Internal`] on code bounds violations.
    fn consume_front_coded_dense(
        &mut self,
        fp_entry: &crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry,
        dict_slot: u32,
        counts: &[u32],
        cancel: Option<&CancellationToken>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<u64> {
        let (part_shift, part_mask) = self.partition_shift_and_mask();
        let poll_chunk = RADIX_CANCEL_POLL_MASK.saturating_add(1);
        let fps = fp_entry.table.fingerprints();
        let validity = fp_entry.table.validity.as_ref();
        let valid_len = counts.len().min(fps.len());
        if u32::try_from(valid_len.saturating_sub(1)).is_err() {
            return Err(DataFusionError::Internal(format!(
                "dictionary length {valid_len} exceeds u32 code range"
            )));
        }
        let mut null_rows = 0_u64;
        let mut incoming_scratch: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch> =
            None;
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
                        null_rows = null_rows.saturating_add(count);
                    } else {
                        let added = self.emit_or_combine_fp128(
                            fp_chunk[i],
                            count,
                            (dict_slot, code, fp_entry, &mut incoming_scratch),
                            (part_shift, part_mask),
                            pre_admit,
                        )?;
                        chunk_added = chunk_added.saturating_add(added);
                    }
                }
                code = code.wrapping_add(1);
            }
            self.total_records = self.total_records.saturating_add(chunk_added);
            base = end;
        }
        Self::verify_no_oob_dense_counts(counts, fps.len())?;
        Ok(null_rows)
    }

    /// Scatters sparse touched codes from a front-coded fingerprint table into
    /// owner partitions, returning the count of dictionary-`NULL` rows observed.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation,
    /// [`DataFusionError::ResourcesExhausted`] on reservation refusal, or
    /// [`DataFusionError::Internal`] on code bounds violations.
    fn consume_front_coded_sparse(
        &mut self,
        fp_entry: &crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry,
        dict_slot: u32,
        counter: &SliceCodeCounter,
        cancel: Option<&CancellationToken>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<u64> {
        const SPARSE_HASH_PREFETCH_DIST: usize = 8;
        let (part_shift, part_mask) = self.partition_shift_and_mask();
        let poll_chunk = RADIX_CANCEL_POLL_MASK.saturating_add(1);
        let fps = fp_entry.table.fingerprints();
        let validity = fp_entry.table.validity.as_ref();
        let fps_len = fps.len();
        let mut null_rows = 0_u64;
        let mut incoming_scratch: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch> =
            None;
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
                    null_rows = null_rows.saturating_add(count);
                    continue;
                }
                let added = self.emit_or_combine_fp128(
                    fp,
                    count,
                    (dict_slot, code, fp_entry, &mut incoming_scratch),
                    (part_shift, part_mask),
                    pre_admit,
                )?;
                chunk_added = chunk_added.saturating_add(added);
            }
            self.total_records = self.total_records.saturating_add(chunk_added);
        }
        Ok(null_rows)
    }

    /// Scatters dense positive counts using precomputed non-null entry hashes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation,
    /// [`DataFusionError::ResourcesExhausted`] on reservation refusal, or
    /// [`DataFusionError::Internal`] on code bounds violations.
    fn consume_cached_hashes_dense(
        &mut self,
        hashes: &[u64],
        flat: &crate::storage::file_cache::FlatDict,
        dict_slot: u32,
        counts: &[u32],
        cancel: Option<&CancellationToken>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        let (part_shift, part_mask) = self.partition_shift_and_mask();
        let poll_chunk = RADIX_CANCEL_POLL_MASK.saturating_add(1);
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
                    let added = self.emit_or_combine_flat_hash(
                        hash_chunk[i],
                        u64::from(cnt),
                        (dict_slot, code),
                        flat,
                        (part_shift, part_mask),
                        pre_admit,
                    )?;
                    chunk_added = chunk_added.saturating_add(added);
                }
                code = code.wrapping_add(1);
            }
            self.total_records = self.total_records.saturating_add(chunk_added);
            base = end;
        }
        Self::verify_no_oob_dense_counts(counts, hashes.len())
    }

    /// Scatters dense positive counts by hashing dictionary entry bytes on the
    /// fly, returning the count of dictionary-`NULL` rows observed.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation,
    /// [`DataFusionError::ResourcesExhausted`] on reservation refusal, or
    /// [`DataFusionError::Internal`] on dictionary lookup errors.
    fn consume_unhashed_dense(
        &mut self,
        dict_slice: &DictValuesSlice,
        dict_slot: u32,
        counts: &[u32],
        cancel: Option<&CancellationToken>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<u64> {
        let (part_shift, part_mask) = self.partition_shift_and_mask();
        let poll_chunk = RADIX_CANCEL_POLL_MASK.saturating_add(1);
        if u32::try_from(counts.len().saturating_sub(1)).is_err() {
            return Err(DataFusionError::Internal(format!(
                "dictionary length {} exceeds u32 code range",
                counts.len()
            )));
        }
        let mut null_rows = 0_u64;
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
                        let part_idx = usize::try_from(hash >> part_shift).unwrap_or(0) & part_mask;
                        self.push_into_part_reserved(
                            part_idx,
                            CompactHashRecord {
                                hash,
                                count,
                                dict_slot,
                                code,
                            },
                            pre_admit,
                        )?;
                        chunk_added = chunk_added.saturating_add(1);
                    } else {
                        null_rows = null_rows.saturating_add(count);
                    }
                }
                code = code.wrapping_add(1);
            }
            self.total_records = self.total_records.saturating_add(chunk_added);
            base = end;
        }
        Ok(null_rows)
    }

    /// Scatters sparse touched codes using precomputed non-null entry hashes
    /// with software-pipelined hash prefetching.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation,
    /// [`DataFusionError::ResourcesExhausted`] on reservation refusal, or
    /// [`DataFusionError::Internal`] on code bounds violations.
    fn consume_cached_hashes_sparse(
        &mut self,
        hashes: &[u64],
        flat: &crate::storage::file_cache::FlatDict,
        dict_slot: u32,
        counter: &SliceCodeCounter,
        cancel: Option<&CancellationToken>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        const SPARSE_HASH_PREFETCH_DIST: usize = 8;
        let (part_shift, part_mask) = self.partition_shift_and_mask();
        let poll_chunk = RADIX_CANCEL_POLL_MASK.saturating_add(1);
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
                let added = self.emit_or_combine_flat_hash(
                    hash,
                    count,
                    (dict_slot, code),
                    flat,
                    (part_shift, part_mask),
                    pre_admit,
                )?;
                chunk_added = chunk_added.saturating_add(added);
            }
            self.total_records = self.total_records.saturating_add(chunk_added);
        }
        Ok(())
    }

    /// Scatters sparse touched codes by hashing dictionary entry bytes on the
    /// fly, returning the count of dictionary-`NULL` rows observed.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation,
    /// [`DataFusionError::ResourcesExhausted`] on reservation refusal, or
    /// [`DataFusionError::Internal`] on dictionary lookup errors.
    fn consume_unhashed_sparse(
        &mut self,
        dict_slice: &DictValuesSlice,
        dict_slot: u32,
        counter: &SliceCodeCounter,
        cancel: Option<&CancellationToken>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<u64> {
        let (part_shift, part_mask) = self.partition_shift_and_mask();
        let poll_chunk = RADIX_CANCEL_POLL_MASK.saturating_add(1);
        let mut null_rows = 0_u64;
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
                    null_rows = null_rows.saturating_add(count);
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
                    pre_admit,
                )?;
                chunk_added = chunk_added.saturating_add(1);
            }
            self.total_records = self.total_records.saturating_add(chunk_added);
        }
        Ok(null_rows)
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
        let mut total_null_count = counter.null_count();
        if counter.live_code_count() > 0 {
            let dict_slot = if let Some(existing) = self.registry.slot_of(&dict_slice) {
                existing
            } else {
                let reg_add = self
                    .registry_growth_bytes(1)
                    .saturating_add(dict_slice.owned_heap_bytes());
                self.ensure_front_drain_headroom_or_flush(reg_add, &mut pre_admit)?;
                self.registry.register(dict_slice.clone())
            };
            let cached_hashes = dict_slice.entry_hashes();
            let dense = counter.is_dense();
            if matches!(dict_slice, DictValuesSlice::FrontCodedFingerprints(_))
                || cached_hashes.is_some()
            {
                self.try_enable_front(&mut pre_admit);
            }
            let dict_nulls =
                if let DictValuesSlice::FrontCodedFingerprints(ref fp_entry) = dict_slice {
                    if dense {
                        self.consume_front_coded_dense(
                            fp_entry,
                            dict_slot,
                            counter.counts(),
                            cancel,
                            &mut pre_admit,
                        )?
                    } else {
                        self.consume_front_coded_sparse(
                            fp_entry,
                            dict_slot,
                            counter,
                            cancel,
                            &mut pre_admit,
                        )?
                    }
                } else if dense {
                    if let (DictValuesSlice::Flat(retained), Some(hashes)) =
                        (&dict_slice, cached_hashes)
                    {
                        self.consume_cached_hashes_dense(
                            hashes,
                            retained.flat(),
                            dict_slot,
                            counter.counts(),
                            cancel,
                            &mut pre_admit,
                        )?;
                        0
                    } else {
                        self.consume_unhashed_dense(
                            &dict_slice,
                            dict_slot,
                            counter.counts(),
                            cancel,
                            &mut pre_admit,
                        )?
                    }
                } else if let (DictValuesSlice::Flat(retained), Some(hashes)) =
                    (&dict_slice, cached_hashes)
                {
                    self.consume_cached_hashes_sparse(
                        hashes,
                        retained.flat(),
                        dict_slot,
                        counter,
                        cancel,
                        &mut pre_admit,
                    )?;
                    0
                } else {
                    self.consume_unhashed_sparse(
                        &dict_slice,
                        dict_slot,
                        counter,
                        cancel,
                        &mut pre_admit,
                    )?
                };
            total_null_count = total_null_count.saturating_add(dict_nulls);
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
        self.flush_front_into_partitions(Some((reservation, 0)))?;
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
    /// `(worker_registry, partitions, null_count, has_null_group)`, flushing
    /// any remaining pre-combined front records first.
    #[must_use]
    pub(crate) fn into_parts(
        mut self,
    ) -> (
        CompactWorkerRegistry,
        Vec<CompactPartitionBlocks>,
        u64,
        bool,
    ) {
        let _ = self.flush_front_into_partitions(None);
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
        Self::try_new_reserved_with_cap(limit, limit, reservation)
    }

    /// Creates an optional shared global count floor for `limit` given an upper
    /// bound `group_upper_bound` on distinct global groups.
    ///
    /// Returns `Ok(None)` without reserving or allocating when `limit == 0` or
    /// `group_upper_bound <= limit`, because no group can ever be eliminated by
    /// a Top-`K` count floor. Otherwise pre-admits a count heap bounded by
    /// `limit.min(group_upper_bound)` on `reservation`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `reservation` rejects
    /// the count heap backing bytes or allocation fails.
    pub(crate) fn try_new_reserved_bounded(
        limit: usize,
        group_upper_bound: usize,
        reservation: &mut FusedReservation,
    ) -> DataFusionResult<Option<Self>> {
        if limit == 0 || group_upper_bound <= limit {
            return Ok(None);
        }
        let cap = limit.min(group_upper_bound);
        Self::try_new_reserved_with_cap(limit, cap, reservation).map(Some)
    }

    /// Shared bounded allocator backing [`Self::try_new_reserved`] and
    /// [`Self::try_new_reserved_bounded`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `reservation` rejects
    /// the count heap backing bytes or allocation fails, reconciling
    /// `reservation` back to `0` on failure.
    fn try_new_reserved_with_cap(
        limit: usize,
        cap: usize,
        reservation: &mut FusedReservation,
    ) -> DataFusionResult<Self> {
        let bytes = cap
            .checked_mul(size_of::<std::cmp::Reverse<u64>>())
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted(format!(
                    "compact global count floor heap byte overflow for cap={cap}"
                ))
            })?;
        reservation.sync_exact(bytes)?;
        let mut buf: Vec<std::cmp::Reverse<u64>> = Vec::new();
        if let Err(e) = buf.try_reserve_exact(cap) {
            let _ = reservation.sync_exact(0);
            return Err(DataFusionError::ResourcesExhausted(format!(
                "compact global count floor heap allocation failed: {e}"
            )));
        }
        let actual_bytes = buf
            .capacity()
            .saturating_mul(size_of::<std::cmp::Reverse<u64>>());
        if actual_bytes != bytes
            && let Err(err) = reservation.sync_exact(actual_bytes)
        {
            drop(buf);
            let _ = reservation.sync_exact(0);
            return Err(err);
        }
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

    /// Records all distinct-key counts yielded by `counts` into this shared
    /// global floor under a single lock acquisition and advances
    /// [`Self::floor`] when the `limit`-th largest count increases.
    fn observe_counts_iter(&self, counts: impl Iterator<Item = u64>) {
        let Ok(mut heap) = self.top_counts.lock() else {
            return;
        };
        let mut cur_floor = self.floor.load(AtomicOrdering::Relaxed);
        for c in counts {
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

    /// Records all exact distinct-key counts from one completed radix partition
    /// and advances [`Self::floor`] when the global `K`-th count increases.
    pub(crate) fn observe_candidates(&self, candidates: &[CompactTopKCandidate]) {
        if self.limit == 0 || candidates.is_empty() {
            return;
        }
        self.observe_counts_iter(candidates.iter().map(|c| c.count));
    }

    /// Records all distinct-key counts from `acc`'s `count_agg_idx` count lane
    /// into this shared global floor and advances [`Self::floor`] when the
    /// global `K`-th count increases.
    ///
    /// Callers must pass only key-disjoint finalized partition accumulators
    /// whose rows have already passed any applicable `HAVING` predicate so no
    /// key is counted more than once.
    pub(crate) fn observe_accumulator_counts(
        &self,
        acc: &DictGroupAccumulator,
        count_agg_idx: usize,
    ) {
        if self.limit == 0 || acc.is_empty() {
            return;
        }
        let Some(AggLaneSlot::Count(lane_idx)) = acc.agg_slots.get(count_agg_idx) else {
            return;
        };
        let Some(counts) = acc.count_lanes.get(*lane_idx) else {
            return;
        };
        self.observe_counts_iter(counts.iter().copied());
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
pub struct CompactHashBucketTable {
    /// Power-of-two slot array (`len == 0` until pre-sized or first insert).
    slots: Vec<CompactHashBucket>,
    /// Compact list of live bucket slot indices populated during ingest while
    /// `occupied <= touched_slots.capacity()`, enabling `O(occupied)` sparse
    /// candidate extraction instead of scanning all `slots.len()` entries.
    ///
    /// Invariant: when `touched_slots.len() == occupied`, `touched_slots`
    /// contains every live slot index of the current generation with no
    /// duplicates; when `touched_slots.len() < occupied`, extraction scans
    /// `slots` sequentially with branchless generation/threshold filtering.
    touched_slots: Vec<u32>,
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
    /// Maximum `total_count` observed across all live buckets in the current
    /// generation (`0` when empty), enabling `O(1)` full-partition elimination
    /// when `max_bucket_count < effective_floor`.
    max_bucket_count: u64,
    /// Exact inclusive count threshold governing [`Self::touched_slots`]
    /// (`1` while all live slots fit; raised adaptively via in-place
    /// compaction on dense partitions so every live bucket with
    /// `total_count >= hot_floor` remains indexed without duplicates).
    hot_floor: u64,
    /// `true` while [`Self::touched_slots`] holds the exact duplicate-free set
    /// of every live bucket with `total_count >= hot_floor`.
    hot_slots_valid: bool,
    /// Monotonic highest [`CompactGlobalCountFloor`] observed by this worker
    /// table across partitions, used to seed [`Self::hot_floor`] compaction on
    /// dense partitions.
    last_known_global_floor: u64,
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
    /// Diagnostic count of bucket slots inspected during the most recent
    /// [`Self::extract_top_k_candidates_with_ctx`] call (`occupied` on sparse
    /// touched-bucket passes vs `slots.len()` on dense table scans).
    #[cfg(test)]
    extract_slots_visited: usize,
    /// Diagnostic count of sparse touched-bucket extraction passes executed by
    /// the most recent [`Self::extract_top_k_candidates_with_ctx`] call.
    #[cfg(test)]
    sparse_extract_passes: usize,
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
