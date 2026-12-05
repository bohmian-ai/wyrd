//! Morsel-0 semi-join pilot for unordered `LIMIT K` queries.
//!
//! When an unordered `GlobalLimitExec(skip = 0, fetch = Some(K))` or
//! `LocalLimitExec(fetch = K)` sits directly above an aggregate (with no
//! `SortExec`, no `FilterExec`/`HAVING`, and a non-`Empty` key layout),
//! [`run_unordered_limit_pilot`] scans the first morsel(s) up to a small row
//! budget until `K` distinct keys are observed:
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

use std::sync::Arc;

use arrow::record_batch::RecordBatch;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::error::Result as DataFusionResult;
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use datafusion::object_store::ObjectStore;
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
use futures_util::StreamExt as _;
use vortex::array::VortexSessionExecute as _;
use vortex_datafusion::{VortexScanBatch, VortexSource};

use super::agg_state::AccSlot;
use super::count_distinct::GroupKey;
use super::dict_eval::{ComputedColSpec, DictEvalCache, materialize_computed_cols};
use super::german_str::{
    BYTE_HASHER_SEED, GermanStr, SharedBorrowedDictRegistry, StrArena, StrStore, mix_u128,
    table_hash,
};
use super::key_layout::KeyLayout;
use super::morsel::MorselScheduler;
use super::phase1::TrackedReservation;
use super::phase2::Phase2Context;
use super::top_k::build_output_batches;
use super::vector::{DictValuesCache, WorkerScratch, peel_scan_batch, resolve_str_segment};

/// Maximum rows scanned by the Morsel-0 pilot before falling back to full aggregation.
const PILOT_MAX_ROWS: usize = 65_536;

/// Generic L1-resident lookup table for fixed-width locked keys (`u32`, `u64`, `u128`).
pub(crate) struct LockedFixedTable<K: GroupKey> {
    /// Probe table mapping key hash -> slot index `0..keys.len()`.
    pub(crate) table: FlatTagTable<u32>,
    /// Locked keys in slot order.
    pub(crate) keys: Vec<K>,
}

