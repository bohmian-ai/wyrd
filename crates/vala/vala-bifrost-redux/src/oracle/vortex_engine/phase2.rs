//! Phase 2 of the 2-level cache-aware radix aggregation engine.
//!
//! For each radix partition `p ∈ 0..16` (executed in parallel across output partitions):
//! - If partition `p` has `<= 32,768` rows, probes directly into one
//!   L2-resident `FlatTagTable<u32>`.
//! - Otherwise splits into **adaptive `64` (`<= 2` scatter cols) or `32`
//!   (`> 2` scatter cols) L2-resident sub-buckets** while **stream-freeing**
//!   Phase 1 worker chunks to avoid 2× peak RAM, including sub-bucketing any
//!   co-occurring `COUNT(DISTINCT)` pair chunks by `(group_hash >> 4) & sb_mask`.
//! - Uses a zero-allocation fixed-size `[u64; 8]` prefetch ring buffer in
//!   `merge_into_table`, zero-allocation rejected candidates in [`StreamingTopK`],
//!   and accurate [`TrackedReservation`] accounting for Phase 2 tables and
//!   sub-bucket scatter buffers.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use arrow::array::ArrayRef;
use arrow::datatypes::SchemaRef;
use arrow::record_batch::RecordBatch;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
use datafusion::physical_expr_common::binary_view_map::{FlatTagTable, prefetch_slice_element};

use super::agg_state::{AccSlot, AggKind, AggregateOutputMode, ScatterSpec};
use super::count_distinct::{DistinctPartitionChunks, GroupKey};
use super::german_str::{BYTE_HASHER_SEED, GermanStr, StrStore, table_hash};
use super::having::{HavingPredicate, matches_all_having};
use super::key_layout::{FixedPlusStrOutputSlot, KeyLayout};
use super::phase1::{
    FlushedPart, NUM_PARTITIONS, PartitionInput, PartitionScatter, PartitionSlot, Phase1Data,
    Phase1Output, Phase1ReservationPool, TrackedReservation,
};
use super::top_k::{
    BorrowedSortVal, StreamingTopK, TopKSpec, build_output_batches, fixed_key_borrowed_sort_val,
};
use super::unordered_limit::emit_locked_results;

/// Maximum total rows in a Phase 2 partition for direct probing before splitting
/// into adaptive 64/32 L2-resident sub-buckets.
pub(crate) const PHASE2_DIRECT_THRESHOLD: usize = 32_768;

/// Sub-bucket count when `<= 2` scattered input columns (L2-resident ~1 MiB).
pub(crate) const PHASE2_SUB_BUCKETS_NARROW: usize = 64;

/// Sub-bucket count when `> 2` scattered input columns (bounded TLB footprint).
pub(crate) const PHASE2_SUB_BUCKETS_WIDE: usize = 32;

/// Software prefetch lookahead distance for Phase 2 hash probes.
const PREFETCH_DIST: usize = 8;

/// Shared immutable parameters for Phase 2 partition execution.
pub(crate) struct Phase2Context<'a> {
    /// Aggregate specifications.
    pub(crate) aggs: &'a [AggKind],
    /// Deduplicated SoA scatter specification.
    pub(crate) scatter_spec: &'a ScatterSpec,
    /// `Final` or `Partial` output schema mode.
    pub(crate) mode: AggregateOutputMode,
    /// Pushed-down `HAVING` predicates evaluated before Top-K and key decoding.
    pub(crate) having: &'a [HavingPredicate],
    /// Optional local Top-K specification.
    pub(crate) top_k: Option<&'a TopKSpec>,
    /// Number of GROUP BY output key columns.
    pub(crate) num_key_cols: usize,
    /// Read-only string store over frozen dicts and worker arenas.
    pub(crate) store: &'a StrStore<'a>,
    /// Fixed-seed byte hasher.
    pub(crate) hasher: &'a LocalByteHasher,
    /// Output `RecordBatch` schema.
    pub(crate) output_schema: &'a SchemaRef,
    /// Task memory pool for child reservations (e.g. `COUNT(DISTINCT)` dedup).
    pub(crate) memory_pool: &'a Arc<dyn MemoryPool>,
    /// Phase 1 reservation pool shrunk as Phase 2 drains worker chunks.
    pub(crate) phase1_res: &'a Phase1ReservationPool,
}

/// Request parameters for executing one output partition's Phase 2 radix merge.
pub(crate) struct Phase2RunRequest<'a> {
    /// Output partition index (`0..num_out_parts`).
    pub(crate) out_part: usize,
    /// Total number of output partitions.
    pub(crate) num_out_parts: usize,
    /// Completed Phase 1 data shared across all output partitions.
    pub(crate) phase1: &'a Phase1Output,
    /// Key layout.
    pub(crate) layout: &'a KeyLayout,
    /// Aggregate specifications.
    pub(crate) aggs: &'a [AggKind],
    /// Deduplicated SoA scatter specification.
    pub(crate) scatter_spec: &'a ScatterSpec,
    /// `Final` or `Partial` output schema mode.
    pub(crate) mode: AggregateOutputMode,
    /// Pushed-down `HAVING` predicates evaluated before Top-K and key decoding.
    pub(crate) having: &'a [HavingPredicate],
    /// Optional local Top-K specification.
    pub(crate) top_k: Option<&'a TopKSpec>,
    /// Output `RecordBatch` schema.
    pub(crate) output_schema: &'a SchemaRef,
    /// DataFusion task memory pool.
    pub(crate) memory_pool: &'a Arc<dyn MemoryPool>,
}

