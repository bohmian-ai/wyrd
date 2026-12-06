//! Output-partition merge stage of the 2-level cache-aware radix aggregation engine.
//!
//! For each radix partition `p ∈ 0..NUM_PARTITIONS` (executed in parallel across
//! output partitions):
//! - If partition `p` has `<= MERGE_DIRECT_THRESHOLD` rows, probes directly into
//!   one L2-resident [`MergeTable`].
//! - Otherwise splits into **adaptive `64` (`<= 2` scatter cols) or `32`
//!   (`> 2` scatter cols) L2-resident sub-buckets** (or 2-pass `16 -> 16` above
//!   [`MERGE_TWO_LEVEL_THRESHOLD`]) while **stream-freeing** ingest worker chunks
//!   to avoid 2× peak RAM, including sub-bucketing any co-occurring
//!   `COUNT(DISTINCT)` pair chunks by
//!   `(group_hash >> NUM_PARTITIONS.trailing_zeros()) & sb_mask`.
//! - Uses a zero-allocation fixed-size `[u64; 8]` prefetch ring buffer in
//!   [`MergeTable`], zero-allocation rejected candidates in [`StreamingTopK`],
//!   and accurate [`TrackedReservation`] accounting for merge tables and
//!   sub-bucket scatter buffers.

mod radix;
mod table;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use arrow::array::ArrayRef;
use arrow::datatypes::SchemaRef;
use arrow::record_batch::RecordBatch;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;

use self::radix::{
    DistinctBucketList, RadixScatterDst, RadixScatterInput, ScatteredSlice, scatter_into_flat_slab,
    scatter_into_owned_buckets, scatter_into_radix_buckets_in_place, scatter_slice_into_flat_slab,
};
use self::table::{MergeScratch, MergeTable};
use super::agg_state::{AccSlot, AggKind, AggregateOutputMode, ScatterSpec};
use super::count_distinct::DistinctPartitionChunks;
use super::german_str::{BYTE_HASHER_SEED, GermanStr, StrStore};
use super::having::{HavingPredicate, matches_all_having};
use super::key_layout::{FixedPlusStrOutputSlot, GroupKey};
use super::memory::{IngestReservationPool, TrackedReservation};
use super::output::build_output_batches;
use super::partitions::{
    EmptyStrPartitions, FlushedPart, IngestOutput, IngestPartitions, NUM_PARTITIONS,
    PartitionInput, PartitionSlot, RadixSplitSpec,
};
use super::top_k::{BorrowedSortVal, StreamingTopK, TopKSpec};
use super::unordered_limit::emit_locked_results;

/// Maximum total rows in a merge partition for direct probing before splitting
/// into adaptive 64/32 L2-resident sub-buckets.
pub(crate) const MERGE_DIRECT_THRESHOLD: usize = 32_768;

/// Row threshold above which a zero-column (`cols.is_empty()`) merge partition
/// uses a 2-level `16 -> 8` (128-leaf, 16-TLB-entry) flat-slab radix split
/// instead of 1-pass `64`-way.
pub(crate) const MERGE_LEAF_128_THRESHOLD: usize = 1_500_000;

/// Row threshold above which a merge partition uses an adaptive 2-pass
/// `16 -> 16` (256-leaf, 16-TLB-entry) radix split instead of 1-pass `64/32`
/// so extreme-cardinality single partitions stay L2-resident and never suffer
/// DTLB thrash.
pub(crate) const MERGE_TWO_LEVEL_THRESHOLD: usize = 8_000_000;

/// Pass-2 radix fanout for the 2-level `16 -> 8` (128-leaf) zero-column split
/// (`total_rows > MERGE_LEAF_128_THRESHOLD` and `<= MERGE_TWO_LEVEL_THRESHOLD`).
const MERGE_TWO_LEVEL_128_PASS2_FANOUT: usize = 8;

/// Adaptive 1-pass sub-bucket fanout for narrow scatter specs (`<= 2` cols):
/// `64` L2-resident sub-buckets (strictly within L1 DTLB capacity).
pub(crate) const MERGE_SUB_BUCKETS_NARROW: usize = 64;

/// Adaptive 1-pass sub-bucket fanout for wide scatter specs (`> 2` cols).
pub(crate) const MERGE_SUB_BUCKETS_WIDE: usize = 32;

/// Radix fanout per level in the 2-pass `16 -> 16` L2-resident split.
const MERGE_TWO_LEVEL_FANOUT: usize = 16;

