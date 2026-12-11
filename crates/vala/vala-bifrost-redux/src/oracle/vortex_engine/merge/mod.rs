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

use std::sync::{Arc, Mutex};

use arrow::array::ArrayRef;
use arrow::datatypes::SchemaRef;
use arrow::record_batch::RecordBatch;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;

use crate::oracle::memory::vec_growth_bytes_for;

use self::radix::{
    RadixScatterDst, RadixScatterInput, ScatteredSlice, scatter_into_flat_slab,
    scatter_into_owned_buckets, scatter_into_radix_buckets_in_place, scatter_slice_into_flat_slab,
};
use self::table::MergeScratch;
pub(crate) use self::table::MergeTable;
use super::agg_state::{AccSlot, AggKind, AggregateOutputMode, ScatterSpec};
use super::german_str::{BYTE_HASHER_SEED, GermanStr, StrStore};
use super::having::{HavingPredicate, matches_all_having};
use super::key_layout::{FixedPlusStrOutputSlot, GroupKey};
use super::memory::{IngestReservationPool, ScatterAccounting, TrackedReservation};
use super::output::build_output_batches;
use super::partitions::{
    FixedPlusStrPartitions, FlushedPart, IngestOutput, IngestPartitions, NUM_PARTITIONS,
    PartitionInput, PartitionScatter, PartitionSlot, RadixSplitSpec,
};
use super::top_k::{BorrowedSortVal, StreamingTopK, TopKSpec};
use super::unordered_limit::emit_locked_results;

/// Maximum total rows in a merge partition for direct probing before splitting
/// into adaptive 64/32 L2-resident sub-buckets.
pub(crate) const MERGE_DIRECT_THRESHOLD: usize = 32_768;

/// Row threshold above which a zero-column (`cols.is_empty()`) narrow-key merge
/// partition uses a 1-pass 128-bucket reusable flat-slab radix split instead of
/// 1-pass 64-way so each leaf [`MergeTable`] stays L2-resident without a second
/// full-key scatter pass.
pub(crate) const MERGE_LEAF_128_THRESHOLD: usize = 1_500_000;

/// Row threshold above which a merge partition uses an adaptive 2-pass
/// `16 -> 16` (256-leaf, 16-TLB-entry) radix split instead of 1-pass `128/64/32`
/// so extreme-cardinality single partitions stay L2-resident and never suffer
/// DTLB thrash.
pub(crate) const MERGE_TWO_LEVEL_THRESHOLD: usize = 8_000_000;

/// Single-pass leaf fanout for high-cardinality zero-column narrow-key partitions
/// (`total_rows > MERGE_LEAF_128_THRESHOLD` and `<= MERGE_TWO_LEVEL_THRESHOLD`).
const MERGE_LEAF_128_BUCKETS: usize = 128;

/// Maximum bucket count supported by [`FlatSlabScratch`] 1-pass SWWC staging.
const FLAT_SLAB_MAX_BUCKETS: usize = MERGE_LEAF_128_BUCKETS;