/// Reusable Phase 2 hash table + key/accumulator storage.
struct Phase2Table<K: GroupKey> {
    /// Open-addressed 1-hop tag table mapping key hashes to dense group indices.
    table: FlatTagTable<u32>,
    /// Dense group keys indexed by group slot.
    keys: Vec<K>,
    /// Cached 64-bit hashes indexed by group slot.
    hashes: Vec<u64>,
    /// Flat row-major accumulator slots (`keys.len() * aggs.len()`).
    accs: Vec<AccSlot>,
}

impl<K: GroupKey> Phase2Table<K> {
    /// Creates an empty reusable [`Phase2Table`].
    fn new() -> Self {
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            hashes: Vec::new(),
            accs: Vec::new(),
        }
    }

    /// Creates a [`Phase2Table`] pre-allocated for `cap` groups and `num_aggs` accumulators.
    fn with_capacity(cap: usize, num_aggs: usize) -> Self {
        Self {
            table: FlatTagTable::with_capacity(cap),
            keys: Vec::with_capacity(cap),
            hashes: if K::STORES_HASH {
                Vec::with_capacity(cap)
            } else {
                Vec::new()
            },
            accs: Vec::with_capacity(cap * num_aggs),
        }
    }

    /// Clears all entries while retaining heap allocations for reuse across sub-buckets.
    fn clear(&mut self) {
        self.table.clear();
        self.keys.clear();
        self.hashes.clear();
        self.accs.clear();
    }

    /// Estimates heap bytes retained by this table and its key/hash/accumulator vectors.
    fn allocated_bytes(&self) -> usize {
        self.table.allocation_size()
            + self.keys.capacity() * size_of::<K>()
            + self.hashes.capacity() * size_of::<u64>()
            + self.accs.capacity() * size_of::<AccSlot>()
    }

    /// Probes or inserts `(key, hash)`, returning `(slot_index, inserted)`.
    #[inline]
    fn probe_or_insert(
        &mut self,
        key: K,
        hash: u64,
        aggs: &[AggKind],
        store: &StrStore<'_>,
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
                    hashes_ref[s] == hash && keys_ref[s].eq_key(key, store)
                },
                |&slot| table_hash(hashes_ref[slot as usize]),
                || next_idx,
            )
        } else {
            self.table.get_or_insert_with(
                th,
                |&slot| keys_ref[slot as usize].eq_key(key, store),
                |&slot| table_hash(keys_ref[slot as usize].hash_key(store, hasher)),
                || next_idx,
            )
        };
        if inserted {
            self.keys.push(key);
            if K::STORES_HASH {
                self.hashes.push(hash);
            }
            for kind in aggs {
                self.accs.push(AccSlot::init(kind));
            }
        }
        (idx as usize, inserted)
    }
}

