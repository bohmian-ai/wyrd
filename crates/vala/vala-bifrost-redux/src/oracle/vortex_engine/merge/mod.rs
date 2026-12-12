//! Output-partition merge stage of the bounded source-run fold aggregation engine.
//!
//! For each radix partition `p ∈ 0..NUM_PARTITIONS` (executed in parallel across
//! output partitions):
//! - Folds read-only ingest [`FlushedPart`] and [`PartitionScatter`] source runs
//!   directly into one bounded L2-resident [`MergeTable`] via [`SubSplitFilter`]
//!   without allocating or scattering destination key slabs.
//! - On bounded group-capacity overflow, refines [`SubSplitFilter`] 8-way (`+3`
//!   hash bits per level) and rereads the same source runs per child slice.
//! - Polls query cancellation across source-run scans and recursive subdivisions,
//!   supports pushed-down `HAVING` and [`StreamingTopK`], and maintains exact
//!   [`TrackedReservation`] accounting.

#[cfg(test)]
mod radix;
mod table;

use std::sync::{Arc, Mutex};

use arrow::array::ArrayRef;
use arrow::datatypes::SchemaRef;
use arrow::record_batch::RecordBatch;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
use tokio_util::sync::CancellationToken;

use self::table::MergeScratch;
pub(crate) use self::table::MergeTable;
use super::agg_state::{AccSlot, AggKind, AggregateOutputMode, InlineFastPlan, ScatterSpec};
use super::german_str::{BYTE_HASHER_SEED, GermanStr, StrStore, table_hash};
use super::having::{HavingPredicate, matches_all_having};
use super::key_layout::{FixedPlusStrOutputSlot, GroupKey};
use super::memory::{IngestReservationPool, TrackedReservation};
use super::output::build_output_batches;
use super::partitions::{
    FixedPlusStrPartitions, FlushedPart, IngestOutput, IngestPartitions, NUM_PARTITIONS,
    PartitionInput, PartitionScatter, PartitionSlot, SubSplitFilter,
    record_direct_source_fold_pass,
};
use super::top_k::{BorrowedSortVal, StreamingTopK, TopKSpec};
use super::unordered_limit::emit_locked_results;
use crate::oracle::memory::pool_owner_region_bytes;

/// Bit shift past ingest's `NUM_PARTITIONS` radix bits (`log2(32) = 5`).
const MERGE_RADIX_SHIFT: u32 = NUM_PARTITIONS.trailing_zeros();

/// Derives the exact largest group capacity whose [`MergeTable`] footprint
/// (`FlatTagTable` + keys + optional hashes + packed accumulator words) fits
/// within `region_bytes`, using [`MergeTable::estimate_capacity_bytes`].
///
/// Returns `None` when even a single group cannot fit within `region_bytes`.
#[inline]
#[must_use]
fn owner_region_max_groups<K: GroupKey>(aggs: &[AggKind], region_bytes: usize) -> Option<usize> {
    if MergeTable::<K>::estimate_capacity_bytes(1, aggs) > region_bytes {
        return None;
    }
    let mut lo = 1usize;
    let min_entry_bytes = size_of::<K>().max(1);
    let mut hi = (region_bytes / min_entry_bytes).max(1);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if MergeTable::<K>::estimate_capacity_bytes(mid, aggs) <= region_bytes {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    Some(lo)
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
    /// Ingest reservation pool shrunk as merge drains worker chunks.
    pub(crate) ingest_res: &'a IngestReservationPool,
}

/// Request parameters for executing one output partition's merge.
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
#[cfg(test)]
pub(crate) fn aggregate_output_partition(
    req: MergeRunRequest<'_>,
) -> DataFusionResult<Vec<RecordBatch>> {
    aggregate_output_partition_with_cancel(req, None)
}

/// Executes the merge stage for one output partition `req.out_part` over its
/// assigned radix partitions while polling `cancel` across direct source-run
/// fold scans and recursive split subdivisions.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if cancellation fires, or if decoding, memory
/// reservation, lock acquisition, or batch creation fails.
pub(crate) fn aggregate_output_partition_with_cancel(
    req: MergeRunRequest<'_>,
    cancel: Option<&CancellationToken>,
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
        ingest_res: &ingest.ingest_reservations,
    };

    let owner_region_bytes = pool_owner_region_bytes(memory_pool, num_out_parts);
    let part_indices: Vec<usize> = (0..NUM_PARTITIONS)
        .filter(|p| p % num_out_parts == out_part)
        .collect();

    match &ingest.data {
        IngestPartitions::Empty { accs } => {
            if out_part != 0 {
                return Ok(Vec::new());
            }
            if ingest.total_rows == 0 && mode == AggregateOutputMode::Partial {
                return Ok(Vec::new());
            }
            if !matches_all_having(having, accs, aggs) {
                return Ok(Vec::new());
            }
            build_output_batches(output_schema, Vec::new(), aggs, mode, accs, 1, &store)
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
            (&part_indices, owner_region_bytes),
            &ctx,
            &mut tracked,
            cancel,
            |k_opt, ci| match k_opt {
                Some(k) => schema.borrowed_sort_val(u128::from(k), ci),
                None => null_fixed_borrowed_sort_val(&schema.cols[ci].data_type),
            },
            |ks| Ok(schema.decode_u32_keys_opt(ks)),
        ),
        IngestPartitions::FixedU64 { schema, parts } => run_merge_parts(
            parts,
            (&part_indices, owner_region_bytes),
            &ctx,
            &mut tracked,
            cancel,
            |k_opt, ci| match k_opt {
                Some(k) => schema.borrowed_sort_val(u128::from(k), ci),
                None => null_fixed_borrowed_sort_val(&schema.cols[ci].data_type),
            },
            |ks| Ok(schema.decode_u64_keys_opt(ks)),
        ),
        IngestPartitions::FixedU128 { schema, parts } => run_merge_parts(
            parts,
            (&part_indices, owner_region_bytes),
            &ctx,
            &mut tracked,
            cancel,
            |k_opt, ci| match k_opt {
                Some(k) => schema.borrowed_sort_val(k, ci),
                None => null_fixed_borrowed_sort_val(&schema.cols[ci].data_type),
            },
            |ks| Ok(schema.decode_u128_keys_opt(ks)),
        ),
        IngestPartitions::GermanStr { schema, parts } => run_merge_parts(
            parts,
            (&part_indices, owner_region_bytes),
            &ctx,
            &mut tracked,
            cancel,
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
            (&part_indices, owner_region_bytes),
            &ctx,
            &mut tracked,
            cancel,
            |k_opt, _| BorrowedSortVal::German(k_opt.map_or(GermanStr::NULL, |k| k.str)),
            |ks| {
                let raw: Vec<GermanStr> = ks
                    .iter()
                    .map(|h| h.map_or(GermanStr::NULL, |v| v.str))
                    .collect();
                schema.decode_keys(&raw, &store)
            },
        ),
        IngestPartitions::FixedPlusStr { schema, lanes } => match lanes {
            FixedPlusStrPartitions::U64 { main, empty_str } => {
                let mut all_batches = run_merge_parts(
                    main,
                    (&part_indices, owner_region_bytes),
                    &ctx,
                    &mut tracked,
                    cancel,
                    |k_opt, ci| {
                        let k = k_opt.expect("FixedPlusStr main never uses null side");
                        match schema.output_order[ci] {
                            FixedPlusStrOutputSlot::Fixed(fi) => schema
                                .fixed_schema
                                .borrowed_sort_val(u128::from(k.fixed), fi),
                            FixedPlusStrOutputSlot::Str => BorrowedSortVal::German(k.str),
                        }
                    },
                    |ks| {
                        let fk: Vec<u128> = ks
                            .iter()
                            .map(|k| u128::from(k.expect("non-null").fixed))
                            .collect();
                        let sk: Vec<GermanStr> =
                            ks.iter().map(|k| k.expect("non-null").str).collect();
                        schema.decode_keys(&fk, &sk, &store)
                    },
                )?;
                let mut empty_batches = run_merge_parts(
                    empty_str,
                    (&part_indices, owner_region_bytes),
                    &ctx,
                    &mut tracked,
                    cancel,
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
                )?;
                all_batches.append(&mut empty_batches);
                Ok(all_batches)
            }
            FixedPlusStrPartitions::U128 { main, empty_str } => {
                let mut all_batches = run_merge_parts(
                    main,
                    (&part_indices, owner_region_bytes),
                    &ctx,
                    &mut tracked,
                    cancel,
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
                let mut empty_batches = run_merge_parts(
                    empty_str,
                    (&part_indices, owner_region_bytes),
                    &ctx,
                    &mut tracked,
                    cancel,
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
                )?;
                all_batches.append(&mut empty_batches);
                Ok(all_batches)
            }
        },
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

/// Runs the bounded source-run fold merge stage across all `part_indices` owned
/// by one output partition, reusing one [`MergeScratch`] and one [`MergeTable`]
/// across partitions to eliminate allocator churn.
fn run_merge_parts<K: GroupKey>(
    parts: &[PartitionSlot<K>; NUM_PARTITIONS],
    part_slice: (&[usize], usize),
    ctx: &MergeContext<'_>,
    tracked: &mut TrackedReservation,
    cancel: Option<&CancellationToken>,
    key_sort_val: impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
    decode_keys: impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
) -> DataFusionResult<Vec<RecordBatch>> {
    let (part_indices, owner_region_bytes) = part_slice;
    let mut out = Vec::new();
    let mut scratch = MergeScratch::new(ctx.aggs.len());
    let mut reusable_table = MergeTable::<K>::new(ctx.aggs);
    let max_groups = owner_region_max_groups::<K>(ctx.aggs, owner_region_bytes).ok_or_else(|| {
        DataFusionError::ResourcesExhausted(format!(
            "partition merge owner region ({owner_region_bytes} bytes) cannot fit a single group"
        ))
    })?;
    tracked.sync_exact(scratch.allocated_bytes())?;
    for &p in part_indices {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        if let Some(inp) = take_slot(&parts[p])? {
            let mut batches = execute_merge_partition_inner(
                inp,
                ctx,
                tracked,
                MergeWorkerState {
                    scratch: &mut scratch,
                    reusable_table: &mut reusable_table,
                    max_groups,
                    cancel,
                },
                (&key_sort_val, &decode_keys),
            )?;
            out.append(&mut batches);
        }
    }
    drop(reusable_table);
    drop(scratch);
    tracked.sync_exact(0)?;
    Ok(out)
}

/// Retained per-partition fold executor borrowing the worker's reusable
/// [`MergeTable`] and owning the optional [`StreamingTopK`] heap and output batches.
struct LeafBucketExecutor<'a, 't, K: GroupKey> {
    /// Reusable L2-resident hash table cleared per leaf fold and retained across partitions.
    table: &'t mut MergeTable<K>,
    /// Optional local Top-K selector fed across all leaf folds.
    topk_heap: Option<StreamingTopK<'a, Option<K>>>,
    /// Accumulated output batches when Top-K is inactive.
    out_batches: Vec<RecordBatch>,
    /// Exact Arrow array memory bytes retained across `out_batches`.
    out_batches_bytes: usize,
}

impl<'a, 't, K: GroupKey> LeafBucketExecutor<'a, 't, K> {
    /// Creates a new [`LeafBucketExecutor`] borrowing `table` for `ctx`,
    /// pre-admitting any initial [`StreamingTopK`] heap capacity against
    /// `tracked` before allocating.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving initial
    /// Top-K heap capacity exceeds the task memory pool limit.
    fn try_new(
        ctx: &MergeContext<'a>,
        table: &'t mut MergeTable<K>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<Self> {
        let topk_heap = ctx
            .top_k
            .map(|spec| {
                StreamingTopK::<Option<K>>::try_new(
                    spec,
                    ctx.num_key_cols,
                    ctx.aggs,
                    tracked,
                    base_bytes,
                )
            })
            .transpose()?;
        Ok(Self {
            table,
            topk_heap,
            out_batches: Vec::new(),
            out_batches_bytes: 0,
        })
    }

    /// Returns heap bytes currently retained by [`Self::topk_heap`] plus
    /// emitted non-Top-K output batches.
    #[inline]
    fn topk_bytes(&self) -> usize {
        self.topk_heap
            .as_ref()
            .map_or(0, StreamingTopK::allocated_bytes)
            .saturating_add(self.out_batches_bytes)
    }

    /// Emits all groups currently populated in [`Self::table`] into
    /// [`Self::topk_heap`] or [`Self::out_batches`], enforcing pushed-down
    /// `HAVING` predicates, Top-K primary-word gating, pre-admission of output
    /// scratch, and cancellation polling.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation, or a
    /// [`DataFusionError`] if memory reservation, key decoding, or batch
    /// construction fails.
    fn emit_current_table(
        &mut self,
        row_scratch: &mut Vec<AccSlot>,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        retained_bytes: usize,
        cancel: Option<&CancellationToken>,
        callbacks: (
            &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
            &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
        ),
    ) -> DataFusionResult<()> {
        let (key_sort_val, decode_keys) = callbacks;
        let MergeContext {
            aggs,
            mode,
            having,
            store,
            output_schema,
            ..
        } = *ctx;
        let merge_table_base = retained_bytes
            .saturating_add(self.table.allocated_bytes())
            .saturating_add(self.out_batches_bytes);
        let stride = self.table.word_layout.stride;
        if let Some(heap) = self.topk_heap.as_mut() {
            let mut primary_gate = heap.primary_word_threshold();
            for (gi, &k) in self.table.keys.iter().enumerate() {
                if gi.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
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
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let num_groups = self.table.keys.len();
            let est_unpacked = num_groups
                .saturating_mul(size_of::<Option<K>>())
                .saturating_add(
                    num_groups
                        .saturating_mul(aggs.len())
                        .saturating_mul(size_of::<AccSlot>()),
                );
            tracked.sync(merge_table_base.saturating_add(est_unpacked))?;
            let mut opt_keys: Vec<Option<K>> = Vec::with_capacity(num_groups);
            let mut unpacked: Vec<AccSlot> =
                Vec::with_capacity(num_groups.saturating_mul(aggs.len()));
            for (gi, &k) in self.table.keys.iter().enumerate() {
                if gi.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                opt_keys.push(Some(k));
                let gw = if stride > 0 {
                    &self.table.acc_words[gi * stride..(gi + 1) * stride]
                } else {
                    &[]
                };
                self.table.word_layout.unpack_group(gw, aggs, row_scratch);
                unpacked.extend_from_slice(row_scratch);
            }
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
            let added_batch_bytes: usize =
                batches.iter().map(RecordBatch::get_array_memory_size).sum();
            self.out_batches_bytes = self.out_batches_bytes.saturating_add(added_batch_bytes);
            self.out_batches.append(&mut batches);
            drop(opt_keys);
            drop(unpacked);
            tracked.sync(merge_table_base.saturating_add(added_batch_bytes))?;
        } else {
            let num_groups = self.table.keys.len();
            let worst_kept_bytes = num_groups
                .saturating_mul(size_of::<Option<K>>())
                .saturating_add(
                    num_groups
                        .saturating_mul(aggs.len())
                        .saturating_mul(size_of::<AccSlot>()),
                );
            tracked.sync(merge_table_base.saturating_add(worst_kept_bytes))?;
            let mut kept_keys: Vec<Option<K>> = Vec::with_capacity(num_groups);
            let mut kept_accs: Vec<AccSlot> =
                Vec::with_capacity(num_groups.saturating_mul(aggs.len()));
            for (gi, &k) in self.table.keys.iter().enumerate() {
                if gi.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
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
            let mut added_batch_bytes = 0usize;
            if !kept_keys.is_empty() {
                let kept_count = kept_keys.len();
                let key_arrays = decode_keys(&kept_keys)?;
                let mut batches = build_output_batches(
                    output_schema,
                    key_arrays,
                    aggs,
                    mode,
                    &kept_accs,
                    kept_count,
                    store,
                )?;
                added_batch_bytes = batches.iter().map(RecordBatch::get_array_memory_size).sum();
                self.out_batches_bytes = self.out_batches_bytes.saturating_add(added_batch_bytes);
                self.out_batches.append(&mut batches);
            }
            drop(kept_keys);
            drop(kept_accs);
            tracked.sync(merge_table_base.saturating_add(added_batch_bytes))?;
        }
        Ok(())
    }
}

/// Probes or inserts `pure_k` (with canonical hash `h`) into `table` without
/// exceeding `max_groups`, returning `Ok(None)` on bounded capacity overflow
/// before mutating or allocating.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new group
/// within budget exceeds `tracked`.
///
/// # Panics
///
/// Panics if the number of distinct groups in `table` exceeds `u32::MAX`.
#[inline]
fn try_probe_or_insert_bounded<K: GroupKey>(
    table: &mut MergeTable<K>,
    pure_k: K,
    h: u64,
    max_groups: usize,
    ctx: &MergeContext<'_>,
    tracked: &mut TrackedReservation,
    base_bytes: usize,
) -> DataFusionResult<Option<usize>> {
    if table.keys.len() >= max_groups {
        let th = table_hash(h);
        let keys_ref: &[K] = &table.keys;
        let hashes_ref: &[u64] = &table.hashes;
        let found = if K::CHEAP_REHASH {
            table.table.find(th, |&slot| {
                keys_ref[slot as usize].eq_key(pure_k, ctx.store)
            })
        } else {
            table.table.find(th, |&slot| {
                let s = slot as usize;
                hashes_ref[s] == h && keys_ref[s].eq_key(pure_k, ctx.store)
            })
        };
        return Ok(found.map(|&slot| slot as usize));
    }
    let (slot, _inserted) = table.try_probe_or_insert(
        pure_k,
        h,
        ctx.aggs,
        ctx.store,
        ctx.hasher,
        (tracked, base_bytes),
    )?;
    Ok(Some(slot))
}

/// Reusable worker-owned scratch, bounded merge table, group cap, and
/// cancellation token threaded across partition merges.
struct MergeWorkerState<'a, K: GroupKey> {
    /// Reusable per-worker row-unpacking scratch.
    scratch: &'a mut MergeScratch,
    /// Reusable bounded merge hash table.
    reusable_table: &'a mut MergeTable<K>,
    /// Bounded group cap per fold pass before 8-way [`SubSplitFilter`] refinement.
    max_groups: usize,
    /// Optional query cancellation token polled across source-run scans and
    /// recursive split subdivisions.
    cancel: Option<&'a CancellationToken>,
}

/// Folds source `inp_flushed` and `inp_scattered` chunks (both zero-column and
/// non-zero-column aggregate specs) matching `split` directly into
/// `executor.table` (bounded to `max_groups`), refining `split` 8-way and
/// rereading the same source runs on overflow without allocating or scattering
/// destination key slabs.
///
/// Polls `cancel` at entry, every 4,096 scanned source records, and before each
/// recursive subdivision. Returns [`DataFusionError::ResourcesExhausted`] if
/// hash bits are exhausted without fitting within `max_groups`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation,
/// [`DataFusionError::ResourcesExhausted`] on memory-pool or hash-bit
/// exhaustion, or a [`DataFusionError`] if key decoding or output batch
/// construction fails.
fn fold_source_runs_subsplit<K: GroupKey>(
    sources: (&[FlushedPart<K>], &[PartitionScatter<K>]),
    split_and_cap: (SubSplitFilter, usize, Option<&CancellationToken>),
    executor: &mut LeafBucketExecutor<'_, '_, K>,
    row_scratch: &mut Vec<AccSlot>,
    ctx: &MergeContext<'_>,
    accounting: (&mut TrackedReservation, usize),
    callbacks: (
        &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
        &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
    ),
) -> DataFusionResult<()> {
    let (inp_flushed, inp_scattered) = sources;
    let (split, max_groups, cancel) = split_and_cap;
    let (tracked, retained_bytes) = accounting;
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let MergeContext {
        aggs,
        scatter_spec,
        store,
        hasher,
        ..
    } = *ctx;
    let num_aggs = aggs.len();
    let key_mask = scatter_spec.key_mask();

    executor.table.clear();
    let topk_bytes = executor.topk_bytes();
    let merge_base = retained_bytes.saturating_add(topk_bytes);
    if executor.table.table.allocation_size() == 0 {
        let total_source_rows: usize = inp_flushed.iter().map(|f| f.keys.len()).sum::<usize>()
            + inp_scattered.iter().map(|s| s.keys.len()).sum::<usize>();
        let init_cap = total_source_rows.min(max_groups).max(1);
        let _ = executor
            .table
            .try_reserve_initial(init_cap, aggs, tracked, merge_base);
    }

    let stride = executor.table.word_layout.stride;
    let mut overflowed = false;
    let mut scanned = 0usize;

    'flushed: for chunk in inp_flushed {
        for (i, &k) in chunk.keys.iter().enumerate() {
            if scanned.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            scanned = scanned.wrapping_add(1);
            let pure_k = k.mask_key(key_mask);
            let h = pure_k.hash_key(store, hasher);
            if !split.matches(h) {
                continue;
            }
            let Some(slot) = try_probe_or_insert_bounded(
                executor.table,
                pure_k,
                h,
                max_groups,
                ctx,
                tracked,
                merge_base,
            )?
            else {
                overflowed = true;
                break 'flushed;
            };
            if num_aggs > 0 {
                let gw = &mut executor.table.acc_words[slot * stride..(slot + 1) * stride];
                let src_base = i * num_aggs;
                for (ai, kind) in aggs.iter().enumerate() {
                    executor.table.word_layout.merge_slot(
                        gw,
                        ai,
                        kind,
                        chunk.accs[src_base + ai],
                        store,
                    );
                }
            }
        }
    }

    if !overflowed {
        if let Some(inline) = &scatter_spec.inline_payload {
            let agg_to_col = &scatter_spec.agg_to_col;
            'inline_scan: for sp in inp_scattered {
                for &k in &sp.keys {
                    if scanned.is_multiple_of(4_096)
                        && cancel.is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    scanned = scanned.wrapping_add(1);
                    let pure_k = k.mask_key(inline.key_mask);
                    let h = pure_k.hash_key(store, hasher);
                    if !split.matches(h) {
                        continue;
                    }
                    let Some(slot) = try_probe_or_insert_bounded(
                        executor.table,
                        pure_k,
                        h,
                        max_groups,
                        ctx,
                        tracked,
                        merge_base,
                    )?
                    else {
                        overflowed = true;
                        break 'inline_scan;
                    };
                    let gw = &mut executor.table.acc_words[slot * stride..(slot + 1) * stride];
                    let raw = k.as_u128_raw();
                    match inline.fast_plan {
                        InlineFastPlan::CountStarSumI64Avg {
                            count_off,
                            sum_off,
                            sum_shift,
                            sum_kind,
                            avg_sum_off,
                            avg_shift,
                            avg_kind,
                        } => {
                            gw[count_off] = gw[count_off].wrapping_add(1);
                            let sv = sum_kind.extract_i64(raw, sum_shift);
                            gw[sum_off] =
                                gw[sum_off].cast_signed().wrapping_add(sv).cast_unsigned();
                            gw[sum_off + 1] = 1;
                            let av = avg_kind.extract_f64(raw, avg_shift);
                            gw[avg_sum_off] = (f64::from_bits(gw[avg_sum_off]) + av).to_bits();
                        }
                        InlineFastPlan::CountStarSumI64 {
                            count_off,
                            sum_off,
                            sum_shift,
                            sum_kind,
                        } => {
                            gw[count_off] = gw[count_off].wrapping_add(1);
                            let sv = sum_kind.extract_i64(raw, sum_shift);
                            gw[sum_off] =
                                gw[sum_off].cast_signed().wrapping_add(sv).cast_unsigned();
                            gw[sum_off + 1] = 1;
                        }
                        InlineFastPlan::CountStarAvg {
                            count_off,
                            avg_sum_off,
                            avg_shift,
                            avg_kind,
                        } => {
                            gw[count_off] = gw[count_off].wrapping_add(1);
                            let av = avg_kind.extract_f64(raw, avg_shift);
                            gw[avg_sum_off] = (f64::from_bits(gw[avg_sum_off]) + av).to_bits();
                        }
                        InlineFastPlan::SumI64Only {
                            sum_off,
                            sum_shift,
                            sum_kind,
                        } => {
                            let sv = sum_kind.extract_i64(raw, sum_shift);
                            gw[sum_off] =
                                gw[sum_off].cast_signed().wrapping_add(sv).cast_unsigned();
                            gw[sum_off + 1] = 1;
                        }
                        InlineFastPlan::Generic => {
                            if num_aggs > 0 {
                                inline.update_group_words_generic(
                                    gw,
                                    raw,
                                    aggs,
                                    agg_to_col,
                                    &executor.table.word_layout,
                                );
                            }
                        }
                    }
                }
            }
        } else if num_aggs == 1 && matches!(aggs[0], AggKind::CountStar) {
            'count_star_scan: for sp in inp_scattered {
                let has_rle = !sp.run_lens.is_empty();
                for (i, &k) in sp.keys.iter().enumerate() {
                    if scanned.is_multiple_of(4_096)
                        && cancel.is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    scanned = scanned.wrapping_add(1);
                    let h = k.hash_key(store, hasher);
                    if !split.matches(h) {
                        continue;
                    }
                    let Some(slot) = try_probe_or_insert_bounded(
                        executor.table,
                        k,
                        h,
                        max_groups,
                        ctx,
                        tracked,
                        merge_base,
                    )?
                    else {
                        overflowed = true;
                        break 'count_star_scan;
                    };
                    let rl = if has_rle {
                        u64::from(sp.run_lens[i])
                    } else {
                        1
                    };
                    executor.table.acc_words[slot] =
                        executor.table.acc_words[slot].wrapping_add(rl);
                }
            }
        } else {
            'generic_scan: for sp in inp_scattered {
                let has_rle = !sp.run_lens.is_empty();
                for (i, &k) in sp.keys.iter().enumerate() {
                    if scanned.is_multiple_of(4_096)
                        && cancel.is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    scanned = scanned.wrapping_add(1);
                    let h = k.hash_key(store, hasher);
                    if !split.matches(h) {
                        continue;
                    }
                    let Some(slot) = try_probe_or_insert_bounded(
                        executor.table,
                        k,
                        h,
                        max_groups,
                        ctx,
                        tracked,
                        merge_base,
                    )?
                    else {
                        overflowed = true;
                        break 'generic_scan;
                    };
                    if num_aggs > 0 {
                        let rl = if has_rle {
                            u64::from(sp.run_lens[i])
                        } else {
                            1
                        };
                        let gw = &mut executor.table.acc_words[slot * stride..(slot + 1) * stride];
                        for (ai, kind) in aggs.iter().enumerate() {
                            let col = scatter_spec.agg_to_col[ai].map(|ci| &sp.cols[ci]);
                            executor.table.word_layout.update_from_scatter(
                                gw,
                                ai,
                                kind,
                                col,
                                (i, rl),
                                store,
                            );
                        }
                    }
                }
            }
        }
    }

    if overflowed {
        if !split.can_refine() {
            return Err(DataFusionError::ResourcesExhausted(
                "partition merge direct source-run fold exhausted hash bits within bounded group capacity"
                    .to_owned(),
            ));
        }
        record_direct_source_fold_pass(true);
        for sub in 0..8u64 {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            fold_source_runs_subsplit(
                sources,
                (split.refine_child(sub), max_groups, cancel),
                executor,
                row_scratch,
                ctx,
                (tracked, retained_bytes),
                callbacks,
            )?;
        }
        return Ok(());
    }

    record_direct_source_fold_pass(false);
    let merge_table_base = retained_bytes.saturating_add(executor.table.allocated_bytes());
    tracked.sync(merge_table_base.saturating_add(topk_bytes))?;
    if !executor.table.keys.is_empty() {
        executor.emit_current_table(
            row_scratch,
            ctx,
            tracked,
            retained_bytes,
            cancel,
            callbacks,
        )?;
    }
    Ok(())
}