/// Stack-staging SWWC burst width for [`FlatSlabScratch`] (`128 * 8 * 16 B = 16 KiB`
/// on stack for `u128` keys, fitting cleanly in L1d cache).
const FLAT_SLAB_SWWC_BURST: usize = 8;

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
        ingest_res: &ingest.ingest_reservations,
    };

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
        IngestPartitions::FixedPlusStr { schema, lanes } => match lanes {
            FixedPlusStrPartitions::U64 { main, empty_str } => {
                let mut all_batches = run_merge_parts(
                    main,
                    &part_indices,
                    &ctx,
                    &mut tracked,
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
                )?;
                all_batches.append(&mut empty_batches);
                Ok(all_batches)
            }
            FixedPlusStrPartitions::U128 { main, empty_str } => {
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
                let mut empty_batches = run_merge_parts(
                    empty_str,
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

/// Computes a power-of-two amortized capacity target `>= needed` and
/// `>= 2 * cur_cap` when `cur_cap < needed`, eliminating repeated small
/// reallocations across partitions while allowing tight-pool exact fallback.
#[inline]
fn pow2_headroom_cap(cur_cap: usize, needed: usize) -> usize {
    if cur_cap >= needed {
        return cur_cap;
    }
    needed
        .checked_next_power_of_two()
        .unwrap_or(needed)
        .max(cur_cap.saturating_mul(2))
}

/// Reusable single-pass contiguous flat-slab radix buffer shared across all
/// partitions owned by one output-partition worker.
///
/// Eliminates per-partition `Vec<K>` slab allocations, kernel page-zeroing on
/// partition reuse, and double-scatter traffic for narrow (`size_of::<K>() <= 16`)
/// zero-column (`cols.is_empty()`) partitions up to `128` leaf buckets.
///
/// When `K::CHEAP_REHASH` is `true`, all side hash buffers (`hashes`,
/// `src_hashes`, `flushed_hashes`) stay empty (`capacity() == 0`) and hashes
/// are recomputed in registers. When `K::CHEAP_REHASH` is `false`, canonical
/// hashes are computed once in Pass 1 and carried into `hashes` /
/// `flushed_hashes` to avoid re-hashing variable-length keys.
struct FlatSlabScratch<K: GroupKey> {
    /// Contiguous scattered keys across all leaf buckets (retained across partitions).
    keys: Vec<K>,
    /// Contiguous canonical 64-bit hashes aligned with [`Self::keys`] when
    /// `!K::CHEAP_REHASH` (empty / 0 capacity when `K::CHEAP_REHASH`).
    hashes: Vec<u64>,
    /// Reusable Pass-1 source hash staging buffer avoiding key re-hashing in
    /// Pass 2 when `!K::CHEAP_REHASH` (empty / 0 capacity when `K::CHEAP_REHASH`).
    src_hashes: Vec<u64>,
    /// Optional contiguous RLE run lengths aligned with [`Self::keys`].
    run_lens: Vec<u16>,
    /// Prefix-sum bucket boundaries (`len == num_buckets + 1`).
    offsets: Vec<usize>,
    /// Reusable per-bucket flushed pre-aggregated chunks (`len >= num_buckets`).
    flushed: Vec<FlushedPart<K>>,
    /// Reusable per-bucket flushed canonical hashes aligned with [`Self::flushed`]
    /// when `!K::CHEAP_REHASH` (empty / 0 capacity when `K::CHEAP_REHASH`).
    flushed_hashes: Vec<Vec<u64>>,
    /// Whether [`Self::run_lens`] holds active RLE run lengths for the current partition.
    has_rle: bool,
}

impl<K: GroupKey> FlatSlabScratch<K> {
    /// Creates an empty reusable [`FlatSlabScratch`].
    fn new() -> Self {
        Self {
            keys: Vec::new(),
            hashes: Vec::new(),
            src_hashes: Vec::new(),
            run_lens: Vec::new(),
            offsets: Vec::new(),
            flushed: Vec::new(),
            flushed_hashes: Vec::new(),
            has_rle: false,
        }
    }

    /// Returns heap bytes currently retained by this reusable flat-slab scratch.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        let flushed_bytes: usize = self
            .flushed
            .capacity()
            .saturating_mul(size_of::<FlushedPart<K>>())
            .saturating_add(self.flushed.iter().map(FlushedPart::allocated_bytes).sum())
            .saturating_add(
                self.flushed_hashes
                    .capacity()
                    .saturating_mul(size_of::<Vec<u64>>()),
            )
            .saturating_add(
                self.flushed_hashes
                    .iter()
                    .map(|v| v.capacity().saturating_mul(size_of::<u64>()))
                    .sum::<usize>(),
            );
        self.keys
            .capacity()
            .saturating_mul(size_of::<K>())
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.src_hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.run_lens.capacity().saturating_mul(size_of::<u16>()))
            .saturating_add(self.offsets.capacity().saturating_mul(size_of::<usize>()))
            .saturating_add(flushed_bytes)
    }

    /// Borrows leaf bucket `b` as a zero-copy [`ScatteredSlice`] with carried
    /// canonical hashes.
    #[inline]
    fn bucket(&self, b: usize) -> ScatteredSlice<'_, K> {
        let start = self.offsets[b];
        let end = self.offsets[b + 1];
        let hashes = if self.hashes.is_empty() {
            &[]
        } else {
            &self.hashes[start..end]
        };
        let run_lens = if self.has_rle {
            &self.run_lens[start..end]
        } else {
            &[]
        };
        ScatteredSlice {
            keys: &self.keys[start..end],
            hashes,
            run_lens,
            cols: &[],
        }
    }

    /// Clears all per-bucket flushed vectors while retaining their heap capacities.
    fn clear_flushed(&mut self) {
        for fl in &mut self.flushed {
            fl.clear();
        }
        for fh in &mut self.flushed_hashes {
            fh.clear();
        }
    }

    /// Scatters zero-column `inp_flushed` and `inp_scattered` chunks in a single
    /// radix pass (`spec.num_buckets <= FLAT_SLAB_MAX_BUCKETS`) into this reusable
    /// contiguous slab using 2-pass exact count-then-scatter with stack-staged SWWC.
    ///
    /// When `K::CHEAP_REHASH` is `true`, recomputes hashes in registers with zero
    /// side hash buffer allocations (`src_hashes`, `hashes`, and `flushed_hashes`
    /// remain at `capacity() == 0`). When `K::CHEAP_REHASH` is `false`, computes
    /// each key's canonical hash once in Pass 1 and carries it into
    /// [`Self::hashes`] and [`Self::flushed_hashes`] for zero-rehash probing.
    ///
    /// Pre-reserves required bytes in `tracked` before any allocation (trying
    /// power-of-two amortized headroom first and falling back to exact sizing on
    /// tight pools) so memory exhaustion returns `ResourcesExhausted` cleanly with
    /// zero leaked bytes.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if reserving slab or flushed-bucket capacity
    /// exceeds the task memory pool limit.
    fn scatter_single_pass(
        &mut self,
        mut inp_flushed: Vec<FlushedPart<K>>,
        mut inp_scattered: Vec<PartitionScatter<K>>,
        spec: RadixSplitSpec,
        base_bytes: usize,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
    ) -> DataFusionResult<()> {
        let num_buckets = spec.num_buckets;
        debug_assert!(num_buckets.is_power_of_two() && num_buckets <= FLAT_SLAB_MAX_BUCKETS);
        debug_assert!(ctx.scatter_spec.cols.is_empty());

        let MergeContext {
            aggs,
            scatter_spec,
            store,
            hasher,
            ingest_res,
            ..
        } = *ctx;
        let num_aggs = aggs.len();
        let key_mask = scatter_spec.key_mask();

        let mut accounting = ScatterAccounting {
            tracked,
            base_bytes,
            ingest_res: Some(ingest_res),
        };

        self.clear_flushed();
        if self.flushed.len() < num_buckets {
            let hash_growth = if K::CHEAP_REHASH {
                0
            } else {
                vec_growth_bytes_for(
                    &self.flushed_hashes,
                    num_buckets.saturating_sub(self.flushed_hashes.len()),
                )
            };
            let growth = vec_growth_bytes_for(&self.flushed, num_buckets - self.flushed.len())
                .saturating_add(hash_growth);
            if growth > 0 {
                accounting.try_grow_with(self.allocated_bytes().saturating_add(growth))?;
            }
            self.flushed.resize_with(num_buckets, || FlushedPart {
                keys: Vec::new(),
                accs: Vec::new(),
            });
            if !K::CHEAP_REHASH {
                self.flushed_hashes.resize_with(num_buckets, Vec::new);
            }
            accounting.sync_with(self.allocated_bytes())?;
        }

        // 1. Exact 2-pass count + pre-reserve + scatter for pre-aggregated flushed chunks
        //    (reusing `self.src_hashes` / `self.flushed_hashes` only when `!K::CHEAP_REHASH`).
        let total_flushed: usize = inp_flushed.iter().map(|f| f.keys.len()).sum();
        if total_flushed == 0 {
            for chunk in inp_flushed.drain(..) {
                let freed = chunk.allocated_bytes();
                drop(chunk);
                accounting.release_drained(freed);
            }
        } else {
            if !K::CHEAP_REHASH && self.src_hashes.capacity() < total_flushed {
                let mut src_cap = pow2_headroom_cap(self.src_hashes.capacity(), total_flushed);
                let extra_headroom =
                    (src_cap - self.src_hashes.capacity()).saturating_mul(size_of::<u64>());
                if accounting
                    .tracked
                    .sync_exact(
                        accounting
                            .base_bytes
                            .saturating_add(self.allocated_bytes())
                            .saturating_add(extra_headroom),
                    )
                    .is_err()
                {
                    src_cap = total_flushed;
                    let extra_exact =
                        (src_cap - self.src_hashes.capacity()).saturating_mul(size_of::<u64>());
                    accounting.tracked.sync_exact(
                        accounting
                            .base_bytes
                            .saturating_add(self.allocated_bytes())
                            .saturating_add(extra_exact),
                    )?;
                }
                self.src_hashes.clear();
                self.src_hashes.reserve_exact(src_cap);
                accounting.sync_with(self.allocated_bytes())?;
            }
            if !K::CHEAP_REHASH {
                self.src_hashes.clear();
            }
            let mut fl_counts = [0usize; FLAT_SLAB_MAX_BUCKETS];
            for chunk in &inp_flushed {
                for &k in &chunk.keys {
                    let h = k.mask_key(key_mask).hash_key(store, hasher);
                    if !K::CHEAP_REHASH {
                        self.src_hashes.push(h);
                    }
                    fl_counts[spec.bucket_for_hash(h)] += 1;
                }
            }
            let mut est_extra_headroom = 0usize;
            for (b, &cnt) in fl_counts.iter().enumerate().take(num_buckets) {
                let fl = &self.flushed[b];
                if cnt > fl.keys.capacity() {
                    let target = pow2_headroom_cap(fl.keys.capacity(), cnt);
                    est_extra_headroom = est_extra_headroom.saturating_add(
                        (target - fl.keys.capacity()).saturating_mul(size_of::<K>()),
                    );
                }
                if !K::CHEAP_REHASH {
                    let fh = &self.flushed_hashes[b];
                    if cnt > fh.capacity() {
                        let target = pow2_headroom_cap(fh.capacity(), cnt);
                        est_extra_headroom = est_extra_headroom.saturating_add(
                            (target - fh.capacity()).saturating_mul(size_of::<u64>()),
                        );
                    }
                }
                let acc_needed = cnt.saturating_mul(num_aggs);
                if acc_needed > fl.accs.capacity() {
                    let target = pow2_headroom_cap(fl.accs.capacity(), acc_needed);
                    est_extra_headroom = est_extra_headroom.saturating_add(
                        (target - fl.accs.capacity()).saturating_mul(size_of::<AccSlot>()),
                    );
                }
            }
            let use_fl_headroom = accounting
                .tracked
                .sync_exact(
                    accounting
                        .base_bytes
                        .saturating_add(self.allocated_bytes())
                        .saturating_add(est_extra_headroom),
                )
                .is_ok();
            if !use_fl_headroom {
                if !K::CHEAP_REHASH && self.src_hashes.capacity() > total_flushed {
                    self.src_hashes.shrink_to_fit();
                }
                let mut est_extra_exact = 0usize;
                for (b, &cnt) in fl_counts.iter().enumerate().take(num_buckets) {
                    let fl = &self.flushed[b];
                    if cnt > fl.keys.capacity() {
                        est_extra_exact = est_extra_exact.saturating_add(
                            (cnt - fl.keys.capacity()).saturating_mul(size_of::<K>()),
                        );
                    }
                    if !K::CHEAP_REHASH {
                        let fh = &self.flushed_hashes[b];
                        if cnt > fh.capacity() {
                            est_extra_exact = est_extra_exact.saturating_add(
                                (cnt - fh.capacity()).saturating_mul(size_of::<u64>()),
                            );
                        }
                    }
                    let acc_needed = cnt.saturating_mul(num_aggs);
                    if acc_needed > fl.accs.capacity() {
                        est_extra_exact = est_extra_exact.saturating_add(
                            (acc_needed - fl.accs.capacity()).saturating_mul(size_of::<AccSlot>()),
                        );
                    }
                }
                accounting.tracked.sync_exact(
                    accounting
                        .base_bytes
                        .saturating_add(self.allocated_bytes())
                        .saturating_add(est_extra_exact),
                )?;
            }
            for (b, &cnt) in fl_counts.iter().enumerate().take(num_buckets) {
                let fl = &mut self.flushed[b];
                if cnt > fl.keys.capacity() {
                    let target = if use_fl_headroom {
                        pow2_headroom_cap(fl.keys.capacity(), cnt)
                    } else {
                        cnt
                    };
                    fl.keys.reserve_exact(target);
                }
                if !K::CHEAP_REHASH {
                    let fh = &mut self.flushed_hashes[b];
                    if cnt > fh.capacity() {
                        let target = if use_fl_headroom {
                            pow2_headroom_cap(fh.capacity(), cnt)
                        } else {
                            cnt
                        };
                        fh.reserve_exact(target);
                    }
                }
                let acc_needed = cnt.saturating_mul(num_aggs);
                if acc_needed > fl.accs.capacity() {
                    let target = if use_fl_headroom {
                        pow2_headroom_cap(fl.accs.capacity(), acc_needed)
                    } else {
                        acc_needed
                    };
                    fl.accs.reserve_exact(target);
                }
            }
            accounting.sync_with(self.allocated_bytes())?;
            let mut fl_hash_cursor = 0usize;
            for chunk in inp_flushed.drain(..) {
                let freed = chunk.allocated_bytes();
                for (i, &k) in chunk.keys.iter().enumerate() {
                    let h = if K::CHEAP_REHASH {
                        k.mask_key(key_mask).hash_key(store, hasher)
                    } else {
                        let cached = self.src_hashes[fl_hash_cursor];
                        fl_hash_cursor += 1;
                        cached
                    };
                    let sb = spec.bucket_for_hash(h);
                    self.flushed[sb].keys.push(k);
                    if !K::CHEAP_REHASH {
                        self.flushed_hashes[sb].push(h);
                    }
                    if num_aggs > 0 {
                        let base = i * num_aggs;
                        self.flushed[sb]
                            .accs
                            .extend_from_slice(&chunk.accs[base..base + num_aggs]);
                    }
                }
                drop(chunk);
                accounting.release_drained(freed);
                accounting.sync_with(self.allocated_bytes())?;
            }
        }

        // 2. Exact 2-pass count + pre-reserve + SWWC scatter for raw scattered chunks.
        //    When `K::CHEAP_REHASH` is `true`, skips `src_hashes` and `hashes` completely
        //    to avoid DRAM bandwidth overhead; otherwise computes hashes once in Pass 1.
        let total_scattered: usize = inp_scattered.iter().map(|s| s.keys.len()).sum();
        let has_rle = inp_scattered.iter().any(|s| !s.run_lens.is_empty());
        self.has_rle = has_rle;

        if total_scattered == 0 {
            for sp in inp_scattered.drain(..) {
                let freed = sp.allocated_bytes();
                drop(sp);
                accounting.release_drained(freed);
            }
            self.offsets.clear();
            let offsets_growth = vec_growth_bytes_for(&self.offsets, num_buckets + 1);
            if offsets_growth > 0 {
                accounting.try_grow_with(self.allocated_bytes().saturating_add(offsets_growth))?;
            }
            self.offsets.resize(num_buckets + 1, 0);
            accounting.sync_with(self.allocated_bytes())?;
            return Ok(());
        }

        let offsets_target_cap = self.offsets.capacity().max(num_buckets + 1);
        let flushed_bytes: usize = self
            .flushed
            .capacity()
            .saturating_mul(size_of::<FlushedPart<K>>())
            .saturating_add(self.flushed.iter().map(FlushedPart::allocated_bytes).sum())
            .saturating_add(
                self.flushed_hashes
                    .capacity()
                    .saturating_mul(size_of::<Vec<u64>>()),
            )
            .saturating_add(
                self.flushed_hashes
                    .iter()
                    .map(|v| v.capacity().saturating_mul(size_of::<u64>()))
                    .sum::<usize>(),
            );
        let calc_slab_bytes =
            |keys_cap: usize, hashes_cap: usize, src_cap: usize, rle_cap: usize| {
                keys_cap
                    .saturating_mul(size_of::<K>())
                    .saturating_add(hashes_cap.saturating_mul(size_of::<u64>()))
                    .saturating_add(src_cap.saturating_mul(size_of::<u64>()))
                    .saturating_add(rle_cap.saturating_mul(size_of::<u16>()))
                    .saturating_add(offsets_target_cap.saturating_mul(size_of::<usize>()))
                    .saturating_add(flushed_bytes)
            };

        let mut keys_target = pow2_headroom_cap(self.keys.capacity(), total_scattered);
        let mut hashes_target = if K::CHEAP_REHASH {
            0
        } else {
            pow2_headroom_cap(self.hashes.capacity(), total_scattered)
        };
        let mut rle_target = if has_rle {
            pow2_headroom_cap(self.run_lens.capacity(), total_scattered)
        } else {
            self.run_lens.capacity()
        };

        if !K::CHEAP_REHASH {
            if self.src_hashes.capacity() < total_scattered {
                // Only commit power-of-two headroom on `src_hashes` when the
                // combined source + destination headroom budget fits; otherwise
                // size `src_hashes` to exact `total_scattered` so tight pools
                // do not starve destination exact fallback.
                let src_headroom = pow2_headroom_cap(self.src_hashes.capacity(), total_scattered);
                let combined_headroom =
                    calc_slab_bytes(keys_target, hashes_target, src_headroom, rle_target);
                let src_cap = if accounting
                    .tracked
                    .sync_exact(accounting.base_bytes.saturating_add(combined_headroom))
                    .is_ok()
                {
                    src_headroom
                } else {
                    let extra_exact = (total_scattered - self.src_hashes.capacity())
                        .saturating_mul(size_of::<u64>());
                    accounting.tracked.sync_exact(
                        accounting
                            .base_bytes
                            .saturating_add(self.allocated_bytes())
                            .saturating_add(extra_exact),
                    )?;
                    total_scattered
                };
                self.src_hashes.clear();
                self.src_hashes.reserve_exact(src_cap);
                accounting.sync_with(self.allocated_bytes())?;
            }
            self.src_hashes.clear();
        }

        let mut counts = [0usize; FLAT_SLAB_MAX_BUCKETS];
        for sp in &inp_scattered {
            for &k in &sp.keys {
                let h = k.mask_key(key_mask).hash_key(store, hasher);
                if !K::CHEAP_REHASH {
                    self.src_hashes.push(h);
                }
                counts[spec.bucket_for_hash(h)] += 1;
            }
        }

        // Pre-admit slab buffers with power-of-two amortized headroom when budget
        // allows (avoiding repeated reallocs on slightly larger partitions),
        // falling back to exact `total_scattered` on tight pools.
        let est_headroom = calc_slab_bytes(
            keys_target,
            hashes_target,
            self.src_hashes.capacity(),
            rle_target,
        );
        if accounting
            .tracked
            .sync_exact(accounting.base_bytes.saturating_add(est_headroom))
            .is_err()
        {
            if !K::CHEAP_REHASH && self.src_hashes.capacity() > total_scattered {
                self.src_hashes.shrink_to_fit();
            }
            keys_target = self.keys.capacity().max(total_scattered);
            hashes_target = if K::CHEAP_REHASH {
                0
            } else {
                self.hashes.capacity().max(total_scattered)
            };
            rle_target = if has_rle {
                self.run_lens.capacity().max(total_scattered)
            } else {
                self.run_lens.capacity()
            };
            let est_exact = calc_slab_bytes(
                keys_target,
                hashes_target,
                self.src_hashes.capacity(),
                rle_target,
            );
            accounting
                .tracked
                .sync_exact(accounting.base_bytes.saturating_add(est_exact))?;
        }

        self.offsets.clear();
        if self.offsets.capacity() < num_buckets + 1 {
            self.offsets.reserve_exact(num_buckets + 1);
        }
        let mut acc = 0usize;
        for &c in &counts[..num_buckets] {
            self.offsets.push(acc);
            acc += c;
        }
        self.offsets.push(acc);
        debug_assert_eq!(acc, total_scattered);

        let mut cursors = [0usize; FLAT_SLAB_MAX_BUCKETS];
        cursors[..num_buckets].copy_from_slice(&self.offsets[..num_buckets]);

        if self.keys.capacity() < total_scattered {
            self.keys.clear();
            self.keys.reserve_exact(keys_target);
        }
        if self.keys.len() < total_scattered {
            self.keys.resize(total_scattered, K::ZERO);
        }
        if !K::CHEAP_REHASH {
            if self.hashes.capacity() < total_scattered {
                self.hashes.clear();
                self.hashes.reserve_exact(hashes_target);
            }
            if self.hashes.len() < total_scattered {
                self.hashes.resize(total_scattered, 0u64);
            }
        }
        if has_rle {
            if self.run_lens.capacity() < total_scattered {
                self.run_lens.clear();
                self.run_lens.reserve_exact(rle_target);
            }
            if self.run_lens.len() < total_scattered {
                self.run_lens.resize(total_scattered, 0u16);
            }
        }
        accounting.sync_with(self.allocated_bytes())?;

        let keys_dst = &mut self.keys[..total_scattered];
        let run_lens_dst = if has_rle {
            &mut self.run_lens[..total_scattered]
        } else {
            &mut []
        };
        if K::CHEAP_REHASH {
            if has_rle {
                let mut stage_k = [[K::ZERO; FLAT_SLAB_SWWC_BURST]; FLAT_SLAB_MAX_BUCKETS];
                let mut stage_r = [[0u16; FLAT_SLAB_SWWC_BURST]; FLAT_SLAB_MAX_BUCKETS];
                let mut stage_len = [0u8; FLAT_SLAB_MAX_BUCKETS];
                for sp in inp_scattered.drain(..) {
                    let freed = sp.allocated_bytes();
                    if !sp.keys.is_empty() {
                        scatter_flat_rle_only_swwc_chunk(
                            &sp.keys,
                            &sp.run_lens,
                            (keys_dst, run_lens_dst),
                            (&mut stage_k, &mut stage_r, &mut stage_len),
                            &mut cursors,
                            key_mask,
                            spec,
                            (store, hasher),
                        );
                    }
                    drop(sp);
                    accounting.release_drained(freed);
                }
                for (sb, &cnt) in stage_len.iter().enumerate().take(num_buckets) {
                    let n = usize::from(cnt);
                    if n > 0 {
                        let pos = cursors[sb];
                        let end = pos + n;
                        keys_dst[pos..end].copy_from_slice(&stage_k[sb][..n]);
                        run_lens_dst[pos..end].copy_from_slice(&stage_r[sb][..n]);
                        cursors[sb] = end;
                    }
                }
            } else {
                let mut stage_k = [[K::ZERO; FLAT_SLAB_SWWC_BURST]; FLAT_SLAB_MAX_BUCKETS];
                let mut stage_len = [0u8; FLAT_SLAB_MAX_BUCKETS];
                for sp in inp_scattered.drain(..) {
                    let freed = sp.allocated_bytes();
                    if !sp.keys.is_empty() {
                        scatter_flat_keys_only_swwc_chunk(
                            &sp.keys,
                            keys_dst,
                            (&mut stage_k, &mut stage_len),
                            &mut cursors,
                            key_mask,
                            spec,
                            (store, hasher),
                        );
                    }
                    drop(sp);
                    accounting.release_drained(freed);
                }
                for (sb, &cnt) in stage_len.iter().enumerate().take(num_buckets) {
                    let n = usize::from(cnt);
                    if n > 0 {
                        let pos = cursors[sb];
                        let end = pos + n;
                        keys_dst[pos..end].copy_from_slice(&stage_k[sb][..n]);
                        cursors[sb] = end;
                    }
                }
            }
        } else {
            let hashes_dst = &mut self.hashes[..total_scattered];
            let src_hashes = &self.src_hashes[..total_scattered];
            let mut hash_cursor = 0usize;
            if has_rle {
                let mut stage_k = [[K::ZERO; FLAT_SLAB_SWWC_BURST]; FLAT_SLAB_MAX_BUCKETS];
                let mut stage_h = [[0u64; FLAT_SLAB_SWWC_BURST]; FLAT_SLAB_MAX_BUCKETS];
                let mut stage_r = [[0u16; FLAT_SLAB_SWWC_BURST]; FLAT_SLAB_MAX_BUCKETS];
                let mut stage_len = [0u8; FLAT_SLAB_MAX_BUCKETS];
                for sp in inp_scattered.drain(..) {
                    let freed = sp.allocated_bytes();
                    let chunk_len = sp.keys.len();
                    if chunk_len > 0 {
                        let chunk_hashes = &src_hashes[hash_cursor..hash_cursor + chunk_len];
                        hash_cursor += chunk_len;
                        scatter_flat_rle_swwc_chunk(
                            &sp.keys,
                            chunk_hashes,
                            &sp.run_lens,
                            (keys_dst, hashes_dst, run_lens_dst),
                            (&mut stage_k, &mut stage_h, &mut stage_r, &mut stage_len),
                            &mut cursors,
                            spec,
                        );
                    }
                    drop(sp);
                    accounting.release_drained(freed);
                }
                for (sb, &cnt) in stage_len.iter().enumerate().take(num_buckets) {
                    let n = usize::from(cnt);
                    if n > 0 {
                        let pos = cursors[sb];
                        let end = pos + n;
                        keys_dst[pos..end].copy_from_slice(&stage_k[sb][..n]);
                        hashes_dst[pos..end].copy_from_slice(&stage_h[sb][..n]);
                        run_lens_dst[pos..end].copy_from_slice(&stage_r[sb][..n]);
                        cursors[sb] = end;
                    }
                }
            } else {
                let mut stage_k = [[K::ZERO; FLAT_SLAB_SWWC_BURST]; FLAT_SLAB_MAX_BUCKETS];
                let mut stage_h = [[0u64; FLAT_SLAB_SWWC_BURST]; FLAT_SLAB_MAX_BUCKETS];
                let mut stage_len = [0u8; FLAT_SLAB_MAX_BUCKETS];
                for sp in inp_scattered.drain(..) {
                    let freed = sp.allocated_bytes();
                    let chunk_len = sp.keys.len();
                    if chunk_len > 0 {
                        let chunk_hashes = &src_hashes[hash_cursor..hash_cursor + chunk_len];
                        hash_cursor += chunk_len;
                        scatter_flat_keys_swwc_chunk(
                            &sp.keys,
                            chunk_hashes,
                            (keys_dst, hashes_dst),
                            (&mut stage_k, &mut stage_h, &mut stage_len),
                            &mut cursors,
                            spec,
                        );
                    }
                    drop(sp);
                    accounting.release_drained(freed);
                }
                for (sb, &cnt) in stage_len.iter().enumerate().take(num_buckets) {
                    let n = usize::from(cnt);
                    if n > 0 {
                        let pos = cursors[sb];
                        let end = pos + n;
                        keys_dst[pos..end].copy_from_slice(&stage_k[sb][..n]);
                        hashes_dst[pos..end].copy_from_slice(&stage_h[sb][..n]);
                        cursors[sb] = end;
                    }
                }
            }
        }
        for (b, &cursor) in cursors.iter().enumerate().take(num_buckets) {
            debug_assert_eq!(cursor, self.offsets[b + 1]);
        }
        accounting.sync_with(self.allocated_bytes())?;
        Ok(())
    }
}