/// Executes Phase 2 for one output partition `req.out_part` over its assigned
/// radix partitions (strided `p % num_out_parts == out_part`).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if decoding, memory reservation, or batch creation fails.
pub(crate) fn run_phase2_for_output_partition(
    req: Phase2RunRequest<'_>,
) -> DataFusionResult<Vec<RecordBatch>> {
    let Phase2RunRequest {
        out_part,
        num_out_parts,
        phase1,
        layout,
        aggs,
        scatter_spec,
        mode,
        having,
        top_k,
        output_schema,
        memory_pool,
    } = req;
    let store = StrStore::new(phase1.borrowed_dicts.as_slice(), &phase1.worker_arenas);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut tracked = TrackedReservation::new(
        format!("VortexAggregateExec::phase2[{out_part}]"),
        memory_pool,
    );
    let p2 = Phase2Context {
        aggs,
        scatter_spec,
        mode,
        having,
        top_k,
        num_key_cols: layout.num_key_cols(),
        store: &store,
        hasher: &hasher,
        output_schema,
        memory_pool,
        phase1_res: &phase1.phase1_reservations,
    };

    let part_indices: Vec<usize> = (0..NUM_PARTITIONS)
        .filter(|p| p % num_out_parts == out_part)
        .collect();

    match &phase1.data {
        Phase1Data::Empty {
            accs,
            distinct_parts,
        } => {
            if out_part != 0 {
                return Ok(Vec::new());
            }
            if phase1.total_rows == 0 && mode == AggregateOutputMode::Partial {
                return Ok(Vec::new());
            }
            let mut final_accs = accs.clone();
            let mut work_items: Vec<(usize, DistinctPartitionChunks<()>)> = Vec::new();
            for slot in distinct_parts {
                if let Some(agg_chunks) = take_slot(slot)? {
                    work_items.extend(agg_chunks);
                }
            }
            if work_items.len() <= 1 {
                for (agg_idx, chunks) in work_items {
                    let mut uniq = 0u64;
                    chunks.dedup(
                        &store,
                        &hasher,
                        memory_pool,
                        Some(&phase1.phase1_reservations),
                        |(), delta| {
                            uniq += delta;
                            Ok(())
                        },
                    )?;
                    final_accs[agg_idx].add_count(uniq);
                }
            } else {
                type GlobalDistinctWorkItem = (usize, DistinctPartitionChunks<()>);
                let avail =
                    std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
                let num_threads = work_items.len().min(avail).clamp(1, NUM_PARTITIONS);
                let slots: Vec<Mutex<Option<GlobalDistinctWorkItem>>> = work_items
                    .into_iter()
                    .map(|item| Mutex::new(Some(item)))
                    .collect();
                let next_idx = AtomicUsize::new(0);
                let store_ref = &store;
                let hasher_ref = &hasher;
                let p1_res_ref = &phase1.phase1_reservations;
                let thread_results: Vec<DataFusionResult<Vec<(usize, u64)>>> =
                    std::thread::scope(|s| {
                        let handles: Vec<_> = (0..num_threads)
                            .map(|_| {
                                let slots = &slots;
                                let next_idx = &next_idx;
                                s.spawn(move || -> DataFusionResult<Vec<(usize, u64)>> {
                                    let mut local = Vec::new();
                                    loop {
                                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                                        if idx >= slots.len() {
                                            break;
                                        }
                                        let taken = {
                                            let mut guard = slots[idx].lock().map_err(|_| {
                                                DataFusionError::Execution(
                                                    "global distinct slot lock poisoned".to_owned(),
                                                )
                                            })?;
                                            guard.take()
                                        };
                                        if let Some((agg_idx, chunks)) = taken {
                                            let mut uniq = 0u64;
                                            chunks.dedup(
                                                store_ref,
                                                hasher_ref,
                                                memory_pool,
                                                Some(p1_res_ref),
                                                |(), delta| {
                                                    uniq += delta;
                                                    Ok(())
                                                },
                                            )?;
                                            local.push((agg_idx, uniq));
                                        }
                                    }
                                    Ok(local)
                                })
                            })
                            .collect();
                        handles
                            .into_iter()
                            .map(|h| {
                                h.join().map_err(|_| {
                                    DataFusionError::Execution(
                                        "global distinct thread panicked".to_owned(),
                                    )
                                })?
                            })
                            .collect()
                    });
                for res in thread_results {
                    for (agg_idx, uniq) in res? {
                        final_accs[agg_idx].add_count(uniq);
                    }
                }
            }
            if !matches_all_having(having, &final_accs, aggs) {
                return Ok(Vec::new());
            }
            build_output_batches(
                output_schema,
                Vec::new(),
                aggs,
                mode,
                &final_accs,
                1,
                &store,
            )
        }
        Phase1Data::Locked { locked, accs, seen } => {
            if out_part != 0 {
                return Ok(Vec::new());
            }
            emit_locked_results(locked, accs, seen, layout, &p2)
        }
        Phase1Data::FixedU32(parts) => {
            let KeyLayout::FixedU32(schema) = layout else {
                unreachable!()
            };
            run_phase2_parts(
                parts,
                &part_indices,
                &p2,
                &mut tracked,
                |k_opt, ci| match k_opt {
                    Some(k) => fixed_key_borrowed_sort_val(layout, u128::from(k), ci),
                    None => null_fixed_borrowed_sort_val(&schema.cols[ci].data_type),
                },
                |ks| Ok(schema.decode_u32_keys_opt(ks)),
            )
        }
        Phase1Data::FixedU64(parts) => {
            let KeyLayout::FixedU64(schema) = layout else {
                unreachable!()
            };
            run_phase2_parts(
                parts,
                &part_indices,
                &p2,
                &mut tracked,
                |k_opt, ci| match k_opt {
                    Some(k) => fixed_key_borrowed_sort_val(layout, u128::from(k), ci),
                    None => null_fixed_borrowed_sort_val(&schema.cols[ci].data_type),
                },
                |ks| Ok(schema.decode_u64_keys_opt(ks)),
            )
        }
        Phase1Data::FixedU128(parts) => {
            let KeyLayout::FixedU128(schema) = layout else {
                unreachable!()
            };
            run_phase2_parts(
                parts,
                &part_indices,
                &p2,
                &mut tracked,
                |k_opt, ci| match k_opt {
                    Some(k) => fixed_key_borrowed_sort_val(layout, k, ci),
                    None => null_fixed_borrowed_sort_val(&schema.cols[ci].data_type),
                },
                |ks| Ok(schema.decode_u128_keys_opt(ks)),
            )
        }
        Phase1Data::GermanStr(parts) => match layout {
            KeyLayout::GermanStr(schema) => run_phase2_parts(
                parts,
                &part_indices,
                &p2,
                &mut tracked,
                |k_opt, _| BorrowedSortVal::German(k_opt.map_or(GermanStr::NULL, |k| k.str)),
                |ks| {
                    let raw: Vec<GermanStr> = ks
                        .iter()
                        .map(|h| h.map_or(GermanStr::NULL, |v| v.str))
                        .collect();
                    Ok(vec![schema.decode_keys(&raw, &store)?])
                },
            ),
            KeyLayout::RowBytes(schema) => run_phase2_parts(
                parts,
                &part_indices,
                &p2,
                &mut tracked,
                |k_opt, _| BorrowedSortVal::German(k_opt.map_or(GermanStr::NULL, |k| k.str)),
                |ks| {
                    let raw: Vec<GermanStr> = ks
                        .iter()
                        .map(|h| h.map_or(GermanStr::NULL, |v| v.str))
                        .collect();
                    schema.decode_keys(&raw, &store)
                },
            ),
            _ => unreachable!(),
        },
        Phase1Data::FixedPlusStr { main, empty_str } => {
            let KeyLayout::FixedPlusStr(schema) = layout else {
                unreachable!()
            };
            let fixed_layout_proxy = KeyLayout::FixedU128(schema.fixed_schema.clone());
            let mut all_batches = run_phase2_parts(
                main,
                &part_indices,
                &p2,
                &mut tracked,
                |k_opt, ci| {
                    let (fixed, hgs) = k_opt.expect("FixedPlusStr main never uses null side");
                    match schema.output_order[ci] {
                        FixedPlusStrOutputSlot::Fixed(fi) => {
                            fixed_key_borrowed_sort_val(&fixed_layout_proxy, fixed, fi)
                        }
                        FixedPlusStrOutputSlot::Str => BorrowedSortVal::German(hgs.str),
                    }
                },
                |ks| {
                    let fk: Vec<u128> = ks.iter().map(|k| k.expect("non-null").0).collect();
                    let sk: Vec<GermanStr> =
                        ks.iter().map(|k| k.expect("non-null").1.str).collect();
                    schema.decode_keys(&fk, &sk, &store)
                },
            )?;
            let mut empty_batches = run_phase2_parts(
                empty_str,
                &part_indices,
                &p2,
                &mut tracked,
                |k_opt, ci| {
                    let fixed = k_opt.expect("FixedPlusStr empty_str never uses null side");
                    match schema.output_order[ci] {
                        FixedPlusStrOutputSlot::Fixed(fi) => {
                            fixed_key_borrowed_sort_val(&fixed_layout_proxy, fixed, fi)
                        }
                        FixedPlusStrOutputSlot::Str => BorrowedSortVal::Slice(Some(b"")),
                    }
                },
                |ks| {
                    let fk: Vec<u128> = ks.iter().map(|k| k.expect("non-null")).collect();
                    let sk = vec![GermanStr::EMPTY; fk.len()];
                    schema.decode_keys(&fk, &sk, &store)
                },
            )?;
            all_batches.append(&mut empty_batches);
            Ok(all_batches)
        }
    }
}

