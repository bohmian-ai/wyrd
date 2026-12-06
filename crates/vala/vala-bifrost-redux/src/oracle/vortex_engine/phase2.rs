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

use super::agg_state::{AccSlot, AccWordLayout, AggKind, AggregateOutputMode, ScatterSpec};
use super::count_distinct::{DISTINCT_PARALLEL_THRESHOLD, DistinctPartitionChunks, GroupKey};
use super::german_str::{BYTE_HASHER_SEED, GermanStr, StrStore, table_hash};
use super::having::{HavingPredicate, matches_all_having};
use super::key_layout::{FixedPlusStrOutputSlot, KeyLayout};
use super::phase1::{
    EmptyStrPhase1Parts, FlushedPart, NUM_PARTITIONS, PartitionInput, PartitionScatter,
    PartitionSlot, Phase1Data, Phase1Output, Phase1ReservationPool, TrackedReservation,
};
use super::top_k::{
    BorrowedSortVal, StreamingTopK, TopKSpec, build_output_batches, fixed_key_borrowed_sort_val,
};
use super::unordered_limit::emit_locked_results;

/// Maximum total rows in a Phase 2 partition for direct probing before splitting
/// into adaptive 64/32 L2-resident sub-buckets.
pub(crate) const PHASE2_DIRECT_THRESHOLD: usize = 32_768;

/// Row threshold above which a Phase 2 partition uses an adaptive 2-pass
/// `16 -> 16` (256-leaf, 16-TLB-entry) radix split instead of 1-pass `64/32`
/// so extreme partitions stay L2-resident while normal high-cardinality
/// partitions (`<= 8M` rows/part, e.g. 100M keys across 32 partitions = 3.1M/part)
/// complete in a single 64-way scatter pass.
pub(crate) const PHASE2_TWO_LEVEL_THRESHOLD: usize = 8_000_000;

/// Sub-bucket count when `<= 2` scattered input columns (64-way split keeps
/// high-cardinality leaf tables like `Q32` at `~1.08 MiB`, L2-resident on Zen 5).
pub(crate) const PHASE2_SUB_BUCKETS_NARROW: usize = 64;

/// Sub-bucket count when `> 2` scattered input columns (bounded TLB footprint).
pub(crate) const PHASE2_SUB_BUCKETS_WIDE: usize = 32;

/// SWWC stack-staging burst width for narrow keys (`size_of::<K>() <= 16 B`:
/// `64 × 8 × 16 B = 8 KiB` on stack, flushing 128 B = 2 cache lines per burst
/// to halve destination DTLB touches).
const SWWC_BURST_NARROW: usize = 8;

/// SWWC stack-staging burst width for wide keys (`size_of::<K>() > 16 B`, e.g.
/// `(u128, HashedGermanStr)`: `64 × 4 × 32 B = 8 KiB` on stack).
const SWWC_BURST_WIDE: usize = 4;

/// Maximum sub-bucket fanout supported by stack-allocated SWWC staging.
const SWWC_MAX_BUCKETS: usize = 64;

/// Reusable scratch vectors owned by one Phase 2 output partition worker and
/// shared across all radix partitions it processes to avoid repeated allocator
/// churn (`mi_page_free_list_extend` and `sb_scattered` alloc/drop).
struct Phase2Scratch<K: GroupKey> {
    /// Sub-bucket index buffer for columnar scatter (`0..num_buckets`).
    sb_indices: Vec<u8>,
    /// Single-row unpacked [`AccSlot`] scratch for `HAVING` / `StreamingTopK`.
    row_scratch: Vec<AccSlot>,
    /// Reusable 1-pass radix sub-bucket flushed buffers (`clear()`ed per partition).
    sb_flushed: Vec<FlushedPart<K>>,
    /// Reusable 1-pass radix sub-bucket scatter buffers (`clear()`ed per partition).
    sb_scattered: Vec<PartitionScatter<K>>,
}

impl<K: GroupKey> Phase2Scratch<K> {
    /// Creates empty reusable Phase 2 scratch buffers.
    fn new(num_aggs: usize) -> Self {
        Self {
            sb_indices: Vec::new(),
            row_scratch: Vec::with_capacity(num_aggs),
            sb_flushed: Vec::new(),
            sb_scattered: Vec::new(),
        }
    }

    /// Clears and sizes `sb_flushed` and `sb_scattered` to `num_buckets` while
    /// preserving all inner vector capacities across partitions.
    fn prepare_sb_buffers(&mut self, num_buckets: usize, scatter_spec: &ScatterSpec) {
        for fl in &mut self.sb_flushed {
            fl.clear();
        }
        for sp in &mut self.sb_scattered {
            sp.clear();
        }
        self.sb_flushed.truncate(num_buckets);
        self.sb_scattered.truncate(num_buckets);
        while self.sb_flushed.len() < num_buckets {
            self.sb_flushed.push(FlushedPart {
                keys: Vec::new(),
                accs: Vec::new(),
            });
        }
        while self.sb_scattered.len() < num_buckets {
            self.sb_scattered.push(PartitionScatter::new(scatter_spec));
        }
    }

    /// Returns heap bytes retained by all reusable scratch vectors (including
    /// retained 1-pass sub-bucket capacities).
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.sb_indices
            .capacity()
            .saturating_add(
                self.row_scratch
                    .capacity()
                    .saturating_mul(size_of::<AccSlot>()),
            )
            .saturating_add(estimate_sb_bytes(&self.sb_flushed, &self.sb_scattered))
    }
}

/// Radix fanout per level in the 2-pass `16 -> 16` L2-resident split.
const PHASE2_TWO_LEVEL_FANOUT: usize = 16;

/// Bit shift past Phase 1's `NUM_PARTITIONS` radix bits (`log2(32) = 5`).
const PHASE2_RADIX_SHIFT: u32 = NUM_PARTITIONS.trailing_zeros();

/// Bit shift for Pass 2 of the 2-pass `16 -> 16` split (`5 + 4 = 9`).
const PHASE2_PASS2_SHIFT: u32 = PHASE2_RADIX_SHIFT + PHASE2_TWO_LEVEL_FANOUT.trailing_zeros();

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

/// Reusable Phase 2 hash table + key and compact word-packed accumulator storage.
struct Phase2Table<K: GroupKey> {
    /// Open-addressed 1-hop tag table mapping key hashes to dense group indices.
    table: FlatTagTable<u32>,
    /// Dense group keys indexed by group slot.
    keys: Vec<K>,
    /// Cached 64-bit hashes indexed by group slot.
    hashes: Vec<u64>,
    /// Compact word-packed accumulators (`keys.len() * word_layout.stride`).
    acc_words: Vec<u64>,
    /// Word layout mapping each aggregate to its 1-word (8 B) or 2-word (16 B) offset.
    word_layout: AccWordLayout,
}