/// Stack-staged SWWC scatter of one non-RLE key chunk into a pre-sized
/// contiguous key slab for cheap-rehash keys (`K::CHEAP_REHASH == true`),
/// computing each key's hash in registers with zero hash-slab memory traffic.
fn scatter_flat_keys_only_swwc_chunk<K: GroupKey>(
    keys: &[K],
    keys_slab: &mut [K],
    stage: (
        &mut [[K; FLAT_SLAB_SWWC_BURST]; FLAT_SLAB_MAX_BUCKETS],
        &mut [u8; FLAT_SLAB_MAX_BUCKETS],
    ),
    cursors: &mut [usize; FLAT_SLAB_MAX_BUCKETS],
    key_mask: u128,
    spec: RadixSplitSpec,
    hash_ctx: (&StrStore<'_>, &LocalByteHasher),
) {
    let (stage_k, stage_len) = stage;
    let (store, hasher) = hash_ctx;
    for &k in keys {
        let h = k.mask_key(key_mask).hash_key(store, hasher);
        let sb = spec.bucket_for_hash(h);
        let cur = usize::from(stage_len[sb]);
        stage_k[sb][cur] = k;
        if cur + 1 == FLAT_SLAB_SWWC_BURST {
            let pos = cursors[sb];
            let end = pos + FLAT_SLAB_SWWC_BURST;
            keys_slab[pos..end].copy_from_slice(&stage_k[sb]);
            cursors[sb] = end;
            stage_len[sb] = 0;
        } else {
            stage_len[sb] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }
}

/// Stack-staged SWWC scatter of one RLE `(keys, run_lens)` chunk into pre-sized
/// contiguous slabs for cheap-rehash keys (`K::CHEAP_REHASH == true`), computing
/// each key's hash in registers with zero hash-slab memory traffic.
#[expect(
    clippy::too_many_arguments,
    reason = "internal RLE cheap-rehash SWWC helper bundling destination slabs, stage buffers, cursors, mask, spec, and hash context"
)]
fn scatter_flat_rle_only_swwc_chunk<K: GroupKey>(
    keys: &[K],
    run_lens: &[u16],
    dst_slabs: (&mut [K], &mut [u16]),
    stage: (
        &mut [[K; FLAT_SLAB_SWWC_BURST]; FLAT_SLAB_MAX_BUCKETS],
        &mut [[u16; FLAT_SLAB_SWWC_BURST]; FLAT_SLAB_MAX_BUCKETS],
        &mut [u8; FLAT_SLAB_MAX_BUCKETS],
    ),
    cursors: &mut [usize; FLAT_SLAB_MAX_BUCKETS],
    key_mask: u128,
    spec: RadixSplitSpec,
    hash_ctx: (&StrStore<'_>, &LocalByteHasher),
) {
    let (keys_slab, run_lens_slab) = dst_slabs;
    let (stage_k, stage_r, stage_len) = stage;
    let (store, hasher) = hash_ctx;
    let has_run_lens = !run_lens.is_empty();
    for (i, &k) in keys.iter().enumerate() {
        let h = k.mask_key(key_mask).hash_key(store, hasher);
        let sb = spec.bucket_for_hash(h);
        let cur = usize::from(stage_len[sb]);
        stage_k[sb][cur] = k;
        stage_r[sb][cur] = if has_run_lens { run_lens[i] } else { 1 };
        if cur + 1 == FLAT_SLAB_SWWC_BURST {
            let pos = cursors[sb];
            let end = pos + FLAT_SLAB_SWWC_BURST;
            keys_slab[pos..end].copy_from_slice(&stage_k[sb]);
            run_lens_slab[pos..end].copy_from_slice(&stage_r[sb]);
            cursors[sb] = end;
            stage_len[sb] = 0;
        } else {
            stage_len[sb] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }
}

/// Stack-staged SWWC scatter of one non-RLE `(keys, hashes)` chunk into
/// pre-sized contiguous slabs for up to [`FLAT_SLAB_MAX_BUCKETS`] (`128`)
/// buckets in one pass, reusing precomputed canonical hashes with zero re-hashing.
///
/// # Preconditions
///
/// - `keys.len() == hashes.len()`.
/// - `spec.num_buckets` is a power of two `<= FLAT_SLAB_MAX_BUCKETS`.
/// - `dst_slabs.0` (`keys_slab`) and `dst_slabs.1` (`hashes_slab`) are pre-sized
///   to cover every bucket range `[cursors[sb]..offsets[sb + 1]]` written by
///   this chunk plus any buffered entries already in `stage`.
/// - `stage_len[sb] < FLAT_SLAB_SWWC_BURST` for every `sb < spec.num_buckets`.
///
/// # Panics
///
/// Panics if `cursors[sb] + FLAT_SLAB_SWWC_BURST` exceeds `keys_slab.len()` or
/// `hashes_slab.len()`, or if `spec.bucket_for_hash(h) >= FLAT_SLAB_MAX_BUCKETS`.
fn scatter_flat_keys_swwc_chunk<K: GroupKey>(
    keys: &[K],
    hashes: &[u64],
    dst_slabs: (&mut [K], &mut [u64]),
    stage: (
        &mut [[K; FLAT_SLAB_SWWC_BURST]; FLAT_SLAB_MAX_BUCKETS],
        &mut [[u64; FLAT_SLAB_SWWC_BURST]; FLAT_SLAB_MAX_BUCKETS],
        &mut [u8; FLAT_SLAB_MAX_BUCKETS],
    ),
    cursors: &mut [usize; FLAT_SLAB_MAX_BUCKETS],
    spec: RadixSplitSpec,
) {
    let (keys_slab, hashes_slab) = dst_slabs;
    let (stage_k, stage_h, stage_len) = stage;
    for (&k, &h) in keys.iter().zip(hashes.iter()) {
        let sb = spec.bucket_for_hash(h);
        let cur = usize::from(stage_len[sb]);
        stage_k[sb][cur] = k;
        stage_h[sb][cur] = h;
        if cur + 1 == FLAT_SLAB_SWWC_BURST {
            let pos = cursors[sb];
            let end = pos + FLAT_SLAB_SWWC_BURST;
            keys_slab[pos..end].copy_from_slice(&stage_k[sb]);
            hashes_slab[pos..end].copy_from_slice(&stage_h[sb]);
            cursors[sb] = end;
            stage_len[sb] = 0;
        } else {
            stage_len[sb] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }
}

/// Stack-staged SWWC scatter of one RLE `(keys, hashes, run_lens)` chunk into
/// pre-sized contiguous slabs for up to [`FLAT_SLAB_MAX_BUCKETS`] (`128`)
/// buckets in one pass, reusing precomputed canonical hashes with zero re-hashing.
///
/// # Preconditions
///
/// - `keys.len() == hashes.len()`, and `run_lens` is either empty or has
///   `run_lens.len() == keys.len()`.
/// - `spec.num_buckets` is a power of two `<= FLAT_SLAB_MAX_BUCKETS`.
/// - `dst_slabs` (`keys_slab`, `hashes_slab`, `run_lens_slab`) are pre-sized
///   to cover every bucket range `[cursors[sb]..offsets[sb + 1]]` written by
///   this chunk plus any buffered entries already in `stage`.
/// - `stage_len[sb] < FLAT_SLAB_SWWC_BURST` for every `sb < spec.num_buckets`.
///
/// # Panics
///
/// Panics if `cursors[sb] + FLAT_SLAB_SWWC_BURST` exceeds any destination slab
/// length, if `run_lens` is non-empty with length `< keys.len()`, or if
/// `spec.bucket_for_hash(h) >= FLAT_SLAB_MAX_BUCKETS`.
#[expect(
    clippy::type_complexity,
    reason = "internal RLE chunk SWWC helper bundling destination slabs and hoisted stage buffers"
)]
fn scatter_flat_rle_swwc_chunk<K: GroupKey>(
    keys: &[K],
    hashes: &[u64],
    run_lens: &[u16],
    dst_slabs: (&mut [K], &mut [u64], &mut [u16]),
    stage: (
        &mut [[K; FLAT_SLAB_SWWC_BURST]; FLAT_SLAB_MAX_BUCKETS],
        &mut [[u64; FLAT_SLAB_SWWC_BURST]; FLAT_SLAB_MAX_BUCKETS],
        &mut [[u16; FLAT_SLAB_SWWC_BURST]; FLAT_SLAB_MAX_BUCKETS],
        &mut [u8; FLAT_SLAB_MAX_BUCKETS],
    ),
    cursors: &mut [usize; FLAT_SLAB_MAX_BUCKETS],
    spec: RadixSplitSpec,
) {
    let (keys_slab, hashes_slab, run_lens_slab) = dst_slabs;
    let (stage_k, stage_h, stage_r, stage_len) = stage;
    let has_run_lens = !run_lens.is_empty();
    for (i, (&k, &h)) in keys.iter().zip(hashes.iter()).enumerate() {
        let sb = spec.bucket_for_hash(h);
        let cur = usize::from(stage_len[sb]);
        stage_k[sb][cur] = k;
        stage_h[sb][cur] = h;
        stage_r[sb][cur] = if has_run_lens { run_lens[i] } else { 1 };
        if cur + 1 == FLAT_SLAB_SWWC_BURST {
            let pos = cursors[sb];
            let end = pos + FLAT_SLAB_SWWC_BURST;
            keys_slab[pos..end].copy_from_slice(&stage_k[sb]);
            hashes_slab[pos..end].copy_from_slice(&stage_h[sb]);
            run_lens_slab[pos..end].copy_from_slice(&stage_r[sb]);
            cursors[sb] = end;
            stage_len[sb] = 0;
        } else {
            stage_len[sb] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }
}

/// Runs the merge stage across all `part_indices` owned by one output partition,
/// reusing one [`MergeScratch`], one [`MergeTable`], and one [`FlatSlabScratch`]
/// across partitions to eliminate allocator churn.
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
    let mut reusable_table = MergeTable::<K>::new(ctx.aggs);
    let mut flat_slab = FlatSlabScratch::<K>::new();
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
                &mut reusable_table,
                &mut flat_slab,
                &key_sort_val,
                &decode_keys,
            )?;
            out.append(&mut batches);
        }
    }
    drop(flat_slab);
    drop(reusable_table);
    drop(scratch);
    tracked.sync_exact(0)?;
    Ok(out)
}

