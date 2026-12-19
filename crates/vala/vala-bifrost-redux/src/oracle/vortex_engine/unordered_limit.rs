//! Adaptive semi-join pilot for unordered `LIMIT K` queries.
//!
//! When an unordered `GlobalLimitExec(skip = 0, fetch = Some(K))` or
//! `LocalLimitExec(fetch = K)` sits directly above an aggregate (with no
//! `SortExec`, no `FilterExec`/`HAVING`, and a non-`Empty` key layout),
//! [`run_unordered_limit_pilot`] claims scan ranges while discovery makes
//! progress toward `K` distinct keys within the query grant:
//!
//! - **`LIMIT 0`:** immediately returns [`LockedKeys::Empty`] without opening
//!   any morsel.
//! - **Locked (`>= K` distinct keys found):** builds a tiny L1-resident
//!   [`LockedKeys`] set (`Arc<LockedKeys>`) broadcast to all workers. Every
//!   worker then only aggregates rows matching one of the `K` locked keys,
//!   producing **exact** aggregate values across the full table with O(1)
//!   per-row lookup and zero hash-table growth.
//! - **Fallback (`< K` distinct keys found):** returns all already-read
//!   [`VortexScanBatch`]es (accounted against the [`MemoryPool`]) so normal
//!   full aggregation replays them without losing or double-counting a single row.

pub(crate) mod scan;

use std::sync::Arc;

use arrow::array::ArrayRef;
use arrow::record_batch::RecordBatch;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use datafusion::object_store::ObjectStore;
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
#[cfg(test)]
use futures_util::StreamExt as _;
use vortex::array::VortexSessionExecute as _;
use vortex_datafusion::{VortexScanBatch, VortexSource};

use super::agg_state::AccSlot;
use super::dict_eval::{
    ComputedColSpec, DictEvalCache, DictEvalCtx, SharedDictEvalRegistry, materialize_computed_cols,
};
use super::german_str::{
    GermanStr, SharedBorrowedDictRegistry, StrArena, StrStore, mix_u128, table_hash,
};
use super::key_layout::{FixedKeySchema, GroupKey, KeyLayout};
use super::memory::TrackedReservation;
use super::merge::MergeContext;
use super::morsel::MorselScheduler;
use super::output::{build_output_batches, emit_admitted};
use super::vector::{DictValuesCache, WorkerScratch, peel_scan_batch, resolve_str_segment};
use crate::storage::dictionary::hash::BYTE_HASHER_SEED;

use crate::resources::memory::estimate_flat_tag_table_bytes;

/// Computes the retained key and index footprint for the selected layout.
/// Variable-length payloads are charged separately as strings are copied.
fn key_bytes(layout: &KeyLayout, limit: usize) -> usize {
    let table = estimate_flat_tag_table_bytes(limit);
    let stride = match layout {
        KeyLayout::FixedU32(_) => size_of::<Option<u32>>(),
        KeyLayout::FixedU64(_) => size_of::<Option<u64>>(),
        KeyLayout::FixedU128(_) => size_of::<Option<u128>>(),
        KeyLayout::GermanStr(_) => size_of::<GermanStr>() + size_of::<u64>(),
        KeyLayout::FixedPlusStr(_) => size_of::<(u128, GermanStr)>() + size_of::<u64>(),
        KeyLayout::Empty | KeyLayout::RowBytes(_) => return 0,
    };
    let filter = if matches!(layout, KeyLayout::FixedPlusStr(_)) {
        table
    } else {
        0
    };
    limit
        .saturating_mul(stride)
        .saturating_add(table)
        .saturating_add(filter)
}

/// Generic L1-resident lookup table for fixed-width locked keys (`u32`, `u64`, `u128`),
/// supporting single-column `NULL` side-accumulator keys via `null_slot`.
pub(crate) struct LockedFixedTable<K: GroupKey> {
    /// Owns the key storage charge until the last worker drops its handle.
    _charge: MemoryReservation,
    /// Probe table mapping key hash -> slot index `0..keys.len()`.
    pub(crate) table: FlatTagTable<u32>,
    /// Locked keys in slot order (`None` represents the single-column `NULL` key).
    pub(crate) keys: Vec<Option<K>>,
    /// Dedicated slot index for the single-column `NULL` key when present.
    pub(crate) null_slot: Option<usize>,
}

impl<K: GroupKey + Eq> LockedFixedTable<K> {
    /// Takes the admitted storage only for the active fixed layout.
    fn new(capacity: usize, charge: &MemoryReservation) -> Self {
        Self {
            _charge: if capacity == 0 {
                charge.new_empty()
            } else {
                charge.split(charge.size())
            },
            table: FlatTagTable::with_capacity(capacity),
            keys: Vec::with_capacity(capacity),
            null_slot: None,
        }
    }

    /// Holds the native key gather alongside selection and Arrow output.
    ///
    /// # Errors
    /// Returns pool exhaustion before allocating or reading any selected key.
    fn decode_selected(
        &self,
        indices: &[usize],
        schema: &FixedKeySchema,
        output: &MemoryReservation,
    ) -> DataFusionResult<Vec<ArrayRef>>
    where
        K: Into<u128>,
    {
        let gather = output.split(0);
        gather.try_grow(indices.len().saturating_mul(size_of::<Option<K>>()))?;
        let keys: Vec<_> = indices.iter().map(|&i| self.keys[i]).collect();
        Ok(schema.decode_keys_opt(&keys))
    }