impl<K: GroupKey> Phase2Table<K> {
    /// Creates an empty reusable [`Phase2Table`].
    fn new(aggs: &[AggKind]) -> Self {
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            hashes: Vec::new(),
            acc_words: Vec::new(),
            word_layout: AccWordLayout::new(aggs),
        }
    }

    /// Creates a [`Phase2Table`] pre-allocated for `cap` groups and `aggs`.
    fn with_capacity(cap: usize, aggs: &[AggKind]) -> Self {
        let word_layout = AccWordLayout::new(aggs);
        let stride = word_layout.stride;
        Self {
            table: FlatTagTable::with_capacity(cap),
            keys: Vec::with_capacity(cap),
            hashes: if K::STORES_HASH {
                Vec::with_capacity(cap)
            } else {
                Vec::new()
            },
            acc_words: Vec::with_capacity(cap * stride),
            word_layout,
        }
    }

    /// Clears all entries while retaining heap allocations for reuse across sub-buckets.
    fn clear(&mut self) {
        self.table.clear();
        self.keys.clear();
        self.hashes.clear();
        self.acc_words.clear();
    }

    /// Estimates heap bytes retained by this table and its key/hash/accumulator vectors.
    fn allocated_bytes(&self) -> usize {
        self.table.allocation_size()
            + self.keys.capacity() * size_of::<K>()
            + self.hashes.capacity() * size_of::<u64>()
            + self.acc_words.capacity() * size_of::<u64>()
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
            self.word_layout.init_group(&mut self.acc_words, aggs);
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
                                            // Outer loop already parallelizes across the 16
                                            // `val_hash & 15` partitions; disable inner
                                            // sub-bucket threads so we never oversubscribe.
                                            chunks.dedup_with_threshold(
                                                store_ref,
                                                hasher_ref,
                                                memory_pool,
                                                Some(p1_res_ref),
                                                usize::MAX,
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
            let mut empty_batches = match empty_str {
                EmptyStrPhase1Parts::U64(parts_u64) => run_phase2_parts(
                    parts_u64,
                    &part_indices,
                    &p2,
                    &mut tracked,
                    |k_opt, ci| {
                        let fixed =
                            u128::from(k_opt.expect("FixedPlusStr empty_str never uses null side"));
                        match schema.output_order[ci] {
                            FixedPlusStrOutputSlot::Fixed(fi) => {
                                fixed_key_borrowed_sort_val(&fixed_layout_proxy, fixed, fi)
                            }
                            FixedPlusStrOutputSlot::Str => BorrowedSortVal::Slice(Some(b"")),
                        }
                    },
                    |ks| {
                        let fk: Vec<u128> = ks
                            .iter()
                            .map(|k| u128::from(k.expect("non-null")))
                            .collect();
                        let sk = vec![GermanStr::EMPTY; fk.len()];
                        schema.decode_keys(&fk, &sk, &store)
                    },
                )?,
                EmptyStrPhase1Parts::U128(parts_u128) => run_phase2_parts(
                    parts_u128,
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
                )?,
            };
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
    let mut scratch = Phase2Scratch::<K>::new(p2.aggs.len());
    tracked.sync_exact(scratch.allocated_bytes())?;
    for &p in part_indices {
        if let Some(inp) = take_slot(&parts[p])? {
            let mut b = execute_phase2_partition_inner(
                inp,
                p2,
                tracked,
                &mut scratch,
                PHASE2_DIRECT_THRESHOLD,
                PHASE2_TWO_LEVEL_THRESHOLD,
                &key_sort_val,
                &decode_keys,
            )?;
            all_batches.append(&mut b);
        }
    }
    drop(scratch);
    tracked.sync_exact(0)?;
    Ok(all_batches)
}

/// Per-bucket grouped `COUNT(DISTINCT)` chunk list: `(agg_idx, chunks, total_pairs)`.
type DistinctBucketList<K> = Vec<(usize, DistinctPartitionChunks<K>, usize)>;

/// One radix bucket holding flushed, scattered, and grouped `COUNT(DISTINCT)`
/// chunks routed by a slice of `group_hash` bits.
struct RadixBucket<K: GroupKey> {
    /// Pre-aggregated flushed rows routed to this bucket.
    flushed: FlushedPart<K>,
    /// Raw scattered rows routed to this bucket.
    scattered: PartitionScatter<K>,
    /// Grouped `COUNT(DISTINCT)` chunks routed to this bucket (`(agg_idx, chunks, total_pairs)`).
    distinct: DistinctBucketList<K>,
}

impl<K: GroupKey> RadixBucket<K> {
    /// Returns `true` when this bucket holds no rows and no distinct pairs.
    #[inline]
    fn is_empty(&self) -> bool {
        self.flushed.keys.is_empty() && self.scattered.keys.is_empty() && self.distinct.is_empty()
    }

    /// Estimates heap bytes retained by this bucket.
    fn allocated_bytes(&self) -> usize {
        let dist_bytes: usize = self
            .distinct
            .iter()
            .map(|(_, d, _)| d.allocated_bytes())
            .sum();
        self.flushed
            .allocated_bytes()
            .saturating_add(self.scattered.allocated_bytes())
            .saturating_add(dist_bytes)
    }
}

/// Estimates total heap bytes held across a slice of radix buckets.
fn estimate_buckets_bytes<K: GroupKey>(buckets: &[RadixBucket<K>]) -> usize {
    buckets.iter().map(RadixBucket::allocated_bytes).sum()
}

/// Stack-staged software write-combining (SWWC) scatter for RLE `(keys, run_lens)`.
fn scatter_rle_swwc<K: GroupKey, const BURST: usize>(
    sp: &PartitionScatter<K>,
    sb_scattered: &mut [PartitionScatter<K>],
    num_buckets: usize,
    shift: u32,
    mask: u64,
    store: &StrStore<'_>,
    hasher: &LocalByteHasher,
) {
    let init_k = sp.keys[0];
    let mut stage_k = [[init_k; BURST]; SWWC_MAX_BUCKETS];
    let mut stage_rl = [[0u16; BURST]; SWWC_MAX_BUCKETS];
    let mut stage_len = [0u8; SWWC_MAX_BUCKETS];
    for (i, &k) in sp.keys.iter().enumerate() {
        let h = k.hash_key(store, hasher);
        let sb = usize::try_from((h >> shift) & mask).expect("bucket index fits in usize");
        let cur = usize::from(stage_len[sb]);
        stage_k[sb][cur] = k;
        stage_rl[sb][cur] = sp.run_lens[i];
        if cur + 1 == BURST {
            let dst = &mut sb_scattered[sb];
            dst.keys.extend_from_slice(&stage_k[sb]);
            dst.run_lens.extend_from_slice(&stage_rl[sb]);
            stage_len[sb] = 0;
        } else {
            stage_len[sb] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }
    for (sb, &cnt) in stage_len.iter().enumerate().take(num_buckets) {
        let n = usize::from(cnt);
        if n > 0 {
            let dst = &mut sb_scattered[sb];
            dst.keys.extend_from_slice(&stage_k[sb][..n]);
            dst.run_lens.extend_from_slice(&stage_rl[sb][..n]);
        }
    }
}

/// Stack-staged SWWC scatter for non-RLE keys, recording `sb_indices` only when
/// `record_indices` is `true` (skipped completely when `sp.cols.is_empty()`).
#[expect(
    clippy::too_many_arguments,
    reason = "const-generic SWWC key scatter helper"
)]
fn scatter_keys_swwc<K: GroupKey, const BURST: usize>(
    keys: &[K],
    sb_scattered: &mut [PartitionScatter<K>],
    sb_indices: Option<&mut Vec<u8>>,
    num_buckets: usize,
    shift: u32,
    mask: u64,
    store: &StrStore<'_>,
    hasher: &LocalByteHasher,
) {
    let init_k = keys[0];
    let mut stage_k = [[init_k; BURST]; SWWC_MAX_BUCKETS];
    let mut stage_len = [0u8; SWWC_MAX_BUCKETS];
    if let Some(indices) = sb_indices {
        for &k in keys {
            let h = k.hash_key(store, hasher);
            let sb_u8 = u8::try_from((h >> shift) & mask).expect("bucket fits in u8");
            indices.push(sb_u8);
            let sb = usize::from(sb_u8);
            let cur = usize::from(stage_len[sb]);
            stage_k[sb][cur] = k;
            if cur + 1 == BURST {
                sb_scattered[sb].keys.extend_from_slice(&stage_k[sb]);
                stage_len[sb] = 0;
            } else {
                stage_len[sb] = u8::try_from(cur + 1).expect("burst fits in u8");
            }
        }
    } else {
        for &k in keys {
            let h = k.hash_key(store, hasher);
            let sb = usize::try_from((h >> shift) & mask).expect("bucket index fits in usize");
            let cur = usize::from(stage_len[sb]);
            stage_k[sb][cur] = k;
            if cur + 1 == BURST {
                sb_scattered[sb].keys.extend_from_slice(&stage_k[sb]);
                stage_len[sb] = 0;
            } else {
                stage_len[sb] = u8::try_from(cur + 1).expect("burst fits in u8");
            }
        }
    }
    for (sb, &cnt) in stage_len.iter().enumerate().take(num_buckets) {
        let n = usize::from(cnt);
        if n > 0 {
            sb_scattered[sb].keys.extend_from_slice(&stage_k[sb][..n]);
        }
    }
}