/// Retained per-partition leaf-bucket executor borrowing the worker's reusable
/// [`MergeTable`] and owning the optional [`StreamingTopK`] heap and output batches.
struct LeafBucketExecutor<'a, 't, K: GroupKey> {
    /// Reusable L2-resident hash table cleared per leaf bucket and retained across partitions.
    table: &'t mut MergeTable<K>,
    /// Optional local Top-K selector fed across all leaf buckets.
    topk_heap: Option<StreamingTopK<'a, Option<K>>>,
    /// Accumulated output batches when Top-K is inactive.
    out_batches: Vec<RecordBatch>,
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
        })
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
        bucket: (&FlushedPart<K>, &[u64], ScatteredSlice<'_, K>),
        row_scratch: &mut Vec<AccSlot>,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        retained_bytes: usize,
        callbacks: (
            &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
            &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
        ),
    ) -> DataFusionResult<()> {
        let (flushed, flushed_hashes, scattered) = bucket;
        let (key_sort_val, decode_keys) = callbacks;
        let MergeContext {
            aggs,
            mode,
            having,
            store,
            output_schema,
            ..
        } = *ctx;
        if flushed.keys.is_empty() && scattered.is_empty() {
            return Ok(());
        }
        self.table.clear();
        let topk_bytes = self.topk_bytes();
        let merge_base = retained_bytes.saturating_add(topk_bytes);
        let leaf_rows = flushed.keys.len().saturating_add(scattered.keys.len());
        if self.table.table.allocation_size() == 0 && leaf_rows > 0 {
            let _ =
                self.table
                    .try_reserve_initial(leaf_rows.min(32_768), aggs, tracked, merge_base);
        }
        let mut prev_alloc = self.table.allocated_bytes();
        if !flushed.keys.is_empty() {
            self.table.merge_flushed_chunk_with_hashes(
                flushed,
                flushed_hashes,
                ctx,
                tracked,
                merge_base,
                &mut prev_alloc,
            )?;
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
        let merge_table_base = retained_bytes.saturating_add(self.table.allocated_bytes());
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
    let mut reusable_table = MergeTable::<K>::new(ctx.aggs);
    let mut flat_slab = FlatSlabScratch::<K>::new();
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
        &mut reusable_table,
        &mut flat_slab,
        key_sort_val,
        decode_keys,
    );
    drop(flat_slab);
    drop(reusable_table);
    drop(scratch);
    tracked.sync_exact(0)?;
    res
}