    /// Looks up a non-null `key`, returning its slot index `0..K` if locked.
    #[inline]
    pub(crate) fn lookup(&self, key: K) -> Option<usize> {
        let empty_store = StrStore::new(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let th = table_hash(key.hash_key(&empty_store, &hasher));
        self.table
            .find(th, |&idx| self.keys[idx as usize].is_some_and(|k| k == key))
            .map(|&idx| idx as usize)
    }

    /// Inserts a non-null `key` if not already present, returning `true` when `keys.len() >= limit`.
    #[inline]
    fn insert_up_to(&mut self, key: K, limit: usize) -> bool {
        let empty_store = StrStore::new(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let th = table_hash(key.hash_key(&empty_store, &hasher));
        let next_idx = u32::try_from(self.keys.len()).expect("pilot keys fit in u32");
        let keys_ref = &self.keys;
        let (_, ins) = self.table.get_or_insert_with(
            th,
            |&i| keys_ref[i as usize].is_some_and(|k| k == key),
            |&i| {
                let k = keys_ref[i as usize].expect("non-null key in table");
                table_hash(k.hash_key(&empty_store, &hasher))
            },
            || next_idx,
        );
        if ins {
            self.keys.push(Some(key));
            return self.keys.len() >= limit;
        }
        false
    }

    /// Inserts the single-column `NULL` key if not already present, returning `true` when `keys.len() >= limit`.
    #[inline]
    fn insert_null_up_to(&mut self, limit: usize) -> bool {
        if self.null_slot.is_some() {
            return false;
        }
        let slot = self.keys.len();
        self.keys.push(None);
        self.null_slot = Some(slot);
        self.keys.len() >= limit
    }
}

/// L1-resident lookup table for locked [`GermanStr`] keys backed by an owned
/// pilot byte arena.
pub(crate) struct LockedStrTable {
    /// Owns the key storage charge until the last worker drops its handle.
    _charge: MemoryReservation,
    /// Probe table mapping key hash -> slot index `0..keys.len()`.
    pub(crate) table: FlatTagTable<u32>,
    /// Locked string keys (inline or referencing `arena`).
    pub(crate) keys: Vec<GermanStr>,
    /// Precomputed hashes aligned with `keys`.
    pub(crate) hashes: Vec<u64>,
    /// Owned pilot byte arena for locked strings `> 12 B`.
    arena: StrArena,
}

impl LockedStrTable {
    /// Looks up a [`GermanStr`] key with precomputed `hash` against `worker_store`,
    /// reusing `scratch` across repeated front-coded lookups.
    ///
    /// # Errors
    ///
    /// Propagates lazy front-coded dictionary resolution errors.
    #[inline]
    pub(crate) fn lookup(
        &self,
        hash: u64,
        key: GermanStr,
        worker_store: &StrStore<'_>,
        scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    ) -> DataFusionResult<Option<usize>> {
        let locked_store = StrStore::single(&[], self.arena.as_slice());
        let th = table_hash(hash);
        let mut eq_err: Option<DataFusionError> = None;
        let found = self.table.find(th, |&idx| {
            if eq_err.is_some() {
                return false;
            }
            let i = idx as usize;
            if self.hashes[i] != hash {
                return false;
            }
            match worker_store.try_with_opt_bytes(key, scratch, |wb| {
                locked_store.resolve_resident_bytes(self.keys[i], |lb| wb == lb)
            }) {
                Ok(eq) => eq,
                Err(err) => {
                    eq_err = Some(err);
                    false
                }
            }
        });
        if let Some(err) = eq_err {
            return Err(err);
        }
        Ok(found.map(|&idx| idx as usize))
    }
}

/// L1-resident lookup table for locked `(u128, GermanStr)` keys with a compact
/// fixed-key pre-filter so non-matching rows skip string resolution.
pub(crate) struct LockedFixedPlusStrTable {
    /// Owns the key storage charge until the last worker drops its handle.
    _charge: MemoryReservation,
    /// Probe table mapping combined hash -> slot index `0..keys.len()`.
    pub(crate) table: FlatTagTable<u32>,
    /// Locked `(fixed, str)` keys.
    pub(crate) keys: Vec<(u128, GermanStr)>,
    /// Precomputed combined hashes aligned with `keys`.
    pub(crate) hashes: Vec<u64>,
    /// Owned pilot byte arena for locked strings `> 12 B`.
    arena: StrArena,
    /// Maps each distinct fixed component to a representative locked key.
    fixed_table: FlatTagTable<u32>,
}

impl LockedFixedPlusStrTable {
    /// Returns `true` when `fixed` matches at least one locked key's fixed-width
    /// component, allowing workers to skip string resolution on non-matching rows.
    #[inline]
    pub(crate) fn contains_fixed(&self, fixed: u128) -> bool {
        self.fixed_table
            .find(table_hash(mix_u128(fixed)), |&idx| {
                self.keys[idx as usize].0 == fixed
            })
            .is_some()
    }

    /// Looks up a `(u128, GermanStr)` key with precomputed `combined_hash`,
    /// reusing `scratch` across repeated front-coded lookups.
    ///
    /// # Errors
    ///
    /// Propagates lazy front-coded dictionary resolution errors.
    #[inline]
    pub(crate) fn lookup(
        &self,
        combined_hash: u64,
        fixed: u128,
        s: GermanStr,
        worker_store: &StrStore<'_>,
        scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    ) -> DataFusionResult<Option<usize>> {
        let locked_store = StrStore::single(&[], self.arena.as_slice());
        let th = table_hash(combined_hash);
        let mut eq_err: Option<DataFusionError> = None;
        let found = self.table.find(th, |&idx| {
            if eq_err.is_some() {
                return false;
            }
            let i = idx as usize;
            if self.hashes[i] != combined_hash || self.keys[i].0 != fixed {
                return false;
            }
            match worker_store.try_with_opt_bytes(s, scratch, |wb| {
                locked_store.resolve_resident_bytes(self.keys[i].1, |lb| wb == lb)
            }) {
                Ok(eq) => eq,
                Err(err) => {
                    eq_err = Some(err);
                    false
                }
            }
        });
        if let Some(err) = eq_err {
            return Err(err);
        }
        Ok(found.map(|&idx| idx as usize))
    }
}

/// Immutable L1-resident set of `K` locked keys broadcast to all workers.
pub(crate) enum LockedKeys {
    /// Zero locked keys (`LIMIT 0` short-circuit).
    Empty,
    /// Locked `u32` fixed-width keys.
    U32(LockedFixedTable<u32>),
    /// Locked `u64` fixed-width keys.
    U64(LockedFixedTable<u64>),
    /// Locked `u128` fixed-width keys.
    U128(LockedFixedTable<u128>),
    /// Locked [`GermanStr`] keys backed by owned pilot byte arena.
    Str(LockedStrTable),
    /// Locked `(u128, GermanStr)` keys backed by owned pilot byte arena.
    FixedPlusStr(LockedFixedPlusStrTable),
}

impl LockedKeys {
    /// Returns the number of locked keys (`K`).
    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::U32(t) => t.keys.len(),
            Self::U64(t) => t.keys.len(),
            Self::U128(t) => t.keys.len(),
            Self::Str(t) => t.keys.len(),
            Self::FixedPlusStr(t) => t.keys.len(),
        }
    }
}

/// Result of running the adaptive unordered-LIMIT pilot.
pub(crate) struct PilotResult {
    /// Locked `K` keys if the pilot found `>= K` distinct keys (or `LIMIT 0`), else `None`.
    pub(crate) locked: Option<Arc<LockedKeys>>,
    /// All batches read by the pilot (must be processed by workers so no rows are lost).
    pub(crate) replayed_batches: Vec<VortexScanBatch>,
    /// Memory reservation accounting for `replayed_batches` (released once workers drain them).
    pub(crate) replayed_reservation: TrackedReservation,
    /// The unread suffix of the last claim, moved to exactly one worker.
    pub(crate) remainder: Option<scan::VortexBatchStream>,
    /// Number of physical files opened by the pilot.
    pub(crate) files_opened: usize,
    /// Number of scans built by the pilot.
    pub(crate) scans_built: usize,
    /// Number of scheduled bytes opened by the pilot.
    pub(crate) bytes_read: usize,
    /// Number of dictionary slices materialized by the pilot.
    pub(crate) dict_slices_materialized: usize,
}