/// Takes ownership of a [`Mutex<Option<T>>`] partition slot.
fn take_slot<T>(slot: &std::sync::Mutex<Option<T>>) -> DataFusionResult<Option<T>> {
    Ok(slot
        .lock()
        .map_err(|_| DataFusionError::Execution("phase2 partition lock poisoned".into()))?
        .take())
}

/// Returns a typed SQL `NULL` [`BorrowedSortVal`] for a fixed-width key column.
#[inline]
fn null_fixed_borrowed_sort_val(dt: &arrow::datatypes::DataType) -> BorrowedSortVal<'static> {
    match dt {
        arrow::datatypes::DataType::UInt64 => BorrowedSortVal::U64(None),
        arrow::datatypes::DataType::Float32 | arrow::datatypes::DataType::Float64 => {
            BorrowedSortVal::F64(None)
        }
        _ => BorrowedSortVal::I64(None),
    }
}

/// Shared Phase 2 partition loop across all concrete key layouts.
fn run_phase2_parts<K: GroupKey>(
    parts: &[PartitionSlot<K>; NUM_PARTITIONS],
    part_indices: &[usize],
    p2: &Phase2Context<'_>,
    tracked: &mut TrackedReservation,
    key_sort_val: impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
    decode_keys: impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
) -> DataFusionResult<Vec<RecordBatch>> {
    let mut all_batches = Vec::new();
    for &p in part_indices {
        if let Some(inp) = take_slot(&parts[p])? {
            let mut b = execute_phase2_partition(inp, p2, tracked, &key_sort_val, &decode_keys)?;
            all_batches.append(&mut b);
        }
    }
    Ok(all_batches)
}

/// Per-sub-bucket pre-deduplicated `COUNT(DISTINCT)` partial counts.
type SbDistinctCounts<K> = Vec<(usize, Vec<(K, u64)>)>;