/// Output of [`execute_merge_partitions_reusing_flat_slab`] capturing merged
/// batches and per-partition `(ptr, capacity)` snapshots of the retained
/// [`FlatSlabScratch::keys`] buffer.
#[cfg(test)]
pub(crate) struct FlatSlabReuseResult {
    /// Finalized output batches across all merged partitions.
    pub(crate) batches: Vec<RecordBatch>,
    /// `(flat_slab.keys.as_ptr() as usize, flat_slab.keys.capacity())` recorded
    /// after each merged partition.
    pub(crate) keys_snapshots: Vec<(usize, usize)>,
}

/// Executes the merge stage across multiple partitions reusing ONE
/// [`FlatSlabScratch`], ONE [`MergeTable`], and ONE [`MergeScratch`] (matching
/// production [`run_merge_parts`]) with explicit `(direct, leaf_128, two_level)`
/// thresholds.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if memory reservation, distinct dedup, key
/// decoding, or batch construction fails.
#[cfg(test)]
pub(crate) fn execute_merge_partitions_reusing_flat_slab<K: GroupKey>(
    inputs: Vec<PartitionInput<K>>,
    ctx: &MergeContext<'_>,
    tracked: &mut TrackedReservation,
    thresholds_tuple: (usize, usize, usize),
    key_sort_val: &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
    decode_keys: &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
) -> DataFusionResult<FlatSlabReuseResult> {
    let mut scratch = MergeScratch::<K>::new(ctx.aggs.len());
    let mut reusable_table = MergeTable::<K>::new(ctx.aggs);
    let mut flat_slab = FlatSlabScratch::<K>::new();
    tracked.sync_exact(scratch.allocated_bytes())?;
    let thresholds = MergeThresholds {
        direct: thresholds_tuple.0,
        leaf_128: thresholds_tuple.1,
        two_level: thresholds_tuple.2,
    };
    let mut batches = Vec::new();
    let mut keys_snapshots = Vec::with_capacity(inputs.len());
    for inp in inputs {
        let mut part_batches = execute_merge_partition_inner(
            inp,
            ctx,
            thresholds,
            tracked,
            &mut scratch,
            &mut reusable_table,
            &mut flat_slab,
            key_sort_val,
            decode_keys,
        )?;
        keys_snapshots.push((flat_slab.keys.as_ptr() as usize, flat_slab.keys.capacity()));
        batches.append(&mut part_batches);
    }
    drop(flat_slab);
    drop(reusable_table);
    drop(scratch);
    tracked.sync_exact(0)?;
    Ok(FlatSlabReuseResult {
        batches,
        keys_snapshots,
    })
}