/// Scatters `flushed`, `scattered`, and `distinct` chunks into pre-cleared
/// `sb_flushed` and `sb_scattered` buffers (length `num_buckets`, power of two)
/// by `(group_hash >> shift) & (num_buckets - 1)`, stream-freeing each input
/// chunk and charging `+6%` headroom against `tracked`.
///
/// Returns `(sb_distinct, total_bytes_in_buckets)` where `total_bytes_in_buckets`
/// equals `estimate_sb_bytes(sb_flushed, sb_scattered) + distinct_bytes`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if memory reservation hits the task pool limit.
#[expect(
    clippy::too_many_arguments,
    reason = "shared radix scatter helper used by both 1-pass 64/32 and 2-pass 16x16 Phase 2"
)]
fn scatter_into_radix_buckets_in_place<K: GroupKey>(
    mut flushed: Vec<FlushedPart<K>>,
    mut scattered: Vec<PartitionScatter<K>>,
    mut distinct: DistinctBucketList<K>,
    sb_flushed: &mut [FlushedPart<K>],
    sb_scattered: &mut [PartitionScatter<K>],
    sb_indices: &mut Vec<u8>,
    shift: u32,
    p2: &Phase2Context<'_>,
    tracked: &mut TrackedReservation,
    mut base_bytes: usize,
    release_phase1: bool,
) -> DataFusionResult<(Vec<DistinctBucketList<K>>, usize)> {
    let num_buckets = sb_flushed.len();
    debug_assert_eq!(num_buckets, sb_scattered.len());
    debug_assert!(num_buckets.is_power_of_two());
    let Phase2Context {
        aggs,
        store,
        hasher,
        phase1_res,
        ..
    } = *p2;
    let num_aggs = aggs.len();
    let mask = (num_buckets - 1) as u64;

    let total_flushed: usize = flushed.iter().map(|f| f.keys.len()).sum();
    let total_scattered: usize = scattered.iter().map(|s| s.keys.len()).sum();
    let flushed_cap = if total_flushed > 0 {
        let base = total_flushed.div_ceil(num_buckets);
        base + base / 16 + 32
    } else {
        0
    };
    let scattered_cap = if total_scattered > 0 {
        let base = total_scattered.div_ceil(num_buckets);
        base + base / 16 + 64
    } else {
        0
    };
    let scattered_has_rle = scattered.iter().any(|s| !s.run_lens.is_empty());

    if flushed_cap > 0 {
        for fl in sb_flushed.iter_mut() {
            fl.keys.reserve(flushed_cap);
            fl.accs.reserve(flushed_cap * num_aggs);
        }
    }
    if scattered_cap > 0 {
        for sp in sb_scattered.iter_mut() {
            sp.keys.reserve(scattered_cap);
            if scattered_has_rle {
                sp.run_lens.reserve(scattered_cap);
            }
            for col in &mut sp.cols {
                col.reserve(scattered_cap);
            }
        }
    }

    let mut sb_bytes = estimate_sb_bytes(sb_flushed, sb_scattered);
    tracked.sync(
        base_bytes
            .saturating_add(sb_bytes)
            .saturating_add(sb_indices.capacity()),
    )?;
    for chunk in flushed.drain(..) {
        let freed = chunk.allocated_bytes();
        for (i, &k) in chunk.keys.iter().enumerate() {
            let h = k.hash_key(store, hasher);
            let sb = usize::try_from((h >> shift) & mask).expect("bucket index fits in usize");
            sb_flushed[sb].keys.push(k);
            if num_aggs > 0 {
                let base = i * num_aggs;
                sb_flushed[sb]
                    .accs
                    .extend_from_slice(&chunk.accs[base..base + num_aggs]);
            }
        }
        drop(chunk);
        if release_phase1 {
            phase1_res.release(freed);
        } else {
            base_bytes = base_bytes.saturating_sub(freed);
        }
        sb_bytes = estimate_sb_bytes(sb_flushed, sb_scattered);
        tracked.sync(
            base_bytes
                .saturating_add(sb_bytes)
                .saturating_add(sb_indices.capacity()),
        )?;
    }

    for sp in scattered.drain(..) {
        let freed = sp.allocated_bytes();
        let has_rle = !sp.run_lens.is_empty();
        if !sp.keys.is_empty() {
            let use_narrow_burst = size_of::<K>() <= 16;
            if has_rle {
                if num_buckets <= SWWC_MAX_BUCKETS {
                    if use_narrow_burst {
                        scatter_rle_swwc::<K, SWWC_BURST_NARROW>(
                            &sp,
                            sb_scattered,
                            num_buckets,
                            shift,
                            mask,
                            store,
                            hasher,
                        );
                    } else {
                        scatter_rle_swwc::<K, SWWC_BURST_WIDE>(
                            &sp,
                            sb_scattered,
                            num_buckets,
                            shift,
                            mask,
                            store,
                            hasher,
                        );
                    }
                } else {
                    for (i, &k) in sp.keys.iter().enumerate() {
                        let h = k.hash_key(store, hasher);
                        let sb = usize::try_from((h >> shift) & mask)
                            .expect("bucket index fits in usize");
                        let dst = &mut sb_scattered[sb];
                        dst.keys.push(k);
                        dst.run_lens.push(sp.run_lens[i]);
                    }
                }
            } else if sp.cols.is_empty() {
                // Zero scatter columns (`COUNT(*)`): skip `sb_indices` entirely!
                if num_buckets <= SWWC_MAX_BUCKETS {
                    if use_narrow_burst {
                        scatter_keys_swwc::<K, SWWC_BURST_NARROW>(
                            &sp.keys,
                            sb_scattered,
                            None,
                            num_buckets,
                            shift,
                            mask,
                            store,
                            hasher,
                        );
                    } else {
                        scatter_keys_swwc::<K, SWWC_BURST_WIDE>(
                            &sp.keys,
                            sb_scattered,
                            None,
                            num_buckets,
                            shift,
                            mask,
                            store,
                            hasher,
                        );
                    }
                } else {
                    for &k in &sp.keys {
                        let h = k.hash_key(store, hasher);
                        let sb = usize::try_from((h >> shift) & mask)
                            .expect("bucket index fits in usize");
                        sb_scattered[sb].keys.push(k);
                    }
                }
            } else {
                sb_indices.clear();
                sb_indices.reserve(sp.keys.len());
                tracked.sync(
                    base_bytes
                        .saturating_add(sb_bytes)
                        .saturating_add(sb_indices.capacity()),
                )?;
                if num_buckets <= SWWC_MAX_BUCKETS {
                    if use_narrow_burst {
                        scatter_keys_swwc::<K, SWWC_BURST_NARROW>(
                            &sp.keys,
                            sb_scattered,
                            Some(sb_indices),
                            num_buckets,
                            shift,
                            mask,
                            store,
                            hasher,
                        );
                    } else {
                        scatter_keys_swwc::<K, SWWC_BURST_WIDE>(
                            &sp.keys,
                            sb_scattered,
                            Some(sb_indices),
                            num_buckets,
                            shift,
                            mask,
                            store,
                            hasher,
                        );
                    }
                } else {
                    for &k in &sp.keys {
                        let h = k.hash_key(store, hasher);
                        let sb = u8::try_from((h >> shift) & mask).expect("bucket fits in u8");
                        sb_indices.push(sb);
                        sb_scattered[usize::from(sb)].keys.push(k);
                    }
                }
                for (ci, col) in sp.cols.iter().enumerate() {
                    col.scatter_by_indices(sb_indices, sb_scattered, ci);
                }
            }
        }
        drop(sp);
        if release_phase1 {
            phase1_res.release(freed);
        } else {
            base_bytes = base_bytes.saturating_sub(freed);
        }
        sb_bytes = estimate_sb_bytes(sb_flushed, sb_scattered);
        tracked.sync(
            base_bytes
                .saturating_add(sb_bytes)
                .saturating_add(sb_indices.capacity()),
        )?;
    }
    tracked.sync(
        base_bytes
            .saturating_add(sb_bytes)
            .saturating_add(sb_indices.capacity()),
    )?;

    let mut sb_distinct: Vec<Vec<(usize, DistinctPartitionChunks<K>, usize)>> =
        (0..num_buckets).map(|_| Vec::new()).collect();
    let p1_opt = release_phase1.then_some(phase1_res);
    for (agg_idx, dchunks, total_pairs) in distinct.drain(..) {
        let freed = dchunks.allocated_bytes();
        let (per_sb, added_bytes) = dchunks.scatter_by_group_bits(
            num_buckets,
            shift,
            store,
            hasher,
            tracked,
            base_bytes
                .saturating_add(sb_bytes)
                .saturating_add(sb_indices.capacity()),
            p1_opt,
        )?;
        if !release_phase1 {
            base_bytes = base_bytes.saturating_sub(freed);
        }
        sb_bytes = sb_bytes.saturating_add(added_bytes);
        for (sb, chunk) in per_sb.into_iter().enumerate() {
            if !chunk.is_empty() {
                sb_distinct[sb].push((agg_idx, chunk, total_pairs));
            }
        }
    }

    tracked.sync(
        base_bytes
            .saturating_add(sb_bytes)
            .saturating_add(sb_indices.capacity()),
    )?;
    Ok((sb_distinct, sb_bytes))
}