/// Executes Phase 2 over one partition `p ∈ 0..16` for key type `K`.
fn execute_phase2_partition<K: GroupKey>(
    mut inp: PartitionInput<K>,
    p2: &Phase2Context<'_>,
    tracked: &mut TrackedReservation,
    key_sort_val: &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
    decode_keys: &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
) -> DataFusionResult<Vec<RecordBatch>> {
    let Phase2Context {
        aggs,
        scatter_spec,
        mode,
        having,
        top_k,
        num_key_cols,
        store,
        hasher,
        output_schema,
        memory_pool,
        phase1_res,
    } = *p2;
    let total_rows: usize = inp.flushed.iter().map(|f| f.keys.len()).sum::<usize>()
        + inp.scattered.iter().map(|s| s.keys.len()).sum::<usize>();
    if total_rows == 0 && inp.distinct_counts.is_empty() && inp.null_acc.is_none() {
        return Ok(Vec::new());
    }

    let num_aggs = aggs.len();

    // Finalize optional single-column `NULL` side accumulator (partition 0 only).
    let null_group: Option<Vec<AccSlot>> = if let Some(mut null_accs) = inp.null_acc.take() {
        for (agg_idx, dchunks) in inp.null_distinct.drain(..) {
            let mut uniq = 0u64;
            dchunks.dedup(store, hasher, memory_pool, Some(phase1_res), |(), delta| {
                uniq += delta;
                Ok(())
            })?;
            null_accs[agg_idx].add_count(uniq);
        }
        matches_all_having(having, &null_accs, aggs).then_some(null_accs)
    } else {
        None
    };

    // Direct path for small partitions (<= 32,768 rows): single L2-resident table.
    if total_rows <= PHASE2_DIRECT_THRESHOLD {
        let mut p2_table = Phase2Table::with_capacity(total_rows.min(16_384), num_aggs);
        tracked.sync(p2_table.allocated_bytes())?;
        merge_into_table(
            &mut p2_table,
            inp.flushed,
            inp.scattered,
            p2,
            tracked,
            0,
            true,
        )?;
        apply_distinct_counts_into_table(&mut p2_table, inp.distinct_counts, p2, tracked, 0, true)?;
        let base_bytes = p2_table.allocated_bytes();
        let res = emit_partition_results(
            p2_table.keys,
            p2_table.accs,
            null_group,
            p2,
            tracked,
            base_bytes,
            key_sort_val,
            decode_keys,
        );
        tracked.sync_exact(0)?;
        return res;
    }

    // High-cardinality path: adaptive 64 (<= 2 scatter cols) or 32 (> 2 scatter cols)
    // L2-resident sub-buckets, stream-freeing Phase 1 chunks as we scatter.
    let num_sb = if scatter_spec.num_cols() <= 2 {
        PHASE2_SUB_BUCKETS_NARROW
    } else {
        PHASE2_SUB_BUCKETS_WIDE
    };
    let sb_mask = (num_sb - 1) as u64;

    let total_flushed: usize = inp.flushed.iter().map(|f| f.keys.len()).sum();
    let total_scattered: usize = inp.scattered.iter().map(|s| s.keys.len()).sum();
    // Add ~6% headroom (+32/+64 slack) over the uniform mean so sub-buckets
    // slightly above average do not trigger 2x realloc + memcpy at 99% full.
    let flushed_cap = if total_flushed > 0 {
        let base = total_flushed.div_ceil(num_sb);
        base + base / 16 + 32
    } else {
        0
    };
    let scattered_cap = if total_scattered > 0 {
        let base = total_scattered.div_ceil(num_sb);
        base + base / 16 + 64
    } else {
        0
    };
    let scattered_has_rle = inp.scattered.iter().any(|s| !s.run_lens.is_empty());

    let mut sb_flushed: Vec<FlushedPart<K>> = (0..num_sb)
        .map(|_| FlushedPart {
            keys: Vec::with_capacity(flushed_cap),
            accs: Vec::with_capacity(flushed_cap * num_aggs),
        })
        .collect();
    let mut sb_scattered: Vec<PartitionScatter<K>> = (0..num_sb)
        .map(|_| {
            let mut sp = PartitionScatter::new(scatter_spec);
            sp.keys.reserve(scattered_cap);
            if scattered_has_rle {
                sp.run_lens.reserve(scattered_cap);
            }
            for col in &mut sp.cols {
                col.reserve(scattered_cap);
            }
            sp
        })
        .collect();

    // Charge pre-reserved sub-bucket buffers up front.
    let mut sb_bytes = estimate_sb_bytes(&sb_flushed, &sb_scattered);
    tracked.sync(sb_bytes)?;
    for chunk in inp.flushed.drain(..) {
        let freed = chunk.allocated_bytes();
        for (i, &k) in chunk.keys.iter().enumerate() {
            let h = k.hash_key(store, hasher);
            let sb = usize::try_from((h >> 4) & sb_mask).expect("sub-bucket index fits in usize");
            sb_flushed[sb].keys.push(k);
            if num_aggs > 0 {
                let base = i * num_aggs;
                sb_flushed[sb]
                    .accs
                    .extend_from_slice(&chunk.accs[base..base + num_aggs]);
            }
        }
        drop(chunk);
        phase1_res.release(freed);
        sb_bytes = estimate_sb_bytes(&sb_flushed, &sb_scattered);
        tracked.sync(sb_bytes)?;
    }

    // Scatter raw chunks, stream-freeing each Phase 1 worker chunk immediately,
    // using a single hoisted variant + nullability loop per scatter column.
    let mut sb_indices: Vec<u8> = Vec::new();
    for sp in inp.scattered.drain(..) {
        let freed = sp.allocated_bytes();
        let has_rle = !sp.run_lens.is_empty();
        if has_rle {
            for (i, &k) in sp.keys.iter().enumerate() {
                let h = k.hash_key(store, hasher);
                let sb =
                    usize::try_from((h >> 4) & sb_mask).expect("sub-bucket index fits in usize");
                let dst = &mut sb_scattered[sb];
                dst.keys.push(k);
                dst.run_lens.push(sp.run_lens[i]);
            }
        } else {
            sb_indices.clear();
            sb_indices.reserve(sp.keys.len());
            for &k in &sp.keys {
                let h = k.hash_key(store, hasher);
                let sb = u8::try_from((h >> 4) & sb_mask).expect("sub-bucket index fits in u8");
                sb_indices.push(sb);
                sb_scattered[usize::from(sb)].keys.push(k);
            }
            for (ci, col) in sp.cols.iter().enumerate() {
                col.scatter_by_indices(&sb_indices, &mut sb_scattered, ci);
            }
        }
        drop(sp);
        phase1_res.release(freed);
        sb_bytes = estimate_sb_bytes(&sb_flushed, &sb_scattered);
        tracked.sync(sb_bytes.saturating_add(sb_indices.capacity()))?;
    }
    drop(sb_indices);
    tracked.sync(sb_bytes)?;

    // Scatter pre-deduplicated COUNT(DISTINCT) partial counts by group_hash sub-bucket.
    let mut sb_distinct: Vec<SbDistinctCounts<K>> = (0..num_sb).map(|_| Vec::new()).collect();
    for (agg_idx, counts) in inp.distinct_counts.drain(..) {
        let freed = counts.capacity() * size_of::<(K, u64)>();
        let mut per_sb: Vec<Vec<(K, u64)>> = (0..num_sb).map(|_| Vec::new()).collect();
        for (k, delta) in counts {
            let h = k.hash_key(store, hasher);
            let sb = usize::try_from((h >> 4) & sb_mask).expect("sub-bucket index fits in usize");
            per_sb[sb].push((k, delta));
        }
        phase1_res.release(freed);
        for (sb, vec) in per_sb.into_iter().enumerate() {
            if !vec.is_empty() {
                sb_bytes = sb_bytes.saturating_add(vec.capacity() * size_of::<(K, u64)>());
                sb_distinct[sb].push((agg_idx, vec));
            }
        }
        tracked.sync(sb_bytes)?;
    }

    // Reuse a single L2-resident Phase2Table across all 64/32 sub-buckets.
    let mut p2_table = Phase2Table::new();
    let mut topk_heap = top_k.map(|spec| StreamingTopK::<Option<K>>::new(spec, num_key_cols, aggs));
    let mut out_batches = Vec::new();

    if let Some(null_accs) = null_group {
        if let Some(heap) = topk_heap.as_mut() {
            heap.push_candidate(
                None,
                &null_accs,
                num_key_cols,
                aggs,
                |ci| key_sort_val(None, ci),
                store,
                tracked,
                sb_bytes,
            )?;
        } else {
            let key_arrays = decode_keys(&[None])?;
            let mut batches =
                build_output_batches(output_schema, key_arrays, aggs, mode, &null_accs, 1, store)?;
            out_batches.append(&mut batches);
        }
    }

    for ((fl, sc), dist_list) in sb_flushed.into_iter().zip(sb_scattered).zip(sb_distinct) {
        let dist_chunk_bytes: usize = dist_list
            .iter()
            .map(|(_, v)| v.capacity() * size_of::<(K, u64)>())
            .sum();
        let sb_chunk_bytes = fl
            .allocated_bytes()
            .saturating_add(sc.allocated_bytes())
            .saturating_add(dist_chunk_bytes);
        if fl.keys.is_empty() && sc.keys.is_empty() && dist_list.is_empty() {
            sb_bytes = sb_bytes.saturating_sub(sb_chunk_bytes);
            continue;
        }
        p2_table.clear();
        let flushed_vec = if fl.keys.is_empty() {
            Vec::new()
        } else {
            vec![fl]
        };
        let scattered_vec = if sc.keys.is_empty() {
            Vec::new()
        } else {
            vec![sc]
        };
        let topk_bytes = topk_heap.as_ref().map_or(0, StreamingTopK::allocated_bytes);
        let merge_base = sb_bytes.saturating_add(topk_bytes);
        merge_into_table(
            &mut p2_table,
            flushed_vec,
            scattered_vec,
            p2,
            tracked,
            merge_base,
            false,
        )?;
        if !dist_list.is_empty() {
            apply_distinct_counts_into_table(
                &mut p2_table,
                dist_list,
                p2,
                tracked,
                merge_base,
                false,
            )?;
        }
        sb_bytes = sb_bytes.saturating_sub(sb_chunk_bytes);
        let p2_base = sb_bytes.saturating_add(p2_table.allocated_bytes());
        tracked.sync(p2_base.saturating_add(topk_bytes))?;

        if let Some(heap) = topk_heap.as_mut() {
            for (gi, &k) in p2_table.keys.iter().enumerate() {
                let base = gi * num_aggs;
                let row_slots = &p2_table.accs[base..base + num_aggs];
                if !having.is_empty() && !matches_all_having(having, row_slots, aggs) {
                    continue;
                }
                heap.push_candidate(
                    Some(k),
                    row_slots,
                    num_key_cols,
                    aggs,
                    |ci| key_sort_val(Some(k), ci),
                    store,
                    tracked,
                    p2_base,
                )?;
            }
        } else if having.is_empty() {
            let opt_keys: Vec<Option<K>> = p2_table.keys.iter().copied().map(Some).collect();
            let num_groups = opt_keys.len();
            let key_arrays = decode_keys(&opt_keys)?;
            let mut batches = build_output_batches(
                output_schema,
                key_arrays,
                aggs,
                mode,
                &p2_table.accs,
                num_groups,
                store,
            )?;
            out_batches.append(&mut batches);
        } else {
            let mut kept_keys: Vec<Option<K>> = Vec::new();
            let mut kept_accs: Vec<AccSlot> = Vec::new();
            for (gi, &k) in p2_table.keys.iter().enumerate() {
                let base = gi * num_aggs;
                let row_slots = &p2_table.accs[base..base + num_aggs];
                if matches_all_having(having, row_slots, aggs) {
                    kept_keys.push(Some(k));
                    kept_accs.extend_from_slice(row_slots);
                }
            }
            let kept_bytes = kept_keys.capacity() * size_of::<Option<K>>()
                + kept_accs.capacity() * size_of::<AccSlot>();
            tracked.sync(p2_base.saturating_add(kept_bytes))?;
            if !kept_keys.is_empty() {
                let num_groups = kept_keys.len();
                let key_arrays = decode_keys(&kept_keys)?;
                let mut batches = build_output_batches(
                    output_schema,
                    key_arrays,
                    aggs,
                    mode,
                    &kept_accs,
                    num_groups,
                    store,
                )?;
                out_batches.append(&mut batches);
            }
            drop(kept_keys);
            drop(kept_accs);
            tracked.sync(p2_base)?;
        }
    }

    let _ = memory_pool;

    if let Some(heap) = topk_heap {
        // Keep retained Top-K heap memory accounted until `heap.finish` and output
        // materialization complete, then drop `tracked` automatically on return.
        tracked.sync_exact(heap.allocated_bytes())?;
        let (top_keys, top_accs) = heap.finish(num_aggs);
        let num_groups = top_keys.len();
        let key_arrays = decode_keys(&top_keys)?;
        let batches = build_output_batches(
            output_schema,
            key_arrays,
            aggs,
            mode,
            &top_accs,
            num_groups,
            store,
        )?;
        tracked.sync_exact(0)?;
        return Ok(batches);
    }
    tracked.sync_exact(0)?;
    Ok(out_batches)
}