/// Core merge partition execution sharing `scratch`, `reusable_table`, and
/// `flat_slab` across all partitions owned by a single output-partition worker.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if memory reservation, distinct dedup, key
/// decoding, or batch construction fails.
#[expect(
    clippy::too_many_arguments,
    reason = "internal worker partition merge threads reusable scratch, table, and flat-slab state"
)]
fn execute_merge_partition_inner<K: GroupKey>(
    mut inp: PartitionInput<K>,
    ctx: &MergeContext<'_>,
    thresholds: MergeThresholds,
    tracked: &mut TrackedReservation,
    scratch: &mut MergeScratch<K>,
    reusable_table: &mut MergeTable<K>,
    flat_slab: &mut FlatSlabScratch<K>,
    key_sort_val: &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
    decode_keys: &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
) -> DataFusionResult<Vec<RecordBatch>> {
    let MergeContext {
        aggs,
        scatter_spec,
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

    let worker_retained_without_table = || {
        scratch
            .allocated_bytes()
            .saturating_add(flat_slab.allocated_bytes())
    };

    // Direct path for small partitions: single L2-resident table.
    if total_rows <= thresholds.direct {
        let retained_worker_bytes = scratch
            .allocated_bytes()
            .saturating_add(reusable_table.allocated_bytes())
            .saturating_add(flat_slab.allocated_bytes());
        let mut table = MergeTable::try_with_capacity(
            total_rows.min(16_384),
            aggs,
            tracked,
            retained_worker_bytes,
        )?;
        table.merge_chunks(
            inp.flushed,
            inp.scattered,
            ctx,
            tracked,
            retained_worker_bytes,
            true,
        )?;
        let base_bytes = table
            .allocated_bytes()
            .saturating_add(retained_worker_bytes);
        let res = table.emit_results(
            null_group,
            ctx,
            tracked,
            base_bytes,
            key_sort_val,
            decode_keys,
        );
        tracked.sync_exact(retained_worker_bytes)?;
        return res;
    }

    // Shared state for 1-pass (128/64/32) and 2-pass (16 -> 16) radix paths.
    reusable_table.clear();
    let executor_base =
        worker_retained_without_table().saturating_add(reusable_table.allocated_bytes());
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
                worker_retained_without_table().saturating_add(executor.table.allocated_bytes()),
            )?;
        } else {
            let key_arrays = decode_keys(&[None])?;
            let mut batches =
                build_output_batches(output_schema, key_arrays, aggs, mode, &null_accs, 1, store)?;
            executor.out_batches.append(&mut batches);
        }
    }

    let use_flat_slab = scatter_spec.cols.is_empty() && size_of::<K>() <= 24;
    let use_two_level = total_rows > thresholds.two_level;
    if use_flat_slab && !use_two_level {
        // 1-pass L2-resident 64- or 128-way contiguous flat-slab scatter reusing
        // `flat_slab` and `executor.table` across partitions (zero double-scatter,
        // zero per-partition slab reallocs).
        let num_buckets = if total_rows > thresholds.leaf_128 {
            MERGE_LEAF_128_BUCKETS
        } else {
            MERGE_SUB_BUCKETS_NARROW
        };
        let topk_init = executor.topk_bytes();
        let scatter_base = topk_init
            .saturating_add(scratch.allocated_bytes())
            .saturating_add(executor.table.allocated_bytes());
        flat_slab.scatter_single_pass(
            inp.flushed,
            inp.scattered,
            RadixSplitSpec {
                num_buckets,
                shift: MERGE_RADIX_SHIFT,
            },
            scatter_base,
            ctx,
            tracked,
        )?;
        for b in 0..num_buckets {
            let retained = flat_slab
                .allocated_bytes()
                .saturating_add(scratch.allocated_bytes());
            let fh: &[u64] = if K::CHEAP_REHASH {
                &[]
            } else {
                &flat_slab.flushed_hashes[b]
            };
            executor.process_leaf(
                (&flat_slab.flushed[b], fh, flat_slab.bucket(b)),
                &mut scratch.row_scratch,
                ctx,
                tracked,
                retained,
                (key_sort_val, decode_keys),
            )?;
            flat_slab.flushed[b].clear();
            if !K::CHEAP_REHASH {
                flat_slab.flushed_hashes[b].clear();
            }
        }
    } else if use_flat_slab && use_two_level {
        // Extreme single-partition skew (> `thresholds.two_level`): 2-level `16 -> 16`
        // flat-slab radix split reusing `executor.table` across leaves and partitions.
        let topk_init = executor.topk_bytes();
        let worker_base = topk_init
            .saturating_add(scratch.allocated_bytes())
            .saturating_add(flat_slab.allocated_bytes())
            .saturating_add(executor.table.allocated_bytes());
        let mut mid = scatter_into_flat_slab(
            RadixScatterInput {
                flushed: inp.flushed,
                flushed_hashes: Vec::new(),
                scattered: inp.scattered,
                scattered_hashes: Vec::new(),
                spec: RadixSplitSpec {
                    num_buckets: MERGE_TWO_LEVEL_FANOUT,
                    shift: MERGE_RADIX_SHIFT,
                },
                base_bytes: worker_base,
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
            let mid_fh = if K::CHEAP_REHASH {
                Vec::new()
            } else {
                std::mem::take(&mut mid.flushed_hashes[m])
            };
            let mid_sc = mid.slab.bucket(m);
            let mid_fl_bytes = mid_fl
                .allocated_bytes()
                .saturating_add(mid_fh.capacity().saturating_mul(size_of::<u64>()));
            if mid_fl.keys.is_empty() && mid_sc.is_empty() {
                mid_retained = mid_retained.saturating_sub(mid_fl_bytes);
                continue;
            }
            let topk_bytes = executor.topk_bytes();
            let pass2_base = mid_retained
                .saturating_add(executor.table.allocated_bytes())
                .saturating_add(scratch.allocated_bytes())
                .saturating_add(flat_slab.allocated_bytes())
                .saturating_add(topk_bytes);
            let mut leaf = scatter_slice_into_flat_slab(
                Some((mid_fl, mid_fh)),
                mid_sc,
                RadixSplitSpec {
                    num_buckets: MERGE_TWO_LEVEL_FANOUT,
                    shift: MERGE_PASS2_SHIFT,
                },
                pass2_base,
                ctx,
                tracked,
            )?;
            mid_retained = mid_retained.saturating_sub(mid_fl_bytes);
            let leaf_retained = leaf.total_bytes;
            tracked.sync(
                mid_retained
                    .saturating_add(leaf_retained)
                    .saturating_add(executor.table.allocated_bytes())
                    .saturating_add(scratch.allocated_bytes())
                    .saturating_add(flat_slab.allocated_bytes())
                    .saturating_add(topk_bytes),
            )?;
            for b in 0..MERGE_TWO_LEVEL_FANOUT {
                let retained = mid_retained
                    .saturating_add(leaf_retained)
                    .saturating_add(scratch.allocated_bytes())
                    .saturating_add(flat_slab.allocated_bytes());
                let leaf_fh: &[u64] = if K::CHEAP_REHASH {
                    &[]
                } else {
                    &leaf.flushed_hashes[b]
                };
                executor.process_leaf(
                    (&leaf.flushed[b], leaf_fh, leaf.slab.bucket(b)),
                    &mut scratch.row_scratch,
                    ctx,
                    tracked,
                    retained,
                    (key_sort_val, decode_keys),
                )?;
                leaf.flushed[b].clear();
                if !K::CHEAP_REHASH {
                    leaf.flushed_hashes[b].clear();
                }
            }
            drop(leaf.flushed);
            drop(leaf.flushed_hashes);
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
                flushed_hashes: Vec::new(),
                scattered: inp.scattered,
                scattered_hashes: Vec::new(),
                spec: RadixSplitSpec {
                    num_buckets: MERGE_TWO_LEVEL_FANOUT,
                    shift: MERGE_RADIX_SHIFT,
                },
                base_bytes: topk_init
                    .saturating_add(executor.table.allocated_bytes())
                    .saturating_add(flat_slab.allocated_bytes()),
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
                .saturating_add(flat_slab.allocated_bytes())
                .saturating_add(topk_bytes);
            let (mid_flushed, mid_flushed_hashes) = if mid.flushed.keys.is_empty() {
                (Vec::new(), Vec::new())
            } else {
                (vec![mid.flushed], vec![mid.flushed_hashes])
            };
            let (mid_scattered, mid_scattered_hashes) = if mid.scattered.keys.is_empty() {
                (Vec::new(), Vec::new())
            } else {
                (vec![mid.scattered], vec![mid.scattered_hashes])
            };
            let (leaf_buckets, leaf_bytes) = scatter_into_owned_buckets(
                RadixScatterInput {
                    flushed: mid_flushed,
                    flushed_hashes: mid_flushed_hashes,
                    scattered: mid_scattered,
                    scattered_hashes: mid_scattered_hashes,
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
                    .saturating_add(flat_slab.allocated_bytes())
                    .saturating_add(topk_bytes),
            )?;
            for leaf in leaf_buckets {
                let leaf_bytes_this = leaf.allocated_bytes();
                let retained = outer_bytes
                    .saturating_add(scratch.allocated_bytes())
                    .saturating_add(flat_slab.allocated_bytes());
                executor.process_leaf(
                    (
                        &leaf.flushed,
                        &leaf.flushed_hashes,
                        ScatteredSlice::from_scatter_with_hashes(
                            &leaf.scattered,
                            &leaf.scattered_hashes,
                        ),
                    ),
                    &mut scratch.row_scratch,
                    ctx,
                    tracked,
                    retained,
                    (key_sort_val, decode_keys),
                )?;
                drop(leaf.flushed);
                drop(leaf.flushed_hashes);
                drop(leaf.scattered);
                drop(leaf.scattered_hashes);
                outer_bytes = outer_bytes.saturating_sub(leaf_bytes_this);
            }
        }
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
        let _sb_bytes = scatter_into_radix_buckets_in_place(
            RadixScatterInput {
                flushed: inp.flushed,
                flushed_hashes: Vec::new(),
                scattered: inp.scattered,
                scattered_hashes: Vec::new(),
                spec: RadixSplitSpec {
                    num_buckets: num_sb,
                    shift: MERGE_RADIX_SHIFT,
                },
                base_bytes: topk_init
                    .saturating_add(row_scratch_bytes)
                    .saturating_add(executor.table.allocated_bytes())
                    .saturating_add(flat_slab.allocated_bytes()),
                release_ingest: true,
            },
            RadixScatterDst {
                flushed: &mut scratch.sb_flushed,
                flushed_hashes: &mut scratch.sb_flushed_hashes,
                scattered: &mut scratch.sb_scattered,
                scattered_hashes: &mut scratch.sb_scattered_hashes,
                indices: &mut scratch.sb_indices,
            },
            ctx,
            tracked,
        )?;
        for sb in 0..num_sb {
            let retained = scratch
                .allocated_bytes()
                .saturating_add(flat_slab.allocated_bytes());
            let fl = &scratch.sb_flushed[sb];
            let fh: &[u64] = if K::CHEAP_REHASH {
                &[]
            } else {
                &scratch.sb_flushed_hashes[sb]
            };
            let sh: &[u64] = if K::CHEAP_REHASH {
                &[]
            } else {
                &scratch.sb_scattered_hashes[sb]
            };
            let sp = ScatteredSlice::from_scatter_with_hashes(&scratch.sb_scattered[sb], sh);
            executor.process_leaf(
                (fl, fh, sp),
                &mut scratch.row_scratch,
                ctx,
                tracked,
                retained,
                (key_sort_val, decode_keys),
            )?;
            scratch.sb_flushed[sb].clear();
            scratch.sb_scattered[sb].clear();
            if !K::CHEAP_REHASH {
                scratch.sb_flushed_hashes[sb].clear();
                scratch.sb_scattered_hashes[sb].clear();
            }
        }
    }

    let worker_end_bytes = scratch
        .allocated_bytes()
        .saturating_add(executor.table.allocated_bytes())
        .saturating_add(flat_slab.allocated_bytes());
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

    /// Verifies that the single-pass 128-leaf narrow `u128` inline-payload
    /// flat-slab merge reuses `FlatSlabScratch` and `MergeTable` across multiple
    /// partitions, matches direct-path aggregate and Top-K results identically
    /// (including mixed flushed + RLE chunks), and releases all pool reservations.
    #[test]
    fn single_pass_flat_slab_u128_reuse_aggregate_and_topk_parity() {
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

        // 1. Reuse one `FlatSlabScratch` and one `MergeTable` across 3 partitions
        //    entering the 1-pass 128-leaf flat-slab path, verifying exact parity
        //    with direct path and zero slab reallocation on partitions 1..2.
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
        let mut scratch = MergeScratch::<u128>::new(aggs.len());
        let mut reusable_table = MergeTable::<u128>::new(&aggs);
        let mut flat_slab = FlatSlabScratch::<u128>::new();
        let mut tracked = TrackedReservation::new("reuse_128", &pool);
        tracked.sync_exact(scratch.allocated_bytes()).expect("sync");

        let thresholds_128 = MergeThresholds {
            direct: 16,
            leaf_128: 64,
            two_level: usize::MAX,
        };
        let mut cap_after_p0 = 0usize;
        let mut table_bytes_after_p0 = 0usize;
        for (p_idx, &(seed, rows)) in [(0usize, 4096usize), (1, 3072), (2, 2048)]
            .iter()
            .enumerate()
        {
            let got = execute_merge_partition_inner(
                make_partition(seed, rows),
                &ctx_full,
                thresholds_128,
                &mut tracked,
                &mut scratch,
                &mut reusable_table,
                &mut flat_slab,
                &key_sort,
                &decode_keys,
            )
            .expect("1-pass 128-leaf merge");
            if p_idx == 0 {
                cap_after_p0 = flat_slab.keys.capacity();
                table_bytes_after_p0 = reusable_table.allocated_bytes();
                assert!(cap_after_p0 >= rows);
                assert!(table_bytes_after_p0 > 0);
            } else {
                assert_eq!(
                    flat_slab.keys.capacity(),
                    cap_after_p0,
                    "flat_slab must reuse allocation without growing on smaller partitions"
                );
                assert!(
                    reusable_table.allocated_bytes() >= table_bytes_after_p0,
                    "reusable_table must retain allocation across partitions"
                );
            }

            let mut tracked_direct = TrackedReservation::new("direct_ref", &pool);
            let expected = execute_merge_partition_with_all_thresholds(
                make_partition(seed, rows),
                &ctx_full,
                &mut tracked_direct,
                (usize::MAX, usize::MAX, usize::MAX),
                &key_sort,
                &decode_keys,
            )
            .expect("direct ref");
            drop(tracked_direct);
            assert_eq!(
                collect_map(&got),
                collect_map(&expected),
                "partition {p_idx} aggregate parity mismatch"
            );
        }
        drop(flat_slab);
        drop(reusable_table);
        drop(scratch);
        tracked.sync_exact(0).expect("sync zero");
        drop(tracked);
        assert_eq!(pool.reserved(), 0);

        // 2. Top-K parity on 1-pass 128-leaf flat-slab path.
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
        let mut tracked_tk_direct = TrackedReservation::new("tk_direct", &pool);
        let tk_direct = execute_merge_partition_with_all_thresholds(
            make_partition(7, 4096),
            &ctx_topk,
            &mut tracked_tk_direct,
            (usize::MAX, usize::MAX, usize::MAX),
            &key_sort,
            &decode_keys,
        )
        .expect("direct topk");
        drop(tracked_tk_direct);

        let mut tracked_tk_128 = TrackedReservation::new("tk_128", &pool);
        let tk_128 = execute_merge_partition_with_all_thresholds(
            make_partition(7, 4096),
            &ctx_topk,
            &mut tracked_tk_128,
            (16, 64, usize::MAX),
            &key_sort,
            &decode_keys,
        )
        .expect("128-leaf topk");
        drop(tracked_tk_128);
        assert_eq!(collect_map(&tk_128), collect_map(&tk_direct));
        assert_eq!(pool.reserved(), 0);

        // 3. Tight MemoryPool OOM during flat-slab pre-reservation must return
        //    ResourcesExhausted and leave `tight_pool.reserved() == 0`.
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024));
        let mut tracked_oom = TrackedReservation::new("oom_128", &tight_pool);
        let err = execute_merge_partition_with_all_thresholds(
            make_partition(3, 4096),
            &ctx_full,
            &mut tracked_oom,
            (16, 64, usize::MAX),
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

    /// Verifies canonical hash reuse across 1-pass 64-leaf, 1-pass 128-leaf,
    /// and 2-level `16 -> 16` flat-slab radix scatter plus `MergeTable` growth
    /// for `Q30`–`Q32`-shaped `u128` inline-payload (`COUNT`, `SUM`, `AVG`)
    /// riders (including mixed flushed + scattered chunks and multi-partition
    /// `FlatSlabScratch` headroom growth), asserting exact parity and
    /// `pool.reserved() == 0`.
    #[test]
    fn hash_reuse_radix_scatter_table_growth_u128_riders_parity_and_pool_release() {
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

        let mut tracked_direct = TrackedReservation::new("e1_direct", &pool);
        let direct = execute_merge_partition_with_all_thresholds(
            make_mixed_input(3000, 1),
            &ctx,
            &mut tracked_direct,
            (usize::MAX, usize::MAX, usize::MAX),
            &key_sort,
            &decode_keys,
        )
        .expect("direct");
        drop(tracked_direct);
        let expected = collect_map(&direct);

        // 1-pass 64-leaf, 1-pass 128-leaf, and 2-level 16->16 must all match direct identically.
        for (label, thresholds) in [
            ("one_pass_64", (16, usize::MAX, usize::MAX)),
            ("one_pass_128", (16, 64, usize::MAX)),
            ("two_level_16x16", (16, 64, 128)),
        ] {
            let mut tracked = TrackedReservation::new(label, &pool);
            let out = execute_merge_partition_with_all_thresholds(
                make_mixed_input(3000, 1),
                &ctx,
                &mut tracked,
                thresholds,
                &key_sort,
                &decode_keys,
            )
            .expect(label);
            drop(tracked);
            assert_eq!(collect_map(&out), expected, "{label} parity mismatch");
        }

        // Reuse one FlatSlabScratch + MergeTable across two partitions where the
        // second partition grows past the first partition's headroom capacity.
        let mut scratch = MergeScratch::<u128>::new(aggs.len());
        let mut table = MergeTable::<u128>::new(&aggs);
        let mut flat_slab = FlatSlabScratch::<u128>::new();
        let mut tracked_reuse = TrackedReservation::new("e1_reuse_grow", &pool);
        let thresholds = MergeThresholds {
            direct: 16,
            leaf_128: 64,
            two_level: usize::MAX,
        };
        let p1 = execute_merge_partition_inner(
            make_mixed_input(1000, 2),
            &ctx,
            thresholds,
            &mut tracked_reuse,
            &mut scratch,
            &mut table,
            &mut flat_slab,
            &key_sort,
            &decode_keys,
        )
        .expect("p1");
        let p2 = execute_merge_partition_inner(
            make_mixed_input(3000, 1),
            &ctx,
            thresholds,
            &mut tracked_reuse,
            &mut scratch,
            &mut table,
            &mut flat_slab,
            &key_sort,
            &decode_keys,
        )
        .expect("p2");
        assert_eq!(collect_map(&p2), expected);
        assert!(!p1.is_empty());
        drop(flat_slab);
        drop(table);
        drop(scratch);
        drop(tracked_reuse);
        assert_eq!(pool.reserved(), 0);
    }

    /// Synthetic non-cheap [`GroupKey`] (`CHEAP_REHASH == false`) verifying
    /// `FlatSlabScratch` and `MergeTable` carry hashes when rehash is expensive.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct NonCheapSlabKey(u64);

    impl GroupKey for NonCheapSlabKey {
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

    /// Verifies that `FlatSlabScratch<u128>` and `MergeTable<u128>` keep all
    /// side hash buffers at `capacity() == 0` across flushed + scattered merge
    /// and multi-partition growth (with power-of-two headroom absorbing small
    /// partition-size increases without reallocation), while non-cheap keys
    /// (`CHEAP_REHASH == false`) still carry hashes in both structures.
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
        let spec = RadixSplitSpec {
            num_buckets: 64,
            shift: MERGE_RADIX_SHIFT,
        };

        // 1. Cheap-rehash `u128`: zero hash allocations in `FlatSlabScratch` and `MergeTable`,
        //    plus power-of-two headroom absorbs slight partition growth without reallocation.
        let mut flat_u128 = FlatSlabScratch::<u128>::new();
        let mut table_u128 = MergeTable::<u128>::new(&aggs);
        let mut tracked_u128 = TrackedReservation::new("cheap_u128", &pool);

        let make_u128_chunks = |n: usize| {
            let mut sp = PartitionScatter::<u128>::new(&scatter_spec);
            for i in 0..n {
                sp.keys.push((i as u128) % 257);
            }
            let mut fl = FlushedPart {
                keys: Vec::new(),
                accs: Vec::new(),
            };
            for g in 0u128..64 {
                fl.keys.push(g);
                fl.accs.push(AccSlot { lo: 2, hi: 0 });
            }
            (vec![fl], vec![sp])
        };

        let (fl0, sp0) = make_u128_chunks(1500);
        flat_u128
            .scatter_single_pass(fl0, sp0, spec, 0, &ctx, &mut tracked_u128)
            .expect("u128 scatter pass 0");
        assert_eq!(flat_u128.hashes.capacity(), 0);
        assert_eq!(flat_u128.src_hashes.capacity(), 0);
        assert_eq!(flat_u128.flushed_hashes.capacity(), 0);
        let cap_after_1500 = flat_u128.keys.capacity();
        assert_eq!(cap_after_1500, 2048);

        // Slight growth (1500 -> 1800) must reuse power-of-two headroom without reallocating.
        let (fl1, sp1) = make_u128_chunks(1800);
        flat_u128
            .scatter_single_pass(fl1, sp1, spec, 0, &ctx, &mut tracked_u128)
            .expect("u128 scatter pass 1");
        assert_eq!(flat_u128.keys.capacity(), cap_after_1500);
        assert_eq!(flat_u128.hashes.capacity(), 0);
        assert_eq!(flat_u128.src_hashes.capacity(), 0);
        assert_eq!(flat_u128.flushed_hashes.capacity(), 0);

        let mut prev_alloc = table_u128.allocated_bytes();
        let slab_bytes = flat_u128.allocated_bytes();
        for b in 0..spec.num_buckets {
            table_u128
                .merge_flushed_chunk_with_hashes(
                    &flat_u128.flushed[b],
                    &[],
                    &ctx,
                    &mut tracked_u128,
                    slab_bytes,
                    &mut prev_alloc,
                )
                .expect("u128 merge flushed");
            table_u128
                .merge_scattered_slice(
                    flat_u128.bucket(b),
                    &ctx,
                    &mut tracked_u128,
                    slab_bytes,
                    &mut prev_alloc,
                )
                .expect("u128 merge scattered");
        }
        assert_eq!(table_u128.hashes.capacity(), 0);
        assert_eq!(table_u128.keys.len(), 257);
        drop(table_u128);
        drop(flat_u128);
        drop(tracked_u128);
        assert_eq!(pool.reserved(), 0);

        // 2. Non-cheap key (`CHEAP_REHASH == false`): carries hashes in both
        //    `FlatSlabScratch` and `MergeTable`.
        let mut flat_nc = FlatSlabScratch::<NonCheapSlabKey>::new();
        let mut table_nc = MergeTable::<NonCheapSlabKey>::new(&aggs);
        let mut tracked_nc = TrackedReservation::new("non_cheap", &pool);

        let mut sp_nc = PartitionScatter::<NonCheapSlabKey>::new(&scatter_spec);
        for i in 0u64..1500 {
            sp_nc.keys.push(NonCheapSlabKey(i % 257));
        }
        let mut fl_nc = FlushedPart {
            keys: Vec::new(),
            accs: Vec::new(),
        };
        for g in 0u64..64 {
            fl_nc.keys.push(NonCheapSlabKey(g));
            fl_nc.accs.push(AccSlot { lo: 2, hi: 0 });
        }
        flat_nc
            .scatter_single_pass(vec![fl_nc], vec![sp_nc], spec, 0, &ctx, &mut tracked_nc)
            .expect("non-cheap scatter");
        assert!(flat_nc.hashes.capacity() >= 1500);
        assert!(flat_nc.src_hashes.capacity() >= 1500);
        assert_eq!(flat_nc.flushed_hashes.len(), spec.num_buckets);
        let mut prev_nc = table_nc.allocated_bytes();
        let slab_nc_bytes = flat_nc.allocated_bytes();
        for b in 0..spec.num_buckets {
            let slice = flat_nc.bucket(b);
            assert_eq!(slice.keys.len(), slice.hashes.len());
            assert_eq!(
                flat_nc.flushed[b].keys.len(),
                flat_nc.flushed_hashes[b].len()
            );
            for (&k, &h) in slice.keys.iter().zip(slice.hashes.iter()) {
                assert_eq!(h, k.hash_key(&store, &hasher));
            }
            table_nc
                .merge_flushed_chunk_with_hashes(
                    &flat_nc.flushed[b],
                    &flat_nc.flushed_hashes[b],
                    &ctx,
                    &mut tracked_nc,
                    slab_nc_bytes,
                    &mut prev_nc,
                )
                .expect("non-cheap merge flushed");
            table_nc
                .merge_scattered_slice(slice, &ctx, &mut tracked_nc, slab_nc_bytes, &mut prev_nc)
                .expect("non-cheap merge scattered");
        }
        assert_eq!(table_nc.keys.len(), 257);
        assert_eq!(table_nc.hashes.len(), 257);
        drop(table_nc);
        drop(flat_nc);
        drop(tracked_nc);
        assert_eq!(pool.reserved(), 0);

        // 3. Tight-pool regression for non-cheap keys: exact budget for 1500
        //    scattered rows (where `pow2_headroom_cap(0, 1500) == 2048` would
        //    exceed the pool) must succeed without `src_hashes` headroom
        //    starving destination exact fallback.
        let n_tight = 1500usize;
        let exact_budget = n_tight
            * (size_of::<NonCheapSlabKey>() + size_of::<u64>() + size_of::<u64>())
            + (spec.num_buckets + 1) * size_of::<usize>()
            + spec.num_buckets
                * (size_of::<FlushedPart<NonCheapSlabKey>>() + size_of::<Vec<u64>>());
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(exact_budget));
        let mut flat_tight = FlatSlabScratch::<NonCheapSlabKey>::new();
        let mut tracked_tight = TrackedReservation::new("non_cheap_tight", &tight_pool);
        let mut sp_tight = PartitionScatter::<NonCheapSlabKey>::new(&scatter_spec);
        for i in 0..n_tight {
            sp_tight.keys.push(NonCheapSlabKey((i as u64) % 257));
        }
        flat_tight
            .scatter_single_pass(
                Vec::new(),
                vec![sp_tight],
                spec,
                0,
                &ctx,
                &mut tracked_tight,
            )
            .expect("non-cheap exact budget must not fail due to src_hashes headroom");
        assert_eq!(flat_tight.src_hashes.capacity(), n_tight);
        assert_eq!(flat_tight.keys.capacity(), n_tight);
        assert_eq!(flat_tight.hashes.capacity(), n_tight);
        drop(flat_tight);
        drop(tracked_tight);
        assert_eq!(tight_pool.reserved(), 0);
    }
}