/// Grouped Phase 2 input chunks and radix pass parameters for owned-bucket scatter.
struct RadixScatterInput<K: GroupKey> {
    flushed: Vec<FlushedPart<K>>,
    scattered: Vec<PartitionScatter<K>>,
    distinct: DistinctBucketList<K>,
    num_buckets: usize,
    shift: u32,
    base_bytes: usize,
    release_phase1: bool,
}

/// Scatters `input` chunks into freshly owned `RadixBucket`s (used by the rare
/// 2-pass `16 -> 16` path so mid-buckets stream-free as each mid-bucket is processed).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if memory reservation hits the task pool limit.
fn scatter_into_owned_buckets<K: GroupKey>(
    input: RadixScatterInput<K>,
    p2: &Phase2Context<'_>,
    tracked: &mut TrackedReservation,
    scratch: &mut Phase2Scratch<K>,
) -> DataFusionResult<(Vec<RadixBucket<K>>, usize)> {
    let mut sb_flushed: Vec<FlushedPart<K>> = (0..input.num_buckets)
        .map(|_| FlushedPart {
            keys: Vec::new(),
            accs: Vec::new(),
        })
        .collect();
    let mut sb_scattered: Vec<PartitionScatter<K>> = (0..input.num_buckets)
        .map(|_| PartitionScatter::new(p2.scatter_spec))
        .collect();
    let scratch_other = scratch
        .allocated_bytes()
        .saturating_sub(scratch.sb_indices.capacity());
    let (sb_distinct, _) = scatter_into_radix_buckets_in_place(
        input.flushed,
        input.scattered,
        input.distinct,
        &mut sb_flushed,
        &mut sb_scattered,
        &mut scratch.sb_indices,
        input.shift,
        p2,
        tracked,
        input.base_bytes.saturating_add(scratch_other),
        input.release_phase1,
    )?;
    let buckets: Vec<RadixBucket<K>> = sb_flushed
        .into_iter()
        .zip(sb_scattered)
        .zip(sb_distinct)
        .map(|((fl, sc), dist)| RadixBucket {
            flushed: fl,
            scattered: sc,
            distinct: dist,
        })
        .collect();
    let actual_bytes = estimate_buckets_bytes(&buckets);
    Ok((buckets, actual_bytes))
}