/// Estimates total heap bytes held across sub-bucket scatter buffers.
fn estimate_sb_bytes<K: GroupKey>(
    sb_flushed: &[FlushedPart<K>],
    sb_scattered: &[PartitionScatter<K>],
) -> usize {
    let fl: usize = sb_flushed.iter().map(FlushedPart::allocated_bytes).sum();
    let sc: usize = sb_scattered
        .iter()
        .map(PartitionScatter::allocated_bytes)
        .sum();
    fl.saturating_add(sc)
}

/// Applies pre-deduplicated `COUNT(DISTINCT)` partial `(key, delta)` counts into
/// `p2_table`, incrementally charging `p2_table` growth against `tracked` and
/// releasing drained count vectors from `phase1_res` when `release_phase1` is `true`.
///
/// # Errors
///
/// Returns a [`datafusion::common::DataFusionError`] if memory reservation hits
/// the pool limit.
fn apply_distinct_counts_into_table<K: GroupKey>(
    p2_table: &mut Phase2Table<K>,
    distinct_counts: Vec<(usize, Vec<(K, u64)>)>,
    p2: &Phase2Context<'_>,
    tracked: &mut TrackedReservation,
    base_bytes: usize,
    release_phase1: bool,
) -> DataFusionResult<()> {
    let num_aggs = p2.aggs.len();
    for (agg_idx, counts) in distinct_counts {
        let freed = counts.capacity() * size_of::<(K, u64)>();
        let mut prev_alloc = p2_table.allocated_bytes();
        for (k, delta) in counts {
            let h = k.hash_key(p2.store, p2.hasher);
            let (slot, inserted) = p2_table.probe_or_insert(k, h, p2.aggs, p2.store, p2.hasher);
            p2_table.accs[slot * num_aggs + agg_idx].add_count(delta);
            if inserted {
                let cur_alloc = p2_table.allocated_bytes();
                if cur_alloc > prev_alloc {
                    prev_alloc = cur_alloc;
                    tracked.sync(base_bytes.saturating_add(cur_alloc))?;
                }
            }
        }
        if release_phase1 {
            p2.phase1_res.release(freed);
        }
    }
    Ok(())
}