/// Parameters for running the adaptive unordered-LIMIT pilot.
pub(crate) struct PilotContext<'a> {
    /// Target number of distinct keys `K`.
    pub(crate) limit: usize,
    /// Key layout.
    pub(crate) layout: &'a KeyLayout,
    /// Scan column projection indices.
    pub(crate) needed_cols: &'a [usize],
    /// Computed columns materialized onto `DecodedSegment::columns`.
    pub(crate) computed_cols: &'a [ComputedColSpec],
    /// Work-stealing scheduler to pop the pilot morsel from.
    pub(crate) scheduler: &'a MorselScheduler,
    /// Underlying Vortex source.
    pub(crate) vortex_source: &'a VortexSource,
    /// File scan configuration.
    pub(crate) file_scan_config: &'a FileScanConfig,
    /// Object store backing the files.
    pub(crate) object_store: &'a Arc<dyn ObjectStore>,
    /// Shared borrowed dictionary registry.
    pub(crate) shared_dicts: &'a SharedBorrowedDictRegistry,
    /// Query-scoped single-flight dictionary evaluation registry.
    pub(crate) shared_eval: &'a SharedDictEvalRegistry,
    /// Vortex session.
    pub(crate) session: &'a vortex::session::VortexSession,
    /// Task memory pool for accounting `replayed_batches`.
    pub(crate) memory_pool: &'a Arc<dyn MemoryPool>,
}

/// Runs the adaptive pilot over `scheduler` to discover `limit` distinct keys.
///
/// Always returns every batch read during the pilot in [`PilotResult::replayed_batches`]
/// so workers process them with exact aggregates whether locking succeeds or falls back.
/// Returns an execution error when the query's cancellation token is set.
fn check_pilot_cancelled(shared_dicts: &SharedBorrowedDictRegistry) -> DataFusionResult<()> {
    if shared_dicts
        .cancellation()
        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    {
        return Err(DataFusionError::Execution(
            "unordered LIMIT cancelled".into(),
        ));
    }
    Ok(())
}

/// Stateful key-locking accumulator owned by [`run_unordered_limit_pilot`].
struct PilotAccumulator {
    /// Target distinct key count `K`.
    limit: usize,
    /// Query memory reservation backing locked key storage.
    key_charge: MemoryReservation,
    /// Worker-local decoded dictionary cache.
    dict_cache: DictValuesCache,
    /// Per-segment dictionary evaluation cache.
    eval_cache: DictEvalCache,
    /// Tracked reservation for transient per-segment scratch vectors.
    scratch_res: TrackedReservation,
    /// Snapshot of shared borrowed dictionaries for string resolution.
    local_dicts: Vec<super::german_str::BorrowedDict>,
    /// Transient arena cleared per segment during string resolution.
    scratch_arena: StrArena,
    /// Arena retaining locked string bytes across batches.
    locked_arena: StrArena,
    /// Fixed-seed byte hasher for string and composite keys.
    hasher: LocalByteHasher,
    /// Vortex execution context.
    ctx: vortex::array::ExecutionCtx,
    /// Locked `u32` key table.
    u32_tbl: LockedFixedTable<u32>,
    /// Locked `u64` key table.
    u64_tbl: LockedFixedTable<u64>,
    /// Locked `u128` key table.
    u128_tbl: LockedFixedTable<u128>,
    /// Shared open-addressed tag table for string and fixed+string keys.
    str_table: FlatTagTable<u32>,
    /// Locked single-column string keys.
    str_keys: Vec<GermanStr>,
    /// Locked fixed+string composite keys.
    fps_keys: Vec<(u128, GermanStr)>,
    /// 64-bit hashes parallel to `str_keys` or `fps_keys`.
    str_hashes: Vec<u64>,
    /// Reusable packed fixed-width key scratch buffer.
    fixed_buf: Vec<u128>,
    /// Reusable validity byte scratch buffer for nullable fixed keys.
    valid_buf: Vec<u8>,
    /// Reusable `(GermanStr, hash)` scratch buffer for string segments.
    str_buf: Vec<(GermanStr, u64)>,
}

impl PilotAccumulator {
    /// Allocates layout-specific locked tables and reusable segment scratch buffers.
    fn new(
        layout: &KeyLayout,
        limit: usize,
        key_charge: MemoryReservation,
        shared_dicts: &SharedBorrowedDictRegistry,
        session: &vortex::session::VortexSession,
        memory_pool: &Arc<dyn MemoryPool>,
    ) -> Self {
        let capacity = |active: bool| if active { limit } else { 0 };
        let u32_cap = capacity(matches!(layout, KeyLayout::FixedU32(_)));
        let u64_cap = capacity(matches!(layout, KeyLayout::FixedU64(_)));
        let u128_cap = capacity(matches!(layout, KeyLayout::FixedU128(_)));
        let str_cap = capacity(matches!(layout, KeyLayout::GermanStr(_)));
        let fps_cap = capacity(matches!(layout, KeyLayout::FixedPlusStr(_)));
        let u32_tbl = LockedFixedTable::<u32>::new(u32_cap, &key_charge);
        let u64_tbl = LockedFixedTable::<u64>::new(u64_cap, &key_charge);
        let u128_tbl = LockedFixedTable::<u128>::new(u128_cap, &key_charge);
        Self {
            limit,
            key_charge,
            dict_cache: DictValuesCache::new(memory_pool),
            eval_cache: DictEvalCache::default(),
            scratch_res: TrackedReservation::new("VortexAggregateExec::pilot_scratch", memory_pool),
            local_dicts: shared_dicts.snapshot(),
            scratch_arena: StrArena::new(),
            locked_arena: StrArena::new(),
            hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            ctx: session.create_execution_ctx(),
            u32_tbl,
            u64_tbl,
            u128_tbl,
            str_table: FlatTagTable::with_capacity(str_cap.max(fps_cap)),
            str_keys: Vec::with_capacity(str_cap),
            fps_keys: Vec::with_capacity(fps_cap),
            str_hashes: Vec::with_capacity(str_cap.max(fps_cap)),
            fixed_buf: Vec::new(),
            valid_buf: Vec::new(),
            str_buf: Vec::new(),
        }
    }