impl<K: GroupKey> LockedFixedTable<K> {
    /// Looks up `key`, returning its slot index `0..K` if locked.
    #[inline]
    pub(crate) fn lookup(&self, key: K) -> Option<usize> {
        let empty_store = StrStore::new(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let th = table_hash(key.hash_key(&empty_store, &hasher));
        self.table
            .find(th, |&idx| self.keys[idx as usize].eq_key(key, &empty_store))
            .map(|&idx| idx as usize)
    }

    /// Inserts `key` if not already present, returning `true` when `keys.len() >= limit`.
    #[inline]
    fn insert_up_to(&mut self, key: K, limit: usize) -> bool {
        let empty_store = StrStore::new(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let th = table_hash(key.hash_key(&empty_store, &hasher));
        let next_idx = u32::try_from(self.keys.len()).expect("pilot keys fit in u32");
        let keys_ref = &self.keys;
        let (_, ins) = self.table.get_or_insert_with(
            th,
            |&i| keys_ref[i as usize].eq_key(key, &empty_store),
            |&i| table_hash(keys_ref[i as usize].hash_key(&empty_store, &hasher)),
            || next_idx,
        );
        if ins {
            self.keys.push(key);
            return self.keys.len() >= limit;
        }
        false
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
    Str {
        /// Probe table mapping key hash -> slot index `0..keys.len()`.
        table: FlatTagTable<u32>,
        /// Locked string keys (inline or referencing `arena`).
        keys: Vec<GermanStr>,
        /// Precomputed hashes aligned with `keys`.
        hashes: Vec<u64>,
        /// Owned pilot byte arena for locked strings `> 12 B`.
        arena: Vec<u8>,
    },
    /// Locked `(u128, GermanStr)` keys backed by owned pilot byte arena.
    FixedPlusStr {
        /// Probe table mapping combined hash -> slot index `0..keys.len()`.
        table: FlatTagTable<u32>,
        /// Locked `(fixed, str)` keys.
        keys: Vec<(u128, GermanStr)>,
        /// Precomputed combined hashes aligned with `keys`.
        hashes: Vec<u64>,
        /// Owned pilot byte arena for locked strings `> 12 B`.
        arena: Vec<u8>,
    },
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
            Self::Str { keys, .. } => keys.len(),
            Self::FixedPlusStr { keys, .. } => keys.len(),
        }
    }

    /// Looks up a `u32` key, returning its slot index `0..K` if locked.
    #[inline]
    pub(crate) fn lookup_u32(&self, key: u32) -> Option<usize> {
        let Self::U32(t) = self else { return None };
        t.lookup(key)
    }

    /// Looks up a `u64` key, returning its slot index `0..K` if locked.
    #[inline]
    pub(crate) fn lookup_u64(&self, key: u64) -> Option<usize> {
        let Self::U64(t) = self else { return None };
        t.lookup(key)
    }

    /// Looks up a `u128` key, returning its slot index `0..K` if locked.
    #[inline]
    pub(crate) fn lookup_u128(&self, key: u128) -> Option<usize> {
        let Self::U128(t) = self else { return None };
        t.lookup(key)
    }

    /// Looks up a [`GermanStr`] key with precomputed `hash` against `worker_store`.
    #[inline]
    pub(crate) fn lookup_str(
        &self,
        hash: u64,
        key: GermanStr,
        worker_store: &StrStore<'_>,
    ) -> Option<usize> {
        let Self::Str {
            table,
            keys,
            hashes,
            arena,
        } = self
        else {
            return None;
        };
        let locked_store = StrStore::single(&[], arena);
        let th = table_hash(hash);
        table
            .find(th, |&idx| {
                let i = idx as usize;
                hashes[i] == hash
                    && worker_store
                        .with_bytes(key, |wb| locked_store.with_bytes(keys[i], |lb| wb == lb))
            })
            .map(|&idx| idx as usize)
    }

    /// Looks up a `(u128, GermanStr)` key with precomputed `combined_hash`.
    #[inline]
    pub(crate) fn lookup_fixed_plus_str(
        &self,
        combined_hash: u64,
        fixed: u128,
        s: GermanStr,
        worker_store: &StrStore<'_>,
    ) -> Option<usize> {
        let Self::FixedPlusStr {
            table,
            keys,
            hashes,
            arena,
        } = self
        else {
            return None;
        };
        let locked_store = StrStore::single(&[], arena);
        let th = table_hash(combined_hash);
        table
            .find(th, |&idx| {
                let i = idx as usize;
                hashes[i] == combined_hash
                    && keys[i].0 == fixed
                    && worker_store
                        .with_bytes(s, |wb| locked_store.with_bytes(keys[i].1, |lb| wb == lb))
            })
            .map(|&idx| idx as usize)
    }
}

/// Result of running the Morsel-0 unordered-LIMIT pilot.
pub(crate) struct PilotResult {
    /// Locked `K` keys if the pilot found `>= K` distinct keys (or `LIMIT 0`), else `None`.
    pub(crate) locked: Option<Arc<LockedKeys>>,
    /// All batches read by the pilot (must be processed by workers so no rows are lost).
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
    /// Vortex session.
    pub(crate) session: &'a vortex::session::VortexSession,
    /// Task memory pool for accounting `replayed_batches`.
    pub(crate) memory_pool: &'a Arc<dyn MemoryPool>,
}

/// Runs the Morsel-0 pilot over `scheduler` to discover `limit` distinct keys.
///
/// Always returns every batch read during the pilot in [`PilotResult::replayed_batches`]
/// so workers process them with exact aggregates whether locking succeeds or falls back.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if opening/scanning fails or memory reservation hits the pool limit.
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
        session,
        memory_pool,
    } = pctx;
    let replayed_reservation =
        MemoryConsumer::new("VortexAggregateExec::pilot_replay").register(memory_pool);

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
        TrackedReservation::new("VortexAggregateExec::pilot_scratch", memory_pool);
    let mut local_dicts = shared_dicts.snapshot();
    let mut scratch_arena = StrArena::new();
    let mut locked_arena = StrArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut ctx = session.create_execution_ctx();

    let init_cap = limit.min(1024);
    let mut u32_tbl = LockedFixedTable::<u32> {
        table: FlatTagTable::with_capacity(init_cap),
        keys: Vec::new(),
    };
    let mut u64_tbl = LockedFixedTable::<u64> {
        table: FlatTagTable::with_capacity(init_cap),
        keys: Vec::new(),
    };
    let mut u128_tbl = LockedFixedTable::<u128> {
        table: FlatTagTable::with_capacity(init_cap),
        keys: Vec::new(),
    };
    let mut str_table: FlatTagTable<u32> = FlatTagTable::with_capacity(init_cap);
    let mut str_keys: Vec<GermanStr> = Vec::new();
    let mut fps_keys: Vec<(u128, GermanStr)> = Vec::new();
    let mut str_hashes: Vec<u64> = Vec::new();
    let mut fixed_buf: Vec<u128> = Vec::new();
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
                materialize_computed_cols(seg, computed_cols, &mut eval_cache, session, &mut ctx)?;
                pilot_scratch_res.sync(
                    eval_cache
                        .allocated_bytes()
                        .saturating_add(dict_cache.allocated_bytes())
                        .saturating_add(scratch_arena.allocated_bytes()),
                )?;
                rows_seen += seg.len;
                match layout {
                    KeyLayout::FixedU32(schema) => {
                        schema.pack_segment_u128(seg, &mut dict_cache, &mut ctx, &mut fixed_buf)?;
                        for &w in &fixed_buf {
                            let k = u32::try_from(w).expect("FixedU32 fits in u32");
                            if u32_tbl.insert_up_to(k, limit) {
                                found_k = true;
                                break;
                            }
                        }
                    }
                    KeyLayout::FixedU64(schema) => {
                        schema.pack_segment_u128(seg, &mut dict_cache, &mut ctx, &mut fixed_buf)?;
                        for &w in &fixed_buf {
                            let k = u64::try_from(w).expect("FixedU64 fits in u64");
                            if u64_tbl.insert_up_to(k, limit) {
                                found_k = true;
                                break;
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
        // Drain any remaining batches from this popped morsel so no rows are dropped.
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
            KeyLayout::GermanStr(_) => LockedKeys::Str {
                table: str_table,
                keys: str_keys,
                hashes: str_hashes,
                arena: locked_arena.into_vec(),
            },
            KeyLayout::FixedPlusStr(_) => LockedKeys::FixedPlusStr {
                table: str_table,
                keys: fps_keys,
                hashes: str_hashes,
                arena: locked_arena.into_vec(),
            },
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
/// Returns a [`DataFusionError`] if key decoding or `RecordBatch` creation fails.
pub(crate) fn emit_locked_results(
    locked: &LockedKeys,
    accs: &[AccSlot],
    seen: &[bool],
    layout: &KeyLayout,
    p2: &Phase2Context<'_>,
) -> DataFusionResult<Vec<RecordBatch>> {
    if matches!(locked, LockedKeys::Empty) {
        return Ok(Vec::new());
    }
    let Phase2Context {
        aggs,
        mode,
        output_schema,
        store,
        ..
    } = *p2;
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
            let k: Vec<u32> = active_indices.iter().map(|&i| t.keys[i]).collect();
            s.decode_u32_keys(&k)
        }
        (LockedKeys::U64(t), KeyLayout::FixedU64(s)) => {
            let k: Vec<u64> = active_indices.iter().map(|&i| t.keys[i]).collect();
            s.decode_u64_keys(&k)
        }
        (LockedKeys::U128(t), KeyLayout::FixedU128(s)) => {
            let k: Vec<u128> = active_indices.iter().map(|&i| t.keys[i]).collect();
            s.decode_u128_keys(&k)
        }
        (LockedKeys::Str { keys, arena, .. }, KeyLayout::GermanStr(s)) => {
            let k: Vec<GermanStr> = active_indices.iter().map(|&i| keys[i]).collect();
            let locked_store = StrStore::single(&[], arena);
            vec![s.decode_keys(&k, &locked_store)?]
        }
        (LockedKeys::FixedPlusStr { keys, arena, .. }, KeyLayout::FixedPlusStr(s)) => {
            let fk: Vec<u128> = active_indices.iter().map(|&i| keys[i].0).collect();
            let sk: Vec<GermanStr> = active_indices.iter().map(|&i| keys[i].1).collect();
            let locked_store = StrStore::single(&[], arena);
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
