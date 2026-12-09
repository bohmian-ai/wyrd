//! Morsel-0 semi-join pilot for unordered grouped `LIMIT K` queries in `oracle/fused/`.
//!
//! When an unordered `GlobalLimitExec(skip = 0, fetch = Some(K))` or
//! `LocalLimitExec(fetch = K)` sits directly above a grouped aggregate (with no
//! `SortExec`, no `FilterExec`/`HAVING`, and a non-`Empty` key layout),
//! [`run_unordered_limit_pilot`] scans the first morsel(s) up to a small row
//! budget until `K` distinct keys are observed:
//!
//! - **`LIMIT 0`:** immediately returns [`LockedKeys::Empty`] without opening
//!   any morsel.
//! - **Locked (`>= K` distinct keys found):** builds a tiny L1-resident
//!   [`LockedKeys`] set (`Arc<LockedKeys>`) broadcast to all workers. Every
//!   worker then aggregates ALL contributing selected rows across BOTH
//!   [`PilotResult::replayed_batches`] (including any trailing batches drained
//!   from the pilot morsel) AND all remaining morsels in `scheduler` for the `K`
//!   locked keys, producing **exact** complete group aggregates across the full
//!   table (never partial first-span counts).
//! - **Fallback (`< K` distinct keys found):** returns all already-read
//!   [`VortexScanBatch`]es (accounted against the [`MemoryPool`]) so normal
//!   full aggregation replays them without losing or double-counting a single row.

use std::sync::Arc;

use arrow::record_batch::RecordBatch;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::error::Result as DataFusionResult;
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use datafusion::object_store::ObjectStore;
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
use datafusion::physical_plan::metrics::{ExecutionPlanMetricsSet, MetricBuilder};
use futures_util::StreamExt as _;
use vortex::array::VortexSessionExecute as _;
use vortex_datafusion::{VortexScanBatch, VortexSource};

use super::memory::FusedReservation;
use super::work_diagnostics_enabled;
use crate::oracle::vortex_engine::agg_state::AccSlot;
use crate::oracle::vortex_engine::dict_eval::{
    ComputedColSpec, DictEvalCache, DictEvalCtx, SharedDictEvalRegistry, materialize_computed_cols,
};
use crate::oracle::vortex_engine::german_str::{
    BYTE_HASHER_SEED, GermanStr, SharedBorrowedDictRegistry, StrArena, StrStore, mix_u128,
    table_hash,
};
use crate::oracle::vortex_engine::key_layout::{GroupKey, KeyLayout};
use crate::oracle::vortex_engine::merge::MergeContext;
use crate::oracle::vortex_engine::morsel::MorselScheduler;
use crate::oracle::vortex_engine::output::build_output_batches;
use crate::oracle::vortex_engine::vector::{
    DictValuesCache, WorkerScratch, peel_scan_batch, resolve_str_segment,
};

/// Pinned DataFusion `MetricValue::Count` name for locked unordered-LIMIT
/// pilot groups when work diagnostics are explicitly enabled.
pub(crate) const UNORDERED_LIMIT_LOCKED_GROUPS_METRIC: &str = "unordered_limit_locked_groups";

/// Maximum rows scanned by the Morsel-0 pilot before falling back to full aggregation.
const PILOT_MAX_ROWS: usize = 65_536;

/// Records `locked_groups` under [`UNORDERED_LIMIT_LOCKED_GROUPS_METRIC`] on
/// `metrics` ONLY when [`work_diagnostics_enabled`] is `true`.
///
/// Allocates zero metric state when work diagnostics are disabled.
#[inline]
pub(crate) fn record_unordered_limit_locked_groups(
    metrics: &ExecutionPlanMetricsSet,
    partition: usize,
    locked_groups: usize,
) {
    if work_diagnostics_enabled() {
        let counter =
            MetricBuilder::new(metrics).counter(UNORDERED_LIMIT_LOCKED_GROUPS_METRIC, partition);
        counter.add(locked_groups);
    }
}