    /// Returns the total distinct keys locked so far.
    fn distinct_count(&self) -> usize {
        self.u32_tbl.keys.len()
            + self.u64_tbl.keys.len()
            + self.u128_tbl.keys.len()
            + self.str_hashes.len()
    }

    /// Prepares reusable per-segment scratch buffers and reserves their capacity.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving scratch capacity fails.
    fn prepare_segment_buffers(
        &mut self,
        layout: &KeyLayout,
        seg_len: usize,
    ) -> DataFusionResult<()> {
        self.scratch_arena.clear();
        if !matches!(layout, KeyLayout::GermanStr(_)) {
            self.fixed_buf.clear();
            self.scratch_res
                .reserve_list(&mut self.fixed_buf, seg_len)?;
        }
        if let KeyLayout::FixedU32(schema) | KeyLayout::FixedU64(schema) = layout
            && schema.single_col_null_side
        {
            self.valid_buf.clear();
            self.scratch_res
                .reserve_list(&mut self.valid_buf, seg_len)?;
        }
        if matches!(layout, KeyLayout::GermanStr(_) | KeyLayout::FixedPlusStr(_)) {
            self.str_buf.clear();
            self.scratch_res.reserve_list(&mut self.str_buf, seg_len)?;
        }
        Ok(())
    }