/// Probes one L2-resident leaf bucket into the reused `p2_table` and emits its
/// groups into `topk_heap` or `out_batches`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if memory reservation, distinct dedup, key
/// decoding, or batch construction fails.
#[expect(
    clippy::too_many_arguments,
    reason = "shared leaf bucket processor for 1-pass 64/32 and 2-pass 16x16 Phase 2"
)]
fn process_leaf_bucket<K: GroupKey>(
    flushed: &FlushedPart<K>,
    scattered: &PartitionScatter<K>,
    distinct: Vec<(usize, DistinctPartitionChunks<K>, usize)>,
    p2_table: &mut Phase2Table<K>,
    topk_heap: &mut Option<StreamingTopK<Option<K>>>,
    out_batches: &mut Vec<RecordBatch>,
    row_scratch: &mut Vec<AccSlot>,
    p2: &Phase2Context<'_>,
    tracked: &mut TrackedReservation,
    retained_bytes: usize,
    key_sort_val: &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
    decode_keys: &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
) -> DataFusionResult<()> {
    let Phase2Context {
        aggs,
        mode,
        having,
        num_key_cols,
        store,
        output_schema,
        ..
    } = *p2;
    if flushed.keys.is_empty() && scattered.keys.is_empty() && distinct.is_empty() {
        return Ok(());
    }
    p2_table.clear();
    let topk_bytes = topk_heap.as_ref().map_or(0, StreamingTopK::allocated_bytes);
    let merge_base = retained_bytes.saturating_add(topk_bytes);
    let mut prev_alloc = p2_table.allocated_bytes();
    if !flushed.keys.is_empty() {
        merge_flushed_chunk(p2_table, flushed, p2, tracked, merge_base, &mut prev_alloc)?;
    }
    if !scattered.keys.is_empty() {
        merge_scattered_chunk(
            p2_table,
            scattered,
            p2,
            tracked,
            merge_base,
            &mut prev_alloc,
        )?;
    }
    let distinct_bytes: usize = distinct.iter().map(|(_, d, _)| d.allocated_bytes()).sum();
    if !distinct.is_empty() {
        apply_distinct_into_table(p2_table, distinct, p2, tracked, merge_base, false)?;
    }
    let retained_after_distinct = retained_bytes.saturating_sub(distinct_bytes);
    let p2_base = retained_after_distinct.saturating_add(p2_table.allocated_bytes());
    tracked.sync(p2_base.saturating_add(topk_bytes))?;

    let stride = p2_table.word_layout.stride;
    if let Some(heap) = topk_heap.as_mut() {
        let mut primary_gate = heap.primary_word_threshold();
        for (gi, &k) in p2_table.keys.iter().enumerate() {
            let gw = if stride > 0 {
                &p2_table.acc_words[gi * stride..(gi + 1) * stride]
            } else {
                &[]
            };
            if let Some(gate) = primary_gate
                && gate.rejects_words(gw, &p2_table.word_layout)
            {
                continue;
            }
            p2_table.word_layout.unpack_group(gw, aggs, row_scratch);
            if !having.is_empty() && !matches_all_having(having, row_scratch, aggs) {
                continue;
            }
            heap.push_candidate(
                Some(k),
                row_scratch,
                num_key_cols,
                aggs,
                |ci| key_sort_val(Some(k), ci),
                store,
                tracked,
                p2_base,
            )?;
            primary_gate = heap.primary_word_threshold();
        }
    } else if having.is_empty() {
        let opt_keys: Vec<Option<K>> = p2_table.keys.iter().copied().map(Some).collect();
        let num_groups = opt_keys.len();
        let unpacked = p2_table
            .word_layout
            .unpack_all(&p2_table.acc_words, num_groups, aggs);
        let unpacked_bytes = opt_keys.capacity() * size_of::<Option<K>>()
            + unpacked.capacity() * size_of::<AccSlot>();
        tracked.sync(p2_base.saturating_add(unpacked_bytes))?;
        let key_arrays = decode_keys(&opt_keys)?;
        let mut batches = build_output_batches(
            output_schema,
            key_arrays,
            aggs,
            mode,
            &unpacked,
            num_groups,
            store,
        )?;
        out_batches.append(&mut batches);
        drop(opt_keys);
        drop(unpacked);
        tracked.sync(p2_base)?;
    } else {
        let mut kept_keys: Vec<Option<K>> = Vec::new();
        let mut kept_accs: Vec<AccSlot> = Vec::new();
        for (gi, &k) in p2_table.keys.iter().enumerate() {
            let gw = if stride > 0 {
                &p2_table.acc_words[gi * stride..(gi + 1) * stride]
            } else {
                &[]
            };
            p2_table.word_layout.unpack_group(gw, aggs, row_scratch);
            if matches_all_having(having, row_scratch, aggs) {
                kept_keys.push(Some(k));
                kept_accs.extend_from_slice(row_scratch);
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
    Ok(())
}

/// Executes Phase 2 over one partition `p ∈ 0..NUM_PARTITIONS` with explicit
/// direct and 2-pass `16 -> 16` row thresholds (allowing deterministic unit
/// tests of the 2-pass `16 -> 16` radix path).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if memory reservation, distinct dedup, key
/// decoding, or batch construction fails.
#[cfg(test)]
pub(crate) fn execute_phase2_partition_with_thresholds<K: GroupKey>(
    inp: PartitionInput<K>,
    p2: &Phase2Context<'_>,
    tracked: &mut TrackedReservation,
    direct_threshold: usize,
    two_level_threshold: usize,
    key_sort_val: &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
    decode_keys: &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
) -> DataFusionResult<Vec<RecordBatch>> {
    let mut scratch = Phase2Scratch::<K>::new(p2.aggs.len());
    tracked.sync_exact(scratch.allocated_bytes())?;
    let res = execute_phase2_partition_inner(
        inp,
        p2,
        tracked,
        &mut scratch,
        direct_threshold,
        two_level_threshold,
        key_sort_val,
        decode_keys,
    );
    drop(scratch);
    tracked.sync_exact(0)?;
    res
}

/// Core Phase 2 partition execution sharing `scratch` across all partitions
/// owned by a single output-partition worker.
#[expect(
    clippy::too_many_arguments,
    reason = "internal Phase 2 partition executor with reusable worker scratch"
)]
fn execute_phase2_partition_inner<K: GroupKey>(
    mut inp: PartitionInput<K>,
    p2: &Phase2Context<'_>,
    tracked: &mut TrackedReservation,
    scratch: &mut Phase2Scratch<K>,
    direct_threshold: usize,
    two_level_threshold: usize,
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
    if total_rows == 0 && inp.distinct.is_empty() && inp.null_acc.is_none() {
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

    // Direct path for small partitions: single L2-resident table.
    if total_rows <= direct_threshold {
        let mut p2_table = Phase2Table::with_capacity(total_rows.min(16_384), aggs);
        let scratch_bytes = scratch.allocated_bytes();
        tracked.sync(p2_table.allocated_bytes().saturating_add(scratch_bytes))?;
        merge_into_table(
            &mut p2_table,
            inp.flushed,
            inp.scattered,
            p2,
            tracked,
            scratch_bytes,
            true,
        )?;
        apply_distinct_into_table(
            &mut p2_table,
            inp.distinct,
            p2,
            tracked,
            scratch_bytes,
            true,
        )?;
        let base_bytes = p2_table.allocated_bytes().saturating_add(scratch_bytes);
        let res = emit_partition_results(
            p2_table.keys,
            p2_table.acc_words,
            &p2_table.word_layout,
            null_group,
            p2,
            tracked,
            base_bytes,
            key_sort_val,
            decode_keys,
        );
        tracked.sync_exact(scratch.allocated_bytes())?;
        return res;
    }

    // Shared state for 1-pass (32) and 2-pass (16 -> 16) radix paths.
    let mut p2_table = Phase2Table::new(aggs);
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
                scratch.allocated_bytes(),
            )?;
        } else {
            let key_arrays = decode_keys(&[None])?;
            let mut batches =
                build_output_batches(output_schema, key_arrays, aggs, mode, &null_accs, 1, store)?;
            out_batches.append(&mut batches);
        }
    }

    if total_rows > two_level_threshold {
        // Adaptive 2-pass `16 -> 16` radix split (256 leaf buckets, 16 TLB entries/pass):
        // Pass 1 scatters by `(h >> PHASE2_RADIX_SHIFT) & 15`, stream-freeing Phase 1 chunks.
        let topk_init = topk_heap.as_ref().map_or(0, StreamingTopK::allocated_bytes);
        let (mid_buckets, mut mid_bytes) = scatter_into_owned_buckets(
            RadixScatterInput {
                flushed: inp.flushed,
                scattered: inp.scattered,
                distinct: inp.distinct,
                num_buckets: PHASE2_TWO_LEVEL_FANOUT,
                shift: PHASE2_RADIX_SHIFT,
                base_bytes: topk_init,
                release_phase1: true,
            },
            p2,
            tracked,
            scratch,
        )?;
        // Pass 2 scatters each mid-bucket by `(h >> PHASE2_PASS2_SHIFT) & 15` into
        // 16 L2-resident leaf buckets, stream-freeing each mid-bucket and leaf immediately.
        for mid in mid_buckets {
            let mid_chunk_bytes = mid.allocated_bytes();
            if mid.is_empty() {
                mid_bytes = mid_bytes.saturating_sub(mid_chunk_bytes);
                continue;
            }
            let topk_bytes = topk_heap.as_ref().map_or(0, StreamingTopK::allocated_bytes);
            let pass2_base = mid_bytes
                .saturating_add(p2_table.allocated_bytes())
                .saturating_add(topk_bytes);
            let mid_flushed = if mid.flushed.keys.is_empty() {
                Vec::new()
            } else {
                vec![mid.flushed]
            };
            let mid_scattered = if mid.scattered.keys.is_empty() {
                Vec::new()
            } else {
                vec![mid.scattered]
            };
            let (leaf_buckets, leaf_bytes) = scatter_into_owned_buckets(
                RadixScatterInput {
                    flushed: mid_flushed,
                    scattered: mid_scattered,
                    distinct: mid.distinct,
                    num_buckets: PHASE2_TWO_LEVEL_FANOUT,
                    shift: PHASE2_PASS2_SHIFT,
                    base_bytes: pass2_base,
                    release_phase1: false,
                },
                p2,
                tracked,
                scratch,
            )?;
            mid_bytes = mid_bytes.saturating_sub(mid_chunk_bytes);
            let mut outer_bytes = mid_bytes.saturating_add(leaf_bytes);
            tracked.sync(
                outer_bytes
                    .saturating_add(p2_table.allocated_bytes())
                    .saturating_add(scratch.allocated_bytes())
                    .saturating_add(topk_bytes),
            )?;
            for leaf in leaf_buckets {
                let leaf_bytes_this = leaf.allocated_bytes();
                let retained = outer_bytes.saturating_add(scratch.allocated_bytes());
                process_leaf_bucket(
                    &leaf.flushed,
                    &leaf.scattered,
                    leaf.distinct,
                    &mut p2_table,
                    &mut topk_heap,
                    &mut out_batches,
                    &mut scratch.row_scratch,
                    p2,
                    tracked,
                    retained,
                    key_sort_val,
                    decode_keys,
                )?;
                drop(leaf.flushed);
                drop(leaf.scattered);
                outer_bytes = outer_bytes.saturating_sub(leaf_bytes_this);
            }
        }
    } else {
        // 1-pass L2-resident 64/32-way sub-buckets reusing `scratch.sb_flushed`
        // and `scratch.sb_scattered` across partitions (zero per-partition alloc/free).
        let num_sb = if scatter_spec.num_cols() <= 2 {
            PHASE2_SUB_BUCKETS_NARROW
        } else {
            PHASE2_SUB_BUCKETS_WIDE
        };
        scratch.prepare_sb_buffers(num_sb, scatter_spec);
        let topk_init = topk_heap.as_ref().map_or(0, StreamingTopK::allocated_bytes);
        let row_scratch_bytes = scratch
            .row_scratch
            .capacity()
            .saturating_mul(size_of::<AccSlot>());
        let (sb_distinct, _sb_bytes) = scatter_into_radix_buckets_in_place(
            inp.flushed,
            inp.scattered,
            inp.distinct,
            &mut scratch.sb_flushed,
            &mut scratch.sb_scattered,
            &mut scratch.sb_indices,
            PHASE2_RADIX_SHIFT,
            p2,
            tracked,
            topk_init.saturating_add(row_scratch_bytes),
            true,
        )?;
        let mut dist_bytes: usize = sb_distinct
            .iter()
            .flat_map(|v| v.iter())
            .map(|(_, d, _)| d.allocated_bytes())
            .sum();
        for (sb, dist) in sb_distinct.into_iter().enumerate() {
            let this_dist_bytes: usize = dist.iter().map(|(_, d, _)| d.allocated_bytes()).sum();
            let retained = scratch.allocated_bytes().saturating_add(dist_bytes);
            let fl = &scratch.sb_flushed[sb];
            let sp = &scratch.sb_scattered[sb];
            process_leaf_bucket(
                fl,
                sp,
                dist,
                &mut p2_table,
                &mut topk_heap,
                &mut out_batches,
                &mut scratch.row_scratch,
                p2,
                tracked,
                retained,
                key_sort_val,
                decode_keys,
            )?;
            scratch.sb_flushed[sb].clear();
            scratch.sb_scattered[sb].clear();
            dist_bytes = dist_bytes.saturating_sub(this_dist_bytes);
        }
    }

    if let Some(heap) = topk_heap {
        // Keep retained Top-K heap and worker scratch memory accounted until
        // `heap.finish` and output materialization complete, then retain only
        // `scratch` for the remaining partitions owned by this worker.
        tracked.sync_exact(
            heap.allocated_bytes()
                .saturating_add(scratch.allocated_bytes()),
        )?;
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
        tracked.sync_exact(scratch.allocated_bytes())?;
        return Ok(batches);
    }
    tracked.sync_exact(scratch.allocated_bytes())?;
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