/// Executes the single bounded source-run fold merge engine over one partition
/// `inp` with explicit bounded `max_groups` cap for deterministic subdivision
/// tests.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if cancellation fires, or if memory
/// reservation, key decoding, or batch construction fails.
#[cfg(test)]
pub(crate) fn execute_merge_partition_with_max_groups<K: GroupKey>(
    inp: PartitionInput<K>,
    ctx: &MergeContext<'_>,
    tracked: &mut TrackedReservation,
    max_groups: usize,
    key_sort_val: &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
    decode_keys: &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
) -> DataFusionResult<Vec<RecordBatch>> {
    let mut scratch = MergeScratch::new(ctx.aggs.len());
    let mut reusable_table = MergeTable::<K>::new(ctx.aggs);
    tracked.sync_exact(scratch.allocated_bytes())?;
    let res = execute_merge_partition_inner(
        inp,
        ctx,
        tracked,
        MergeWorkerState {
            scratch: &mut scratch,
            reusable_table: &mut reusable_table,
            max_groups,
            cancel: None,
        },
        (key_sort_val, decode_keys),
    );
    drop(reusable_table);
    drop(scratch);
    if res.is_ok() {
        tracked.sync_exact(0)?;
    }
    res
}

/// Core single-engine merge partition execution folding source runs directly
/// through [`fold_source_runs_subsplit`] into `state.reusable_table` with
/// bounded owner-region capacity and 8-way [`SubSplitFilter`] subdivision on
/// overflow.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if cancellation fires, or if memory
/// reservation, key decoding, or batch construction fails.
fn execute_merge_partition_inner<K: GroupKey>(
    mut inp: PartitionInput<K>,
    ctx: &MergeContext<'_>,
    tracked: &mut TrackedReservation,
    state: MergeWorkerState<'_, K>,
    callbacks: (
        &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
        &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
    ),
) -> DataFusionResult<Vec<RecordBatch>> {
    let MergeWorkerState {
        scratch,
        reusable_table,
        max_groups,
        cancel,
    } = state;
    let (key_sort_val, decode_keys) = callbacks;
    let MergeContext {
        aggs,
        mode,
        having,
        store,
        output_schema,
        ..
    } = *ctx;
    let total_rows: usize = inp.flushed.iter().map(|f| f.keys.len()).sum::<usize>()
        + inp.scattered.iter().map(|s| s.keys.len()).sum::<usize>();
    if total_rows == 0 && inp.null_acc.is_none() {
        return Ok(Vec::new());
    }

    // Finalize optional single-column `NULL` side accumulator (partition 0 only).
    let null_group: Option<Vec<AccSlot>> = inp
        .null_acc
        .take()
        .filter(|null_accs| matches_all_having(having, null_accs, aggs));

    reusable_table.clear();
    let executor_base = scratch
        .allocated_bytes()
        .saturating_add(reusable_table.allocated_bytes());
    let mut executor =
        LeafBucketExecutor::<K>::try_new(ctx, reusable_table, tracked, executor_base)?;

    if let Some(null_accs) = null_group {
        if let Some(heap) = executor.topk_heap.as_mut() {
            heap.push_candidate(
                None,
                &null_accs,
                |ci| key_sort_val(None, ci),
                store,
                tracked,
                scratch
                    .allocated_bytes()
                    .saturating_add(executor.table.allocated_bytes()),
            )?;
        } else {
            let key_arrays = decode_keys(&[None])?;
            let mut batches =
                build_output_batches(output_schema, key_arrays, aggs, mode, &null_accs, 1, store)?;
            executor.out_batches.append(&mut batches);
        }
    }

    if total_rows > 0 {
        let retained = scratch.allocated_bytes();
        fold_source_runs_subsplit(
            (&inp.flushed, &inp.scattered),
            (SubSplitFilter::root(MERGE_RADIX_SHIFT), max_groups, cancel),
            &mut executor,
            &mut scratch.row_scratch,
            ctx,
            (tracked, retained),
            (key_sort_val, decode_keys),
        )?;
        let mut freed = 0usize;
        for chunk in inp.flushed.drain(..) {
            freed = freed.saturating_add(chunk.allocated_bytes());
            drop(chunk);
        }
        for sp in inp.scattered.drain(..) {
            freed = freed.saturating_add(sp.allocated_bytes());
            drop(sp);
        }
        ctx.ingest_res.release(freed);
    }

    let worker_end_bytes = scratch
        .allocated_bytes()
        .saturating_add(executor.table.allocated_bytes());
    if let Some(heap) = executor.topk_heap {
        tracked.sync_exact(heap.allocated_bytes().saturating_add(worker_end_bytes))?;
        let (top_keys, top_accs) = heap.finish(tracked, worker_end_bytes)?;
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
        tracked.sync_exact(worker_end_bytes)?;
        return Ok(batches);
    }
    tracked.sync_exact(worker_end_bytes)?;
    Ok(executor.out_batches)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use arrow::array::{Array as _, Float64Array, Int64Array};
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool, UnboundedMemoryPool};

    use super::*;
    use crate::oracle::vortex_engine::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
    use crate::oracle::vortex_engine::key_layout::{FixedKeySchema, KeyLayout};
    use crate::oracle::vortex_engine::top_k::{TopKSortCol, TopKSpec};

    /// Reuses one [`MergeScratch`] and one [`MergeTable`] across `partitions`
    /// using the single bounded source-run fold merge engine.
    fn execute_merge_partitions_for_test<K: GroupKey>(
        partitions: Vec<PartitionInput<K>>,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        max_groups: usize,
        key_sort_val: &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
        decode_keys: &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
    ) -> DataFusionResult<Vec<RecordBatch>> {
        let mut scratch = MergeScratch::new(ctx.aggs.len());
        let mut reusable_table = MergeTable::<K>::new(ctx.aggs);
        tracked.sync_exact(scratch.allocated_bytes())?;
        let mut out = Vec::new();
        for inp in partitions {
            let mut batches = execute_merge_partition_inner(
                inp,
                ctx,
                tracked,
                MergeWorkerState {
                    scratch: &mut scratch,
                    reusable_table: &mut reusable_table,
                    max_groups,
                    cancel: None,
                },
                (key_sort_val, decode_keys),
            )?;
            out.append(&mut batches);
        }
        drop(reusable_table);
        drop(scratch);
        tracked.sync_exact(0)?;
        Ok(out)
    }

    /// Verifies that the bounded source-run fold merge engine reuses one
    /// [`MergeTable`] and [`MergeScratch`] across multiple `u128` inline-payload
    /// partitions under forced 8-way subdivision, matches unsplit aggregate and
    /// Top-K results identically, and releases all pool reservations on normal
    /// drop and on OOM.
    #[test]
    fn source_fold_u128_reuse_aggregate_and_topk_parity() {
        let store = StrStore::new(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
        let ingest_res = IngestReservationPool::new(Vec::new());
        let key_field = Arc::new(Field::new("k", DataType::Int64, false));
        let key_cols = vec![(0usize, Arc::clone(&key_field))];
        let mut layout = KeyLayout::FixedU64(
            FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false)
                .expect("FixedU64 schema"),
        );
        let aggs = vec![
            AggKind::CountStar,
            AggKind::Sum {
                proj_col: 1,
                input_type: DataType::Int32,
                output_type: DataType::Int64,
                input_nullable: false,
            },
            AggKind::Avg {
                proj_col: 2,
                input_type: DataType::Int32,
                input_nullable: false,
            },
        ];
        let scatter_spec = ScatterSpec::build_with_inline(
            &aggs,
            &[None, Some((-100, 100)), Some((0, 4096))],
            &key_cols,
            &mut layout,
        );
        let inline = scatter_spec
            .inline_payload
            .as_ref()
            .expect("inline payload active");
        let sum_shift = inline.cols[0].fixed_col.bit_offset;
        let avg_shift = inline.cols[1].fixed_col.bit_offset;

        let output_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, false),
            Field::new("cnt", DataType::Int64, false),
            Field::new("s", DataType::Int64, true),
            Field::new("a", DataType::Float64, true),
        ]));
        let KeyLayout::FixedU128(fixed_schema) = &layout else {
            panic!("expected promoted FixedU128 layout");
        };
        let key_sort = |k_opt: Option<u128>, ci: usize| {
            fixed_schema.borrowed_sort_val(k_opt.expect("non-null key"), ci)
        };
        let decode_keys = |ks: &[Option<u128>]| Ok(fixed_schema.decode_u128_keys_opt(ks));

        let make_partition = |seed: usize, rows: usize| -> PartitionInput<u128> {
            let mut sp = PartitionScatter::<u128>::new(&scatter_spec);
            for i in 0..rows {
                let key = i64::try_from((seed * 10_000 + i) % 409).expect("key fits i64");
                let s_val = i8::try_from((i + seed) % 21).expect("s_val fits i8") - 10;
                let a_val = u16::try_from(((i * 19) + seed * 7) % 1920).expect("a_val fits u16");
                let packed = u128::from(key.cast_unsigned())
                    | (u128::from(s_val.cast_unsigned()) << sum_shift)
                    | (u128::from(a_val) << avg_shift);
                sp.keys.push(packed);
            }
            PartitionInput {
                flushed: Vec::new(),
                scattered: vec![sp],
                null_acc: None,
            }
        };

        let collect_map = |batches: &[RecordBatch]| -> BTreeMap<i64, (i64, i64, u64)> {
            let mut map = BTreeMap::new();
            for b in batches {
                let ks = b
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("k");
                let cs = b
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("cnt");
                let ss = b
                    .column(2)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("sum");
                let av = b
                    .column(3)
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .expect("avg");
                for r in 0..b.num_rows() {
                    assert!(!ss.is_null(r) && !av.is_null(r));
                    let prev = map.insert(
                        ks.value(r),
                        (cs.value(r), ss.value(r), av.value(r).to_bits()),
                    );
                    assert!(prev.is_none(), "duplicate group key in output");
                }
            }
            map
        };

        // 1. Reuse one `MergeTable` and one `MergeScratch` across 3 partitions
        //    with tight `max_groups = 64` forcing 8-way subdivision, verifying
        //    exact parity against unsplit folding.
        let ctx_full = MergeContext {
            aggs: &aggs,
            scatter_spec: &scatter_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            store: &store,
            hasher: &hasher,
            output_schema: &output_schema,
            ingest_res: &ingest_res,
        };
        let mut scratch = MergeScratch::new(aggs.len());
        let mut reusable_table = MergeTable::<u128>::new(&aggs);
        let mut tracked = TrackedReservation::new("reuse_subsplit", &pool);
        tracked.sync_exact(scratch.allocated_bytes()).expect("sync");

        let mut table_bytes_after_p0 = 0usize;
        for (p_idx, &(seed, rows)) in [(0usize, 4096usize), (1, 3072), (2, 2048)]
            .iter()
            .enumerate()
        {
            let got = execute_merge_partition_inner(
                make_partition(seed, rows),
                &ctx_full,
                &mut tracked,
                MergeWorkerState {
                    scratch: &mut scratch,
                    reusable_table: &mut reusable_table,
                    max_groups: 64,
                    cancel: None,
                },
                (&key_sort, &decode_keys),
            )
            .expect("subsplit merge");
            if p_idx == 0 {
                table_bytes_after_p0 = reusable_table.allocated_bytes();
                assert!(table_bytes_after_p0 > 0);
            } else {
                assert!(
                    reusable_table.allocated_bytes() >= table_bytes_after_p0,
                    "reusable_table must retain allocation across partitions"
                );
            }

            let mut tracked_ref = TrackedReservation::new("unsplit_ref", &pool);
            let expected = execute_merge_partition_with_max_groups(
                make_partition(seed, rows),
                &ctx_full,
                &mut tracked_ref,
                usize::MAX,
                &key_sort,
                &decode_keys,
            )
            .expect("unsplit ref");
            drop(tracked_ref);
            assert_eq!(
                collect_map(&got),
                collect_map(&expected),
                "partition {p_idx} aggregate parity mismatch"
            );
        }
        drop(reusable_table);
        drop(scratch);
        tracked.sync_exact(0).expect("sync zero");
        drop(tracked);
        assert_eq!(pool.reserved(), 0);

        // 2. Top-K parity under forced 8-way subdivision.
        let top_k = TopKSpec {
            limit: 10,
            sort_cols: vec![
                TopKSortCol {
                    output_col: 1,
                    descending: true,
                    nulls_first: false,
                },
                TopKSortCol {
                    output_col: 0,
                    descending: false,
                    nulls_first: false,
                },
            ],
        };
        let ctx_topk = MergeContext {
            top_k: Some(&top_k),
            ..ctx_full
        };
        let mut tracked_tk_unsplit = TrackedReservation::new("tk_unsplit", &pool);
        let tk_unsplit = execute_merge_partition_with_max_groups(
            make_partition(7, 4096),
            &ctx_topk,
            &mut tracked_tk_unsplit,
            usize::MAX,
            &key_sort,
            &decode_keys,
        )
        .expect("unsplit topk");
        drop(tracked_tk_unsplit);

        let mut tracked_tk_split = TrackedReservation::new("tk_split", &pool);
        let tk_split = execute_merge_partition_with_max_groups(
            make_partition(7, 4096),
            &ctx_topk,
            &mut tracked_tk_split,
            64,
            &key_sort,
            &decode_keys,
        )
        .expect("subsplit topk");
        drop(tracked_tk_split);
        assert_eq!(collect_map(&tk_split), collect_map(&tk_unsplit));
        assert_eq!(pool.reserved(), 0);

        // 3. Tight MemoryPool OOM during bounded fold must return
        //    ResourcesExhausted and leave `tight_pool.reserved() == 0`.
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
        let mut tracked_oom = TrackedReservation::new("oom_subsplit", &tight_pool);
        let err = execute_merge_partition_with_max_groups(
            make_partition(3, 4096),
            &ctx_full,
            &mut tracked_oom,
            64,
            &key_sort,
            &decode_keys,
        );
        assert!(
            matches!(err, Err(DataFusionError::ResourcesExhausted(_))),
            "expected ResourcesExhausted on tight pool, got {err:?}"
        );
        drop(tracked_oom);
        assert_eq!(tight_pool.reserved(), 0);
    }

    /// Verifies bounded source-run fold parity across multiple subdivision caps
    /// and multi-partition [`MergeTable`] reuse for `u128` inline-payload
    /// (`COUNT`, `SUM`, `AVG`) riders (including mixed flushed + scattered
    /// chunks), asserting exact parity and `pool.reserved() == 0`.
    #[test]
    fn source_fold_u128_riders_parity_and_pool_release() {
        let store = StrStore::new(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
        let ingest_res = IngestReservationPool::new(Vec::new());
        let key_field = Arc::new(Field::new("k", DataType::Int64, false));
        let key_cols = vec![(0usize, Arc::clone(&key_field))];
        let mut layout = KeyLayout::FixedU64(
            FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false)
                .expect("FixedU64 schema"),
        );
        let aggs = vec![
            AggKind::CountStar,
            AggKind::Sum {
                proj_col: 1,
                input_type: DataType::Int32,
                output_type: DataType::Int64,
                input_nullable: false,
            },
            AggKind::Avg {
                proj_col: 2,
                input_type: DataType::Int32,
                input_nullable: false,
            },
        ];
        let scatter_spec = ScatterSpec::build_with_inline(
            &aggs,
            &[None, Some((-100, 100)), Some((0, 4096))],
            &key_cols,
            &mut layout,
        );
        let inline = scatter_spec
            .inline_payload
            .as_ref()
            .expect("inline payload active");
        let sum_shift = inline.cols[0].fixed_col.bit_offset;
        let avg_shift = inline.cols[1].fixed_col.bit_offset;

        let output_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, false),
            Field::new("cnt", DataType::Int64, false),
            Field::new("s", DataType::Int64, true),
            Field::new("a", DataType::Float64, true),
        ]));
        let KeyLayout::FixedU128(fixed_schema) = &layout else {
            panic!("expected promoted FixedU128 layout");
        };
        let key_sort = |k_opt: Option<u128>, ci: usize| {
            fixed_schema.borrowed_sort_val(k_opt.expect("non-null key"), ci)
        };
        let decode_keys = |ks: &[Option<u128>]| Ok(fixed_schema.decode_u128_keys_opt(ks));

        let ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &scatter_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            store: &store,
            hasher: &hasher,
            output_schema: &output_schema,
            ingest_res: &ingest_res,
        };

        let make_mixed_input = |rows: usize, seed: usize| -> PartitionInput<u128> {
            let mut sp1 = PartitionScatter::<u128>::new(&scatter_spec);
            let mut sp2 = PartitionScatter::<u128>::new(&scatter_spec);
            for i in 0..rows {
                let key = i64::try_from((i * 13 + seed * 17) % 1021).expect("fits i64");
                let s_val = i8::try_from((i + seed) % 19).expect("fits i8") - 9;
                let a_val = u16::try_from((i * 23 + seed * 5) % 2048).expect("fits u16");
                let packed = u128::from(key.cast_unsigned())
                    | (u128::from(s_val.cast_unsigned()) << sum_shift)
                    | (u128::from(a_val) << avg_shift);
                if i % 2 == 0 {
                    sp1.keys.push(packed);
                } else {
                    sp2.keys.push(packed);
                }
            }
            let mut fl = FlushedPart {
                keys: Vec::new(),
                accs: Vec::new(),
            };
            for g in 0_i64..64 {
                fl.keys.push(u128::from(g.cast_unsigned()));
                fl.accs.push(AccSlot { lo: 3, hi: 0 });
                fl.accs.push(AccSlot {
                    lo: (g - 20).cast_unsigned(),
                    hi: 1,
                });
                fl.accs.push(AccSlot {
                    lo: ((g as f64) * 3.0).to_bits(),
                    hi: 3,
                });
            }
            PartitionInput {
                flushed: vec![fl],
                scattered: vec![sp1, sp2],
                null_acc: None,
            }
        };

        let collect_map = |batches: &[RecordBatch]| -> BTreeMap<i64, (i64, i64, u64)> {
            let mut map = BTreeMap::new();
            for b in batches {
                let ks = b
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("k");
                let cs = b
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("cnt");
                let ss = b
                    .column(2)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("sum");
                let av = b
                    .column(3)
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .expect("avg");
                for r in 0..b.num_rows() {
                    let prev = map.insert(
                        ks.value(r),
                        (cs.value(r), ss.value(r), av.value(r).to_bits()),
                    );
                    assert!(prev.is_none(), "duplicate group key in output");
                }
            }
            map
        };

        let mut tracked_unsplit = TrackedReservation::new("unsplit", &pool);
        let unsplit = execute_merge_partition_with_max_groups(
            make_mixed_input(3000, 1),
            &ctx,
            &mut tracked_unsplit,
            usize::MAX,
            &key_sort,
            &decode_keys,
        )
        .expect("unsplit");
        drop(tracked_unsplit);
        let expected = collect_map(&unsplit);

        for (label, max_groups) in [("subsplit_64", 64usize), ("subsplit_256", 256)] {
            let mut tracked = TrackedReservation::new(label, &pool);
            let out = execute_merge_partition_with_max_groups(
                make_mixed_input(3000, 1),
                &ctx,
                &mut tracked,
                max_groups,
                &key_sort,
                &decode_keys,
            )
            .expect(label);
            drop(tracked);
            assert_eq!(collect_map(&out), expected, "{label} parity mismatch");
        }

        // Reuse one MergeTable + MergeScratch across two partitions where the
        // second partition grows past the first.
        let mut scratch = MergeScratch::new(aggs.len());
        let mut table = MergeTable::<u128>::new(&aggs);
        let mut tracked_reuse = TrackedReservation::new("reuse_grow", &pool);
        let p1 = execute_merge_partition_inner(
            make_mixed_input(1000, 2),
            &ctx,
            &mut tracked_reuse,
            MergeWorkerState {
                scratch: &mut scratch,
                reusable_table: &mut table,
                max_groups: 128,
                cancel: None,
            },
            (&key_sort, &decode_keys),
        )
        .expect("p1");
        let p2 = execute_merge_partition_inner(
            make_mixed_input(3000, 1),
            &ctx,
            &mut tracked_reuse,
            MergeWorkerState {
                scratch: &mut scratch,
                reusable_table: &mut table,
                max_groups: 128,
                cancel: None,
            },
            (&key_sort, &decode_keys),
        )
        .expect("p2");
        assert_eq!(collect_map(&p2), expected);
        assert!(!p1.is_empty());
        drop(table);
        drop(scratch);
        drop(tracked_reuse);
        assert_eq!(pool.reserved(), 0);
    }

    /// Synthetic non-cheap [`GroupKey`] (`CHEAP_REHASH == false`) verifying
    /// [`MergeTable`] carries hashes when rehash is expensive.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct NonCheapKey(u64);

    impl GroupKey for NonCheapKey {
        const STORES_HASH: bool = true;
        const CHEAP_REHASH: bool = false;
        const ZERO: Self = Self(0);

        fn hash_key(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
            crate::oracle::vortex_engine::german_str::mix_u64(self.0)
        }

        fn eq_key(self, other: Self, _store: &StrStore<'_>) -> bool {
            self.0 == other.0
        }

        fn tag_arena_id(self, _worker_idx: u16) -> Self {
            self
        }
    }

    /// Verifies that `MergeTable<u128>` keeps `hashes.capacity() == 0` under
    /// bounded source-run folding while `MergeTable<NonCheapKey>`
    /// (`CHEAP_REHASH == false`) carries exact hashes across flushed + scattered
    /// source-run folds and releases all memory reservations.
    #[test]
    fn cheap_rehash_skips_hash_buffers_while_non_cheap_carries_hashes() {
        let store = StrStore::new(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
        let ingest_res = IngestReservationPool::new(Vec::new());
        let aggs = vec![AggKind::CountStar];
        let scatter_spec = ScatterSpec::build(&aggs);
        let output_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, false),
            Field::new("cnt", DataType::Int64, false),
        ]));
        let ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &scatter_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            store: &store,
            hasher: &hasher,
            output_schema: &output_schema,
            ingest_res: &ingest_res,
        };

        // 1. Cheap-rehash `u128`: zero hash allocations in `MergeTable`.
        let mut sp_u128 = PartitionScatter::<u128>::new(&scatter_spec);
        for i in 0..1500usize {
            sp_u128.keys.push((i as u128) % 257);
        }
        let mut fl_u128 = FlushedPart {
            keys: Vec::new(),
            accs: Vec::new(),
        };
        for g in 0u128..64 {
            fl_u128.keys.push(g);
            fl_u128.accs.push(AccSlot { lo: 2, hi: 0 });
        }
        let mut scratch_u128 = MergeScratch::new(aggs.len());
        let mut table_u128 = MergeTable::<u128>::new(&aggs);
        let mut tracked_u128 = TrackedReservation::new("cheap_u128", &pool);
        let batches_u128 = execute_merge_partition_inner(
            PartitionInput {
                flushed: vec![fl_u128],
                scattered: vec![sp_u128],
                null_acc: None,
            },
            &ctx,
            &mut tracked_u128,
            MergeWorkerState {
                scratch: &mut scratch_u128,
                reusable_table: &mut table_u128,
                max_groups: 512,
                cancel: None,
            },
            (
                &|k_opt: Option<u128>, _| {
                    BorrowedSortVal::I64(k_opt.map(|v| i64::try_from(v).expect("fits")))
                },
                &|ks: &[Option<u128>]| {
                    let arr = Int64Array::from_iter_values(
                        ks.iter()
                            .map(|v| i64::try_from(v.expect("non-null")).expect("fits")),
                    );
                    Ok(vec![Arc::new(arr) as ArrayRef])
                },
            ),
        )
        .expect("u128 source-run fold");
        assert_eq!(table_u128.hashes.capacity(), 0);
        assert_eq!(table_u128.keys.len(), 257);
        assert_eq!(
            batches_u128
                .iter()
                .map(RecordBatch::num_rows)
                .sum::<usize>(),
            257
        );
        drop(table_u128);
        drop(scratch_u128);
        drop(tracked_u128);
        assert_eq!(pool.reserved(), 0);

        // 2. Non-cheap key (`CHEAP_REHASH == false`): carries exact hashes in `MergeTable`.
        let mut sp_nc = PartitionScatter::<NonCheapKey>::new(&scatter_spec);
        for i in 0u64..1500 {
            sp_nc.keys.push(NonCheapKey(i % 257));
        }
        let mut fl_nc = FlushedPart {
            keys: Vec::new(),
            accs: Vec::new(),
        };
        for g in 0u64..64 {
            fl_nc.keys.push(NonCheapKey(g));
            fl_nc.accs.push(AccSlot { lo: 2, hi: 0 });
        }
        let mut scratch_nc = MergeScratch::new(aggs.len());
        let mut table_nc = MergeTable::<NonCheapKey>::new(&aggs);
        let mut tracked_nc = TrackedReservation::new("non_cheap", &pool);
        let batches_nc = execute_merge_partition_inner(
            PartitionInput {
                flushed: vec![fl_nc],
                scattered: vec![sp_nc],
                null_acc: None,
            },
            &ctx,
            &mut tracked_nc,
            MergeWorkerState {
                scratch: &mut scratch_nc,
                reusable_table: &mut table_nc,
                max_groups: 512,
                cancel: None,
            },
            (
                &|k_opt: Option<NonCheapKey>, _| {
                    BorrowedSortVal::I64(k_opt.map(|v| i64::try_from(v.0).expect("fits")))
                },
                &|ks: &[Option<NonCheapKey>]| {
                    let arr = Int64Array::from_iter_values(
                        ks.iter()
                            .map(|v| i64::try_from(v.expect("non-null").0).expect("fits")),
                    );
                    Ok(vec![Arc::new(arr) as ArrayRef])
                },
            ),
        )
        .expect("non-cheap source-run fold");
        assert_eq!(table_nc.keys.len(), 257);
        assert_eq!(table_nc.hashes.len(), 257);
        for (&k, &h) in table_nc.keys.iter().zip(table_nc.hashes.iter()) {
            assert_eq!(h, k.hash_key(&store, &hasher));
        }
        assert_eq!(
            batches_nc.iter().map(RecordBatch::num_rows).sum::<usize>(),
            257
        );
        drop(table_nc);
        drop(scratch_nc);
        drop(tracked_nc);
        assert_eq!(pool.reserved(), 0);
    }

    /// Wave R2 realistic-scale regression test for carried-hash
    /// [`CompactFixed64StrKey`] and single-engine source-run merge:
    /// - verifies `size_of::<CompactFixed64StrKey>() <= 32` and `CHEAP_REHASH == true`;
    /// - exercises both flat (`VarBinViewArray`) and front-coded
    ///   (`RetainedFlatDict`) dictionary ingest-to-merge paths with raw non-RLE
    ///   out-of-line strings;
    /// - verifies `merge_string_bytes_hashed == 0`, `source_hash_scratch_bytes == 0`,
    ///   exact histogram/copy/output record visit counts, `destination_key_and_hash_bytes <= 32 * N`,
    ///   and `0` warm scratch alloc/realloc calls and bytes across ascending,
    ///   descending, and alternating partition sizes;
    /// - verifies exact byte-level collision equality under forced 64-bit hash collisions.
    #[test]
    fn test_wave_r2_compact_fixed64_carried_hash_zero_rehash_budget() {
        use std::sync::Arc;

        use arrow::datatypes::{DataType, Field, Schema};
        use datafusion::common::hash_utils::LocalByteHasher;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
        use vortex::array::dtype::{DType, Nullability};
        use vortex::array::validity::Validity;
        use vortex::buffer::Buffer;
        use vortex::mask::Mask;

        use crate::oracle::vortex_engine::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
        use crate::oracle::vortex_engine::german_str::{
            BYTE_HASHER_SEED, GermanStr, HashedGermanStr, SharedBorrowedDictRegistry, StrArena,
            StrStore,
        };
        use crate::oracle::vortex_engine::ingest::{
            FixedPlusStrLane, SegmentScratchBufs, WorkerState,
        };
        use crate::oracle::vortex_engine::key_layout::{
            CompactFixed64StrKey, FixedPlusStrOutputSlot, GroupKey, KeyLayout,
        };
        use crate::oracle::vortex_engine::memory::{IngestReservationPool, TrackedReservation};
        use crate::oracle::vortex_engine::partitions::{
            PartitionInput, PartitionScatter, merge_scatter_metrics_snapshot,
            reset_merge_scatter_metrics,
        };
        use crate::oracle::vortex_engine::top_k::BorrowedSortVal;
        use crate::oracle::vortex_engine::vector::{
            DecodedSegment, DictCodes, DictValuesCache, VortexColumn, WorkerScratch,
        };
        use crate::storage::file_cache::{
            CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, ObjectIdentity,
            RetainedFlatDict, varbin_array_from_retained_flat_dict,
        };
        use wyrd_spec::DataTenantId;

        // 1. Key layout & carried-hash invariants.
        const { assert!(size_of::<CompactFixed64StrKey>() <= 32) };
        const { assert!(size_of::<CompactFixed64StrKey>() < size_of::<(u128, HashedGermanStr)>()) };
        assert_eq!(size_of::<CompactFixed64StrKey>(), 32);
        const {
            assert!(
                <CompactFixed64StrKey as GroupKey>::CHEAP_REHASH,
                "CompactFixed64StrKey must advertise CHEAP_REHASH == true"
            );
        };
        const {
            assert!(
                !<CompactFixed64StrKey as GroupKey>::STORES_HASH,
                "CompactFixed64StrKey carries its hash inline and must set STORES_HASH == false"
            );
        };

        let aggs = [AggKind::CountStar];
        let scatter_spec = ScatterSpec::build(&aggs);
        let output_schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

        // Build 256 long (>12 B) distinct dictionary strings so every non-empty
        // string is an out-of-line dictionary reference rather than inline.
        let dict_strings: Vec<String> = (0..256usize)
            .map(|i| format!("wyrd_carried_hash_search_phrase_entry_{i:04}"))
            .collect();

        // 2. Full ingest -> source-run merge for BOTH flat (`VarBinViewArray`)
        //    and front-coded (`RetainedFlatDict`) dictionary representations.
        let key_cols = vec![
            (
                0usize,
                Arc::new(Field::new("user_id", DataType::Int64, false)),
            ),
            (
                1usize,
                Arc::new(Field::new("search_phrase", DataType::Utf8, true)),
            ),
        ];
        let layout = KeyLayout::choose(&key_cols);
        let KeyLayout::FixedPlusStr(fps_schema) = &layout else {
            panic!("expected FixedPlusStr layout");
        };
        assert!(fps_schema.is_narrow_fixed());

        let flat_varbin_dict =
            VarBinViewArray::from_iter_str(dict_strings.iter().map(String::as_str)).into_array();

        let mut flat_bytes = Vec::new();
        let mut flat_offsets = Vec::with_capacity(dict_strings.len() + 1);
        flat_offsets.push(0u32);
        for s in &dict_strings {
            flat_bytes.extend_from_slice(s.as_bytes());
            flat_offsets.push(u32::try_from(flat_bytes.len()).expect("offsets fit u32"));
        }
        let flat_dict = FlatDict {
            offsets: Buffer::from(flat_offsets),
            bytes: flat_bytes,
            is_sorted: true,
            empty_code: None,
            is_binary: false,
        };
        let file_cache = ImmutableFileCache::new(64 * 1024 * 1024, None);
        let flat_dict_key = FlatDictKey {
            tenant_id: DataTenantId::new(uuid::Uuid::now_v7()).expect("valid tenant id"),
            object: ObjectIdentity::from_path("test/wave_r2_front_coded.vortex", None),
            col_id: 1,
            dict_slice_id: 0,
        };
        let CacheOutcome::Cached(cached_flat) = file_cache
            .get_or_insert_flat_dict(flat_dict_key, flat_dict.retained_bytes(), || {
                Ok::<_, ()>(flat_dict)
            })
            .expect("cache admits flat dict")
        else {
            panic!("expected cached FlatDict");
        };
        let front_coded_retained_dict = varbin_array_from_retained_flat_dict(
            RetainedFlatDict::Cached(cached_flat),
            DType::Utf8(Nullability::NonNullable),
        );

        for (dict_label, dict_values) in [
            ("flat_varbinview", flat_varbin_dict),
            ("front_coded_retained", front_coded_retained_dict),
        ] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
            let mut ws =
                WorkerState::new_with_pool(&layout, &aggs, &scatter_spec, None, Some(&pool));
            let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
            let mut local_dicts = Vec::new();
            let mut arena = StrArena::new();
            let mut dict_cache = DictValuesCache::default();
            let mut vx_ctx =
                vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
            let mut bufs = SegmentScratchBufs::default();

            let seg_len = 16_384usize;
            let num_segs = 4usize;
            let total_ingest_rows = seg_len * num_segs;
            {
                let mut scratch = WorkerScratch {
                    shared_dicts: &shared_dicts,
                    local_dicts: &mut local_dicts,
                    arena: &mut arena,
                    hasher: &hasher,
                    dict_cache: &mut dict_cache,
                    shared_eval: None,
                    ctx: &mut vx_ctx,
                };
                for seg_idx in 0..num_segs {
                    let mut uids = Vec::with_capacity(seg_len);
                    let mut codes = Vec::with_capacity(seg_len);
                    for r in 0..seg_len {
                        let g = seg_idx * seg_len + r;
                        // Distinct adjacent keys -> raw non-RLE stream.
                        uids.push(i64::try_from(g).expect("fits i64"));
                        codes.push(u32::try_from((g * 37) % dict_strings.len()).expect("fits u32"));
                    }
                    let seg = DecodedSegment {
                        columns: vec![
                            VortexColumn::Primitive {
                                array: PrimitiveArray::new(
                                    Buffer::from(uids),
                                    Validity::NonNullable,
                                ),
                                validity: Mask::new_true(seg_len),
                                offset: 0,
                                len: seg_len,
                            },
                            VortexColumn::Dict {
                                codes: DictCodes::Primitive(PrimitiveArray::new(
                                    Buffer::from(codes),
                                    Validity::NonNullable,
                                )),
                                codes_validity: Mask::new_true(seg_len),
                                values: dict_values.clone(),
                                compacted: None,
                                offset: 0,
                                len: seg_len,
                            },
                        ],
                        len: seg_len,
                    };
                    ws.ingest_segment(&seg, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                        .expect("ingest segment");
                }
            }

            let mut finished = match ws {
                WorkerState::FixedPlusStr(fps) => match fps.lane {
                    FixedPlusStrLane::U64 { main, .. } => main.finish(0, &aggs),
                    FixedPlusStrLane::U128 { .. } => panic!("expected compact U64 lane"),
                },
                _ => panic!("expected FixedPlusStr worker state"),
            };
            let frozen_dicts = shared_dicts.freeze().expect("freeze dicts");
            let worker_arenas = vec![arena.into_vec()];
            let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
            let ingest_res = IngestReservationPool::new(Vec::new());
            let ctx = MergeContext {
                aggs: &aggs,
                scatter_spec: &scatter_spec,
                mode: AggregateOutputMode::Final,
                having: &[],
                top_k: None,
                num_key_cols: 2,
                store: &store,
                hasher: &hasher,
                output_schema: &output_schema,
                ingest_res: &ingest_res,
            };
            let part_inputs: Vec<PartitionInput<CompactFixed64StrKey>> = (0..NUM_PARTITIONS)
                .map(|p| PartitionInput {
                    flushed: std::mem::take(&mut finished.flushed[p]),
                    scattered: std::mem::take(&mut finished.scattered[p]),
                    ..Default::default()
                })
                .collect();

            reset_merge_scatter_metrics();
            let mut tracked = TrackedReservation::new("wave_r2_dict_merge", &pool);
            let batches = execute_merge_partitions_for_test(
                part_inputs,
                &ctx,
                &mut tracked,
                owner_region_max_groups::<CompactFixed64StrKey>(
                    ctx.aggs,
                    pool_owner_region_bytes(&pool, 1),
                )
                .expect("pool fits"),
                &|k_opt, ci| {
                    let k = k_opt.expect("non-null");
                    match fps_schema.output_order[ci] {
                        FixedPlusStrOutputSlot::Fixed(fi) => fps_schema
                            .fixed_schema
                            .borrowed_sort_val(u128::from(k.fixed), fi),
                        FixedPlusStrOutputSlot::Str => BorrowedSortVal::German(k.str),
                    }
                },
                &|ks| {
                    let fk: Vec<u128> = ks
                        .iter()
                        .map(|k| u128::from(k.expect("non-null").fixed))
                        .collect();
                    let sk: Vec<GermanStr> = ks.iter().map(|k| k.expect("non-null").str).collect();
                    fps_schema.decode_keys(&fk, &sk, &store)
                },
            )
            .expect("source-run fold merge");
            let snap = merge_scatter_metrics_snapshot();
            assert_eq!(
                snap.merge_string_bytes_hashed, 0,
                "{dict_label}: merge must hash 0 string bytes"
            );
            assert!(
                snap.direct_source_fold_passes > 0,
                "{dict_label}: must exercise bounded source-run fold"
            );

            let merged_rows: i64 = batches
                .iter()
                .map(|b| {
                    b.column(2)
                        .as_any()
                        .downcast_ref::<arrow::array::Int64Array>()
                        .expect("count col")
                        .values()
                        .iter()
                        .sum::<i64>()
                })
                .sum();
            assert_eq!(
                usize::try_from(merged_rows).expect("non-negative"),
                total_ingest_rows,
                "{dict_label}: exact row conservation"
            );
            drop(tracked);
            drop(finished);
            drop(local_dicts);
            drop(frozen_dicts);
            assert_eq!(pool.reserved(), 0, "{dict_label}: pool must drain to 0");
        }

        // 4. Forced 64-bit hash collision equality preservation.
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
            let mut arena = StrArena::new();
            let gs_a = GermanStr::from_bytes_in_arena(b"collision_string_alpha_12345", &mut arena);
            let gs_b = GermanStr::from_bytes_in_arena(b"collision_string_bravo_67890", &mut arena);
            let gs_a_dup =
                GermanStr::from_bytes_in_arena(b"collision_string_alpha_12345", &mut arena);
            let worker_arenas = vec![arena.into_vec()];
            let store = StrStore::new(&[], &worker_arenas);

            let forced_hash = 0xDEAD_BEEF_CAFE_BABEu64;
            let k_a = CompactFixed64StrKey::new(42, gs_a, forced_hash);
            let k_b = CompactFixed64StrKey::new(42, gs_b, forced_hash);
            let k_a_dup = CompactFixed64StrKey::new(42, gs_a_dup, forced_hash);
            let k_diff_hash = CompactFixed64StrKey::new(42, gs_a, forced_hash ^ 1);

            assert_eq!(
                k_a.hash_key(&store, &hasher),
                k_b.hash_key(&store, &hasher),
                "forced collision keys must produce identical 64-bit hash_key"
            );
            assert!(
                !k_a.eq_key(k_b, &store),
                "exact byte-level equality must distinguish colliding strings"
            );
            assert!(
                k_a.eq_key(k_a_dup, &store),
                "identical strings at distinct arena offsets with same hash must compare equal"
            );
            assert!(
                !k_a.eq_key(k_diff_hash, &store),
                "cached-hash fast-reject must reject differing str_hash"
            );

            let ingest_res = IngestReservationPool::new(Vec::new());
            let ctx = MergeContext {
                aggs: &aggs,
                scatter_spec: &scatter_spec,
                mode: AggregateOutputMode::Final,
                having: &[],
                top_k: None,
                num_key_cols: 2,
                store: &store,
                hasher: &hasher,
                output_schema: &output_schema,
                ingest_res: &ingest_res,
            };
            let mut sp = PartitionScatter::<CompactFixed64StrKey>::new(&scatter_spec);
            sp.keys.extend_from_slice(&[k_a, k_b, k_a_dup, k_b, k_a]);
            let mut tracked = TrackedReservation::new("wave_r2_collision", &pool);

            reset_merge_scatter_metrics();
            let batches = execute_merge_partition_with_max_groups(
                PartitionInput {
                    flushed: Vec::new(),
                    scattered: vec![sp],
                    null_acc: None,
                },
                &ctx,
                &mut tracked,
                64,
                &|k_opt, ci| {
                    let k = k_opt.expect("non-null");
                    match fps_schema.output_order[ci] {
                        FixedPlusStrOutputSlot::Fixed(fi) => fps_schema
                            .fixed_schema
                            .borrowed_sort_val(u128::from(k.fixed), fi),
                        FixedPlusStrOutputSlot::Str => BorrowedSortVal::German(k.str),
                    }
                },
                &|ks| {
                    let fk: Vec<u128> = ks
                        .iter()
                        .map(|k| u128::from(k.expect("non-null").fixed))
                        .collect();
                    let sk: Vec<GermanStr> = ks.iter().map(|k| k.expect("non-null").str).collect();
                    fps_schema.decode_keys(&fk, &sk, &store)
                },
            )
            .expect("collision source-run fold");
            let mut counts: Vec<u64> = Vec::new();
            for b in &batches {
                let c_col = b
                    .column(2)
                    .as_any()
                    .downcast_ref::<arrow::array::Int64Array>()
                    .expect("count col");
                for r in 0..b.num_rows() {
                    counts.push(u64::try_from(c_col.value(r)).expect("non-negative"));
                }
            }
            let distinct_groups = counts.len();
            counts.sort_unstable();
            assert_eq!(
                distinct_groups, 2,
                "forced hash collision must keep k_a and k_b as 2 distinct groups"
            );
            assert_eq!(
                counts,
                vec![2, 3],
                "k_b must have count 2 and k_a + k_a_dup must merge to count 3"
            );
            let snap = merge_scatter_metrics_snapshot();
            assert_eq!(snap.merge_string_bytes_hashed, 0);

            drop(tracked);
            assert_eq!(pool.reserved(), 0);
        }

        // 6. Full N = 1,048,576 raw non-RLE Composite matrix covering:
        //    - real dictionary ingest (`WorkerState::ingest_segment`) for BOTH
        //      flat (`VarBinViewArray`) and front-coded (`RetainedFlatDict`) dicts,
        //    - both fixed widths (`u64` 32B carried-hash flat-slab lane and
        //      `u128` 48B wide radix-scatter lane, never bypassing scatter),
        //    - worker counts `{1, 4}` across real threads.
        {
            const MATRIX_N: usize = 1_048_576;
            const SEG_LEN: usize = 16_384;

            let wide_key_cols = vec![
                (
                    0usize,
                    Arc::new(Field::new("user_id", DataType::Int64, true)),
                ),
                (
                    1usize,
                    Arc::new(Field::new("region_id", DataType::Int32, false)),
                ),
                (
                    2usize,
                    Arc::new(Field::new("search_phrase", DataType::Utf8, true)),
                ),
            ];
            let wide_layout = KeyLayout::choose(&wide_key_cols);
            let KeyLayout::FixedPlusStr(wide_fps_schema) = &wide_layout else {
                panic!("expected wide FixedPlusStr layout");
            };
            assert!(
                !wide_fps_schema.is_narrow_fixed(),
                "nullable Int64 + Int32 + Utf8 (>64 bits) must select wide u128 FixedPlusStr lane"
            );
            let wide_output_schema = Arc::new(Schema::new(vec![
                Field::new("user_id", DataType::Int64, true),
                Field::new("region_id", DataType::Int32, false),
                Field::new("search_phrase", DataType::Utf8, true),
                Field::new("c", DataType::Int64, false),
            ]));

            let matrix_flat_dict =
                VarBinViewArray::from_iter_str(dict_strings.iter().map(String::as_str))
                    .into_array();
            let mut m_flat_bytes = Vec::new();
            let mut m_flat_offsets = Vec::with_capacity(dict_strings.len() + 1);
            m_flat_offsets.push(0u32);
            for s in &dict_strings {
                m_flat_bytes.extend_from_slice(s.as_bytes());
                m_flat_offsets.push(u32::try_from(m_flat_bytes.len()).expect("offsets fit u32"));
            }
            let m_flat = FlatDict {
                offsets: Buffer::from(m_flat_offsets),
                bytes: m_flat_bytes,
                is_sorted: true,
                empty_code: None,
                is_binary: false,
            };
            let m_cache = ImmutableFileCache::new(64 * 1024 * 1024, None);
            let m_key = FlatDictKey {
                tenant_id: DataTenantId::new(uuid::Uuid::now_v7()).expect("valid tenant id"),
                object: ObjectIdentity::from_path("test/wave_r2_matrix_front_coded.vortex", None),
                col_id: 2,
                dict_slice_id: 0,
            };
            let CacheOutcome::Cached(m_cached) = m_cache
                .get_or_insert_flat_dict(m_key, m_flat.retained_bytes(), || Ok::<_, ()>(m_flat))
                .expect("cache admits matrix flat dict")
            else {
                panic!("expected cached FlatDict");
            };
            let matrix_front_coded_dict = varbin_array_from_retained_flat_dict(
                RetainedFlatDict::Cached(m_cached),
                DType::Utf8(Nullability::NonNullable),
            );

            // 6a. Narrow `u64` (`CompactFixed64StrKey`) 1,048,576-row dictionary
            //     ingest -> source-run merge across flat & front-coded dicts
            //     and workers `{1, 4}`.
            for (dict_label, dict_values, workers) in [
                ("u64_flat_w1", matrix_flat_dict.clone(), 1usize),
                ("u64_flat_w4", matrix_flat_dict.clone(), 4usize),
                (
                    "u64_front_coded_w1",
                    matrix_front_coded_dict.clone(),
                    1usize,
                ),
                (
                    "u64_front_coded_w4",
                    matrix_front_coded_dict.clone(),
                    4usize,
                ),
            ] {
                let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024 * 1024));
                let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
                let total_segs = MATRIX_N / SEG_LEN;
                let segs_per_worker = total_segs / workers;

                let worker_results: Vec<_> = std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(workers);
                    for w in 0..workers {
                        let pool = Arc::clone(&pool);
                        let shared_dicts_ref = &shared_dicts;
                        let layout_ref = &layout;
                        let aggs_ref = &aggs;
                        let scatter_spec_ref = &scatter_spec;
                        let dict_vals = dict_values.clone();
                        let dict_len = dict_strings.len();
                        handles.push(scope.spawn(move || {
                            let mut ws = WorkerState::new_with_pool(
                                layout_ref,
                                aggs_ref,
                                scatter_spec_ref,
                                None,
                                Some(&pool),
                            );
                            let mut local_dicts = Vec::new();
                            let mut arena = StrArena::new();
                            let worker_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                            let mut dict_cache = DictValuesCache::default();
                            let mut vx_ctx = vortex::array::ExecutionCtx::new(
                                vortex::session::VortexSession::empty(),
                            );
                            let mut bufs = SegmentScratchBufs::default();
                            {
                                let mut scratch = WorkerScratch {
                                    shared_dicts: shared_dicts_ref,
                                    local_dicts: &mut local_dicts,
                                    arena: &mut arena,
                                    hasher: &worker_hasher,
                                    dict_cache: &mut dict_cache,
                                    shared_eval: None,
                                    ctx: &mut vx_ctx,
                                };
                                for ls in 0..segs_per_worker {
                                    let seg_idx = w * segs_per_worker + ls;
                                    let base_row = seg_idx * SEG_LEN;
                                    let mut uids = Vec::with_capacity(SEG_LEN);
                                    let mut codes = Vec::with_capacity(SEG_LEN);
                                    for r in 0..SEG_LEN {
                                        let g = base_row + r;
                                        uids.push(i64::try_from(g).expect("fits i64"));
                                        codes
                                            .push(u32::try_from((g * 37) % dict_len).expect("u32"));
                                    }
                                    let seg = DecodedSegment {
                                        columns: vec![
                                            VortexColumn::Primitive {
                                                array: PrimitiveArray::new(
                                                    Buffer::from(uids),
                                                    Validity::NonNullable,
                                                ),
                                                validity: Mask::new_true(SEG_LEN),
                                                offset: 0,
                                                len: SEG_LEN,
                                            },
                                            VortexColumn::Dict {
                                                codes: DictCodes::Primitive(PrimitiveArray::new(
                                                    Buffer::from(codes),
                                                    Validity::NonNullable,
                                                )),
                                                codes_validity: Mask::new_true(SEG_LEN),
                                                values: dict_vals.clone(),
                                                compacted: None,
                                                offset: 0,
                                                len: SEG_LEN,
                                            },
                                        ],
                                        len: SEG_LEN,
                                    };
                                    ws.ingest_segment(
                                        &seg,
                                        aggs_ref,
                                        scatter_spec_ref,
                                        &mut scratch,
                                        &mut bufs,
                                    )
                                    .expect("u64 1M dict ingest");
                                }
                            }
                            ws.flush_l2();
                            let finished = match ws {
                                WorkerState::FixedPlusStr(fps) => match fps.lane {
                                    FixedPlusStrLane::U64 { main, .. } => {
                                        main.finish(u16::try_from(w).expect("w fits u16"), aggs_ref)
                                    }
                                    FixedPlusStrLane::U128 { .. } => panic!("expected U64 lane"),
                                },
                                _ => panic!("expected FixedPlusStr"),
                            };
                            (finished, arena.into_vec())
                        }));
                    }
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("u64 ingest worker join"))
                        .collect()
                });

                let mut part_inputs: Vec<PartitionInput<CompactFixed64StrKey>> = (0
                    ..NUM_PARTITIONS)
                    .map(|_| PartitionInput::default())
                    .collect();
                let mut worker_arenas = Vec::with_capacity(workers);
                for (mut finished, arena_vec) in worker_results {
                    worker_arenas.push(arena_vec);
                    for (p, inp) in part_inputs.iter_mut().enumerate() {
                        inp.flushed.append(&mut finished.flushed[p]);
                        inp.scattered.append(&mut finished.scattered[p]);
                    }
                }
                let frozen_dicts = shared_dicts.freeze().expect("freeze u64 dicts");
                let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
                let ingest_res = IngestReservationPool::new(Vec::new());
                let part_slots: Vec<Mutex<Option<PartitionInput<CompactFixed64StrKey>>>> =
                    part_inputs
                        .into_iter()
                        .map(|p| Mutex::new(Some(p)))
                        .collect();
                let parts_per_worker = NUM_PARTITIONS / workers;

                reset_merge_scatter_metrics();
                let merged_rows: i64 = std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(workers);
                    for w in 0..workers {
                        let pool = Arc::clone(&pool);
                        let store_ref = &store;
                        let aggs_ref = &aggs;
                        let scatter_spec_ref = &scatter_spec;
                        let output_schema_ref = &output_schema;
                        let ingest_res_ref = &ingest_res;
                        let part_slots_ref = &part_slots;
                        handles.push(scope.spawn(move || {
                            let merge_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                            let ctx = MergeContext {
                                aggs: aggs_ref,
                                scatter_spec: scatter_spec_ref,
                                mode: AggregateOutputMode::Final,
                                having: &[],
                                top_k: None,
                                num_key_cols: 2,
                                store: store_ref,
                                hasher: &merge_hasher,
                                output_schema: output_schema_ref,
                                ingest_res: ingest_res_ref,
                            };
                            let mut scratch = MergeScratch::new(aggs_ref.len());
                            let mut table = MergeTable::<CompactFixed64StrKey>::new(aggs_ref);
                            let mut tracked = TrackedReservation::new(
                                format!("wave_r2_{dict_label}_m{w}"),
                                &pool,
                            );
                            let max_groups = owner_region_max_groups::<CompactFixed64StrKey>(
                                ctx.aggs,
                                pool_owner_region_bytes(&pool, 1),
                            )
                            .expect("pool fits");
                            let mut local_rows = 0i64;
                            for lp in 0..parts_per_worker {
                                let p = w * parts_per_worker + lp;
                                let inp = part_slots_ref[p]
                                    .lock()
                                    .expect("slot lock")
                                    .take()
                                    .expect("partition present");
                                let batches = execute_merge_partition_inner(
                                    inp,
                                    &ctx,
                                    &mut tracked,
                                    MergeWorkerState {
                                        scratch: &mut scratch,
                                        reusable_table: &mut table,
                                        max_groups,
                                        cancel: None,
                                    },
                                    (
                                        &|k_opt, ci| {
                                            let k = k_opt.expect("non-null");
                                            match fps_schema.output_order[ci] {
                                                FixedPlusStrOutputSlot::Fixed(fi) => fps_schema
                                                    .fixed_schema
                                                    .borrowed_sort_val(u128::from(k.fixed), fi),
                                                FixedPlusStrOutputSlot::Str => {
                                                    BorrowedSortVal::German(k.str)
                                                }
                                            }
                                        },
                                        &|ks| {
                                            let fk: Vec<u128> = ks
                                                .iter()
                                                .map(|k| u128::from(k.expect("non-null").fixed))
                                                .collect();
                                            let sk: Vec<GermanStr> = ks
                                                .iter()
                                                .map(|k| k.expect("non-null").str)
                                                .collect();
                                            fps_schema.decode_keys(&fk, &sk, store_ref)
                                        },
                                    ),
                                )
                                .expect("u64 1M source-run fold merge");
                                assert_eq!(table.hashes.capacity(), 0);
                                for b in &batches {
                                    local_rows += b
                                        .column(2)
                                        .as_any()
                                        .downcast_ref::<arrow::array::Int64Array>()
                                        .expect("count col")
                                        .values()
                                        .iter()
                                        .sum::<i64>();
                                }
                            }
                            drop(table);
                            drop(scratch);
                            drop(tracked);
                            local_rows
                        }));
                    }
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("u64 merge worker join"))
                        .sum()
                });

                let snap = merge_scatter_metrics_snapshot();
                assert_eq!(
                    usize::try_from(merged_rows).expect("fits"),
                    MATRIX_N,
                    "{dict_label}: exact 1,048,576 row conservation"
                );
                assert_eq!(
                    snap.merge_string_bytes_hashed, 0,
                    "{dict_label}: merge_string_bytes_hashed must be 0 at N=1,048,576"
                );
                assert!(
                    snap.direct_source_fold_passes > 0,
                    "{dict_label}: must complete direct source-run fold passes"
                );
                drop(frozen_dicts);
                assert_eq!(pool.reserved(), 0, "{dict_label}: pool must drain to 0");
            }

            // 6b. Wide `u128` (`(u128, HashedGermanStr)`) 1,048,576-row dictionary
            //     ingest -> radix scatter merge (`direct = 0`, exercising real
            //     64-way radix scatter) across flat & front-coded dicts and
            //     workers `{1, 4}`.
            for (dict_label, dict_values, workers) in [
                ("u128_flat_w1", matrix_flat_dict.clone(), 1usize),
                ("u128_flat_w4", matrix_flat_dict, 4usize),
                (
                    "u128_front_coded_w1",
                    matrix_front_coded_dict.clone(),
                    1usize,
                ),
                ("u128_front_coded_w4", matrix_front_coded_dict, 4usize),
            ] {
                let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024 * 1024));
                let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
                let total_segs = MATRIX_N / SEG_LEN;
                let segs_per_worker = total_segs / workers;

                let worker_results: Vec<_> = std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(workers);
                    for w in 0..workers {
                        let pool = Arc::clone(&pool);
                        let shared_dicts_ref = &shared_dicts;
                        let layout_ref = &wide_layout;
                        let aggs_ref = &aggs;
                        let scatter_spec_ref = &scatter_spec;
                        let dict_vals = dict_values.clone();
                        let dict_len = dict_strings.len();
                        handles.push(scope.spawn(move || {
                            let mut ws = WorkerState::new_with_pool(
                                layout_ref,
                                aggs_ref,
                                scatter_spec_ref,
                                None,
                                Some(&pool),
                            );
                            let mut local_dicts = Vec::new();
                            let mut arena = StrArena::new();
                            let worker_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                            let mut dict_cache = DictValuesCache::default();
                            let mut vx_ctx = vortex::array::ExecutionCtx::new(
                                vortex::session::VortexSession::empty(),
                            );
                            let mut bufs = SegmentScratchBufs::default();
                            {
                                let mut scratch = WorkerScratch {
                                    shared_dicts: shared_dicts_ref,
                                    local_dicts: &mut local_dicts,
                                    arena: &mut arena,
                                    hasher: &worker_hasher,
                                    dict_cache: &mut dict_cache,
                                    shared_eval: None,
                                    ctx: &mut vx_ctx,
                                };
                                for ls in 0..segs_per_worker {
                                    let seg_idx = w * segs_per_worker + ls;
                                    let base_row = seg_idx * SEG_LEN;
                                    let mut uids = Vec::with_capacity(SEG_LEN);
                                    let mut regions = Vec::with_capacity(SEG_LEN);
                                    let mut codes = Vec::with_capacity(SEG_LEN);
                                    for r in 0..SEG_LEN {
                                        let g = base_row + r;
                                        uids.push(i64::try_from(g).expect("fits i64"));
                                        regions.push(i32::try_from(g % 1024).expect("fits i32"));
                                        codes
                                            .push(u32::try_from((g * 37) % dict_len).expect("u32"));
                                    }
                                    let seg = DecodedSegment {
                                        columns: vec![
                                            VortexColumn::Primitive {
                                                array: PrimitiveArray::new(
                                                    Buffer::from(uids),
                                                    Validity::AllValid,
                                                ),
                                                validity: Mask::new_true(SEG_LEN),
                                                offset: 0,
                                                len: SEG_LEN,
                                            },
                                            VortexColumn::Primitive {
                                                array: PrimitiveArray::new(
                                                    Buffer::from(regions),
                                                    Validity::NonNullable,
                                                ),
                                                validity: Mask::new_true(SEG_LEN),
                                                offset: 0,
                                                len: SEG_LEN,
                                            },
                                            VortexColumn::Dict {
                                                codes: DictCodes::Primitive(PrimitiveArray::new(
                                                    Buffer::from(codes),
                                                    Validity::NonNullable,
                                                )),
                                                codes_validity: Mask::new_true(SEG_LEN),
                                                values: dict_vals.clone(),
                                                compacted: None,
                                                offset: 0,
                                                len: SEG_LEN,
                                            },
                                        ],
                                        len: SEG_LEN,
                                    };
                                    ws.ingest_segment(
                                        &seg,
                                        aggs_ref,
                                        scatter_spec_ref,
                                        &mut scratch,
                                        &mut bufs,
                                    )
                                    .expect("u128 1M dict ingest");
                                }
                            }
                            ws.flush_l2();
                            let finished = match ws {
                                WorkerState::FixedPlusStr(fps) => match fps.lane {
                                    FixedPlusStrLane::U128 { main, .. } => {
                                        main.finish(u16::try_from(w).expect("w fits u16"), aggs_ref)
                                    }
                                    FixedPlusStrLane::U64 { .. } => panic!("expected U128 lane"),
                                },
                                _ => panic!("expected FixedPlusStr"),
                            };
                            (finished, arena.into_vec())
                        }));
                    }
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("u128 ingest worker join"))
                        .collect()
                });

                let mut part_inputs: Vec<PartitionInput<(u128, HashedGermanStr)>> = (0
                    ..NUM_PARTITIONS)
                    .map(|_| PartitionInput::default())
                    .collect();
                let mut worker_arenas = Vec::with_capacity(workers);
                for (mut finished, arena_vec) in worker_results {
                    worker_arenas.push(arena_vec);
                    for (p, inp) in part_inputs.iter_mut().enumerate() {
                        inp.flushed.append(&mut finished.flushed[p]);
                        inp.scattered.append(&mut finished.scattered[p]);
                    }
                }
                let frozen_dicts = shared_dicts.freeze().expect("freeze u128 dicts");
                let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
                let ingest_res = IngestReservationPool::new(Vec::new());
                let part_slots: Vec<PartitionSlot<(u128, HashedGermanStr)>> = part_inputs
                    .into_iter()
                    .map(|p| Mutex::new(Some(p)))
                    .collect();
                let parts_per_worker = NUM_PARTITIONS / workers;

                reset_merge_scatter_metrics();
                let merged_rows: i64 = std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(workers);
                    for w in 0..workers {
                        let pool = Arc::clone(&pool);
                        let store_ref = &store;
                        let aggs_ref = &aggs;
                        let scatter_spec_ref = &scatter_spec;
                        let output_schema_ref = &wide_output_schema;
                        let ingest_res_ref = &ingest_res;
                        let part_slots_ref = &part_slots;
                        handles.push(scope.spawn(move || {
                            let merge_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                            let ctx = MergeContext {
                                aggs: aggs_ref,
                                scatter_spec: scatter_spec_ref,
                                mode: AggregateOutputMode::Final,
                                having: &[],
                                top_k: None,
                                num_key_cols: 3,
                                store: store_ref,
                                hasher: &merge_hasher,
                                output_schema: output_schema_ref,
                                ingest_res: ingest_res_ref,
                            };
                            let mut scratch = MergeScratch::new(aggs_ref.len());
                            let mut table = MergeTable::<(u128, HashedGermanStr)>::new(aggs_ref);
                            let mut tracked = TrackedReservation::new(
                                format!("wave_r2_{dict_label}_m{w}"),
                                &pool,
                            );
                            let max_groups = owner_region_max_groups::<(u128, HashedGermanStr)>(
                                ctx.aggs,
                                pool_owner_region_bytes(&pool, 1),
                            )
                            .expect("pool fits");
                            let mut local_rows = 0i64;
                            for lp in 0..parts_per_worker {
                                let p = w * parts_per_worker + lp;
                                let inp = part_slots_ref[p]
                                    .lock()
                                    .expect("slot lock")
                                    .take()
                                    .expect("partition present");
                                let batches = execute_merge_partition_inner(
                                    inp,
                                    &ctx,
                                    &mut tracked,
                                    MergeWorkerState {
                                        scratch: &mut scratch,
                                        reusable_table: &mut table,
                                        max_groups,
                                        cancel: None,
                                    },
                                    (
                                        &|k_opt, ci| {
                                            let (fixed, hgs) = k_opt.expect("non-null");
                                            match wide_fps_schema.output_order[ci] {
                                                FixedPlusStrOutputSlot::Fixed(fi) => {
                                                    wide_fps_schema
                                                        .fixed_schema
                                                        .borrowed_sort_val(fixed, fi)
                                                }
                                                FixedPlusStrOutputSlot::Str => {
                                                    BorrowedSortVal::German(hgs.str)
                                                }
                                            }
                                        },
                                        &|ks| {
                                            let fk: Vec<u128> =
                                                ks.iter().map(|k| k.expect("non-null").0).collect();
                                            let sk: Vec<GermanStr> = ks
                                                .iter()
                                                .map(|k| k.expect("non-null").1.str)
                                                .collect();
                                            wide_fps_schema.decode_keys(&fk, &sk, store_ref)
                                        },
                                    ),
                                )
                                .expect("u128 1M source-run fold merge");
                                assert_eq!(table.hashes.capacity(), 0);
                                for b in &batches {
                                    local_rows += b
                                        .column(3)
                                        .as_any()
                                        .downcast_ref::<arrow::array::Int64Array>()
                                        .expect("count col")
                                        .values()
                                        .iter()
                                        .sum::<i64>();
                                }
                            }
                            drop(table);
                            drop(scratch);
                            drop(tracked);
                            local_rows
                        }));
                    }
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("u128 merge worker join"))
                        .sum()
                });

                let snap = merge_scatter_metrics_snapshot();
                assert_eq!(
                    usize::try_from(merged_rows).expect("fits"),
                    MATRIX_N,
                    "{dict_label}: exact 1,048,576 row conservation"
                );
                assert_eq!(
                    snap.merge_string_bytes_hashed, 0,
                    "{dict_label}: merge_string_bytes_hashed must be 0 at N=1,048,576"
                );
                drop(frozen_dicts);
                assert_eq!(pool.reserved(), 0, "{dict_label}: pool must drain to 0");
            }
        }
    }

    /// Wave S4 realistic-scale regression test for keyed 128-bit `Fp128`
    /// (`[u64; 2]`, `exact: true`) dictionary-encoded `FixedPlusStr` composite
    /// grouping:
    /// - exercises `N = 1,048,576` raw non-RLE rows with repeated keys across
    ///   `u64` (`CompactFixed64StrKey`, 32 B) and `u128` (`(u128, HashedGermanStr)`,
    ///   48 B) fixed widths, flat (`VarBinViewArray`) and front-coded
    ///   (`RetainedFlatDict`) dictionaries, and workers `{1, 4}`;
    /// - asserts `str_store_eq_calls == 0`, `merge_string_bytes_hashed == 0`,
    ///   `source_hash_scratch_bytes == 0`, `string_arena_bytes_copied == 0`,
    ///   exact group counts, exact output string parity (including Top-K
    ///   `ORDER BY count DESC, search_phrase ASC LIMIT 25` lexical tie-break),
    ///   cross-dictionary `Fp128` merge parity, and `pool.reserved() == 0`;
    /// - runs non-vacuous positive controls proving `StrStore::eq` increments
    ///   `str_store_eq_calls` and `StrArena` copies increment
    ///   `string_arena_bytes_copied`.
    #[test]
    fn test_wave_s4_fixed_plus_str_fp128_zero_byte_eq_and_zero_arena_copy() {
        use std::sync::Arc;

        use arrow::array::{Int32Array, Int64Array, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use datafusion::common::hash_utils::LocalByteHasher;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
        use vortex::array::dtype::{DType, Nullability};
        use vortex::array::validity::Validity;
        use vortex::buffer::Buffer;
        use vortex::mask::Mask;

        use crate::oracle::vortex_engine::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
        use crate::oracle::vortex_engine::german_str::{
            BYTE_HASHER_SEED, GermanStr, HashedGermanStr, SharedBorrowedDictRegistry, StrArena,
            StrStore,
        };
        use crate::oracle::vortex_engine::ingest::{
            FixedPlusStrLane, SegmentScratchBufs, WorkerState,
        };
        use crate::oracle::vortex_engine::key_layout::{
            CompactFixed64StrKey, FixedPlusStrOutputSlot, GroupKey, KeyLayout,
        };
        use crate::oracle::vortex_engine::memory::{IngestReservationPool, TrackedReservation};
        use crate::oracle::vortex_engine::partitions::{
            PartitionInput, PartitionSlot, merge_scatter_metrics_snapshot,
            reset_merge_scatter_metrics,
        };
        use crate::oracle::vortex_engine::top_k::{BorrowedSortVal, TopKSortCol, TopKSpec};
        use crate::oracle::vortex_engine::vector::{
            DecodedSegment, DictCodes, DictValuesCache, VortexColumn, WorkerScratch,
        };
        use crate::storage::file_cache::{
            CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, ObjectIdentity,
            RetainedFlatDict, varbin_array_from_retained_flat_dict,
        };
        use wyrd_spec::DataTenantId;

        const MATRIX_N: usize = 1_048_576;
        const SEG_LEN: usize = 16_384;
        // 262,144 distinct composite keys (4 rows per key), strictly exceeding
        // `INGEST_L2_MAX_ENTRIES` so workers overflow L2 into scatter and merge
        // probes hit `GroupKey::eq_key` on every repeated key without RLE.
        const DISTINCT_KEYS: usize = 262_144;
        const ROWS_PER_KEY: i64 = 4;
        const TOP_K_LIMIT: usize = 25;

        const { assert!(MATRIX_N == DISTINCT_KEYS * 4) };

        const { assert!(size_of::<CompactFixed64StrKey>() == 32) };
        const { assert!(<CompactFixed64StrKey as GroupKey>::CHEAP_REHASH) };
        const { assert!(!<CompactFixed64StrKey as GroupKey>::STORES_HASH) };
        const { assert!(<(u128, HashedGermanStr) as GroupKey>::CHEAP_REHASH) };
        const { assert!(!<(u128, HashedGermanStr) as GroupKey>::STORES_HASH) };

        let aggs = [AggKind::CountStar];
        let scatter_spec = ScatterSpec::build(&aggs);

        // 256 long (>12 B) distinct dictionary strings so every non-empty
        // string would require out-of-line handling if not keyed by Fp128.
        let dict_strings: Vec<String> = (0..256usize)
            .map(|i| format!("wyrd_fp128_composite_search_phrase_entry_{i:04}"))
            .collect();

        let flat_dict_arr =
            VarBinViewArray::from_iter_str(dict_strings.iter().map(String::as_str)).into_array();

        let mut fc_bytes = Vec::new();
        let mut fc_offsets = Vec::with_capacity(dict_strings.len() + 1);
        fc_offsets.push(0u32);
        for s in &dict_strings {
            fc_bytes.extend_from_slice(s.as_bytes());
            fc_offsets.push(u32::try_from(fc_bytes.len()).expect("offsets fit u32"));
        }
        let flat_dict = FlatDict {
            offsets: Buffer::from(fc_offsets),
            bytes: fc_bytes,
            is_sorted: true,
            empty_code: None,
            is_binary: false,
        };
        let file_cache = ImmutableFileCache::new(64 * 1024 * 1024, None);
        let flat_dict_key = FlatDictKey {
            tenant_id: DataTenantId::new(uuid::Uuid::now_v7()).expect("valid tenant id"),
            object: ObjectIdentity::from_path("test/wave_s4_front_coded.vortex", None),
            col_id: 1,
            dict_slice_id: 0,
        };
        let CacheOutcome::Cached(cached_flat) = file_cache
            .get_or_insert_flat_dict(flat_dict_key, flat_dict.retained_bytes(), || {
                Ok::<_, ()>(flat_dict)
            })
            .expect("cache admits front-coded dict")
        else {
            panic!("expected cached FlatDict");
        };
        let front_coded_dict_arr = varbin_array_from_retained_flat_dict(
            RetainedFlatDict::Cached(cached_flat),
            DType::Utf8(Nullability::NonNullable),
        );

        // --- 1. Narrow `u64` (`CompactFixed64StrKey`, 32 B) matrix ---
        let u64_key_cols = vec![
            (
                0usize,
                Arc::new(Field::new("user_id", DataType::Int64, false)),
            ),
            (
                1usize,
                Arc::new(Field::new("search_phrase", DataType::Utf8, true)),
            ),
        ];
        let u64_layout = KeyLayout::choose(&u64_key_cols);
        let KeyLayout::FixedPlusStr(u64_fps_schema) = &u64_layout else {
            panic!("expected narrow FixedPlusStr layout");
        };
        assert!(u64_fps_schema.is_narrow_fixed());
        let u64_output_schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let u64_top_k = TopKSpec {
            sort_cols: vec![
                TopKSortCol {
                    output_col: 2,
                    descending: true,
                    nulls_first: false,
                },
                TopKSortCol {
                    output_col: 1,
                    descending: false,
                    nulls_first: false,
                },
                TopKSortCol {
                    output_col: 0,
                    descending: false,
                    nulls_first: false,
                },
            ],
            limit: TOP_K_LIMIT,
        };

        for (label, dict_values, workers) in [
            ("u64_flat_w1", flat_dict_arr.clone(), 1usize),
            ("u64_flat_w4", flat_dict_arr.clone(), 4usize),
            ("u64_front_coded_w1", front_coded_dict_arr.clone(), 1usize),
            ("u64_front_coded_w4", front_coded_dict_arr.clone(), 4usize),
        ] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024 * 1024));
            let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
            let total_segs = MATRIX_N / SEG_LEN;
            let segs_per_worker = total_segs / workers;

            reset_merge_scatter_metrics();

            let worker_results: Vec<_> = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(workers);
                for w in 0..workers {
                    let pool = Arc::clone(&pool);
                    let shared_dicts_ref = &shared_dicts;
                    let layout_ref = &u64_layout;
                    let aggs_ref = &aggs;
                    let scatter_spec_ref = &scatter_spec;
                    let dict_vals = dict_values.clone();
                    let dict_len = dict_strings.len();
                    handles.push(scope.spawn(move || {
                        let mut ws = WorkerState::new_with_pool(
                            layout_ref,
                            aggs_ref,
                            scatter_spec_ref,
                            None,
                            Some(&pool),
                        );
                        let mut local_dicts = Vec::new();
                        let mut arena = StrArena::new();
                        let worker_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                        let mut dict_cache = DictValuesCache::default();
                        let mut vx_ctx = vortex::array::ExecutionCtx::new(
                            vortex::session::VortexSession::empty(),
                        );
                        let mut bufs = SegmentScratchBufs::default();
                        {
                            let mut scratch = WorkerScratch {
                                shared_dicts: shared_dicts_ref,
                                local_dicts: &mut local_dicts,
                                arena: &mut arena,
                                hasher: &worker_hasher,
                                dict_cache: &mut dict_cache,
                                shared_eval: None,
                                ctx: &mut vx_ctx,
                            };
                            for ls in 0..segs_per_worker {
                                let seg_idx = w * segs_per_worker + ls;
                                let base_row = seg_idx * SEG_LEN;
                                let mut uids = Vec::with_capacity(SEG_LEN);
                                let mut codes = Vec::with_capacity(SEG_LEN);
                                for r in 0..SEG_LEN {
                                    let g = base_row + r;
                                    // Non-RLE interleaved key across all 4 repetitions.
                                    let key_id = g % DISTINCT_KEYS;
                                    uids.push(i64::try_from(key_id).expect("fits i64"));
                                    codes.push(
                                        u32::try_from((key_id * 37) % dict_len).expect("u32"),
                                    );
                                }
                                let seg = DecodedSegment {
                                    columns: vec![
                                        VortexColumn::Primitive {
                                            array: PrimitiveArray::new(
                                                Buffer::from(uids),
                                                Validity::NonNullable,
                                            ),
                                            validity: Mask::new_true(SEG_LEN),
                                            offset: 0,
                                            len: SEG_LEN,
                                        },
                                        VortexColumn::Dict {
                                            codes: DictCodes::Primitive(PrimitiveArray::new(
                                                Buffer::from(codes),
                                                Validity::NonNullable,
                                            )),
                                            codes_validity: Mask::new_true(SEG_LEN),
                                            values: dict_vals.clone(),
                                            compacted: None,
                                            offset: 0,
                                            len: SEG_LEN,
                                        },
                                    ],
                                    len: SEG_LEN,
                                };
                                ws.ingest_segment(
                                    &seg,
                                    aggs_ref,
                                    scatter_spec_ref,
                                    &mut scratch,
                                    &mut bufs,
                                )
                                .expect("s4 u64 ingest");
                            }
                        }
                        ws.flush_l2();
                        let finished = match ws {
                            WorkerState::FixedPlusStr(fps) => match fps.lane {
                                FixedPlusStrLane::U64 { main, .. } => {
                                    main.finish(u16::try_from(w).expect("w fits u16"), aggs_ref)
                                }
                                FixedPlusStrLane::U128 { .. } => panic!("expected U64 lane"),
                            },
                            _ => panic!("expected FixedPlusStr"),
                        };
                        (finished, arena.into_vec())
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().expect("s4 u64 ingest join"))
                    .collect()
            });

            let mut part_inputs: Vec<PartitionInput<CompactFixed64StrKey>> = (0..NUM_PARTITIONS)
                .map(|_| PartitionInput::default())
                .collect();
            let mut worker_arenas = Vec::with_capacity(workers);
            for (mut finished, arena_vec) in worker_results {
                assert!(
                    arena_vec.is_empty(),
                    "{label}: dict-encoded FixedPlusStr must copy 0 bytes to worker arena"
                );
                worker_arenas.push(arena_vec);
                for (p, inp) in part_inputs.iter_mut().enumerate() {
                    inp.flushed.append(&mut finished.flushed[p]);
                    inp.scattered.append(&mut finished.scattered[p]);
                }
            }
            let frozen_dicts = shared_dicts.freeze().expect("freeze s4 u64 dicts");
            let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
            let ingest_res = IngestReservationPool::new(Vec::new());
            let part_slots: Vec<PartitionSlot<CompactFixed64StrKey>> = part_inputs
                .into_iter()
                .map(|p| Mutex::new(Some(p)))
                .collect();
            let parts_per_worker = NUM_PARTITIONS / workers;

            let (total_groups, total_rows, mut top_k_candidates): (
                usize,
                i64,
                Vec<(i64, String, i64)>,
            ) = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(workers);
                for w in 0..workers {
                    let pool = Arc::clone(&pool);
                    let store_ref = &store;
                    let aggs_ref = &aggs;
                    let scatter_spec_ref = &scatter_spec;
                    let output_schema_ref = &u64_output_schema;
                    let ingest_res_ref = &ingest_res;
                    let part_slots_ref = &part_slots;
                    let dict_strings_ref = &dict_strings;
                    let top_k_ref = &u64_top_k;
                    handles.push(scope.spawn(move || {
                        let merge_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                        let ctx = MergeContext {
                            aggs: aggs_ref,
                            scatter_spec: scatter_spec_ref,
                            mode: AggregateOutputMode::Final,
                            having: &[],
                            top_k: None,
                            num_key_cols: 2,
                            store: store_ref,
                            hasher: &merge_hasher,
                            output_schema: output_schema_ref,
                            ingest_res: ingest_res_ref,
                        };
                        let mut scratch = MergeScratch::new(aggs_ref.len());
                        let mut table = MergeTable::<CompactFixed64StrKey>::new(aggs_ref);
                        let mut tracked =
                            TrackedReservation::new(format!("wave_s4_{label}_m{w}"), &pool);
                        let max_groups = owner_region_max_groups::<CompactFixed64StrKey>(
                            ctx.aggs,
                            pool_owner_region_bytes(&pool, 1),
                        )
                        .expect("pool fits");
                        let mut local_groups = 0usize;
                        let mut local_rows = 0i64;
                        let mut local_top_k: Vec<(i64, String, i64)> = Vec::new();
                        for lp in 0..parts_per_worker {
                            let p = w * parts_per_worker + lp;
                            let inp = part_slots_ref[p]
                                .lock()
                                .expect("slot lock")
                                .take()
                                .expect("partition present");
                            let batches = execute_merge_partition_inner(
                                inp,
                                &ctx,
                                &mut tracked,
                                MergeWorkerState {
                                    scratch: &mut scratch,
                                    reusable_table: &mut table,
                                    max_groups,
                                    cancel: None,
                                },
                                (
                                    &|k_opt, ci| {
                                        let k = k_opt.expect("non-null");
                                        match u64_fps_schema.output_order[ci] {
                                            FixedPlusStrOutputSlot::Fixed(fi) => u64_fps_schema
                                                .fixed_schema
                                                .borrowed_sort_val(u128::from(k.fixed), fi),
                                            FixedPlusStrOutputSlot::Str => {
                                                BorrowedSortVal::German(k.str)
                                            }
                                        }
                                    },
                                    &|ks| {
                                        let fk: Vec<u128> = ks
                                            .iter()
                                            .map(|k| u128::from(k.expect("non-null").fixed))
                                            .collect();
                                        let sk: Vec<GermanStr> =
                                            ks.iter().map(|k| k.expect("non-null").str).collect();
                                        u64_fps_schema.decode_keys(&fk, &sk, store_ref)
                                    },
                                ),
                            )
                            .expect("s4 u64 merge");
                            assert_eq!(table.hashes.capacity(), 0);
                            for b in &batches {
                                let uids = b
                                    .column(0)
                                    .as_any()
                                    .downcast_ref::<Int64Array>()
                                    .expect("uid col");
                                let strs = b
                                    .column(1)
                                    .as_any()
                                    .downcast_ref::<StringArray>()
                                    .expect("str col");
                                let cnts = b
                                    .column(2)
                                    .as_any()
                                    .downcast_ref::<Int64Array>()
                                    .expect("cnt col");
                                local_groups += b.num_rows();
                                for r in 0..b.num_rows() {
                                    let uid = uids.value(r);
                                    let expected_str = &dict_strings_ref[(usize::try_from(uid)
                                        .expect("uid")
                                        * 37)
                                        % dict_strings_ref.len()];
                                    assert_eq!(
                                        strs.value(r),
                                        expected_str.as_str(),
                                        "{label}: output string mismatch for uid={uid}"
                                    );
                                    assert_eq!(
                                        cnts.value(r),
                                        ROWS_PER_KEY,
                                        "{label}: exact group count mismatch for uid={uid}"
                                    );
                                    local_rows += cnts.value(r);
                                    if local_top_k.len() < top_k_ref.limit
                                        || (strs.value(r), uid)
                                            < (
                                                local_top_k[top_k_ref.limit - 1].1.as_str(),
                                                local_top_k[top_k_ref.limit - 1].0,
                                            )
                                    {
                                        local_top_k.push((
                                            uid,
                                            strs.value(r).to_owned(),
                                            cnts.value(r),
                                        ));
                                        local_top_k.sort_by(|a, b| {
                                            b.2.cmp(&a.2)
                                                .then_with(|| a.1.cmp(&b.1))
                                                .then_with(|| a.0.cmp(&b.0))
                                        });
                                        local_top_k.truncate(top_k_ref.limit);
                                    }
                                }
                            }
                        }
                        drop(table);
                        drop(scratch);
                        drop(tracked);
                        (local_groups, local_rows, local_top_k)
                    }));
                }
                let mut g = 0usize;
                let mut r = 0i64;
                let mut top = Vec::new();
                for h in handles {
                    let (lg, lr, mut lt) = h.join().expect("s4 u64 merge join");
                    g += lg;
                    r += lr;
                    top.append(&mut lt);
                }
                (g, r, top)
            });

            top_k_candidates.sort_by(|a, b| {
                b.2.cmp(&a.2)
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| a.0.cmp(&b.0))
            });
            top_k_candidates.truncate(TOP_K_LIMIT);
            assert_eq!(top_k_candidates.len(), TOP_K_LIMIT);
            assert_eq!(
                top_k_candidates[0].1, dict_strings[0],
                "{label}: top-K lexical tie-break must resolve dictionary entry 0 first"
            );

            let snap = merge_scatter_metrics_snapshot();
            assert_eq!(
                total_groups, DISTINCT_KEYS,
                "{label}: exact distinct group count"
            );
            assert_eq!(
                usize::try_from(total_rows).expect("fits"),
                MATRIX_N,
                "{label}: exact 1,048,576 row conservation"
            );
            assert_eq!(
                snap.str_store_eq_calls, 0,
                "{label}: Fp128 exact keying must invoke 0 StrStore::eq calls"
            );
            assert_eq!(
                snap.merge_string_bytes_hashed, 0,
                "{label}: merge_string_bytes_hashed must be 0"
            );
            assert_eq!(
                snap.string_arena_bytes_copied, 0,
                "{label}: string_arena_bytes_copied must be 0"
            );
            drop(frozen_dicts);
            assert_eq!(pool.reserved(), 0, "{label}: pool must drain to 0");
        }

        // --- 2. Wide `u128` (`(u128, HashedGermanStr)`, 48 B) matrix ---
        let wide_key_cols = vec![
            (
                0usize,
                Arc::new(Field::new("user_id", DataType::Int64, true)),
            ),
            (
                1usize,
                Arc::new(Field::new("region_id", DataType::Int32, false)),
            ),
            (
                2usize,
                Arc::new(Field::new("search_phrase", DataType::Utf8, true)),
            ),
        ];
        let wide_layout = KeyLayout::choose(&wide_key_cols);
        let KeyLayout::FixedPlusStr(wide_fps_schema) = &wide_layout else {
            panic!("expected wide FixedPlusStr layout");
        };
        assert!(!wide_fps_schema.is_narrow_fixed());
        let wide_output_schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, true),
            Field::new("region_id", DataType::Int32, false),
            Field::new("search_phrase", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));

        for (label, dict_values, workers) in [
            ("u128_flat_w1", flat_dict_arr.clone(), 1usize),
            ("u128_flat_w4", flat_dict_arr.clone(), 4usize),
            ("u128_front_coded_w1", front_coded_dict_arr.clone(), 1usize),
            ("u128_front_coded_w4", front_coded_dict_arr.clone(), 4usize),
        ] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024 * 1024));
            let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
            let total_segs = MATRIX_N / SEG_LEN;
            let segs_per_worker = total_segs / workers;

            reset_merge_scatter_metrics();

            let worker_results: Vec<_> = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(workers);
                for w in 0..workers {
                    let pool = Arc::clone(&pool);
                    let shared_dicts_ref = &shared_dicts;
                    let layout_ref = &wide_layout;
                    let aggs_ref = &aggs;
                    let scatter_spec_ref = &scatter_spec;
                    let dict_vals = dict_values.clone();
                    let dict_len = dict_strings.len();
                    handles.push(scope.spawn(move || {
                        let mut ws = WorkerState::new_with_pool(
                            layout_ref,
                            aggs_ref,
                            scatter_spec_ref,
                            None,
                            Some(&pool),
                        );
                        let mut local_dicts = Vec::new();
                        let mut arena = StrArena::new();
                        let worker_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                        let mut dict_cache = DictValuesCache::default();
                        let mut vx_ctx = vortex::array::ExecutionCtx::new(
                            vortex::session::VortexSession::empty(),
                        );
                        let mut bufs = SegmentScratchBufs::default();
                        {
                            let mut scratch = WorkerScratch {
                                shared_dicts: shared_dicts_ref,
                                local_dicts: &mut local_dicts,
                                arena: &mut arena,
                                hasher: &worker_hasher,
                                dict_cache: &mut dict_cache,
                                shared_eval: None,
                                ctx: &mut vx_ctx,
                            };
                            for ls in 0..segs_per_worker {
                                let seg_idx = w * segs_per_worker + ls;
                                let base_row = seg_idx * SEG_LEN;
                                let mut uids = Vec::with_capacity(SEG_LEN);
                                let mut regions = Vec::with_capacity(SEG_LEN);
                                let mut codes = Vec::with_capacity(SEG_LEN);
                                for r in 0..SEG_LEN {
                                    let g = base_row + r;
                                    let key_id = g % DISTINCT_KEYS;
                                    uids.push(i64::try_from(key_id).expect("fits i64"));
                                    regions.push(i32::try_from(key_id % 1024).expect("fits i32"));
                                    codes.push(
                                        u32::try_from((key_id * 37) % dict_len).expect("u32"),
                                    );
                                }
                                let seg = DecodedSegment {
                                    columns: vec![
                                        VortexColumn::Primitive {
                                            array: PrimitiveArray::new(
                                                Buffer::from(uids),
                                                Validity::AllValid,
                                            ),
                                            validity: Mask::new_true(SEG_LEN),
                                            offset: 0,
                                            len: SEG_LEN,
                                        },
                                        VortexColumn::Primitive {
                                            array: PrimitiveArray::new(
                                                Buffer::from(regions),
                                                Validity::NonNullable,
                                            ),
                                            validity: Mask::new_true(SEG_LEN),
                                            offset: 0,
                                            len: SEG_LEN,
                                        },
                                        VortexColumn::Dict {
                                            codes: DictCodes::Primitive(PrimitiveArray::new(
                                                Buffer::from(codes),
                                                Validity::NonNullable,
                                            )),
                                            codes_validity: Mask::new_true(SEG_LEN),
                                            values: dict_vals.clone(),
                                            compacted: None,
                                            offset: 0,
                                            len: SEG_LEN,
                                        },
                                    ],
                                    len: SEG_LEN,
                                };
                                ws.ingest_segment(
                                    &seg,
                                    aggs_ref,
                                    scatter_spec_ref,
                                    &mut scratch,
                                    &mut bufs,
                                )
                                .expect("s4 u128 ingest");
                            }
                        }
                        ws.flush_l2();
                        let finished = match ws {
                            WorkerState::FixedPlusStr(fps) => match fps.lane {
                                FixedPlusStrLane::U128 { main, .. } => {
                                    main.finish(u16::try_from(w).expect("w fits u16"), aggs_ref)
                                }
                                FixedPlusStrLane::U64 { .. } => panic!("expected U128 lane"),
                            },
                            _ => panic!("expected FixedPlusStr"),
                        };
                        (finished, arena.into_vec())
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().expect("s4 u128 ingest join"))
                    .collect()
            });

            let mut part_inputs: Vec<PartitionInput<(u128, HashedGermanStr)>> = (0..NUM_PARTITIONS)
                .map(|_| PartitionInput::default())
                .collect();
            let mut worker_arenas = Vec::with_capacity(workers);
            for (mut finished, arena_vec) in worker_results {
                assert!(
                    arena_vec.is_empty(),
                    "{label}: dict-encoded wide FixedPlusStr must copy 0 bytes to worker arena"
                );
                worker_arenas.push(arena_vec);
                for (p, inp) in part_inputs.iter_mut().enumerate() {
                    inp.flushed.append(&mut finished.flushed[p]);
                    inp.scattered.append(&mut finished.scattered[p]);
                }
            }
            let frozen_dicts = shared_dicts.freeze().expect("freeze s4 u128 dicts");
            let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
            let ingest_res = IngestReservationPool::new(Vec::new());
            let part_slots: Vec<PartitionSlot<(u128, HashedGermanStr)>> = part_inputs
                .into_iter()
                .map(|p| Mutex::new(Some(p)))
                .collect();
            let parts_per_worker = NUM_PARTITIONS / workers;

            let (total_groups, total_rows): (usize, i64) = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(workers);
                for w in 0..workers {
                    let pool = Arc::clone(&pool);
                    let store_ref = &store;
                    let aggs_ref = &aggs;
                    let scatter_spec_ref = &scatter_spec;
                    let output_schema_ref = &wide_output_schema;
                    let ingest_res_ref = &ingest_res;
                    let part_slots_ref = &part_slots;
                    let dict_strings_ref = &dict_strings;
                    handles.push(scope.spawn(move || {
                        let merge_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                        let ctx = MergeContext {
                            aggs: aggs_ref,
                            scatter_spec: scatter_spec_ref,
                            mode: AggregateOutputMode::Final,
                            having: &[],
                            top_k: None,
                            num_key_cols: 3,
                            store: store_ref,
                            hasher: &merge_hasher,
                            output_schema: output_schema_ref,
                            ingest_res: ingest_res_ref,
                        };
                        let mut scratch = MergeScratch::new(aggs_ref.len());
                        let mut table = MergeTable::<(u128, HashedGermanStr)>::new(aggs_ref);
                        let mut tracked =
                            TrackedReservation::new(format!("wave_s4_{label}_m{w}"), &pool);
                        let max_groups = owner_region_max_groups::<(u128, HashedGermanStr)>(
                            ctx.aggs,
                            pool_owner_region_bytes(&pool, 1),
                        )
                        .expect("pool fits");
                        let mut local_groups = 0usize;
                        let mut local_rows = 0i64;
                        for lp in 0..parts_per_worker {
                            let p = w * parts_per_worker + lp;
                            let inp = part_slots_ref[p]
                                .lock()
                                .expect("slot lock")
                                .take()
                                .expect("partition present");
                            let batches = execute_merge_partition_inner(
                                inp,
                                &ctx,
                                &mut tracked,
                                MergeWorkerState {
                                    scratch: &mut scratch,
                                    reusable_table: &mut table,
                                    max_groups,
                                    cancel: None,
                                },
                                (
                                    &|k_opt, ci| {
                                        let (fixed, hgs) = k_opt.expect("non-null");
                                        match wide_fps_schema.output_order[ci] {
                                            FixedPlusStrOutputSlot::Fixed(fi) => wide_fps_schema
                                                .fixed_schema
                                                .borrowed_sort_val(fixed, fi),
                                            FixedPlusStrOutputSlot::Str => {
                                                BorrowedSortVal::German(hgs.str)
                                            }
                                        }
                                    },
                                    &|ks| {
                                        let fk: Vec<u128> =
                                            ks.iter().map(|k| k.expect("non-null").0).collect();
                                        let sk: Vec<GermanStr> =
                                            ks.iter().map(|k| k.expect("non-null").1.str).collect();
                                        wide_fps_schema.decode_keys(&fk, &sk, store_ref)
                                    },
                                ),
                            )
                            .expect("s4 u128 merge");
                            assert_eq!(table.hashes.capacity(), 0);
                            for b in &batches {
                                let uids = b
                                    .column(0)
                                    .as_any()
                                    .downcast_ref::<Int64Array>()
                                    .expect("uid col");
                                let regs = b
                                    .column(1)
                                    .as_any()
                                    .downcast_ref::<Int32Array>()
                                    .expect("region col");
                                let strs = b
                                    .column(2)
                                    .as_any()
                                    .downcast_ref::<StringArray>()
                                    .expect("str col");
                                let cnts = b
                                    .column(3)
                                    .as_any()
                                    .downcast_ref::<Int64Array>()
                                    .expect("cnt col");
                                local_groups += b.num_rows();
                                for r in 0..b.num_rows() {
                                    let uid = uids.value(r);
                                    let key_id = usize::try_from(uid).expect("uid");
                                    assert_eq!(
                                        regs.value(r),
                                        i32::try_from(key_id % 1024).expect("fits i32")
                                    );
                                    let expected_str =
                                        &dict_strings_ref[(key_id * 37) % dict_strings_ref.len()];
                                    assert_eq!(
                                        strs.value(r),
                                        expected_str.as_str(),
                                        "{label}: output string mismatch for uid={uid}"
                                    );
                                    assert_eq!(
                                        cnts.value(r),
                                        ROWS_PER_KEY,
                                        "{label}: exact group count mismatch for uid={uid}"
                                    );
                                    local_rows += cnts.value(r);
                                }
                            }
                        }
                        drop(table);
                        drop(scratch);
                        drop(tracked);
                        (local_groups, local_rows)
                    }));
                }
                let mut g = 0usize;
                let mut r = 0i64;
                for h in handles {
                    let (lg, lr) = h.join().expect("s4 u128 merge join");
                    g += lg;
                    r += lr;
                }
                (g, r)
            });

            let snap = merge_scatter_metrics_snapshot();
            assert_eq!(
                total_groups, DISTINCT_KEYS,
                "{label}: exact distinct group count"
            );
            assert_eq!(
                usize::try_from(total_rows).expect("fits"),
                MATRIX_N,
                "{label}: exact 1,048,576 row conservation"
            );
            assert_eq!(
                snap.str_store_eq_calls, 0,
                "{label}: Fp128 exact keying must invoke 0 StrStore::eq calls"
            );
            assert_eq!(
                snap.merge_string_bytes_hashed, 0,
                "{label}: merge_string_bytes_hashed must be 0"
            );
            assert_eq!(
                snap.string_arena_bytes_copied, 0,
                "{label}: string_arena_bytes_copied must be 0"
            );
            drop(frozen_dicts);
            assert_eq!(pool.reserved(), 0, "{label}: pool must drain to 0");
        }

        // --- 3. Cross-dictionary Fp128 exact merge + StreamingTopK ORDER BY parity ---
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
            let mut ws =
                WorkerState::new_with_pool(&u64_layout, &aggs, &scatter_spec, None, Some(&pool));
            let mut local_dicts = Vec::new();
            let mut arena = StrArena::new();
            let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
            let mut dict_cache = DictValuesCache::default();
            let mut vx_ctx =
                vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
            let mut bufs = SegmentScratchBufs::default();

            reset_merge_scatter_metrics();
            {
                let mut scratch = WorkerScratch {
                    shared_dicts: &shared_dicts,
                    local_dicts: &mut local_dicts,
                    arena: &mut arena,
                    hasher: &hasher,
                    dict_cache: &mut dict_cache,
                    shared_eval: None,
                    ctx: &mut vx_ctx,
                };
                // Ingest 64 keys from flat dict, then the exact same 64 keys
                // from front-coded dict (distinct dict_slot, identical strings).
                for dict_vals in [flat_dict_arr, front_coded_dict_arr] {
                    let seg_len = 64usize;
                    let uids: Vec<i64> = (0..seg_len)
                        .map(|i| i64::try_from(i).expect("i64"))
                        .collect();
                    let codes: Vec<u32> = (0..seg_len)
                        .map(|i| u32::try_from(i).expect("u32"))
                        .collect();
                    let seg = DecodedSegment {
                        columns: vec![
                            VortexColumn::Primitive {
                                array: PrimitiveArray::new(
                                    Buffer::from(uids),
                                    Validity::NonNullable,
                                ),
                                validity: Mask::new_true(seg_len),
                                offset: 0,
                                len: seg_len,
                            },
                            VortexColumn::Dict {
                                codes: DictCodes::Primitive(PrimitiveArray::new(
                                    Buffer::from(codes),
                                    Validity::NonNullable,
                                )),
                                codes_validity: Mask::new_true(seg_len),
                                values: dict_vals,
                                compacted: None,
                                offset: 0,
                                len: seg_len,
                            },
                        ],
                        len: seg_len,
                    };
                    ws.ingest_segment(&seg, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                        .expect("cross-dict ingest");
                }
            }
            ws.flush_l2();
            let mut finished = match ws {
                WorkerState::FixedPlusStr(fps) => match fps.lane {
                    FixedPlusStrLane::U64 { main, .. } => main.finish(0, &aggs),
                    FixedPlusStrLane::U128 { .. } => panic!("expected U64 lane"),
                },
                _ => panic!("expected FixedPlusStr"),
            };
            let frozen_dicts = shared_dicts.freeze().expect("freeze cross dicts");
            let worker_arenas = vec![arena.into_vec()];
            let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
            let ingest_res = IngestReservationPool::new(Vec::new());
            let ctx = MergeContext {
                aggs: &aggs,
                scatter_spec: &scatter_spec,
                mode: AggregateOutputMode::Final,
                having: &[],
                top_k: Some(&u64_top_k),
                num_key_cols: 2,
                store: &store,
                hasher: &hasher,
                output_schema: &u64_output_schema,
                ingest_res: &ingest_res,
            };
            // Combine all 64 keys into one partition so `StreamingTopK` trims
            // 64 -> 25 using `BorrowedSortVal::German` lexical tie-breaking.
            let mut single_part = PartitionInput::<CompactFixed64StrKey>::default();
            for p in 0..NUM_PARTITIONS {
                single_part.flushed.append(&mut finished.flushed[p]);
                single_part.scattered.append(&mut finished.scattered[p]);
            }
            let part_inputs = vec![single_part];
            let mut tracked = TrackedReservation::new("wave_s4_cross_dict_topk", &pool);
            let batches = execute_merge_partitions_for_test(
                part_inputs,
                &ctx,
                &mut tracked,
                owner_region_max_groups::<CompactFixed64StrKey>(
                    ctx.aggs,
                    pool_owner_region_bytes(&pool, 1),
                )
                .expect("pool fits"),
                &|k_opt, ci| {
                    let k = k_opt.expect("non-null");
                    match u64_fps_schema.output_order[ci] {
                        FixedPlusStrOutputSlot::Fixed(fi) => u64_fps_schema
                            .fixed_schema
                            .borrowed_sort_val(u128::from(k.fixed), fi),
                        FixedPlusStrOutputSlot::Str => BorrowedSortVal::German(k.str),
                    }
                },
                &|ks| {
                    let fk: Vec<u128> = ks
                        .iter()
                        .map(|k| u128::from(k.expect("non-null").fixed))
                        .collect();
                    let sk: Vec<GermanStr> = ks.iter().map(|k| k.expect("non-null").str).collect();
                    u64_fps_schema.decode_keys(&fk, &sk, &store)
                },
            )
            .expect("cross-dict topk merge");
            let mut emitted: Vec<(i64, String, i64)> = Vec::new();
            for b in &batches {
                let uids = b
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("uid");
                let strs = b
                    .column(1)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .expect("str");
                let cnts = b
                    .column(2)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("cnt");
                for r in 0..b.num_rows() {
                    emitted.push((uids.value(r), strs.value(r).to_owned(), cnts.value(r)));
                }
            }
            assert_eq!(
                emitted.len(),
                TOP_K_LIMIT,
                "Top-K must emit exactly 25 rows"
            );
            for (rank, (uid, phrase, cnt)) in emitted.iter().enumerate() {
                assert_eq!(*uid, i64::try_from(rank).expect("i64"));
                assert_eq!(phrase.as_str(), dict_strings[rank].as_str());
                assert_eq!(
                    *cnt, 2,
                    "cross-dictionary equal strings must merge to count 2"
                );
            }
            let snap = merge_scatter_metrics_snapshot();
            assert_eq!(snap.str_store_eq_calls, 0);
            assert_eq!(snap.merge_string_bytes_hashed, 0);
            assert_eq!(snap.string_arena_bytes_copied, 0);
            drop(tracked);
            drop(finished);
            drop(local_dicts);
            drop(frozen_dicts);
            assert_eq!(pool.reserved(), 0);
        }

        // --- 4. Positive controls proving counters are non-vacuous ---
        {
            reset_merge_scatter_metrics();
            let mut arena = StrArena::new();
            let payload_a = b"wave_s4_positive_control_arena_string_alpha";
            let payload_b = b"wave_s4_positive_control_arena_string_bravo";
            let gs_a = GermanStr::from_bytes_in_arena(payload_a, &mut arena);
            let gs_b = GermanStr::from_bytes_in_arena(payload_b, &mut arena);
            let expected_copied = (payload_a.len() + payload_b.len()) as u64;
            assert_eq!(
                merge_scatter_metrics_snapshot().string_arena_bytes_copied,
                expected_copied,
                "positive control: StrArena copy must increment string_arena_bytes_copied"
            );

            let worker_arenas = vec![arena.into_vec()];
            let store = StrStore::new(&[], &worker_arenas);
            assert!(store.eq(gs_a, gs_a));
            assert!(!store.eq(gs_a, gs_b));
            assert_eq!(
                merge_scatter_metrics_snapshot().str_store_eq_calls,
                2,
                "positive control: StrStore::eq must increment str_store_eq_calls"
            );
        }

        // --- 5. Single-flight concurrent Fp128 build, tight-pool refusal, and
        //        mixed dict + plain keys with NULL vs "" separation ---
        {
            use std::sync::Barrier;

            // 5a. Concurrent single-flight build: 4 threads racing on the same
            //     dictionary slot must execute strictly 1 Fp128 table build and
            //     return identical `Arc<Vec<[u64; 2]>>` pointers with exact
            //     single-allocation memory reservation.
            let sf_strings: Vec<String> = (0..1024usize)
                .map(|i| format!("wyrd_single_flight_fp128_entry_{i:04}"))
                .collect();
            let sf_arr =
                VarBinViewArray::from_iter_str(sf_strings.iter().map(String::as_str)).into_array();
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let reg = SharedBorrowedDictRegistry::new(&pool, false);
            let mut vx_ctx =
                vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
            let (slot, decoded) = reg
                .get_or_decode_varbinview(&sf_arr, &mut vx_ctx)
                .expect("register decoded dict");
            let before_fp_reserved = pool.reserved();
            let expected_fp_bytes =
                sf_strings.len() * size_of::<[u64; 2]>() + size_of::<Vec<[u64; 2]>>();

            let barrier = Barrier::new(4);
            let results: Vec<_> = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(4);
                for _ in 0..4 {
                    let reg_ref = &reg;
                    let dec_ref = &decoded;
                    let bar_ref = &barrier;
                    handles.push(scope.spawn(move || {
                        bar_ref.wait();
                        reg_ref
                            .entry_fp128_for_decoded(slot, dec_ref)
                            .expect("single-flight entry_fp128_for_decoded")
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().expect("single-flight worker join"))
                    .collect()
            });
            assert_eq!(
                reg.fp128_build_count(),
                1,
                "4 concurrent workers on same slot must build Fp128 table strictly once"
            );
            for r in &results[1..] {
                assert!(
                    Arc::ptr_eq(&results[0], r),
                    "all concurrent workers must share the exact same Arc<Vec<[u64; 2]>>"
                );
            }
            assert_eq!(results[0].len(), sf_strings.len());
            assert_eq!(results[0].capacity(), sf_strings.len());
            assert_eq!(
                pool.reserved() - before_fp_reserved,
                expected_fp_bytes,
                "single-flight Fp128 reservation must match exact Vec bytes with zero 2x peak"
            );
            drop(results);
            drop(decoded);
            drop(reg);
            assert_eq!(pool.reserved(), 0, "single-flight pool must drain to 0");

            // 5b. Tight-pool admission refusal: pool with headroom smaller than
            //     `expected_fp_bytes` must fail with `ResourcesExhausted`, perform
            //     0 builds, and drain back to 0 on drop.
            let dict_bytes_only = {
                let probe_pool: Arc<dyn MemoryPool> =
                    Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
                let probe_reg = SharedBorrowedDictRegistry::new(&probe_pool, false);
                let _ = probe_reg
                    .get_or_decode_varbinview(&sf_arr, &mut vx_ctx)
                    .expect("probe dict");
                let used = probe_pool.reserved();
                drop(probe_reg);
                assert_eq!(probe_pool.reserved(), 0);
                used
            };
            let tight_limit = dict_bytes_only + expected_fp_bytes.saturating_sub(1);
            let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
            let tight_reg = SharedBorrowedDictRegistry::new(&tight_pool, false);
            let (tight_slot, tight_decoded) = tight_reg
                .get_or_decode_varbinview(&sf_arr, &mut vx_ctx)
                .expect("register dict inside tight pool");
            let err = tight_reg
                .entry_fp128_for_decoded(tight_slot, &tight_decoded)
                .expect_err("tight pool must refuse Fp128 allocation");
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted, got {err:?}"
            );
            assert_eq!(
                tight_reg.fp128_build_count(),
                0,
                "refused Fp128 reservation must perform 0 builds"
            );
            drop(tight_decoded);
            drop(tight_reg);
            assert_eq!(tight_pool.reserved(), 0, "tight pool must drain to 0");

            // 5c. Mixed dict (Fp128) + plain (VarBinView) keys AND NULL vs ""
            //     separation in FixedPlusStr (`u64` lane).
            let mix_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let mix_shared_dicts = SharedBorrowedDictRegistry::new(&mix_pool, false);
            let mut mix_ws = WorkerState::new_with_pool(
                &u64_layout,
                &aggs,
                &scatter_spec,
                None,
                Some(&mix_pool),
            );
            let mut mix_local_dicts = Vec::new();
            let mut mix_arena = StrArena::new();
            let mix_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
            let mut mix_dict_cache = DictValuesCache::default();
            let mut mix_bufs = SegmentScratchBufs::default();

            let long_str = "wyrd_mixed_dict_and_plain_long_string_payload";
            let mix_dict_vals =
                VarBinViewArray::from_iter_nullable_str([Some(long_str), Some(""), None])
                    .into_array();
            let plain_arrow: ArrayRef =
                Arc::new(StringArray::from(vec![Some(long_str), Some(""), None]));

            {
                let mut scratch = WorkerScratch {
                    shared_dicts: &mix_shared_dicts,
                    local_dicts: &mut mix_local_dicts,
                    arena: &mut mix_arena,
                    hasher: &mix_hasher,
                    dict_cache: &mut mix_dict_cache,
                    shared_eval: None,
                    ctx: &mut vx_ctx,
                };
                // Segment 0: Dict-encoded (Fp128 + FP128_NULL + empty_str).
                let seg_dict = DecodedSegment {
                    columns: vec![
                        VortexColumn::Primitive {
                            array: PrimitiveArray::new(
                                Buffer::from(vec![7i64, 7i64, 7i64]),
                                Validity::NonNullable,
                            ),
                            validity: Mask::new_true(3),
                            offset: 0,
                            len: 3,
                        },
                        VortexColumn::Dict {
                            codes: DictCodes::Primitive(PrimitiveArray::new(
                                Buffer::from(vec![0u32, 1u32, 2u32]),
                                Validity::NonNullable,
                            )),
                            codes_validity: Mask::from_iter([true, true, false]),
                            values: mix_dict_vals,
                            compacted: None,
                            offset: 0,
                            len: 3,
                        },
                    ],
                    len: 3,
                };
                // Segment 1: Plain Arrow StringArray (arena GermanStr + GermanStr::NULL + empty_str).
                let seg_plain = DecodedSegment {
                    columns: vec![
                        VortexColumn::Primitive {
                            array: PrimitiveArray::new(
                                Buffer::from(vec![7i64, 7i64, 7i64]),
                                Validity::NonNullable,
                            ),
                            validity: Mask::new_true(3),
                            offset: 0,
                            len: 3,
                        },
                        VortexColumn::ArrowFallback {
                            array: plain_arrow,
                            offset: 0,
                            len: 3,
                        },
                    ],
                    len: 3,
                };
                mix_ws
                    .ingest_segment(&seg_dict, &aggs, &scatter_spec, &mut scratch, &mut mix_bufs)
                    .expect("ingest dict seg");
                mix_ws
                    .ingest_segment(
                        &seg_plain,
                        &aggs,
                        &scatter_spec,
                        &mut scratch,
                        &mut mix_bufs,
                    )
                    .expect("ingest plain seg");
            }
            mix_ws.flush_l2();
            let (mut fin_main, mut fin_empty) = match mix_ws {
                WorkerState::FixedPlusStr(fps) => match fps.lane {
                    FixedPlusStrLane::U64 { main, empty_str } => (
                        main.finish(0, &aggs),
                        empty_str
                            .expect("empty_str must be populated")
                            .finish(0, &aggs),
                    ),
                    FixedPlusStrLane::U128 { .. } => panic!("expected U64 lane"),
                },
                _ => panic!("expected FixedPlusStr"),
            };
            let mix_frozen = mix_shared_dicts.freeze().expect("freeze mix dicts");
            let mix_arenas = vec![mix_arena.into_vec()];
            let mix_store = StrStore::new(mix_frozen.as_slice(), &mix_arenas);
            let mix_ingest_res = IngestReservationPool::new(Vec::new());
            let mix_ctx = MergeContext {
                aggs: &aggs,
                scatter_spec: &scatter_spec,
                mode: AggregateOutputMode::Final,
                having: &[],
                top_k: None,
                num_key_cols: 2,
                store: &mix_store,
                hasher: &mix_hasher,
                output_schema: &u64_output_schema,
                ingest_res: &mix_ingest_res,
            };
            let main_inputs: Vec<PartitionInput<CompactFixed64StrKey>> = (0..NUM_PARTITIONS)
                .map(|p| PartitionInput {
                    flushed: std::mem::take(&mut fin_main.flushed[p]),
                    scattered: std::mem::take(&mut fin_main.scattered[p]),
                    ..Default::default()
                })
                .collect();
            let empty_inputs: Vec<PartitionInput<u64>> = (0..NUM_PARTITIONS)
                .map(|p| PartitionInput {
                    flushed: std::mem::take(&mut fin_empty.flushed[p]),
                    scattered: std::mem::take(&mut fin_empty.scattered[p]),
                    ..Default::default()
                })
                .collect();

            let mut mix_tracked = TrackedReservation::new("wave_s4_mixed_merge", &mix_pool);
            let mut main_batches = execute_merge_partitions_for_test(
                main_inputs,
                &mix_ctx,
                &mut mix_tracked,
                owner_region_max_groups::<CompactFixed64StrKey>(
                    mix_ctx.aggs,
                    pool_owner_region_bytes(&mix_pool, 1),
                )
                .expect("pool fits"),
                &|k_opt, ci| {
                    let k = k_opt.expect("non-null");
                    match u64_fps_schema.output_order[ci] {
                        FixedPlusStrOutputSlot::Fixed(fi) => u64_fps_schema
                            .fixed_schema
                            .borrowed_sort_val(u128::from(k.fixed), fi),
                        FixedPlusStrOutputSlot::Str => BorrowedSortVal::German(k.str),
                    }
                },
                &|ks| {
                    let fk: Vec<u128> = ks
                        .iter()
                        .map(|k| u128::from(k.expect("non-null").fixed))
                        .collect();
                    let sk: Vec<GermanStr> = ks.iter().map(|k| k.expect("non-null").str).collect();
                    u64_fps_schema.decode_keys(&fk, &sk, &mix_store)
                },
            )
            .expect("mixed main merge");
            let mut empty_batches = execute_merge_partitions_for_test(
                empty_inputs,
                &mix_ctx,
                &mut mix_tracked,
                owner_region_max_groups::<u64>(mix_ctx.aggs, pool_owner_region_bytes(&mix_pool, 1))
                    .expect("pool fits"),
                &|k_opt, ci| {
                    let fixed = u128::from(k_opt.expect("non-null"));
                    match u64_fps_schema.output_order[ci] {
                        FixedPlusStrOutputSlot::Fixed(fi) => {
                            u64_fps_schema.fixed_schema.borrowed_sort_val(fixed, fi)
                        }
                        FixedPlusStrOutputSlot::Str => BorrowedSortVal::Slice(Some(b"")),
                    }
                },
                &|ks| {
                    let fk: Vec<u128> = ks
                        .iter()
                        .map(|k| u128::from(k.expect("non-null")))
                        .collect();
                    let sk = vec![GermanStr::EMPTY; fk.len()];
                    u64_fps_schema.decode_keys(&fk, &sk, &mix_store)
                },
            )
            .expect("mixed empty_str merge");
            main_batches.append(&mut empty_batches);

            let mut rows: Vec<(i64, Option<String>, i64)> = Vec::new();
            for b in &main_batches {
                let uids = b
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("uid");
                let strs = b
                    .column(1)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .expect("str");
                let cnts = b
                    .column(2)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("cnt");
                for r in 0..b.num_rows() {
                    let s = if strs.is_null(r) {
                        None
                    } else {
                        Some(strs.value(r).to_owned())
                    };
                    rows.push((uids.value(r), s, cnts.value(r)));
                }
            }
            rows.sort();
            assert_eq!(
                rows,
                vec![
                    (7, None, 2),
                    (7, Some(String::new()), 2),
                    (7, Some(long_str.to_owned()), 2),
                ],
                "mixed dict + plain keys must merge identical strings, merge NULLs, and separate NULL from empty string"
            );
            drop(mix_tracked);
            drop(fin_main);
            drop(fin_empty);
            drop(mix_local_dicts);
            drop(mix_frozen);
            assert_eq!(mix_pool.reserved(), 0, "mixed pool must drain to 0");
        }
    }

    /// Verifies that direct source-run partition merge folds `FlushedPart` and
    /// RLE-encoded `PartitionScatter` runs directly through [`SubSplitFilter`]
    /// into bounded owner storage, refining 8-way on overflow without
    /// allocating or scattering destination key slabs, while preserving exact
    /// counts, RLE multiplicities, non-zero-column `SUM`, cancellation polling,
    /// and zero residual memory reservations.
    #[test]
    fn partition_merge_folds_source_runs_without_destination_slabs() {
        use std::collections::HashMap;
        use std::sync::Arc;

        use arrow::array::Int64Array;
        use arrow::datatypes::{DataType, Field, Schema};
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

        use super::super::agg_state::{
            AccSlot, AggKind, AggregateOutputMode, ScatterSpec, TypedScatterCol,
        };
        use super::super::german_str::{BYTE_HASHER_SEED, StrStore};
        use super::super::memory::IngestReservationPool;
        use super::super::partitions::{
            FlushedPart, PartitionInput, PartitionScatter, merge_scatter_metrics_snapshot,
            reset_merge_scatter_metrics,
        };
        use super::super::top_k::BorrowedSortVal;
        use super::{
            MergeContext, MergeScratch, MergeTable, MergeWorkerState, TrackedReservation,
            execute_merge_partition_inner, execute_merge_partition_with_max_groups,
        };

        reset_merge_scatter_metrics();

        let aggs = vec![AggKind::CountStar];
        let scatter_spec = ScatterSpec::build(&aggs);
        assert!(scatter_spec.cols.is_empty());
        let output_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, false),
            Field::new("cnt", DataType::Int64, false),
        ]));
        let store = StrStore::new(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
        let ingest_res = IngestReservationPool::new(Vec::new());

        let build_input = || -> (PartitionInput<u64>, HashMap<u64, i64>) {
            let mut expected: HashMap<u64, i64> = HashMap::new();
            let mut fl_keys = Vec::with_capacity(256);
            let mut fl_accs = Vec::with_capacity(256);
            for k in 0..256u64 {
                let c = (k % 7) + 1;
                fl_keys.push(k);
                fl_accs.push(AccSlot { lo: c, hi: 0 });
                *expected.entry(k).or_default() += i64::try_from(c).expect("fits");
            }
            let mut scattered = Vec::new();
            for chunk_idx in 0..2u64 {
                let mut sp = PartitionScatter::<u64>::new(&scatter_spec);
                for i in 0..1_200u64 {
                    let k = (chunk_idx * 900 + i) % 2_000;
                    let rl = u16::try_from((i % 11) + 1).expect("fits in u16");
                    sp.keys.push(k);
                    sp.run_lens.push(rl);
                    *expected.entry(k).or_default() += i64::from(rl);
                }
                scattered.push(sp);
            }
            (
                PartitionInput {
                    flushed: vec![FlushedPart {
                        keys: fl_keys,
                        accs: fl_accs,
                    }],
                    scattered,
                    null_acc: None,
                },
                expected,
            )
        };

        let ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &scatter_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            store: &store,
            hasher: &hasher,
            output_schema: &output_schema,
            ingest_res: &ingest_res,
        };
        let key_sort = |k_opt: Option<u64>, _ci: usize| {
            BorrowedSortVal::I64(k_opt.map(|k| i64::try_from(k).expect("fits")))
        };
        let decode_keys = |ks: &[Option<u64>]| -> DataFusionResult<Vec<ArrayRef>> {
            let arr = Int64Array::from_iter_values(
                ks.iter()
                    .map(|k| i64::try_from(k.expect("non-null")).expect("fits")),
            );
            Ok(vec![Arc::new(arr) as ArrayRef])
        };

        let collect_map = |batches: &[RecordBatch]| -> HashMap<u64, i64> {
            let mut map = HashMap::new();
            for b in batches {
                let ks = b
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("k col");
                let cs = b
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("cnt col");
                for r in 0..b.num_rows() {
                    let key = u64::try_from(ks.value(r)).expect("non-negative");
                    let prev = map.insert(key, cs.value(r));
                    assert!(prev.is_none(), "duplicate output key {key} in merge");
                }
            }
            map
        };

        // 1. Direct source-run fold with tight max_groups = 128 forcing
        //    multi-level 8-way SubSplitFilter subdivision (2,000 keys > 128).
        let (inp, expected) = build_input();
        let mut scratch = MergeScratch::new(aggs.len());
        let mut reusable_table = MergeTable::<u64>::new(&aggs);
        let mut tracked = TrackedReservation::new("direct_source_fold::test", &pool);
        tracked
            .sync_exact(scratch.allocated_bytes())
            .expect("sync initial");

        let batches = execute_merge_partition_inner(
            inp,
            &ctx,
            &mut tracked,
            MergeWorkerState {
                scratch: &mut scratch,
                reusable_table: &mut reusable_table,
                max_groups: 128,
                cancel: None,
            },
            (&key_sort, &decode_keys),
        )
        .expect("direct source-run fold succeeds");

        let snap = merge_scatter_metrics_snapshot();
        assert!(
            snap.direct_source_fold_subdivisions > 0 && snap.direct_source_fold_subdivisions <= 9,
            "tight group cap must force bounded 2-level 8-way SubSplitFilter subdivision (got {})",
            snap.direct_source_fold_subdivisions
        );
        assert!(
            snap.direct_source_fold_passes >= 8 && snap.direct_source_fold_passes <= 73,
            "subdivided merge must stay within upper 2-level source-run pass budget (got {})",
            snap.direct_source_fold_passes
        );
        assert!(
            reusable_table.keys.capacity() <= 512,
            "bounded owner table capacity must stay bounded across subdivisions (got {})",
            reusable_table.keys.capacity()
        );

        let got = collect_map(&batches);
        assert_eq!(
            got, expected,
            "direct source-run fold counts and RLE multiplicities must match exact truth"
        );

        // 2. Parity check against unsplit fold.
        let (inp_unsplit, _) = build_input();
        let mut unsplit_tracked = TrackedReservation::new("direct_source_fold::baseline", &pool);
        let baseline_batches = execute_merge_partition_with_max_groups(
            inp_unsplit,
            &ctx,
            &mut unsplit_tracked,
            usize::MAX,
            &key_sort,
            &decode_keys,
        )
        .expect("unsplit baseline succeeds");
        assert_eq!(got, collect_map(&baseline_batches));

        drop(reusable_table);
        drop(scratch);
        tracked.sync_exact(0).expect("release reservation");
        drop(unsplit_tracked);
        assert_eq!(pool.reserved(), 0, "pool must drain to 0");

        // 3. Non-zero-column aggregate (`SUM(Int64)`) direct source-run fold
        //    with forced subdivision, plus cancellation polling check.
        let sum_aggs = vec![AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int64,
            output_type: DataType::Int64,
            input_nullable: false,
        }];
        let sum_spec = ScatterSpec::build(&sum_aggs);
        assert!(!sum_spec.cols.is_empty());
        let sum_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, false),
            Field::new("s", DataType::Int64, true),
        ]));
        let mut expected_sum: HashMap<u64, i64> = HashMap::new();
        let mut sum_sp = PartitionScatter::<u64>::new(&sum_spec);
        for i in 0..400u64 {
            let k = i % 200;
            let v = i64::try_from((i % 13) + 1).expect("fits");
            sum_sp.keys.push(k);
            if let TypedScatterCol::I64(vals) = &mut sum_sp.cols[0] {
                vals.push_opt(Some(v));
            }
            *expected_sum.entry(k).or_default() += v;
        }
        let sum_ctx = MergeContext {
            aggs: &sum_aggs,
            scatter_spec: &sum_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            store: &store,
            hasher: &hasher,
            output_schema: &sum_schema,
            ingest_res: &ingest_res,
        };
        let mut sum_tracked = TrackedReservation::new("direct_source_fold::sum", &pool);
        let sum_batches = execute_merge_partition_with_max_groups(
            PartitionInput {
                flushed: Vec::new(),
                scattered: vec![sum_sp],
                null_acc: None,
            },
            &sum_ctx,
            &mut sum_tracked,
            64,
            &key_sort,
            &decode_keys,
        )
        .expect("non-zero-column direct source-run fold succeeds");
        assert_eq!(collect_map(&sum_batches), expected_sum);
        drop(sum_tracked);
        assert_eq!(pool.reserved(), 0);

        // 4. Cancellation polling aborts production `aggregate_output_partition_with_cancel` cleanly.
        let cancel_token = CancellationToken::new();
        cancel_token.cancel();
        let (inp_cancel, _) = build_input();
        let mut opt_cancel = Some(inp_cancel);
        let cancel_parts: [PartitionSlot<u64>; NUM_PARTITIONS] =
            std::array::from_fn(|p| Mutex::new(if p == 0 { opt_cancel.take() } else { None }));
        let dict_reg = super::super::german_str::SharedBorrowedDictRegistry::new(&pool, false);
        let frozen_dicts = dict_reg.freeze().expect("freeze empty dicts");
        let fixed_schema = super::super::key_layout::FixedKeySchema::try_new(
            &[(0, DataType::Int64, false)],
            64,
            false,
        )
        .expect("FixedU64 schema");
        let cancel_ingest = super::super::partitions::IngestOutput {
            borrowed_dicts: frozen_dicts,
            worker_arenas: Vec::new(),
            data: super::super::partitions::IngestPartitions::FixedU64 {
                schema: fixed_schema,
                parts: cancel_parts,
            },
            total_rows: 1,
            ingest_reservations: IngestReservationPool::new(Vec::new()),
        };
        let cancel_err = super::aggregate_output_partition_with_cancel(
            super::MergeRunRequest {
                out_part: 0,
                num_out_parts: 1,
                ingest: &cancel_ingest,
                aggs: &aggs,
                scatter_spec: &scatter_spec,
                mode: AggregateOutputMode::Final,
                having: &[],
                top_k: None,
                output_schema: &output_schema,
                memory_pool: &pool,
            },
            Some(&cancel_token),
        )
        .expect_err("cancelled token must abort production aggregate_output_partition_with_cancel");
        assert!(cancel_err.to_string().contains("cancelled"));
        drop(cancel_ingest);

        // 5. Mid-execution cancellation: token starts live, flips during the first
        //    leaf emission callback, and aborts the next recursive child before completion.
        let mid_cancel = CancellationToken::new();
        let mid_cancel_clone = mid_cancel.clone();
        let decode_keys_mid_cancel = move |ks: &[Option<u64>]| -> DataFusionResult<Vec<ArrayRef>> {
            mid_cancel_clone.cancel();
            let vals: Vec<Option<i64>> = ks
                .iter()
                .map(|opt| opt.map(|k| i64::try_from(k).expect("fits i64")))
                .collect();
            Ok(vec![Arc::new(Int64Array::from(vals)) as ArrayRef])
        };
        let (inp_mid, _) = build_input();
        let mut mid_scratch = MergeScratch::new(aggs.len());
        let mut mid_table = MergeTable::<u64>::new(&aggs);
        let mut mid_tracked = TrackedReservation::new("direct_source_fold::mid_cancel", &pool);
        mid_tracked
            .sync_exact(mid_scratch.allocated_bytes())
            .expect("sync initial");
        let mid_err = execute_merge_partition_inner(
            inp_mid,
            &ctx,
            &mut mid_tracked,
            MergeWorkerState {
                scratch: &mut mid_scratch,
                reusable_table: &mut mid_table,
                max_groups: 128,
                cancel: Some(&mid_cancel),
            },
            (&key_sort, &decode_keys_mid_cancel),
        )
        .expect_err("mid-execution cancellation must abort remaining SubSplitFilter leaves");
        assert!(mid_err.to_string().contains("cancelled"));
        drop(mid_table);
        drop(mid_scratch);
        drop(mid_tracked);
        assert_eq!(pool.reserved(), 0);
    }
}