/// Generic L1-resident lookup table for fixed-width locked keys (`u32`, `u64`, `u128`),
/// supporting single-column `NULL` side-accumulator keys via `null_slot`.
pub(crate) struct LockedFixedTable<K: GroupKey> {
    /// Probe table mapping key hash -> slot index `0..keys.len()`.
    pub(crate) table: FlatTagTable<u32>,
    /// Locked keys in slot order (`None` represents the single-column `NULL` key).
    pub(crate) keys: Vec<Option<K>>,
    /// Dedicated slot index for the single-column `NULL` key when present.
    pub(crate) null_slot: Option<usize>,
}

impl<K: GroupKey> LockedFixedTable<K> {
    /// Looks up a non-null `key`, returning its slot index `0..K` if locked.
    #[inline]
    #[must_use]
    pub(crate) fn lookup(&self, key: K) -> Option<usize> {
        let empty_store = StrStore::new(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let th = table_hash(key.hash_key(&empty_store, &hasher));
        self.table
            .find(th, |&idx| {
                self.keys[idx as usize].is_some_and(|k| k.eq_key(key, &empty_store))
            })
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
            |&i| keys_ref[i as usize].is_some_and(|k| k.eq_key(key, &empty_store)),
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
    /// Probe table mapping key hash -> slot index `0..keys.len()`.
    pub(crate) table: FlatTagTable<u32>,
    /// Locked string keys (inline or referencing `arena`).
    pub(crate) keys: Vec<GermanStr>,
    /// Precomputed hashes aligned with `keys`.
    pub(crate) hashes: Vec<u64>,
    /// Owned pilot byte arena for locked strings `> 12 B`.
    pub(crate) arena: Vec<u8>,
}

impl LockedStrTable {
    /// Looks up a [`GermanStr`] key with precomputed `hash` against `worker_store`.
    #[inline]
    #[must_use]
    pub(crate) fn lookup(
        &self,
        hash: u64,
        key: GermanStr,
        worker_store: &StrStore<'_>,
    ) -> Option<usize> {
        let locked_store = StrStore::single(&[], &self.arena);
        let th = table_hash(hash);
        self.table
            .find(th, |&idx| {
                let i = idx as usize;
                self.hashes[i] == hash
                    && worker_store.with_bytes(key, |wb| {
                        locked_store.with_bytes(self.keys[i], |lb| wb == lb)
                    })
            })
            .map(|&idx| idx as usize)
    }
}

/// L1-resident lookup table for locked `(u128, GermanStr)` keys with a compact
/// fixed-key pre-filter so non-matching rows skip string resolution.
pub(crate) struct LockedFixedPlusStrTable {
    /// Probe table mapping combined hash -> slot index `0..keys.len()`.
    pub(crate) table: FlatTagTable<u32>,
    /// Locked `(fixed, str)` keys.
    pub(crate) keys: Vec<(u128, GermanStr)>,
    /// Precomputed combined hashes aligned with `keys`.
    pub(crate) hashes: Vec<u64>,
    /// Owned pilot byte arena for locked strings `> 12 B`.
    pub(crate) arena: Vec<u8>,
    /// Distinct locked fixed-width key words for O(1) fixed-first short-circuit.
    pub(crate) fixed_filter: Vec<u128>,
    /// Hash table over `fixed_filter` used when `fixed_filter.len() > 64`.
    pub(crate) fixed_table: Option<FlatTagTable<u32>>,
}

impl LockedFixedPlusStrTable {
    /// Returns `true` when `fixed` matches at least one locked key's fixed-width
    /// component, allowing workers to skip string resolution on non-matching rows.
    #[inline]
    #[must_use]
    pub(crate) fn contains_fixed(&self, fixed: u128) -> bool {
        if let Some(tbl) = &self.fixed_table {
            let th = table_hash(mix_u128(fixed));
            tbl.find(th, |&idx| self.fixed_filter[idx as usize] == fixed)
                .is_some()
        } else {
            self.fixed_filter.contains(&fixed)
        }
    }

    /// Looks up a `(u128, GermanStr)` key with precomputed `combined_hash`.
    #[inline]
    #[must_use]
    pub(crate) fn lookup(
        &self,
        combined_hash: u64,
        fixed: u128,
        s: GermanStr,
        worker_store: &StrStore<'_>,
    ) -> Option<usize> {
        let locked_store = StrStore::single(&[], &self.arena);
        let th = table_hash(combined_hash);
        self.table
            .find(th, |&idx| {
                let i = idx as usize;
                self.hashes[i] == combined_hash
                    && self.keys[i].0 == fixed
                    && worker_store.with_bytes(s, |wb| {
                        locked_store.with_bytes(self.keys[i].1, |lb| wb == lb)
                    })
            })
            .map(|&idx| idx as usize)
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
    #[must_use]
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

/// Result of running the Morsel-0 unordered-LIMIT pilot.
pub(crate) struct PilotResult {
    /// Locked `K` keys if the pilot found `>= K` distinct keys (or `LIMIT 0`), else `None`.
    pub(crate) locked: Option<Arc<LockedKeys>>,
    /// All batches read by the pilot (must be processed by workers alongside all
    /// remaining morsels so no contributing rows for locked groups are ever lost).
    pub(crate) replayed_batches: Vec<VortexScanBatch>,
    /// Memory reservation accounting for `replayed_batches` (released once workers drain them).
    pub(crate) replayed_reservation: MemoryReservation,
}

/// Parameters for running the Morsel-0 unordered-LIMIT pilot.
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

/// Runs the Morsel-0 pilot over `scheduler` to discover `limit` distinct keys.
///
/// Always returns every batch read during the pilot (including any remaining
/// batches drained from the popped pilot morsel) in
/// [`PilotResult::replayed_batches`] so workers consume all contributing
/// selected rows across every span and file whether locking succeeds or falls
/// back.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if opening/scanning fails
/// or memory reservation hits the pool limit.
pub(crate) async fn run_unordered_limit_pilot(
    pctx: PilotContext<'_>,
) -> DataFusionResult<PilotResult> {
    let PilotContext {
        limit,
        layout,
        needed_cols,
        computed_cols,
        scheduler,
        vortex_source,
        file_scan_config,
        object_store,
        shared_dicts,
        shared_eval,
        session,
        memory_pool,
    } = pctx;
    let replayed_reservation =
        MemoryConsumer::new("FusedAggregateExec::pilot_replay").register(memory_pool);

    if limit == 0 {
        return Ok(PilotResult {
            locked: Some(Arc::new(LockedKeys::Empty)),
            replayed_batches: Vec::new(),
            replayed_reservation,
        });
    }
    if matches!(layout, KeyLayout::Empty | KeyLayout::RowBytes(_)) {
        return Ok(PilotResult {
            locked: None,
            replayed_batches: Vec::new(),
            replayed_reservation,
        });
    }

    let mut replayed_batches = Vec::new();
    let mut rows_seen = 0usize;
    let mut dict_cache = DictValuesCache::default();
    let mut eval_cache = DictEvalCache::default();
    let mut pilot_scratch_res =
        FusedReservation::new("FusedAggregateExec::pilot_scratch", memory_pool);
    let mut local_dicts = shared_dicts.snapshot();
    let mut scratch_arena = StrArena::new();
    let mut locked_arena = StrArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut ctx = session.create_execution_ctx();

    let init_cap = limit.min(1024);
    let mut u32_tbl = LockedFixedTable::<u32> {
        table: FlatTagTable::with_capacity(init_cap),
        keys: Vec::new(),
        null_slot: None,
    };
    let mut u64_tbl = LockedFixedTable::<u64> {
        table: FlatTagTable::with_capacity(init_cap),
        keys: Vec::new(),
        null_slot: None,
    };
    let mut u128_tbl = LockedFixedTable::<u128> {
        table: FlatTagTable::with_capacity(init_cap),
        keys: Vec::new(),
        null_slot: None,
    };
    let mut str_table: FlatTagTable<u32> = FlatTagTable::with_capacity(init_cap);
    let mut str_keys: Vec<GermanStr> = Vec::new();
    let mut fps_keys: Vec<(u128, GermanStr)> = Vec::new();
    let mut str_hashes: Vec<u64> = Vec::new();
    let mut fixed_buf: Vec<u128> = Vec::new();
    let mut valid_buf: Vec<u8> = Vec::new();
    let mut str_buf: Vec<(GermanStr, u64)> = Vec::new();

    let mut found_k = false;

    while rows_seen < PILOT_MAX_ROWS && !found_k {
        let Some(morsel) = scheduler.pop_pilot() else {
            break;
        };
        let open_fut = vortex_source.open_scan_batches(
            Arc::clone(object_store),
            file_scan_config,
            morsel.group_idx,
            morsel.file,
        )?;
        let mut stream = open_fut.await?;
        while let Some(item) = stream.next().await {
            let batch = item?;
            replayed_reservation.try_grow(estimate_scan_batch_bytes(&batch))?;
            let batch_for_peel = match &batch {
                VortexScanBatch::Vortex(a) => VortexScanBatch::Vortex(a.clone()),
                VortexScanBatch::Arrow(b) => VortexScanBatch::Arrow(b.clone()),
            };
            replayed_batches.push(batch);

            let mut segments = peel_scan_batch(batch_for_peel, needed_cols, &mut ctx)?;
            for seg in &mut segments {
                let mut eval_ctx = DictEvalCtx {
                    cache: &mut eval_cache,
                    shared_eval,
                    shared_dicts: Some(shared_dicts),
                    session,
                    ctx: &mut ctx,
                };
                materialize_computed_cols(seg, computed_cols, &mut eval_ctx)?;
                pilot_scratch_res.sync(
                    eval_cache
                        .allocated_bytes()
                        .saturating_add(dict_cache.allocated_bytes())
                        .saturating_add(scratch_arena.allocated_bytes()),
                )?;
                rows_seen += seg.len;
                match layout {
                    KeyLayout::FixedU32(schema) => {
                        let has_nulls = schema.pack_segment_u128_with_nulls(
                            seg,
                            &mut dict_cache,
                            &mut ctx,
                            &mut fixed_buf,
                            &mut valid_buf,
                        )?;
                        if has_nulls {
                            for (r, &w) in fixed_buf.iter().enumerate() {
                                let hit = if valid_buf[r] != 0 {
                                    let k = u32::try_from(w).expect("FixedU32 fits in u32");
                                    u32_tbl.insert_up_to(k, limit)
                                } else {
                                    u32_tbl.insert_null_up_to(limit)
                                };
                                if hit {
                                    found_k = true;
                                    break;
                                }
                            }
                        } else {
                            for &w in &fixed_buf {
                                let k = u32::try_from(w).expect("FixedU32 fits in u32");
                                if u32_tbl.insert_up_to(k, limit) {
                                    found_k = true;
                                    break;
                                }
                            }
                        }
                    }
                    KeyLayout::FixedU64(schema) => {
                        let has_nulls = schema.pack_segment_u128_with_nulls(
                            seg,
                            &mut dict_cache,
                            &mut ctx,
                            &mut fixed_buf,
                            &mut valid_buf,
                        )?;
                        if has_nulls {
                            for (r, &w) in fixed_buf.iter().enumerate() {
                                let hit = if valid_buf[r] != 0 {
                                    let k = u64::try_from(w).expect("FixedU64 fits in u64");
                                    u64_tbl.insert_up_to(k, limit)
                                } else {
                                    u64_tbl.insert_null_up_to(limit)
                                };
                                if hit {
                                    found_k = true;
                                    break;
                                }
                            }
                        } else {
                            for &w in &fixed_buf {
                                let k = u64::try_from(w).expect("FixedU64 fits in u64");
                                if u64_tbl.insert_up_to(k, limit) {
                                    found_k = true;
                                    break;
                                }
                            }
                        }
                    }
                    KeyLayout::FixedU128(schema) => {
                        schema.pack_segment_u128(seg, &mut dict_cache, &mut ctx, &mut fixed_buf)?;
                        for &k in &fixed_buf {
                            if u128_tbl.insert_up_to(k, limit) {
                                found_k = true;
                                break;
                            }
                        }
                    }
                    KeyLayout::GermanStr(schema) => {
                        let mut scratch = WorkerScratch {
                            dict_cache: &mut dict_cache,
                            shared_dicts,
                            shared_eval: Some(shared_eval),
                            local_dicts: &mut local_dicts,
                            arena: &mut scratch_arena,
                            hasher: &hasher,
                            ctx: &mut ctx,
                        };
                        resolve_str_segment(
                            &seg.columns[schema.proj_col],
                            seg.len,
                            &mut scratch,
                            &mut str_buf,
                        )?;
                        let wstore = StrStore::single(&local_dicts, scratch_arena.as_slice());
                        for &(gs, h) in &str_buf {
                            let lstore = StrStore::single(&[], locked_arena.as_slice());
                            let th = table_hash(h);
                            let next_idx =
                                u32::try_from(str_keys.len()).expect("pilot keys fit in u32");
                            let (_, ins) = str_table.get_or_insert_with(
                                th,
                                |&i| {
                                    let idx = i as usize;
                                    str_hashes[idx] == h
                                        && wstore.with_bytes(gs, |wb| {
                                            lstore.with_bytes(str_keys[idx], |lb| wb == lb)
                                        })
                                },
                                |&i| table_hash(str_hashes[i as usize]),
                                || next_idx,
                            );
                            if ins {
                                let stored = wstore.with_bytes(gs, |opt| {
                                    GermanStr::from_opt_bytes_in_arena(opt, &mut locked_arena)
                                });
                                str_keys.push(stored);
                                str_hashes.push(h);
                                if str_keys.len() >= limit {
                                    found_k = true;
                                    break;
                                }
                            }
                        }
                    }
                    KeyLayout::FixedPlusStr(schema) => {
                        schema.fixed_schema.pack_segment_u128(
                            seg,
                            &mut dict_cache,
                            &mut ctx,
                            &mut fixed_buf,
                        )?;
                        let mut scratch = WorkerScratch {
                            dict_cache: &mut dict_cache,
                            shared_dicts,
                            shared_eval: Some(shared_eval),
                            local_dicts: &mut local_dicts,
                            arena: &mut scratch_arena,
                            hasher: &hasher,
                            ctx: &mut ctx,
                        };
                        resolve_str_segment(
                            &seg.columns[schema.str_col.proj_col],
                            seg.len,
                            &mut scratch,
                            &mut str_buf,
                        )?;
                        let wstore = StrStore::single(&local_dicts, scratch_arena.as_slice());
                        for (&fixed, &(gs, sh)) in fixed_buf.iter().zip(&str_buf) {
                            let h = mix_u128(fixed) ^ sh.rotate_left(17);
                            let lstore = StrStore::single(&[], locked_arena.as_slice());
                            let th = table_hash(h);
                            let next_idx =
                                u32::try_from(fps_keys.len()).expect("pilot keys fit in u32");
                            let (_, ins) = str_table.get_or_insert_with(
                                th,
                                |&i| {
                                    let idx = i as usize;
                                    str_hashes[idx] == h
                                        && fps_keys[idx].0 == fixed
                                        && wstore.with_bytes(gs, |wb| {
                                            lstore.with_bytes(fps_keys[idx].1, |lb| wb == lb)
                                        })
                                },
                                |&i| table_hash(str_hashes[i as usize]),
                                || next_idx,
                            );
                            if ins {
                                let stored = wstore.with_bytes(gs, |opt| {
                                    GermanStr::from_opt_bytes_in_arena(opt, &mut locked_arena)
                                });
                                fps_keys.push((fixed, stored));
                                str_hashes.push(h);
                                if fps_keys.len() >= limit {
                                    found_k = true;
                                    break;
                                }
                            }
                        }
                    }
                    KeyLayout::Empty | KeyLayout::RowBytes(_) => {}
                }
                if found_k {
                    break;
                }
            }
            if found_k || rows_seen >= PILOT_MAX_ROWS {
                break;
            }
        }
        // Drain any remaining batches from this popped morsel so no contributing
        // rows for locked pilot groups are ever dropped.
        while let Some(item) = stream.next().await {
            let batch = item?;
            replayed_reservation.try_grow(estimate_scan_batch_bytes(&batch))?;
            replayed_batches.push(batch);
        }
    }

    let locked = if found_k {
        Some(Arc::new(match layout {
            KeyLayout::FixedU32(_) => LockedKeys::U32(u32_tbl),
            KeyLayout::FixedU64(_) => LockedKeys::U64(u64_tbl),
            KeyLayout::FixedU128(_) => LockedKeys::U128(u128_tbl),
            KeyLayout::GermanStr(_) => LockedKeys::Str(LockedStrTable {
                table: str_table,
                keys: str_keys,
                hashes: str_hashes,
                arena: locked_arena.into_vec(),
            }),
            KeyLayout::FixedPlusStr(_) => {
                let mut fixed_filter: Vec<u128> = Vec::with_capacity(fps_keys.len());
                for &(f, _) in &fps_keys {
                    if !fixed_filter.contains(&f) {
                        fixed_filter.push(f);
                    }
                }
                let fixed_table = if fixed_filter.len() > 64 {
                    let mut ft = FlatTagTable::with_capacity(fixed_filter.len());
                    for (idx, &f) in fixed_filter.iter().enumerate() {
                        let th = table_hash(mix_u128(f));
                        let idx_u32 = u32::try_from(idx).expect("fixed filter fits in u32");
                        ft.get_or_insert_with(
                            th,
                            |&i| fixed_filter[i as usize] == f,
                            |&i| table_hash(mix_u128(fixed_filter[i as usize])),
                            || idx_u32,
                        );
                    }
                    Some(ft)
                } else {
                    None
                };
                LockedKeys::FixedPlusStr(LockedFixedPlusStrTable {
                    table: str_table,
                    keys: fps_keys,
                    hashes: str_hashes,
                    arena: locked_arena.into_vec(),
                    fixed_filter,
                    fixed_table,
                })
            }
            KeyLayout::Empty | KeyLayout::RowBytes(_) => unreachable!(),
        }))
    } else {
        None
    };

    Ok(PilotResult {
        locked,
        replayed_batches,
        replayed_reservation,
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
/// Returns a [`datafusion::error::DataFusionError`] if key decoding or
/// `RecordBatch` creation fails.
pub(crate) fn emit_locked_results(
    locked: &LockedKeys,
    accs: &[AccSlot],
    seen: &[bool],
    layout: &KeyLayout,
    ctx: &MergeContext<'_>,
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
    let active_indices: Vec<usize> = seen
        .iter()
        .enumerate()
        .filter(|(_, s)| **s)
        .map(|(i, _)| i)
        .collect();
    if active_indices.is_empty() {
        return Ok(Vec::new());
    }
    let mut active_accs = Vec::with_capacity(active_indices.len() * num_aggs);
    for &idx in &active_indices {
        let base = idx * num_aggs;
        active_accs.extend_from_slice(&accs[base..base + num_aggs]);
    }
    let key_arrays = match (locked, layout) {
        (LockedKeys::U32(t), KeyLayout::FixedU32(s)) => {
            let k: Vec<Option<u32>> = active_indices.iter().map(|&i| t.keys[i]).collect();
            s.decode_u32_keys_opt(&k)
        }
        (LockedKeys::U64(t), KeyLayout::FixedU64(s)) => {
            let k: Vec<Option<u64>> = active_indices.iter().map(|&i| t.keys[i]).collect();
            s.decode_u64_keys_opt(&k)
        }
        (LockedKeys::U128(t), KeyLayout::FixedU128(s)) => {
            let k: Vec<Option<u128>> = active_indices.iter().map(|&i| t.keys[i]).collect();
            s.decode_u128_keys_opt(&k)
        }
        (LockedKeys::Str(t), KeyLayout::GermanStr(s)) => {
            let k: Vec<GermanStr> = active_indices.iter().map(|&i| t.keys[i]).collect();
            let locked_store = StrStore::single(&[], &t.arena);
            vec![s.decode_keys(&k, &locked_store)?]
        }
        (LockedKeys::FixedPlusStr(t), KeyLayout::FixedPlusStr(s)) => {
            let fk: Vec<u128> = active_indices.iter().map(|&i| t.keys[i].0).collect();
            let sk: Vec<GermanStr> = active_indices.iter().map(|&i| t.keys[i].1).collect();
            let locked_store = StrStore::single(&[], &t.arena);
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::StringArray;
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::datasource::memory::DataSourceExec;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::metrics::MetricValue;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use url::Url;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex_datafusion::VortexFormat;

    use crate::oracle::vortex_engine::key_layout::StrKeySchema;

    async fn build_multi_part_string_fixture(
        parts: &[Vec<&str>],
    ) -> (
        Arc<dyn ObjectStore>,
        FileScanConfig,
        VortexSource,
        vortex::session::VortexSession,
    ) {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let schema = Arc::new(Schema::new(vec![Field::new("key", DataType::Utf8, false)]));
        for (idx, keys) in parts.iter().enumerate() {
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(StringArray::from(keys.clone()))],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from(format!("ulim/part-{idx}.vortex"));
            let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
                .await
                .expect("open writer");
            session
                .write_options()
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown");
        }

        let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://ulim/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            runtime,
        );
        let format = Arc::new(VortexFormat::new(session.clone()));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url = ListingTableUrl::parse("memory://ulim/ulim/").expect("url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        ctx.register_table("t", table).expect("register");
        let plan = ctx
            .sql("SELECT key FROM t")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let dse = plan
            .downcast_ref::<DataSourceExec>()
            .expect("DataSourceExec");
        let fsc = dse
            .data_source()
            .downcast_ref::<FileScanConfig>()
            .expect("FileScanConfig")
            .clone();
        let vs = fsc
            .file_source()
            .downcast_ref::<VortexSource>()
            .expect("VortexSource")
            .clone();
        (store, fsc, vs, session)
    }

    /// Required Acceptance 3.6 (unordered grouped LIMIT):
    /// Give each of two pilot groups ("alpha", "beta") one early row in part 0
    /// and two later rows across parts 1 and 2, and run `GROUP BY key LIMIT 1`.
    /// Either group may be locked, and its completed count across replayed
    /// batches + remaining morsels MUST be 3 (a partial first-span count of 1
    /// fails). Also verifies `unordered_limit_locked_groups` metric gating.
    #[tokio::test]
    async fn unordered_limit_pilot_completes_all_contributing_rows_across_spans_and_files() {
        let (object_store, fsc, vs, session) = build_multi_part_string_fixture(&[
            vec!["alpha", "beta"],
            vec!["alpha", "beta", "gamma"],
            vec!["alpha", "beta", "delta"],
        ])
        .await;

        let layout = KeyLayout::GermanStr(StrKeySchema {
            proj_col: 0,
            data_type: DataType::Utf8,
            nullable: false,
        });
        let scheduler = MorselScheduler::new(&fsc, 1);
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
        let shared_eval = SharedDictEvalRegistry::new(&pool);

        let pilot = run_unordered_limit_pilot(PilotContext {
            limit: 1,
            layout: &layout,
            needed_cols: &[0],
            computed_cols: &[],
            scheduler: &scheduler,
            vortex_source: &vs,
            file_scan_config: &fsc,
            object_store: &object_store,
            shared_dicts: &shared_dicts,
            shared_eval: &shared_eval,
            session: &session,
            memory_pool: &pool,
        })
        .await
        .expect("pilot run");

        let locked = pilot.locked.expect("pilot must lock 1 group");
        assert_eq!(locked.len(), 1);
        let LockedKeys::Str(str_tbl) = locked.as_ref() else {
            panic!("expected LockedKeys::Str");
        };

        // Record locked groups metric under work diagnostics and verify value == 1.
        let metrics = ExecutionPlanMetricsSet::new();
        {
            let _diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
            record_unordered_limit_locked_groups(&metrics, 0, locked.len());
        }
        let recorded = metrics
            .clone_inner()
            .iter()
            .find_map(|m| match m.value() {
                MetricValue::Count { name, count }
                    if name.as_ref() == UNORDERED_LIMIT_LOCKED_GROUPS_METRIC =>
                {
                    Some(count.value())
                }
                _ => None,
            })
            .expect("metric recorded when work diagnostics enabled");
        assert_eq!(recorded, 1);

        // Now accumulate ALL contributing rows for the locked group across BOTH
        // `pilot.replayed_batches` AND all remaining morsels in `scheduler`.
        let mut ctx = session.create_execution_ctx();
        let mut dict_cache = DictValuesCache::default();
        let mut local_dicts = shared_dicts.snapshot();
        let mut arena = StrArena::new();
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut str_buf: Vec<(GermanStr, u64)> = Vec::new();
        let mut locked_count: u64 = 0;

        let mut all_batches: Vec<VortexScanBatch> = pilot.replayed_batches;
        drop(pilot.replayed_reservation);
        while let Some(morsel) = scheduler.next_for_worker(0) {
            let mut stream = vs
                .open_scan_batches(
                    Arc::clone(&object_store),
                    &fsc,
                    morsel.group_idx,
                    morsel.file,
                )
                .expect("open")
                .await
                .expect("stream");
            while let Some(item) = stream.next().await {
                all_batches.push(item.expect("batch"));
            }
        }

        for batch in all_batches {
            let segs = peel_scan_batch(batch, &[0], &mut ctx).expect("peel");
            for seg in &segs {
                let mut scratch = WorkerScratch {
                    dict_cache: &mut dict_cache,
                    shared_dicts: &shared_dicts,
                    shared_eval: Some(&shared_eval),
                    local_dicts: &mut local_dicts,
                    arena: &mut arena,
                    hasher: &hasher,
                    ctx: &mut ctx,
                };
                resolve_str_segment(&seg.columns[0], seg.len, &mut scratch, &mut str_buf)
                    .expect("resolve");
                let wstore = StrStore::single(&local_dicts, arena.as_slice());
                for &(gs, h) in &str_buf {
                    if str_tbl.lookup(h, gs, &wstore).is_some() {
                        locked_count += 1;
                    }
                }
            }
        }

        let locked_store = StrStore::single(&[], &str_tbl.arena);
        let locked_name = locked_store.with_bytes(str_tbl.keys[0], |b| {
            std::str::from_utf8(b.expect("non-null key"))
                .expect("utf8")
                .to_owned()
        });
        assert!(
            locked_name == "alpha" || locked_name == "beta",
            "locked pilot key must be one of the two early pilot groups, got {locked_name}"
        );
        assert_eq!(
            locked_count, 3,
            "locked group '{locked_name}' must complete all 3 contributing rows across spans/files (never partial count 1)"
        );
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies `LIMIT 0` short-circuits without opening any morsels.
    #[tokio::test]
    async fn unordered_limit_zero_short_circuits_without_scanning() {
        let (object_store, fsc, vs, session) =
            build_multi_part_string_fixture(&[vec!["alpha", "beta"]]).await;
        let layout = KeyLayout::GermanStr(StrKeySchema {
            proj_col: 0,
            data_type: DataType::Utf8,
            nullable: false,
        });
        let scheduler = MorselScheduler::new(&fsc, 1);
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
        let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
        let shared_eval = SharedDictEvalRegistry::new(&pool);

        let pilot = run_unordered_limit_pilot(PilotContext {
            limit: 0,
            layout: &layout,
            needed_cols: &[0],
            computed_cols: &[],
            scheduler: &scheduler,
            vortex_source: &vs,
            file_scan_config: &fsc,
            object_store: &object_store,
            shared_dicts: &shared_dicts,
            shared_eval: &shared_eval,
            session: &session,
            memory_pool: &pool,
        })
        .await
        .expect("limit 0");
        assert!(matches!(pilot.locked.as_deref(), Some(LockedKeys::Empty)));
        assert!(pilot.replayed_batches.is_empty());
        drop(pilot);
        assert_eq!(pool.reserved(), 0);
    }
}