/// Merges flushed and raw scattered chunks into `p2_table` using a zero-allocation
/// `[u64; PREFETCH_DIST]` hash ring buffer for software prefetching.
///
/// Charges `p2_table` growth incrementally on group insertion and releases Phase 1
/// chunk reservations as drained chunks drop when `release_phase1` is `true`.
///
/// # Errors
///
/// Returns a [`datafusion::common::DataFusionError`] if incremental memory
/// reservation hits the task memory pool limit.
fn merge_into_table<K: GroupKey>(
    p2_table: &mut Phase2Table<K>,
    mut flushed: Vec<FlushedPart<K>>,
    mut scattered: Vec<PartitionScatter<K>>,
    p2: &Phase2Context<'_>,
    tracked: &mut TrackedReservation,
    base_bytes: usize,
    release_phase1: bool,
) -> DataFusionResult<()> {
    let Phase2Context {
        aggs,
        scatter_spec,
        store,
        hasher,
        phase1_res,
        ..
    } = *p2;
    let num_aggs = aggs.len();
    let mut ring = [0u64; PREFETCH_DIST];
    let mut prev_alloc = p2_table.allocated_bytes();

    // 1. Merge pre-aggregated flushed chunks.
    for chunk in flushed.drain(..) {
        let freed = chunk.allocated_bytes();
        let len = chunk.keys.len();
        let prime = len.min(PREFETCH_DIST);
        for (slot_i, &k) in chunk.keys[..prime].iter().enumerate() {
            let h = k.hash_key(store, hasher);
            ring[slot_i] = h;
            p2_table.table.prefetch(table_hash(h));
        }
        for i in 0..len {
            let h = ring[i % PREFETCH_DIST];
            let ahead = i + PREFETCH_DIST;
            if ahead < len {
                let ah = chunk.keys[ahead].hash_key(store, hasher);
                ring[ahead % PREFETCH_DIST] = ah;
                p2_table.table.prefetch(table_hash(ah));
                prefetch_slice_element(&chunk.keys, ahead);
            }
            let k = chunk.keys[i];
            let (slot, inserted) = p2_table.probe_or_insert(k, h, aggs, store, hasher);
            if inserted {
                let cur_alloc = p2_table.allocated_bytes();
                if cur_alloc > prev_alloc {
                    prev_alloc = cur_alloc;
                    tracked.sync(base_bytes.saturating_add(cur_alloc))?;
                }
            }
            if num_aggs > 0 {
                let dst_base = slot * num_aggs;
                let src_base = i * num_aggs;
                for (ai, kind) in aggs.iter().enumerate() {
                    p2_table.accs[dst_base + ai].merge(kind, chunk.accs[src_base + ai], store);
                }
            }
        }
        drop(chunk);
        if release_phase1 {
            phase1_res.release(freed);
        }
    }

    // 2. Merge raw scattered chunks (stream-freed on drop).
    for sp in scattered.drain(..) {
        let freed = sp.allocated_bytes();
        let has_rle = !sp.run_lens.is_empty();
        let len = sp.keys.len();
        let prime = len.min(PREFETCH_DIST);
        for (slot_i, &k) in sp.keys[..prime].iter().enumerate() {
            let h = k.hash_key(store, hasher);
            ring[slot_i] = h;
            p2_table.table.prefetch(table_hash(h));
        }
        for i in 0..len {
            let h = ring[i % PREFETCH_DIST];
            let ahead = i + PREFETCH_DIST;
            if ahead < len {
                let ah = sp.keys[ahead].hash_key(store, hasher);
                ring[ahead % PREFETCH_DIST] = ah;
                p2_table.table.prefetch(table_hash(ah));
                prefetch_slice_element(&sp.keys, ahead);
            }
            let k = sp.keys[i];
            let (slot, inserted) = p2_table.probe_or_insert(k, h, aggs, store, hasher);
            if inserted {
                let cur_alloc = p2_table.allocated_bytes();
                if cur_alloc > prev_alloc {
                    prev_alloc = cur_alloc;
                    tracked.sync(base_bytes.saturating_add(cur_alloc))?;
                }
            }
            if num_aggs > 0 {
                let run_len = if has_rle {
                    u64::from(sp.run_lens[i])
                } else {
                    1
                };
                let dst_base = slot * num_aggs;
                for (ai, kind) in aggs.iter().enumerate() {
                    let col = scatter_spec.agg_to_col[ai].map(|ci| &sp.cols[ci]);
                    p2_table.accs[dst_base + ai].update_from_scatter(kind, col, i, run_len, store);
                }
            }
        }
        drop(sp);
        if release_phase1 {
            phase1_res.release(freed);
        }
    }
    Ok(())
}