/// Deduplicates grouped `COUNT(DISTINCT)` chunks into `p2_table`, enabling
/// inner 64-sub-bucket parallelism only when this partition/bucket is
/// mathematically skewed (`part_pairs >= 512K && part_pairs * 16 > total_pairs * 2`)
/// so uniform queries never oversubscribe OS threads.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if memory reservation hits the task pool limit.
fn apply_distinct_into_table<K: GroupKey>(
    p2_table: &mut Phase2Table<K>,
    distinct: Vec<(usize, DistinctPartitionChunks<K>, usize)>,
    p2: &Phase2Context<'_>,
    tracked: &mut TrackedReservation,
    base_bytes: usize,
    release_phase1: bool,
) -> DataFusionResult<()> {
    let p1_opt = release_phase1.then_some(p2.phase1_res);
    let stride = p2_table.word_layout.stride;
    for (agg_idx, dchunks, total_distinct_pairs) in distinct {
        let part_pairs = dchunks.total_pairs();
        let is_skewed = part_pairs >= DISTINCT_PARALLEL_THRESHOLD
            && part_pairs.saturating_mul(NUM_PARTITIONS) > total_distinct_pairs.saturating_mul(2);
        let parallel_threshold = if is_skewed {
            DISTINCT_PARALLEL_THRESHOLD
        } else {
            usize::MAX
        };
        let agg_off = p2_table.word_layout.offsets[agg_idx];
        let mut prev_alloc = p2_table.allocated_bytes();
        dchunks.dedup_with_threshold(
            p2.store,
            p2.hasher,
            p2.memory_pool,
            p1_opt,
            parallel_threshold,
            |k, delta| {
                let h = k.hash_key(p2.store, p2.hasher);
                let (slot, inserted) = p2_table.probe_or_insert(k, h, p2.aggs, p2.store, p2.hasher);
                let gw = &mut p2_table.acc_words[slot * stride..(slot + 1) * stride];
                AccWordLayout::add_count(gw, agg_off, delta);
                if inserted {
                    let cur_alloc = p2_table.allocated_bytes();
                    if cur_alloc > prev_alloc {
                        prev_alloc = cur_alloc;
                        tracked.sync(base_bytes.saturating_add(cur_alloc))?;
                    }
                }
                Ok(())
            },
        )?;
    }
    Ok(())
}