    /// Packs and inserts `FixedU32` keys from `seg`, returning `true` once `limit` is reached.
    ///
    /// # Errors
    ///
    /// Propagates segment packing errors.
    fn ingest_fixed_u32(
        &mut self,
        schema: &super::key_layout::FixedKeySchema,
        seg: &super::vector::DecodedSegment,
    ) -> DataFusionResult<bool> {
        let has_nulls = schema.pack_segment_u128_with_nulls(
            seg,
            &mut self.dict_cache,
            &mut self.ctx,
            &mut self.fixed_buf,
            &mut self.valid_buf,
        )?;
        if has_nulls {
            for (r, &w) in self.fixed_buf.iter().enumerate() {
                let hit = if self.valid_buf[r] != 0 {
                    let k = u32::try_from(w).expect("FixedU32 fits in u32");
                    self.u32_tbl.insert_up_to(k, self.limit)
                } else {
                    self.u32_tbl.insert_null_up_to(self.limit)
                };
                if hit {
                    return Ok(true);
                }
            }
        } else {
            for &w in &self.fixed_buf {
                let k = u32::try_from(w).expect("FixedU32 fits in u32");
                if self.u32_tbl.insert_up_to(k, self.limit) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Packs and inserts `FixedU64` keys from `seg`, returning `true` once `limit` is reached.
    ///
    /// # Errors
    ///
    /// Propagates segment packing errors.
    fn ingest_fixed_u64(
        &mut self,
        schema: &super::key_layout::FixedKeySchema,
        seg: &super::vector::DecodedSegment,
    ) -> DataFusionResult<bool> {
        let has_nulls = schema.pack_segment_u128_with_nulls(
            seg,
            &mut self.dict_cache,
            &mut self.ctx,
            &mut self.fixed_buf,
            &mut self.valid_buf,
        )?;
        if has_nulls {
            for (r, &w) in self.fixed_buf.iter().enumerate() {
                let hit = if self.valid_buf[r] != 0 {
                    let k = u64::try_from(w).expect("FixedU64 fits in u64");
                    self.u64_tbl.insert_up_to(k, self.limit)
                } else {
                    self.u64_tbl.insert_null_up_to(self.limit)
                };
                if hit {
                    return Ok(true);
                }
            }
        } else {
            for &w in &self.fixed_buf {
                let k = u64::try_from(w).expect("FixedU64 fits in u64");
                if self.u64_tbl.insert_up_to(k, self.limit) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Resolves and inserts `GermanStr` keys from `seg`, returning `true` once `limit` is reached.
    ///
    /// # Errors
    ///
    /// Propagates string resolution, lazy dictionary decode, or memory-pool errors.
    fn ingest_german_str(
        &mut self,
        schema: &super::key_layout::StrKeySchema,
        seg: &super::vector::DecodedSegment,
        pctx: &PilotContext<'_>,
    ) -> DataFusionResult<bool> {
        let mut scratch = WorkerScratch {
            dict_cache: &mut self.dict_cache,
            shared_dicts: pctx.shared_dicts,
            shared_eval: Some(pctx.shared_eval),
            local_dicts: &mut self.local_dicts,
            arena: &mut self.scratch_arena,
            hasher: &self.hasher,
            ctx: &mut self.ctx,
        };
        resolve_str_segment(
            &seg.columns[schema.proj_col],
            seg.len,
            &mut scratch,
            &mut self.str_buf,
        )?;
        let wstore = StrStore::single(&self.local_dicts, self.scratch_arena.as_slice());
        let mut fp_scratch = None;
        for &(gs, h) in &self.str_buf {
            let lstore = StrStore::single(&[], self.locked_arena.as_slice());
            let th = table_hash(h);
            let mut eq_err: Option<DataFusionError> = None;
            let found = self.str_table.find(th, |&i| {
                if eq_err.is_some() {
                    return false;
                }
                let idx = i as usize;
                if self.str_hashes[idx] != h {
                    return false;
                }
                match wstore.try_with_opt_bytes(gs, &mut fp_scratch, |wb| {
                    lstore.resolve_resident_bytes(self.str_keys[idx], |lb| wb == lb)
                }) {
                    Ok(eq) => eq,
                    Err(err) => {
                        eq_err = Some(err);
                        false
                    }
                }
            });
            if let Some(err) = eq_err {
                return Err(err);
            }
            if found.is_none() {
                let stored = wstore.try_with_opt_bytes(gs, &mut fp_scratch, |opt| {
                    GermanStr::try_from_opt_bytes_in_arena(
                        opt,
                        &mut self.locked_arena,
                        pctx.memory_pool,
                    )
                })??;
                let next_idx = u32::try_from(self.str_keys.len()).expect("pilot keys fit in u32");
                let _ = self.str_table.get_or_insert_with(
                    th,
                    |_| false,
                    |&i| table_hash(self.str_hashes[i as usize]),
                    || next_idx,
                );
                self.str_keys.push(stored);
                self.str_hashes.push(h);
                if self.str_keys.len() >= self.limit {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Resolves and inserts `FixedPlusStr` keys from `seg`, returning `true` once `limit` is reached.
    ///
    /// # Errors
    ///
    /// Propagates key packing, string resolution, or memory-pool errors.
    fn ingest_fixed_plus_str(
        &mut self,
        schema: &super::key_layout::FixedPlusStrSchema,
        seg: &super::vector::DecodedSegment,
        pctx: &PilotContext<'_>,
    ) -> DataFusionResult<bool> {
        schema.fixed_schema.pack_segment_u128(
            seg,
            &mut self.dict_cache,
            &mut self.ctx,
            &mut self.fixed_buf,
        )?;
        let mut scratch = WorkerScratch {
            dict_cache: &mut self.dict_cache,
            shared_dicts: pctx.shared_dicts,
            shared_eval: Some(pctx.shared_eval),
            local_dicts: &mut self.local_dicts,
            arena: &mut self.scratch_arena,
            hasher: &self.hasher,
            ctx: &mut self.ctx,
        };
        resolve_str_segment(
            &seg.columns[schema.str_col.proj_col],
            seg.len,
            &mut scratch,
            &mut self.str_buf,
        )?;
        let wstore = StrStore::single(&self.local_dicts, self.scratch_arena.as_slice());
        let mut fp_scratch = None;
        for (&fixed, &(gs, sh)) in self.fixed_buf.iter().zip(&self.str_buf) {
            let h = mix_u128(fixed) ^ sh.rotate_left(17);
            let lstore = StrStore::single(&[], self.locked_arena.as_slice());
            let th = table_hash(h);
            let mut eq_err: Option<DataFusionError> = None;
            let found = self.str_table.find(th, |&i| {
                if eq_err.is_some() {
                    return false;
                }
                let idx = i as usize;
                if self.str_hashes[idx] != h || self.fps_keys[idx].0 != fixed {
                    return false;
                }
                match wstore.try_with_opt_bytes(gs, &mut fp_scratch, |wb| {
                    lstore.resolve_resident_bytes(self.fps_keys[idx].1, |lb| wb == lb)
                }) {
                    Ok(eq) => eq,
                    Err(err) => {
                        eq_err = Some(err);
                        false
                    }
                }
            });
            if let Some(err) = eq_err {
                return Err(err);
            }
            if found.is_none() {
                let stored = wstore.try_with_opt_bytes(gs, &mut fp_scratch, |opt| {
                    GermanStr::try_from_opt_bytes_in_arena(
                        opt,
                        &mut self.locked_arena,
                        pctx.memory_pool,
                    )
                })??;
                let next_idx = u32::try_from(self.fps_keys.len()).expect("pilot keys fit in u32");
                let _ = self.str_table.get_or_insert_with(
                    th,
                    |_| false,
                    |&i| table_hash(self.str_hashes[i as usize]),
                    || next_idx,
                );
                self.fps_keys.push((fixed, stored));
                self.str_hashes.push(h);
                if self.fps_keys.len() >= self.limit {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Evaluates computed columns and ingests one decoded segment into the
    /// layout-specific locked key table, returning `true` once `limit` is hit.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, computed-column evaluation, scratch reservation,
    /// and key ingestion errors.
    fn ingest_segment(
        &mut self,
        seg: &mut super::vector::DecodedSegment,
        pctx: &PilotContext<'_>,
    ) -> DataFusionResult<bool> {
        let mut eval_ctx = DictEvalCtx {
            cache: &mut self.eval_cache,
            shared_eval: pctx.shared_eval,
            shared_dicts: Some(pctx.shared_dicts),
            session: pctx.session,
            ctx: &mut self.ctx,
        };
        check_pilot_cancelled(pctx.shared_dicts)?;
        materialize_computed_cols(seg, pctx.computed_cols, &mut eval_ctx)?;
        self.prepare_segment_buffers(pctx.layout, seg.len)?;
        check_pilot_cancelled(pctx.shared_dicts)?;
        match pctx.layout {
            KeyLayout::FixedU32(schema) => self.ingest_fixed_u32(schema, seg),
            KeyLayout::FixedU64(schema) => self.ingest_fixed_u64(schema, seg),
            KeyLayout::FixedU128(schema) => {
                schema.pack_segment_u128(
                    seg,
                    &mut self.dict_cache,
                    &mut self.ctx,
                    &mut self.fixed_buf,
                )?;
                for &k in &self.fixed_buf {
                    if self.u128_tbl.insert_up_to(k, self.limit) {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            KeyLayout::GermanStr(schema) => self.ingest_german_str(schema, seg, pctx),
            KeyLayout::FixedPlusStr(schema) => self.ingest_fixed_plus_str(schema, seg, pctx),
            KeyLayout::Empty | KeyLayout::RowBytes(_) => Ok(false),
        }
    }

    /// Consumes this accumulator and freezes its locked key table for `layout`.
    fn into_locked_keys(self, layout: &KeyLayout) -> Arc<LockedKeys> {
        Arc::new(match layout {
            KeyLayout::FixedU32(_) => LockedKeys::U32(self.u32_tbl),
            KeyLayout::FixedU64(_) => LockedKeys::U64(self.u64_tbl),
            KeyLayout::FixedU128(_) => LockedKeys::U128(self.u128_tbl),
            KeyLayout::GermanStr(_) => LockedKeys::Str(LockedStrTable {
                _charge: self.key_charge,
                table: self.str_table,
                keys: self.str_keys,
                hashes: self.str_hashes,
                arena: self.locked_arena,
            }),
            KeyLayout::FixedPlusStr(_) => {
                let mut fixed_table = FlatTagTable::with_capacity(self.fps_keys.len());
                for (idx, &(fixed, _)) in self.fps_keys.iter().enumerate() {
                    fixed_table.get_or_insert_with(
                        table_hash(mix_u128(fixed)),
                        |&i| self.fps_keys[i as usize].0 == fixed,
                        |&i| table_hash(mix_u128(self.fps_keys[i as usize].0)),
                        || u32::try_from(idx).expect("pilot keys fit in u32"),
                    );
                }
                LockedKeys::FixedPlusStr(LockedFixedPlusStrTable {
                    _charge: self.key_charge,
                    table: self.str_table,
                    keys: self.fps_keys,
                    hashes: self.str_hashes,
                    arena: self.locked_arena,
                    fixed_table,
                })
            }
            KeyLayout::Empty | KeyLayout::RowBytes(_) => unreachable!(),
        })
    }
}

/// The unread stream moves separately to a single worker without further polling.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, scan failure, or refused replay or scratch storage.
///
/// # Panics
///
/// Requires packed keys to match the selected layout and locked indices to fit u32.
pub(crate) async fn run_unordered_limit_pilot(
    pctx: PilotContext<'_>,
) -> DataFusionResult<PilotResult> {
    let mut replayed_reservation =
        TrackedReservation::new("VortexAggregateExec::pilot_replay", pctx.memory_pool);

    if pctx.limit == 0 {
        return Ok(PilotResult {
            locked: Some(Arc::new(LockedKeys::Empty)),
            replayed_batches: Vec::new(),
            replayed_reservation,
            remainder: None,
            files_opened: 0,
            scans_built: 0,
            bytes_read: 0,
            dict_slices_materialized: 0,
        });
    }
    check_pilot_cancelled(pctx.shared_dicts)?;
    let key_charge =
        MemoryConsumer::new("VortexAggregateExec::locked_keys").register(pctx.memory_pool);
    if matches!(pctx.layout, KeyLayout::Empty | KeyLayout::RowBytes(_))
        || u32::try_from(pctx.limit).is_err()
        || key_charge
            .try_grow(key_bytes(pctx.layout, pctx.limit))
            .is_err()
    {
        return Ok(PilotResult {
            locked: None,
            replayed_batches: Vec::new(),
            replayed_reservation,
            remainder: None,
            files_opened: 0,
            scans_built: 0,
            bytes_read: 0,
            dict_slices_materialized: 0,
        });
    }

    let mut replayed_batches = Vec::new();
    let mut acc = PilotAccumulator::new(
        pctx.layout,
        pctx.limit,
        key_charge,
        pctx.shared_dicts,
        pctx.session,
        pctx.memory_pool,
    );
    let mut found_k = false;
    let mut pilot = scan::AdaptivePilot::new(
        pctx.limit,
        pctx.scheduler,
        pctx.vortex_source,
        pctx.file_scan_config,
        pctx.object_store,
        pctx.shared_dicts.cancellation(),
    );
    let mut distinct = 0;
    while let Some(batch) = pilot.next_batch(distinct).await? {
        replayed_reservation.try_grow_to(
            replayed_reservation
                .reserved()
                .saturating_add(estimate_scan_batch_bytes(&batch)),
        )?;
        replayed_reservation.reserve_list(&mut replayed_batches, 1)?;
        let batch_for_peel = match &batch {
            VortexScanBatch::Vortex(a) => VortexScanBatch::Vortex(a.clone()),
            VortexScanBatch::Arrow(b) => VortexScanBatch::Arrow(b.clone()),
        };
        replayed_batches.push(batch);

        let mut segments = peel_scan_batch(batch_for_peel, pctx.needed_cols, &mut acc.ctx)?;
        for seg in &mut segments {
            if acc.ingest_segment(seg, &pctx)? {
                found_k = true;
                break;
            }
        }
        drop(segments);
        acc.eval_cache.release_segment_reservations();
        distinct = acc.distinct_count();
    }

    let dict_slices_materialized = acc.dict_cache.slices_materialized();
    let locked = found_k.then(|| acc.into_locked_keys(pctx.layout));

    Ok(PilotResult {
        locked,
        replayed_batches,
        replayed_reservation,
        files_opened: pilot.files_opened,
        scans_built: pilot.files_opened,
        bytes_read: pilot.bytes_read,
        remainder: pilot.into_remainder(),
        dict_slices_materialized,
    })
}

/// Estimates heap bytes retained by a buffered [`VortexScanBatch`].
#[inline]
fn estimate_scan_batch_bytes(batch: &VortexScanBatch) -> usize {
    match batch {
        VortexScanBatch::Vortex(arr) => usize::try_from(arr.nbytes()).unwrap_or(0),
        VortexScanBatch::Arrow(rb) => rb.get_array_memory_size(),
    }
}

/// Emits final output [`RecordBatch`]es for the locked-key unordered `LIMIT K` fast path.
///
/// # Errors
///
/// Propagates scratch and output admission, key decoding and batch construction failures.
pub(crate) fn emit_locked_results(
    locked: &LockedKeys,
    accs: &[AccSlot],
    seen: &[bool],
    layout: &KeyLayout,
    ctx: &MergeContext<'_>,
    output: &datafusion::execution::memory_pool::MemoryReservation,
) -> DataFusionResult<Vec<RecordBatch>> {
    if matches!(locked, LockedKeys::Empty) {
        return Ok(Vec::new());
    }
    let MergeContext {
        aggs,
        mode,
        output_schema,
        store,
        ..
    } = *ctx;
    let num_aggs = aggs.len();
    let active = seen.iter().filter(|&&s| s).count();
    if active == 0 {
        return Ok(Vec::new());
    }
    let slots = active.saturating_mul(num_aggs);
    let scratch = output.split(0);
    scratch.try_grow(
        active
            .saturating_mul(size_of::<usize>())
            .saturating_add(slots.saturating_mul(size_of::<AccSlot>())),
    )?;
    let mut active_indices = Vec::with_capacity(active);
    let mut active_accs = Vec::with_capacity(slots);
    for (idx, &present) in seen.iter().enumerate() {
        if !present {
            continue;
        }
        active_indices.push(idx);
        let base = idx * num_aggs;
        active_accs.extend_from_slice(&accs[base..base + num_aggs]);
    }
    let keys = active_indices.iter().map_while(|&i| match locked {
        LockedKeys::Str(t) => Some(t.keys[i]),
        LockedKeys::FixedPlusStr(t) => Some(t.keys[i].1),
        _ => None,
    });
    emit_admitted(Some(output), ctx, active, keys, &active_accs, || {
        let key_arrays = match (locked, layout) {
            (LockedKeys::U32(t), KeyLayout::FixedU32(s)) => {
                t.decode_selected(&active_indices, s, output)?
            }
            (LockedKeys::U64(t), KeyLayout::FixedU64(s)) => {
                t.decode_selected(&active_indices, s, output)?
            }
            (LockedKeys::U128(t), KeyLayout::FixedU128(s)) => {
                t.decode_selected(&active_indices, s, output)?
            }
            (LockedKeys::Str(t), KeyLayout::GermanStr(s)) => {
                let k: Vec<GermanStr> = active_indices.iter().map(|&i| t.keys[i]).collect();
                let locked_store = StrStore::single(&[], t.arena.as_slice());
                vec![s.decode_keys(&k, &locked_store)?]
            }
            (LockedKeys::FixedPlusStr(t), KeyLayout::FixedPlusStr(s)) => {
                let fk: Vec<u128> = active_indices.iter().map(|&i| t.keys[i].0).collect();
                let sk: Vec<GermanStr> = active_indices.iter().map(|&i| t.keys[i].1).collect();
                let locked_store = StrStore::single(&[], t.arena.as_slice());
                s.decode_keys(&fk, &sk, &locked_store)?
            }
            _ => unreachable!("mismatched LockedKeys and KeyLayout"),
        };
        build_output_batches(
            output_schema,
            key_arrays,
            aggs,
            mode,
            &active_accs,
            active_indices.len(),
            store,
        )
    })
}

/// A one-byte scratch shortfall must stop selection before it reads any slot.
#[test]
fn locked_output_refuses_before_selection() {
    use super::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
    use super::memory::IngestReservationPool;
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::UInt32, false),
        Field::new("n", DataType::Int64, false),
    ]));
    let layout = KeyLayout::choose(&[(0, Arc::clone(&schema.fields()[0]))]);
    let aggs = [AggKind::CountStar];
    let ctx = MergeContext {
        aggs: &aggs,
        scatter_spec: &ScatterSpec::build(&aggs),
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        num_key_cols: 1,
        arrow_rows: false,
        store: &StrStore::new(&[], &[]),
        hasher: &LocalByteHasher::with_seed(BYTE_HASHER_SEED),
        output_schema: &schema,
        ingest_res: &IngestReservationPool::default(),
    };
    let scratch = 2 * (size_of::<usize>() + size_of::<AccSlot>());
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(scratch - 1));
    let output = MemoryConsumer::new("locked output").register(&pool);
    let locked = LockedKeys::U32(LockedFixedTable {
        _charge: output.new_empty(),
        table: FlatTagTable::new(),
        keys: vec![Some(1), Some(2), Some(3)],
        null_slot: None,
    });
    // The empty source makes any attempt to gather before admission observable.
    let result = emit_locked_results(&locked, &[], &[true, false, true], &layout, &ctx, &output);
    assert!(matches!(
        result,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(pool.reserved(), 0);
}

/// Selection and output fit, but an unadmitted gather would index an empty table.
#[test]
fn locked_output_refuses_before_numeric_gather() {
    use super::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
    use super::memory::IngestReservationPool;
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::UInt32, false),
        Field::new("n", DataType::Int64, false),
    ]));
    let layout = KeyLayout::choose(&[(0, Arc::clone(&schema.fields()[0]))]);
    let aggs = [AggKind::CountStar];
    let ctx = MergeContext {
        aggs: &aggs,
        scatter_spec: &ScatterSpec::build(&aggs),
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        num_key_cols: 1,
        arrow_rows: false,
        store: &StrStore::new(&[], &[]),
        hasher: &LocalByteHasher::with_seed(BYTE_HASHER_SEED),
        output_schema: &schema,
        ingest_res: &IngestReservationPool::default(),
    };
    let rows = 1024;
    let slots = vec![AccSlot::init(&aggs[0]); rows];
    let seen = vec![true; rows];
    let selection = rows * (size_of::<usize>() + size_of::<AccSlot>());
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(selection + 16 * 1024));
    let output = MemoryConsumer::new("locked output").register(&pool);
    let locked = LockedKeys::U32(LockedFixedTable {
        _charge: output.new_empty(),
        table: FlatTagTable::new(),
        keys: Vec::new(),
        null_slot: None,
    });
    let result = emit_locked_results(&locked, &slots, &seen, &layout, &ctx, &output);
    assert!(matches!(
        result,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(pool.reserved(), 0);

    // A native gather fits here, but a second widened vector would not.

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(selection + 24 * 1024));
    let output = MemoryConsumer::new("locked output").register(&pool);
    let locked = LockedKeys::U32(LockedFixedTable {
        _charge: output.new_empty(),
        table: FlatTagTable::new(),
        keys: (0..1024_u32).map(Some).collect(),
        null_slot: None,
    });
    let batches = emit_locked_results(&locked, &slots, &seen, &layout, &ctx, &output)
        .expect("native gather fits");
    let values = batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<arrow::array::UInt32Array>()
        .expect("UInt32 keys");
    assert!(values.iter().eq((0..1024_u32).map(Some)));
    drop(batches);
    assert_eq!(pool.reserved(), 0);
}

/// Writes a 400k-row `regions.vortex` file with 8 chunks and builds a
/// 4-range [`FileScanConfig`] for unordered `LIMIT` pilot contract tests.
///
/// # Panics
///
/// Panics if writing or inspecting the in-memory Vortex file fails.
#[cfg(test)]
async fn setup_regions_pilot_fixture() -> (
    Arc<dyn ObjectStore>,
    vortex::session::VortexSession,
    Arc<VortexSource>,
    FileScanConfig,
) {
    use arrow::array::StringArray;
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::datasource::listing::PartitionedFile;
    use datafusion::datasource::object_store::ObjectStoreUrl;
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use object_store::ObjectStoreExt as _;
    use object_store::memory::InMemory;
    use object_store::path::Path;
    use vortex::array::stream::ArrayStreamAdapter;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex::layout::LayoutStrategy;
    use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex::layout::layouts::struct_::writer::StructStrategy;
    use vortex_datafusion::VortexAccessPlan;

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![Field::new("key", DataType::Utf8, false)]));
    let keys = StringArray::from_iter_values(
        ["east", "west", "north", "south"]
            .into_iter()
            .flat_map(|key| std::iter::repeat_n(key, 100_000)),
    );
    let batch = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(keys)]).expect("batch");
    let chunks: Vec<_> = (0..8)
        .map(|i| {
            session
                .arrow()
                .from_arrow_record_batch(batch.slice(i * 50_000, 50_000), &schema)
                .expect("Vortex batch")
        })
        .collect();
    let stream = ArrayStreamAdapter::new(
        chunks[0].dtype().clone(),
        futures_util::stream::iter(chunks.into_iter().map(Ok)),
    );
    let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
    let strategy = Arc::new(StructStrategy::new(
        Arc::clone(&flat),
        Arc::new(ChunkedLayoutStrategy::new(flat)),
    ));
    let path = Path::from("regions.vortex");
    let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
        .await
        .expect("open");
    session
        .write_options()
        .with_strategy(strategy)
        .write(&mut writer, stream)
        .await
        .expect("write");
    vortex::io::VortexWrite::shutdown(&mut writer)
        .await
        .expect("finish");
    let size = store.head(&path).await.expect("metadata").size;
    let source = Arc::new(VortexSource::new(schema.into(), session.clone()));
    let files = (0..4)
        .map(|i| {
            let mut file = PartitionedFile::new("regions.vortex", size);
            file.extensions
                .insert(VortexAccessPlan::default().with_row_range(i * 100_000..(i + 1) * 100_000));
            file
        })
        .collect();
    let scan = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://regions").expect("URL"),
        source.clone(),
    )
    .with_file_groups(vec![FileGroup::new(files)])
    .build();
    (store, session, source, scan)
}

/// Drives a real scan with the second key beyond the first physical row range.
///
/// # Panics
///
/// Panics if the fixture cannot be scanned, discovery runs past
/// the second range, or grant refusal or cancellation consumes work.
#[tokio::test]
async fn byte_governed_morsel_limit_and_dict_eval_contract() {
    use super::key_layout::StrKeySchema;
    use arrow::datatypes::DataType;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex_datafusion::VortexAccessPlan;

    let (store, session, source, scan) = setup_regions_pilot_fixture().await;
    let scheduler = MorselScheduler::new(&scan, 1);
    let token = tokio_util::sync::CancellationToken::new();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let dicts = SharedBorrowedDictRegistry::new(&pool, false).with_cancellation(token.clone());
    let eval = SharedDictEvalRegistry::new(&pool);
    let layout = KeyLayout::GermanStr(StrKeySchema {
        proj_col: 0,
        data_type: DataType::Utf8,
        nullable: false,
    });
    let pilot = |limit| {
        run_unordered_limit_pilot(PilotContext {
            limit,
            layout: &layout,
            needed_cols: &[0],
            computed_cols: &[],
            scheduler: &scheduler,
            vortex_source: &source,
            file_scan_config: &scan,
            object_store: &store,
            shared_dicts: &dicts,
            shared_eval: &eval,
            session: &session,
            memory_pool: &pool,
        })
    };
    let refused = pilot(100_000_000)
        .await
        .expect("oversized pilot falls back");
    assert!(refused.locked.is_none());
    assert_eq!(refused.scans_built, 0);
    let mut result = pilot(2).await.expect("pilot");
    assert_eq!(result.locked.as_ref().expect("locked").len(), 2);
    assert_eq!(result.scans_built, 2);
    assert_eq!(
        result.replayed_batches.len(),
        3,
        "only the discovery prefix is buffered"
    );
    assert!(result.replayed_reservation.reserved() > 0);
    let tail = result.remainder.as_mut().expect("unread suffix");
    let remaining = tail.next().await.expect("last chunk").expect("scan");
    let remaining_rows = match remaining {
        VortexScanBatch::Vortex(arr) => arr.len(),
        VortexScanBatch::Arrow(batch) => batch.num_rows(),
    };
    assert_eq!(remaining_rows, 50_000);
    assert!(tail.next().await.is_none());
    token.cancel();
    assert!(pilot(2).await.is_err());
    let next = scheduler.pop_pilot().expect("unclaimed third range");
    assert_eq!(
        next.file
            .extensions
            .get::<VortexAccessPlan>()
            .expect("plan")
            .row_ranges()
            .expect("rows")[0],
        200_000..300_000
    );
    drop((refused, result, dicts, eval));
    assert_eq!(pool.reserved(), 0);
}

/// Locked workers must admit every accumulator and presence flag before scanning.
#[test]
fn locked_worker_admits_all_slots_before_ingest() {
    use super::agg_state::{AggKind, ScatterSpec};
    use super::ingest::WorkerState;
    use crate::oracle::hash_partition::PartitionPlan;
    use arrow::datatypes::{DataType, Field};
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let layout = KeyLayout::choose(&[(0, Arc::new(Field::new("k", DataType::UInt32, false)))]);
    let aggs = [AggKind::CountStar, AggKind::CountStar];
    let slots = 3 * (aggs.len() * size_of::<AccSlot>() + size_of::<bool>());
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(slots - 1));
    let locked = Arc::new(LockedKeys::U32(LockedFixedTable {
        _charge: MemoryConsumer::new("keys").register(&pool),
        table: FlatTagTable::new(),
        keys: vec![Some(1), Some(2), Some(3)],
        null_slot: None,
    }));
    let worker = |pool: &Arc<dyn MemoryPool>, tracked: &mut TrackedReservation| {
        WorkerState::new_with_plan(
            &layout,
            &aggs,
            &ScatterSpec::build(&aggs),
            Some((Arc::clone(&locked), tracked)),
            Some(pool),
            PartitionPlan::default_plan(),
        )
    };
    let result = worker(&pool, &mut TrackedReservation::new("short", &pool));
    assert!(matches!(
        result,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(pool.reserved(), 0);

    // Two complete workers fit. The fold must reuse one and retire the other.
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2 * slots));
    let mut reservations = [
        TrackedReservation::new("first", &pool),
        TrackedReservation::new("second", &pool),
    ];
    let workers = reservations
        .iter_mut()
        .map(|tracked| worker(&pool, tracked).expect("slots fit"))
        .collect();
    assert_eq!(pool.reserved(), 2 * slots);
    let data = super::assemble_locked_data(
        locked,
        &layout,
        workers,
        &mut reservations,
        &aggs,
        &StrStore::new(&[], &[]),
    );
    assert_eq!(pool.reserved(), slots);
    drop(data);
    drop(reservations);
    assert_eq!(pool.reserved(), 0);
}

/// A refused long-string copy leaves the final segment's arena untouched.
#[tokio::test]
async fn pilot_string_scratch_refuses_before_copying() {
    use super::vector::VortexColumn;
    use arrow::array::StringArray;
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1023));
    let dicts = SharedBorrowedDictRegistry::new(&pool, false);
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut arena = StrArena::new();
    let mut scratch = WorkerScratch {
        dict_cache: &mut DictValuesCache::new(&pool),
        shared_dicts: &dicts,
        shared_eval: None,
        local_dicts: &mut Vec::new(),
        arena: &mut arena,
        hasher: &LocalByteHasher::with_seed(BYTE_HASHER_SEED),
        ctx: &mut session.create_execution_ctx(),
    };
    let col = VortexColumn::ArrowFallback {
        array: Arc::new(StringArray::from_iter_values(["x".repeat(1024)])),
        offset: 0,
        len: 1,
    };
    let result = resolve_str_segment(&col, 1, &mut scratch, &mut Vec::with_capacity(1));
    assert!(matches!(
        result,
        Err(datafusion::error::DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(arena.allocated_bytes(), 0);
    assert_eq!(pool.reserved(), 0);
}

/// Growing from 100 bytes to 101 must admit both the old and doubled vectors.
#[test]
fn pilot_string_scratch_accounts_for_replacement_peak() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    for limit in [299, 300] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
        let mut arena = StrArena::new();
        arena.try_reserve(100, &pool).expect("initial backing");
        arena.push_bytes(&[1; 100]);
        assert_eq!(pool.reserved(), 100);
        let result = arena.try_reserve(1, &pool);
        if limit == 299 {
            assert!(matches!(
                result,
                Err(datafusion::error::DataFusionError::ResourcesExhausted(_))
            ));
            assert_eq!(arena.allocated_bytes(), 100);
        } else {
            result.expect("replacement fits");
            assert_eq!(arena.allocated_bytes(), 200);
        }
        assert_eq!(arena.as_slice(), &[1; 100]);
        assert_eq!(pool.reserved(), arena.allocated_bytes());
        drop(arena);
        assert_eq!(pool.reserved(), 0);
    }
}