/// Emits finalized groups for a direct-path partition (with optional `HAVING`
/// filtering, `NULL` side group, and zero-alloc Top-K).
#[expect(
    clippy::too_many_arguments,
    reason = "internal Phase 2 direct-path emission with optional HAVING and NULL side group"
)]
fn emit_partition_results<K: GroupKey>(
    keys: Vec<K>,
    accs: Vec<AccSlot>,
    null_group: Option<Vec<AccSlot>>,
    p2: &Phase2Context<'_>,
    tracked: &mut TrackedReservation,
    base_bytes: usize,
    key_sort_val: &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
    decode_keys: &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
) -> DataFusionResult<Vec<RecordBatch>> {
    let Phase2Context {
        aggs,
        mode,
        having,
        top_k,
        num_key_cols,
        store,
        output_schema,
        ..
    } = *p2;
    let num_aggs = aggs.len();
    if let Some(spec) = top_k {
        let mut heap: StreamingTopK<Option<K>> = StreamingTopK::new(spec, num_key_cols, aggs);
        if let Some(null_accs) = null_group {
            heap.push_candidate(
                None,
                &null_accs,
                num_key_cols,
                aggs,
                |ci| key_sort_val(None, ci),
                store,
                tracked,
                base_bytes,
            )?;
        }
        for (gi, &k) in keys.iter().enumerate() {
            let base = gi * num_aggs;
            let row_slots = &accs[base..base + num_aggs];
            if !having.is_empty() && !matches_all_having(having, row_slots, aggs) {
                continue;
            }
            heap.push_candidate(
                Some(k),
                row_slots,
                num_key_cols,
                aggs,
                |ci| key_sort_val(Some(k), ci),
                store,
                tracked,
                base_bytes,
            )?;
        }
        let (top_keys, top_accs) = heap.finish(num_aggs);
        if top_keys.is_empty() {
            return Ok(Vec::new());
        }
        let num_groups = top_keys.len();
        let key_arrays = decode_keys(&top_keys)?;
        return build_output_batches(
            output_schema,
            key_arrays,
            aggs,
            mode,
            &top_accs,
            num_groups,
            store,
        );
    }
    let mut out_keys: Vec<Option<K>> =
        Vec::with_capacity(keys.len() + usize::from(null_group.is_some()));
    let mut out_accs: Vec<AccSlot> =
        Vec::with_capacity((keys.len() + usize::from(null_group.is_some())) * num_aggs);
    let out_buf_bytes =
        out_keys.capacity() * size_of::<Option<K>>() + out_accs.capacity() * size_of::<AccSlot>();
    tracked.sync(base_bytes.saturating_add(out_buf_bytes))?;
    if let Some(null_accs) = null_group {
        out_keys.push(None);
        out_accs.extend_from_slice(&null_accs);
    }
    if having.is_empty() {
        out_keys.extend(keys.into_iter().map(Some));
        out_accs.extend_from_slice(&accs);
    } else {
        for (gi, &k) in keys.iter().enumerate() {
            let base = gi * num_aggs;
            let row_slots = &accs[base..base + num_aggs];
            if matches_all_having(having, row_slots, aggs) {
                out_keys.push(Some(k));
                out_accs.extend_from_slice(row_slots);
            }
        }
    }
    if out_keys.is_empty() {
        return Ok(Vec::new());
    }
    let num_groups = out_keys.len();
    let key_arrays = decode_keys(&out_keys)?;
    build_output_batches(
        output_schema,
        key_arrays,
        aggs,
        mode,
        &out_accs,
        num_groups,
        store,
    )
}