/// Bit shift past ingest's `NUM_PARTITIONS` radix bits (`log2(32) = 5`).
const MERGE_RADIX_SHIFT: u32 = NUM_PARTITIONS.trailing_zeros();

/// Bit shift for Pass 2 of the 2-pass `16 -> 16` split (`5 + 4 = 9`).
const MERGE_PASS2_SHIFT: u32 = MERGE_RADIX_SHIFT + MERGE_TWO_LEVEL_FANOUT.trailing_zeros();

/// Adaptive row-count thresholds controlling direct vs 1-pass (128/64/32) vs
/// 2-pass radix merge.
#[derive(Clone, Copy)]
struct MergeThresholds {
    /// Maximum rows handled directly in a single [`MergeTable`].
    direct: usize,
    /// Row count above which zero-column partitions use 128-leaf 1-pass radix split.
    leaf_128: usize,
    /// Row count above which 2-pass `16 -> 16` radix splitting activates.
    two_level: usize,
}

/// Shared immutable parameters for merge partition execution.
pub(crate) struct MergeContext<'a> {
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
    /// Ingest reservation pool shrunk as merge drains worker chunks.
    pub(crate) ingest_res: &'a IngestReservationPool,
}

/// Request parameters for executing one output partition's radix merge.
pub(crate) struct MergeRunRequest<'a> {
    /// Output partition index (`0..num_out_parts`).
    pub(crate) out_part: usize,
    /// Total number of output partitions.
    pub(crate) num_out_parts: usize,
    /// Completed ingest output shared across all output partitions.
    pub(crate) ingest: &'a IngestOutput,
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