/// Merges one pre-aggregated [`FlushedPart`] into `p2_table` using a
/// zero-allocation `[u64; PREFETCH_DIST]` hash ring buffer.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if incremental memory reservation hits the
/// task memory pool limit.
fn merge_flushed_chunk<K: GroupKey>(
    p2_table: &mut Phase2Table<K>,
    chunk: &FlushedPart<K>,
    p2: &Phase2Context<'_>,
    tracked: &mut TrackedReservation,
    base_bytes: usize,
    prev_alloc: &mut usize,
) -> DataFusionResult<()> {
    let Phase2Context {
        aggs,
        store,
        hasher,
        ..
    } = *p2;
    let num_aggs = aggs.len();
    let stride = p2_table.word_layout.stride;
    let is_single_count_star = num_aggs == 1 && matches!(aggs[0], AggKind::CountStar);
    let mut ring = [0u64; PREFETCH_DIST];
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
        if inserted && p2_table.keys.len().is_multiple_of(1024) {
            let cur_alloc = p2_table.allocated_bytes();
            if cur_alloc > *prev_alloc {
                *prev_alloc = cur_alloc;
                tracked.sync(base_bytes.saturating_add(cur_alloc))?;
            }
        }
        if is_single_count_star {
            p2_table.acc_words[slot] = p2_table.acc_words[slot].wrapping_add(chunk.accs[i].lo);
        } else if num_aggs > 0 {
            let gw = &mut p2_table.acc_words[slot * stride..(slot + 1) * stride];
            let src_base = i * num_aggs;
            for (ai, kind) in aggs.iter().enumerate() {
                let off = p2_table.word_layout.offsets[ai];
                AccWordLayout::merge_slot(gw, off, kind, chunk.accs[src_base + ai], store);
            }
        }
    }
    let cur_alloc = p2_table.allocated_bytes();
    if cur_alloc > *prev_alloc {
        *prev_alloc = cur_alloc;
        tracked.sync(base_bytes.saturating_add(cur_alloc))?;
    }
    Ok(())
}