/// Executes the merge stage for one output partition `req.out_part` over its
/// assigned radix partitions (strided `p % num_out_parts == out_part`).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if decoding, memory reservation, lock
/// acquisition, or batch creation fails.
pub(crate) fn aggregate_output_partition(
    req: MergeRunRequest<'_>,
) -> DataFusionResult<Vec<RecordBatch>> {
    let MergeRunRequest {
        out_part,
        num_out_parts,
        ingest,
        aggs,
        scatter_spec,
        mode,
        having,
        top_k,
        output_schema,
        memory_pool,
    } = req;
    let store = StrStore::new(ingest.borrowed_dicts.as_slice(), &ingest.worker_arenas);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut tracked = TrackedReservation::new(
        format!("VortexAggregateExec::merge[{out_part}]"),
        memory_pool,
    );
    let ctx = MergeContext {
        aggs,
        scatter_spec,
        mode,
        having,
        top_k,
        num_key_cols: ingest.data.num_key_cols(),
        store: &store,
        hasher: &hasher,
        output_schema,
        memory_pool,
        ingest_res: &ingest.ingest_reservations,
    };

    let part_indices: Vec<usize> = (0..NUM_PARTITIONS)
        .filter(|p| p % num_out_parts == out_part)
        .collect();

    match &ingest.data {
        IngestPartitions::Empty {
            accs,
            distinct_parts,
        } => {
            if out_part != 0 {
                return Ok(Vec::new());
            }
            if ingest.total_rows == 0 && mode == AggregateOutputMode::Partial {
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
                        Some(&ingest.ingest_reservations),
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
                let ingest_res_ref = &ingest.ingest_reservations;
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
                                            // Outer loop already parallelizes across the
                                            // `NUM_PARTITIONS` value-hash partitions; disable
                                            // inner sub-bucket threads to avoid oversubscription.
                                            chunks.dedup_with_threshold(
                                                store_ref,
                                                hasher_ref,
                                                memory_pool,
                                                Some(ingest_res_ref),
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
        IngestPartitions::Locked {
            locked,
            layout,
            accs,
            seen,
        } => {
            if out_part != 0 {
                return Ok(Vec::new());
            }
            emit_locked_results(locked, accs, seen, layout, &ctx)
        }
        IngestPartitions::FixedU32 { schema, parts } => run_merge_parts(
            parts,
            &part_indices,
            &ctx,
            &mut tracked,
            |k_opt, ci| match k_opt {
                Some(k) => schema.borrowed_sort_val(u128::from(k), ci),
                None => null_fixed_borrowed_sort_val(&schema.cols[ci].data_type),
            },
            |ks| Ok(schema.decode_u32_keys_opt(ks)),
        ),
        IngestPartitions::FixedU64 { schema, parts } => run_merge_parts(
            parts,
            &part_indices,
            &ctx,
            &mut tracked,
            |k_opt, ci| match k_opt {
                Some(k) => schema.borrowed_sort_val(u128::from(k), ci),
                None => null_fixed_borrowed_sort_val(&schema.cols[ci].data_type),
            },
            |ks| Ok(schema.decode_u64_keys_opt(ks)),
        ),
        IngestPartitions::FixedU128 { schema, parts } => run_merge_parts(
            parts,
            &part_indices,
            &ctx,
            &mut tracked,
            |k_opt, ci| match k_opt {
                Some(k) => schema.borrowed_sort_val(k, ci),
                None => null_fixed_borrowed_sort_val(&schema.cols[ci].data_type),
            },
            |ks| Ok(schema.decode_u128_keys_opt(ks)),
        ),
        IngestPartitions::GermanStr { schema, parts } => run_merge_parts(
            parts,
            &part_indices,
            &ctx,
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
        IngestPartitions::RowBytes { schema, parts } => run_merge_parts(
            parts,
            &part_indices,
            &ctx,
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
        IngestPartitions::FixedPlusStr {
            schema,
            main,
            empty_str,
        } => {
            let mut all_batches = run_merge_parts(
                main,
                &part_indices,
                &ctx,
                &mut tracked,
                |k_opt, ci| {
                    let (fixed, hgs) = k_opt.expect("FixedPlusStr main never uses null side");
                    match schema.output_order[ci] {
                        FixedPlusStrOutputSlot::Fixed(fi) => {
                            schema.fixed_schema.borrowed_sort_val(fixed, fi)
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
                EmptyStrPartitions::U64(parts_u64) => run_merge_parts(
                    parts_u64,
                    &part_indices,
                    &ctx,
                    &mut tracked,
                    |k_opt, ci| {
                        let fixed =
                            u128::from(k_opt.expect("FixedPlusStr empty_str never uses null side"));
                        match schema.output_order[ci] {
                            FixedPlusStrOutputSlot::Fixed(fi) => {
                                schema.fixed_schema.borrowed_sort_val(fixed, fi)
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
                EmptyStrPartitions::U128(parts_u128) => run_merge_parts(
                    parts_u128,
                    &part_indices,
                    &ctx,
                    &mut tracked,
                    |k_opt, ci| {
                        let fixed = k_opt.expect("FixedPlusStr empty_str never uses null side");
                        match schema.output_order[ci] {
                            FixedPlusStrOutputSlot::Fixed(fi) => {
                                schema.fixed_schema.borrowed_sort_val(fixed, fi)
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

/// Takes ownership of a partition slot's payload so drained ingest chunks are freed immediately.
fn take_slot<T>(slot: &Mutex<Option<T>>) -> DataFusionResult<Option<T>> {
    let mut guard = slot
        .lock()
        .map_err(|_| DataFusionError::Execution("partition slot mutex poisoned".into()))?;
    Ok(guard.take())
}

/// Returns a typed NULL [`BorrowedSortVal`] matching a fixed-width Arrow [`arrow::datatypes::DataType`].
#[inline]
fn null_fixed_borrowed_sort_val(dt: &arrow::datatypes::DataType) -> BorrowedSortVal<'static> {
    match dt {
        arrow::datatypes::DataType::Float32 | arrow::datatypes::DataType::Float64 => {
            BorrowedSortVal::F64(None)
        }
        arrow::datatypes::DataType::UInt64 => BorrowedSortVal::U64(None),
        _ => BorrowedSortVal::I64(None),
    }
}

/// Runs the merge stage across all `part_indices` owned by one output partition,
/// reusing one [`MergeScratch`] across partitions to eliminate allocator churn.
fn run_merge_parts<K: GroupKey>(
    parts: &[PartitionSlot<K>; NUM_PARTITIONS],
    part_indices: &[usize],
    ctx: &MergeContext<'_>,
    tracked: &mut TrackedReservation,
    key_sort_val: impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
    decode_keys: impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
) -> DataFusionResult<Vec<RecordBatch>> {
    let mut out = Vec::new();
    let mut scratch = MergeScratch::<K>::new(ctx.aggs.len());
    let thresholds = MergeThresholds {
        direct: MERGE_DIRECT_THRESHOLD,
        leaf_128: MERGE_LEAF_128_THRESHOLD,
        two_level: MERGE_TWO_LEVEL_THRESHOLD,
    };
    tracked.sync_exact(scratch.allocated_bytes())?;
    for &p in part_indices {
        if let Some(inp) = take_slot(&parts[p])? {
            let mut batches = execute_merge_partition_inner(
                inp,
                ctx,
                thresholds,
                tracked,
                &mut scratch,
                &key_sort_val,
                &decode_keys,
            )?;
            out.append(&mut batches);
        }
    }
    drop(scratch);
    tracked.sync_exact(0)?;
    Ok(out)
}

/// Retained per-partition leaf-bucket executor owning the reusable [`MergeTable`],
/// optional [`StreamingTopK`] heap, output batches, and row-unpack scratch.
struct LeafBucketExecutor<'a, K: GroupKey> {
    /// Reusable L2-resident hash table cleared per leaf bucket.
    table: MergeTable<K>,
    /// Optional local Top-K selector fed across all leaf buckets.
    topk_heap: Option<StreamingTopK<'a, Option<K>>>,
    /// Accumulated output batches when Top-K is inactive.
    out_batches: Vec<RecordBatch>,
}

impl<'a, K: GroupKey> LeafBucketExecutor<'a, K> {
    /// Creates a new [`LeafBucketExecutor`] for `ctx`.
    fn new(ctx: &MergeContext<'a>) -> Self {
        Self {
            table: MergeTable::new(ctx.aggs),
            topk_heap: ctx
                .top_k
                .map(|spec| StreamingTopK::<Option<K>>::new(spec, ctx.num_key_cols, ctx.aggs)),
            out_batches: Vec::new(),
        }
    }

    /// Returns heap bytes currently retained by [`Self::topk_heap`].
    #[inline]
    fn topk_bytes(&self) -> usize {
        self.topk_heap
            .as_ref()
            .map_or(0, StreamingTopK::allocated_bytes)
    }

    /// Probes one L2-resident leaf bucket into [`Self::table`] and emits its
    /// groups into [`Self::topk_heap`] or [`Self::out_batches`].
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if memory reservation, distinct dedup, key
    /// decoding, or batch construction fails.
    fn process_leaf(
        &mut self,
        bucket: (
            &FlushedPart<K>,
            ScatteredSlice<'_, K>,
            DistinctBucketList<K>,
        ),
        row_scratch: &mut Vec<AccSlot>,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        retained_bytes: usize,
        callbacks: (
            &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
            &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
        ),
    ) -> DataFusionResult<()> {
        let (flushed, scattered, distinct) = bucket;
        let (key_sort_val, decode_keys) = callbacks;
        let MergeContext {
            aggs,
            mode,
            having,
            store,
            output_schema,
            ..
        } = *ctx;
        if flushed.keys.is_empty() && scattered.is_empty() && distinct.is_empty() {
            return Ok(());
        }
        self.table.clear();
        let topk_bytes = self.topk_bytes();
        let merge_base = retained_bytes.saturating_add(topk_bytes);
        let mut prev_alloc = self.table.allocated_bytes();
        if !flushed.keys.is_empty() {
            self.table
                .merge_flushed_chunk(flushed, ctx, tracked, merge_base, &mut prev_alloc)?;
        }
        if !scattered.is_empty() {
            self.table.merge_scattered_slice(
                scattered,
                ctx,
                tracked,
                merge_base,
                &mut prev_alloc,
            )?;
        }
        let distinct_bytes: usize = distinct.iter().map(|(_, d, _)| d.allocated_bytes()).sum();
        if !distinct.is_empty() {
            self.table
                .apply_distinct(distinct, ctx, tracked, merge_base, false)?;
        }
        let retained_after_distinct = retained_bytes.saturating_sub(distinct_bytes);
        let merge_table_base = retained_after_distinct.saturating_add(self.table.allocated_bytes());
        tracked.sync(merge_table_base.saturating_add(topk_bytes))?;

        let stride = self.table.word_layout.stride;
        if let Some(heap) = self.topk_heap.as_mut() {
            let mut primary_gate = heap.primary_word_threshold();
            for (gi, &k) in self.table.keys.iter().enumerate() {
                let gw = if stride > 0 {
                    &self.table.acc_words[gi * stride..(gi + 1) * stride]
                } else {
                    &[]
                };
                if let Some(gate) = primary_gate
                    && gate.rejects_words(gw, &self.table.word_layout)
                {
                    continue;
                }
                self.table.word_layout.unpack_group(gw, aggs, row_scratch);
                if !having.is_empty() && !matches_all_having(having, row_scratch, aggs) {
                    continue;
                }
                heap.push_candidate(
                    Some(k),
                    row_scratch,
                    |ci| key_sort_val(Some(k), ci),
                    store,
                    tracked,
                    merge_table_base,
                )?;
                primary_gate = heap.primary_word_threshold();
            }
        } else if having.is_empty() {
            let opt_keys: Vec<Option<K>> = self.table.keys.iter().copied().map(Some).collect();
            let num_groups = opt_keys.len();
            let unpacked =
                self.table
                    .word_layout
                    .unpack_all(&self.table.acc_words, num_groups, aggs);
            let unpacked_bytes = opt_keys.capacity() * size_of::<Option<K>>()
                + unpacked.capacity() * size_of::<AccSlot>();
            tracked.sync(merge_table_base.saturating_add(unpacked_bytes))?;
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
            self.out_batches.append(&mut batches);
            drop(opt_keys);
            drop(unpacked);
            tracked.sync(merge_table_base)?;
        } else {
            let mut kept_keys: Vec<Option<K>> = Vec::new();
            let mut kept_accs: Vec<AccSlot> = Vec::new();
            for (gi, &k) in self.table.keys.iter().enumerate() {
                let gw = if stride > 0 {
                    &self.table.acc_words[gi * stride..(gi + 1) * stride]
                } else {
                    &[]
                };
                self.table.word_layout.unpack_group(gw, aggs, row_scratch);
                if matches_all_having(having, row_scratch, aggs) {
                    kept_keys.push(Some(k));
                    kept_accs.extend_from_slice(row_scratch);
                }
            }
            let kept_bytes = kept_keys.capacity() * size_of::<Option<K>>()
                + kept_accs.capacity() * size_of::<AccSlot>();
            tracked.sync(merge_table_base.saturating_add(kept_bytes))?;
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
                self.out_batches.append(&mut batches);
            }
            drop(kept_keys);
            drop(kept_accs);
            tracked.sync(merge_table_base)?;
        }
        Ok(())
    }
}

/// Executes the merge stage over one partition `p ∈ 0..NUM_PARTITIONS` with
/// explicit direct and 2-pass `16 -> 16` row thresholds (allowing deterministic
/// unit tests of the 2-pass `16 -> 16` radix path).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if memory reservation, distinct dedup, key
/// decoding, or batch construction fails.
#[cfg(test)]
pub(crate) fn execute_merge_partition_with_thresholds<K: GroupKey>(
    inp: PartitionInput<K>,
    ctx: &MergeContext<'_>,
    tracked: &mut TrackedReservation,
    direct_threshold: usize,
    two_level_threshold: usize,
    key_sort_val: &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
    decode_keys: &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
) -> DataFusionResult<Vec<RecordBatch>> {
    execute_merge_partition_with_all_thresholds(
        inp,
        ctx,
        tracked,
        (
            direct_threshold,
            MERGE_LEAF_128_THRESHOLD,
            two_level_threshold,
        ),
        key_sort_val,
        decode_keys,
    )
}

/// Executes the merge stage over one partition with explicit `(direct, leaf_128,
/// two_level)` row thresholds for deterministic unit tests of the 128-leaf and
/// 2-pass `16 -> 16` radix paths.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if memory reservation, distinct dedup, key
/// decoding, or batch construction fails.
#[cfg(test)]
pub(crate) fn execute_merge_partition_with_all_thresholds<K: GroupKey>(
    inp: PartitionInput<K>,
    ctx: &MergeContext<'_>,
    tracked: &mut TrackedReservation,
    thresholds_tuple: (usize, usize, usize),
    key_sort_val: &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
    decode_keys: &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
) -> DataFusionResult<Vec<RecordBatch>> {
    let mut scratch = MergeScratch::<K>::new(ctx.aggs.len());
    tracked.sync_exact(scratch.allocated_bytes())?;
    let thresholds = MergeThresholds {
        direct: thresholds_tuple.0,
        leaf_128: thresholds_tuple.1,
        two_level: thresholds_tuple.2,
    };
    let res = execute_merge_partition_inner(
        inp,
        ctx,
        thresholds,
        tracked,
        &mut scratch,
        key_sort_val,
        decode_keys,
    );
    drop(scratch);
    tracked.sync_exact(0)?;
    res
}

/// Core merge partition execution sharing `scratch` across all partitions
/// owned by a single output-partition worker.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if memory reservation, distinct dedup, key
/// decoding, or batch construction fails.
fn execute_merge_partition_inner<K: GroupKey>(
    mut inp: PartitionInput<K>,
    ctx: &MergeContext<'_>,
    thresholds: MergeThresholds,
    tracked: &mut TrackedReservation,
    scratch: &mut MergeScratch<K>,
    key_sort_val: &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
    decode_keys: &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
) -> DataFusionResult<Vec<RecordBatch>> {
    let MergeContext {
        aggs,
        scatter_spec,
        mode,
        having,
        store,
        hasher,
        output_schema,
        memory_pool,
        ingest_res,
        ..
    } = *ctx;
    let total_rows: usize = inp.flushed.iter().map(|f| f.keys.len()).sum::<usize>()
        + inp.scattered.iter().map(|s| s.keys.len()).sum::<usize>();
    if total_rows == 0 && inp.distinct.is_empty() && inp.null_acc.is_none() {
        return Ok(Vec::new());
    }

    // Finalize optional single-column `NULL` side accumulator (partition 0 only).
    let null_group: Option<Vec<AccSlot>> = if let Some(mut null_accs) = inp.null_acc.take() {
        for (agg_idx, dchunks) in inp.null_distinct.drain(..) {
            let mut uniq = 0u64;
            dchunks.dedup(store, hasher, memory_pool, Some(ingest_res), |(), delta| {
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
    if total_rows <= thresholds.direct {
        let mut table = MergeTable::with_capacity(total_rows.min(16_384), aggs);
        let scratch_bytes = scratch.allocated_bytes();
        tracked.sync(table.allocated_bytes().saturating_add(scratch_bytes))?;
        table.merge_chunks(
            inp.flushed,
            inp.scattered,
            ctx,
            tracked,
            scratch_bytes,
            true,
        )?;
        table.apply_distinct(inp.distinct, ctx, tracked, scratch_bytes, true)?;
        let base_bytes = table.allocated_bytes().saturating_add(scratch_bytes);
        let res = table.emit_results(
            null_group,
            ctx,
            tracked,
            base_bytes,
            key_sort_val,
            decode_keys,
        );
        tracked.sync_exact(scratch.allocated_bytes())?;
        return res;
    }

    // Shared state for 1-pass (64/32) and 2-pass (16 -> 16) radix paths.
    let mut executor = LeafBucketExecutor::<K>::new(ctx);

    if let Some(null_accs) = null_group {
        if let Some(heap) = executor.topk_heap.as_mut() {
            heap.push_candidate(
                None,
                &null_accs,
                |ci| key_sort_val(None, ci),
                store,
                tracked,
                scratch.allocated_bytes(),
            )?;
        } else {
            let key_arrays = decode_keys(&[None])?;
            let mut batches =
                build_output_batches(output_schema, key_arrays, aggs, mode, &null_accs, 1, store)?;
            executor.out_batches.append(&mut batches);
        }
    }

    let has_rle = inp.scattered.iter().any(|s| !s.run_lens.is_empty());
    let use_flat_slab = scatter_spec.cols.is_empty() && !has_rle && size_of::<K>() <= 16;
    let use_two_level =
        total_rows > thresholds.two_level || (use_flat_slab && total_rows > thresholds.leaf_128);
    if use_two_level && use_flat_slab {
        // 2-level non-RLE narrow fixed-key flat-slab radix split (`16 -> 8` = 128 leaves
        // above `thresholds.leaf_128`, or `16 -> 16` = 256 leaves above `thresholds.two_level`):
        // each pass touches <= 16 streams (100% L1 DTLB resident) with 1 contiguous slab.
        let pass2_fanout = if total_rows > thresholds.two_level {
            MERGE_TWO_LEVEL_FANOUT
        } else {
            MERGE_TWO_LEVEL_128_PASS2_FANOUT
        };
        let topk_init = executor.topk_bytes();
        let mut mid = scatter_into_flat_slab(
            RadixScatterInput {
                flushed: inp.flushed,
                scattered: inp.scattered,
                distinct: inp.distinct,
                spec: RadixSplitSpec {
                    num_buckets: MERGE_TWO_LEVEL_FANOUT,
                    shift: MERGE_RADIX_SHIFT,
                },
                base_bytes: topk_init.saturating_add(scratch.allocated_bytes()),
                release_ingest: true,
            },
            ctx,
            tracked,
        )?;
        let mut mid_retained = mid.total_bytes;
        for m in 0..MERGE_TWO_LEVEL_FANOUT {
            let mid_fl = std::mem::replace(
                &mut mid.flushed[m],
                FlushedPart {
                    keys: Vec::new(),
                    accs: Vec::new(),
                },
            );
            let mid_dist = std::mem::take(&mut mid.distinct[m]);
            let mid_sc = mid.slab.bucket(m);
            let mid_fl_bytes = mid_fl.allocated_bytes();
            let mid_dist_bytes: usize = mid_dist.iter().map(|(_, d, _)| d.allocated_bytes()).sum();
            if mid_fl.keys.is_empty() && mid_sc.is_empty() && mid_dist.is_empty() {
                mid_retained =
                    mid_retained.saturating_sub(mid_fl_bytes.saturating_add(mid_dist_bytes));
                continue;
            }
            let topk_bytes = executor.topk_bytes();
            let pass2_base = mid_retained
                .saturating_add(executor.table.allocated_bytes())
                .saturating_add(scratch.allocated_bytes())
                .saturating_add(topk_bytes);
            let mut leaf = scatter_slice_into_flat_slab(
                Some(mid_fl),
                mid_sc,
                mid_dist,
                RadixSplitSpec {
                    num_buckets: pass2_fanout,
                    shift: MERGE_PASS2_SHIFT,
                },
                pass2_base,
                ctx,
                tracked,
            )?;
            mid_retained = mid_retained.saturating_sub(mid_fl_bytes.saturating_add(mid_dist_bytes));
            let mut leaf_retained = leaf.total_bytes;
            tracked.sync(
                mid_retained
                    .saturating_add(leaf_retained)
                    .saturating_add(executor.table.allocated_bytes())
                    .saturating_add(scratch.allocated_bytes())
                    .saturating_add(topk_bytes),
            )?;
            for (b, dist) in leaf.distinct.into_iter().enumerate() {
                let this_dist_bytes: usize = dist.iter().map(|(_, d, _)| d.allocated_bytes()).sum();
                let retained = mid_retained
                    .saturating_add(leaf_retained)
                    .saturating_add(scratch.allocated_bytes());
                executor.process_leaf(
                    (&leaf.flushed[b], leaf.slab.bucket(b), dist),
                    &mut scratch.row_scratch,
                    ctx,
                    tracked,
                    retained,
                    (key_sort_val, decode_keys),
                )?;
                leaf.flushed[b].clear();
                leaf_retained = leaf_retained.saturating_sub(this_dist_bytes);
            }
            drop(leaf.flushed);
            drop(leaf.slab);
        }
        drop(mid);
    } else if use_two_level {
        // Adaptive 2-pass `16 -> 16` columnar radix split (256 leaf buckets, 16 TLB entries/pass):
        // Pass 1 scatters by `(h >> MERGE_RADIX_SHIFT) & 15`, stream-freeing ingest chunks.
        let topk_init = executor.topk_bytes();
        let (mid_buckets, mut mid_bytes) = scatter_into_owned_buckets(
            RadixScatterInput {
                flushed: inp.flushed,
                scattered: inp.scattered,
                distinct: inp.distinct,
                spec: RadixSplitSpec {
                    num_buckets: MERGE_TWO_LEVEL_FANOUT,
                    shift: MERGE_RADIX_SHIFT,
                },
                base_bytes: topk_init,
                release_ingest: true,
            },
            ctx,
            tracked,
            scratch,
        )?;
        // Pass 2 scatters each mid-bucket by `(h >> MERGE_PASS2_SHIFT) & 15` into
        // 16 L2-resident leaf buckets, stream-freeing each mid-bucket and leaf immediately.
        for mid in mid_buckets {
            let mid_chunk_bytes = mid.allocated_bytes();
            if mid.is_empty() {
                mid_bytes = mid_bytes.saturating_sub(mid_chunk_bytes);
                continue;
            }
            let topk_bytes = executor.topk_bytes();
            let pass2_base = mid_bytes
                .saturating_add(executor.table.allocated_bytes())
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
                    spec: RadixSplitSpec {
                        num_buckets: MERGE_TWO_LEVEL_FANOUT,
                        shift: MERGE_PASS2_SHIFT,
                    },
                    base_bytes: pass2_base,
                    release_ingest: false,
                },
                ctx,
                tracked,
                scratch,
            )?;
            mid_bytes = mid_bytes.saturating_sub(mid_chunk_bytes);
            let mut outer_bytes = mid_bytes.saturating_add(leaf_bytes);
            tracked.sync(
                outer_bytes
                    .saturating_add(executor.table.allocated_bytes())
                    .saturating_add(scratch.allocated_bytes())
                    .saturating_add(topk_bytes),
            )?;
            for leaf in leaf_buckets {
                let leaf_bytes_this = leaf.allocated_bytes();
                let retained = outer_bytes.saturating_add(scratch.allocated_bytes());
                executor.process_leaf(
                    (
                        &leaf.flushed,
                        ScatteredSlice::from_scatter(&leaf.scattered),
                        leaf.distinct,
                    ),
                    &mut scratch.row_scratch,
                    ctx,
                    tracked,
                    retained,
                    (key_sort_val, decode_keys),
                )?;
                drop(leaf.flushed);
                drop(leaf.scattered);
                outer_bytes = outer_bytes.saturating_sub(leaf_bytes_this);
            }
        }
    } else if use_flat_slab {
        // 1-pass L2-resident 64-way contiguous flat-slab scatter for non-RLE
        // narrow fixed-width keys (1 allocation, zero reallocs).
        let topk_init = executor.topk_bytes();
        let mut flat = scatter_into_flat_slab(
            RadixScatterInput {
                flushed: inp.flushed,
                scattered: inp.scattered,
                distinct: inp.distinct,
                spec: RadixSplitSpec {
                    num_buckets: MERGE_SUB_BUCKETS_NARROW,
                    shift: MERGE_RADIX_SHIFT,
                },
                base_bytes: topk_init.saturating_add(scratch.allocated_bytes()),
                release_ingest: true,
            },
            ctx,
            tracked,
        )?;
        let mut flat_retained = flat.total_bytes;
        for (sb, dist) in flat.distinct.into_iter().enumerate() {
            let this_dist_bytes: usize = dist.iter().map(|(_, d, _)| d.allocated_bytes()).sum();
            let retained = flat_retained.saturating_add(scratch.allocated_bytes());
            executor.process_leaf(
                (&flat.flushed[sb], flat.slab.bucket(sb), dist),
                &mut scratch.row_scratch,
                ctx,
                tracked,
                retained,
                (key_sort_val, decode_keys),
            )?;
            flat.flushed[sb].clear();
            flat_retained = flat_retained.saturating_sub(this_dist_bytes);
        }
        drop(flat.flushed);
        drop(flat.slab);
    } else {
        // 1-pass L2-resident 64/32-way columnar sub-buckets reusing `scratch.sb_flushed`
        // and `scratch.sb_scattered` across partitions (capped at 64 for L1 DTLB residency).
        let num_sb = if scatter_spec.num_cols() <= 2 {
            MERGE_SUB_BUCKETS_NARROW
        } else {
            MERGE_SUB_BUCKETS_WIDE
        };
        scratch.prepare_sb_buffers(num_sb, scatter_spec);
        let topk_init = executor.topk_bytes();
        let row_scratch_bytes = scratch
            .row_scratch
            .capacity()
            .saturating_mul(size_of::<AccSlot>());
        let (sb_distinct, _sb_bytes) = scatter_into_radix_buckets_in_place(
            RadixScatterInput {
                flushed: inp.flushed,
                scattered: inp.scattered,
                distinct: inp.distinct,
                spec: RadixSplitSpec {
                    num_buckets: num_sb,
                    shift: MERGE_RADIX_SHIFT,
                },
                base_bytes: topk_init.saturating_add(row_scratch_bytes),
                release_ingest: true,
            },
            RadixScatterDst {
                flushed: &mut scratch.sb_flushed,
                scattered: &mut scratch.sb_scattered,
                indices: &mut scratch.sb_indices,
            },
            ctx,
            tracked,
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
            let sp = ScatteredSlice::from_scatter(&scratch.sb_scattered[sb]);
            executor.process_leaf(
                (fl, sp, dist),
                &mut scratch.row_scratch,
                ctx,
                tracked,
                retained,
                (key_sort_val, decode_keys),
            )?;
            scratch.sb_flushed[sb].clear();
            scratch.sb_scattered[sb].clear();
            dist_bytes = dist_bytes.saturating_sub(this_dist_bytes);
        }
    }

    if let Some(heap) = executor.topk_heap {
        tracked.sync_exact(
            heap.allocated_bytes()
                .saturating_add(scratch.allocated_bytes()),
        )?;
        let (top_keys, top_accs) = heap.finish();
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
    Ok(executor.out_batches)
}