/// Merges one raw [`PartitionScatter`] into `p2_table` using inline 1-word
/// updates for single-`CountStar` and inline row-wise [`AccWordLayout::update_from_scatter`]
/// right after `probe_or_insert` (preserving L1D locality on `acc_words`).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if incremental memory reservation hits the
/// task memory pool limit.
fn merge_scattered_chunk<K: GroupKey>(
    p2_table: &mut Phase2Table<K>,
    sp: &PartitionScatter<K>,
    p2: &Phase2Context<'_>,
    tracked: &mut TrackedReservation,
    base_bytes: usize,
    prev_alloc: &mut usize,
) -> DataFusionResult<()> {
    let Phase2Context {
        aggs,
        scatter_spec,
        store,
        hasher,
        ..
    } = *p2;
    let num_aggs = aggs.len();
    let stride = p2_table.word_layout.stride;
    let is_single_count_star = num_aggs == 1 && matches!(aggs[0], AggKind::CountStar);
    let mut ring = [0u64; PREFETCH_DIST];
    let has_rle = !sp.run_lens.is_empty();
    let len = sp.keys.len();
    let prime = len.min(PREFETCH_DIST);
    for (slot_i, &k) in sp.keys[..prime].iter().enumerate() {
        let h = k.hash_key(store, hasher);
        ring[slot_i] = h;
        p2_table.table.prefetch(table_hash(h));
    }
    if is_single_count_star {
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
            if inserted && p2_table.keys.len().is_multiple_of(1024) {
                let cur_alloc = p2_table.allocated_bytes();
                if cur_alloc > *prev_alloc {
                    *prev_alloc = cur_alloc;
                    tracked.sync(base_bytes.saturating_add(cur_alloc))?;
                }
            }
            let rl = if has_rle {
                u64::from(sp.run_lens[i])
            } else {
                1
            };
            p2_table.acc_words[slot] = p2_table.acc_words[slot].wrapping_add(rl);
        }
    } else {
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
            if inserted && p2_table.keys.len().is_multiple_of(1024) {
                let cur_alloc = p2_table.allocated_bytes();
                if cur_alloc > *prev_alloc {
                    *prev_alloc = cur_alloc;
                    tracked.sync(base_bytes.saturating_add(cur_alloc))?;
                }
            }
            if num_aggs > 0 {
                let rl = if has_rle {
                    u64::from(sp.run_lens[i])
                } else {
                    1
                };
                let gw = &mut p2_table.acc_words[slot * stride..(slot + 1) * stride];
                for (ai, kind) in aggs.iter().enumerate() {
                    let off = p2_table.word_layout.offsets[ai];
                    let col = scatter_spec.agg_to_col[ai].map(|ci| &sp.cols[ci]);
                    AccWordLayout::update_from_scatter(gw, off, kind, col, i, rl, store);
                }
            }
        }
    }
    let cur_alloc = p2_table.allocated_bytes();
    if cur_alloc > *prev_alloc {
        *prev_alloc = cur_alloc;
        tracked.sync(base_bytes.saturating_add(cur_alloc))?;
    }
    Ok(())
}

/// Merges flushed and raw scattered chunks into `p2_table`, stream-freeing
/// drained chunks and releasing Phase 1 reservations when `release_phase1` is `true`.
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
    let mut prev_alloc = p2_table.allocated_bytes();
    for chunk in flushed.drain(..) {
        let freed = chunk.allocated_bytes();
        merge_flushed_chunk(p2_table, &chunk, p2, tracked, base_bytes, &mut prev_alloc)?;
        drop(chunk);
        if release_phase1 {
            p2.phase1_res.release(freed);
        }
    }
    for sp in scattered.drain(..) {
        let freed = sp.allocated_bytes();
        merge_scattered_chunk(p2_table, &sp, p2, tracked, base_bytes, &mut prev_alloc)?;
        drop(sp);
        if release_phase1 {
            p2.phase1_res.release(freed);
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
    acc_words: Vec<u64>,
    word_layout: &AccWordLayout,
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
    let stride = word_layout.stride;
    let mut row_scratch = Vec::with_capacity(num_aggs);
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
        let mut primary_gate = heap.primary_word_threshold();
        for (gi, &k) in keys.iter().enumerate() {
            let gw = if stride > 0 {
                &acc_words[gi * stride..(gi + 1) * stride]
            } else {
                &[]
            };
            if let Some(gate) = primary_gate
                && gate.rejects_words(gw, word_layout)
            {
                continue;
            }
            word_layout.unpack_group(gw, aggs, &mut row_scratch);
            if !having.is_empty() && !matches_all_having(having, &row_scratch, aggs) {
                continue;
            }
            heap.push_candidate(
                Some(k),
                &row_scratch,
                num_key_cols,
                aggs,
                |ci| key_sort_val(Some(k), ci),
                store,
                tracked,
                base_bytes,
            )?;
            primary_gate = heap.primary_word_threshold();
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
        for (gi, &k) in keys.iter().enumerate() {
            out_keys.push(Some(k));
            let gw = if stride > 0 {
                &acc_words[gi * stride..(gi + 1) * stride]
            } else {
                &[]
            };
            word_layout.unpack_group(gw, aggs, &mut row_scratch);
            out_accs.extend_from_slice(&row_scratch);
        }
    } else {
        for (gi, &k) in keys.iter().enumerate() {
            let gw = if stride > 0 {
                &acc_words[gi * stride..(gi + 1) * stride]
            } else {
                &[]
            };
            word_layout.unpack_group(gw, aggs, &mut row_scratch);
            if matches_all_having(having, &row_scratch, aggs) {
                out_keys.push(Some(k));
                out_accs.extend_from_slice(&row_scratch);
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
