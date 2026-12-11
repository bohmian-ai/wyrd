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

use std::mem::MaybeUninit;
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
    PartitionInput, PartitionScatter, PartitionSlot, RadixSplitSpec, record_flat_slab_scatter_pass,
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

/// Stack-staging SWWC burst width for narrow keys (`size_of::<K>() <= 16 B`)
/// in [`FlatSlabScratch`] (`128 * 8 * 16 B = 16 KiB` on stack, fitting in L1d).
const FLAT_SLAB_SWWC_BURST: usize = 8;

/// Stack-staging SWWC burst width for wider flat-slab keys (`16 B < size_of::<K>() <= 32 B`,
/// e.g. `CompactFixed64StrKey` / `HashedGermanStr`) so stack staging stays
/// `<= 128 * 4 * 32 B = 16 KiB` and L1d-resident.
const FLAT_SLAB_SWWC_BURST_WIDE: usize = 4;

/// Copies `src` into uninitialized destination slice `dst` without requiring
/// prior zero-initialization of `dst`.
#[inline]
fn write_slice_uninit<T: Copy>(dst: &mut [MaybeUninit<T>], src: &[T]) {
    debug_assert_eq!(dst.len(), src.len());
    for (slot, &val) in dst.iter_mut().zip(src.iter()) {
        slot.write(val);
    }
}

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
    ///
    /// # Panics
    ///
    /// Panics if `spec.num_buckets` is not a power of two `<= FLAT_SLAB_MAX_BUCKETS`,
    /// if `ctx.scatter_spec.cols` is non-empty, if prefix-sum bucket boundaries do
    /// not cover `0..total_scattered`, or if any bucket's final write cursor does
    /// not match its exact prefix-sum end before `set_len`.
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
        assert!(
            num_buckets.is_power_of_two() && num_buckets <= FLAT_SLAB_MAX_BUCKETS,
            "FlatSlabScratch requires power-of-two num_buckets <= {FLAT_SLAB_MAX_BUCKETS}, got {num_buckets}"
        );
        assert!(
            ctx.scatter_spec.cols.is_empty(),
            "FlatSlabScratch only supports zero-column scatter specs"
        );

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
        let mut src_hash_scratch_bytes = 0usize;
        let mut hist_visits = 0usize;
        let mut copy_visits = 0usize;
        let mut out_records = 0usize;
        let mut dst_key_and_hash_bytes = 0usize;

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
                    hist_visits = hist_visits.saturating_add(1);
                    if !K::CHEAP_REHASH {
                        self.src_hashes.push(h);
                        src_hash_scratch_bytes =
                            src_hash_scratch_bytes.saturating_add(size_of::<u64>());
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
                    copy_visits = copy_visits.saturating_add(1);
                    let h = if K::CHEAP_REHASH {
                        k.mask_key(key_mask).hash_key(store, hasher)
                    } else {
                        let cached = self.src_hashes[fl_hash_cursor];
                        fl_hash_cursor += 1;
                        cached
                    };
                    let sb = spec.bucket_for_hash(h);
                    self.flushed[sb].keys.push(k);
                    dst_key_and_hash_bytes = dst_key_and_hash_bytes.saturating_add(size_of::<K>());
                    if !K::CHEAP_REHASH {
                        self.flushed_hashes[sb].push(h);
                        dst_key_and_hash_bytes =
                            dst_key_and_hash_bytes.saturating_add(size_of::<u64>());
                    }
                    out_records = out_records.saturating_add(1);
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
            self.keys.clear();
            self.hashes.clear();
            self.run_lens.clear();
            self.offsets.clear();
            let offsets_growth = vec_growth_bytes_for(&self.offsets, num_buckets + 1);
            if offsets_growth > 0 {
                accounting.try_grow_with(self.allocated_bytes().saturating_add(offsets_growth))?;
            }
            self.offsets.resize(num_buckets + 1, 0);
            accounting.sync_with(self.allocated_bytes())?;
            record_flat_slab_scatter_pass(
                src_hash_scratch_bytes,
                hist_visits,
                copy_visits,
                out_records,
                dst_key_and_hash_bytes,
            );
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
                hist_visits = hist_visits.saturating_add(1);
                if !K::CHEAP_REHASH {
                    self.src_hashes.push(h);
                    src_hash_scratch_bytes =
                        src_hash_scratch_bytes.saturating_add(size_of::<u64>());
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
        assert_eq!(
            acc, total_scattered,
            "FlatSlabScratch prefix-sum total must match total_scattered"
        );
        assert_eq!(
            self.offsets[0], 0,
            "FlatSlabScratch first bucket offset must be 0"
        );
        assert_eq!(
            self.offsets[num_buckets], total_scattered,
            "FlatSlabScratch final bucket offset must equal total_scattered"
        );

        let mut cursors = [0usize; FLAT_SLAB_MAX_BUCKETS];
        cursors[..num_buckets].copy_from_slice(&self.offsets[..num_buckets]);

        self.keys.clear();
        if self.keys.capacity() < total_scattered {
            self.keys.reserve_exact(keys_target);
        }
        if !K::CHEAP_REHASH {
            self.hashes.clear();
            if self.hashes.capacity() < total_scattered {
                self.hashes.reserve_exact(hashes_target);
            }
        }
        if has_rle {
            self.run_lens.clear();
            if self.run_lens.capacity() < total_scattered {
                self.run_lens.reserve_exact(rle_target);
            }
        }
        accounting.sync_with(self.allocated_bytes())?;

        let keys_dst = &mut self.keys.spare_capacity_mut()[..total_scattered];
        let run_lens_dst = if has_rle {
            &mut self.run_lens.spare_capacity_mut()[..total_scattered]
        } else {
            &mut []
        };
        let pass_counts = if K::CHEAP_REHASH {
            if size_of::<K>() <= 16 {
                scatter_flat_cheap_pass::<K, FLAT_SLAB_SWWC_BURST>(
                    &mut inp_scattered,
                    (keys_dst, run_lens_dst),
                    has_rle,
                    &mut cursors,
                    key_mask,
                    spec,
                    (store, hasher),
                    &mut accounting,
                )
            } else {
                scatter_flat_cheap_pass::<K, FLAT_SLAB_SWWC_BURST_WIDE>(
                    &mut inp_scattered,
                    (keys_dst, run_lens_dst),
                    has_rle,
                    &mut cursors,
                    key_mask,
                    spec,
                    (store, hasher),
                    &mut accounting,
                )
            }
        } else {
            let hashes_dst = &mut self.hashes.spare_capacity_mut()[..total_scattered];
            let src_hashes = &self.src_hashes[..total_scattered];
            if size_of::<K>() <= 16 {
                scatter_flat_hashed_pass::<K, FLAT_SLAB_SWWC_BURST>(
                    &mut inp_scattered,
                    src_hashes,
                    (keys_dst, hashes_dst, run_lens_dst),
                    has_rle,
                    &mut cursors,
                    spec,
                    &mut accounting,
                )
            } else {
                scatter_flat_hashed_pass::<K, FLAT_SLAB_SWWC_BURST_WIDE>(
                    &mut inp_scattered,
                    src_hashes,
                    (keys_dst, hashes_dst, run_lens_dst),
                    has_rle,
                    &mut cursors,
                    spec,
                    &mut accounting,
                )
            }
        };
        for (b, &cursor) in cursors.iter().enumerate().take(num_buckets) {
            assert_eq!(
                cursor,
                self.offsets[b + 1],
                "FlatSlabScratch bucket {b} write cursor must reach exact prefix-sum end"
            );
        }
        assert!(
            self.keys.capacity() >= total_scattered,
            "FlatSlabScratch keys capacity must cover total_scattered"
        );
        assert!(
            K::CHEAP_REHASH || self.hashes.capacity() >= total_scattered,
            "FlatSlabScratch hashes capacity must cover total_scattered"
        );
        assert!(
            !has_rle || self.run_lens.capacity() >= total_scattered,
            "FlatSlabScratch run_lens capacity must cover total_scattered"
        );
        // SAFETY: `offsets[0] == 0`, `offsets[num_buckets] == total_scattered`,
        // each bucket `b` started at `offsets[b]` and advanced contiguously to
        // `cursors[b] == offsets[b + 1]` (all verified by unconditional `assert!`
        // above), so every element in `0..total_scattered` is initialized and
        // each vector's capacity is >= `total_scattered`.
        #[expect(
            unsafe_code,
            reason = "avoid zero-initializing flat-slab destination buffers before full scatter overwrite"
        )]
        unsafe {
            self.keys.set_len(total_scattered);
            if !K::CHEAP_REHASH {
                self.hashes.set_len(total_scattered);
            }
            if has_rle {
                self.run_lens.set_len(total_scattered);
            }
        }
        copy_visits = copy_visits.saturating_add(pass_counts.copy_visits);
        out_records = out_records.saturating_add(pass_counts.output_records);
        dst_key_and_hash_bytes =
            dst_key_and_hash_bytes.saturating_add(pass_counts.dst_key_and_hash_bytes);
        record_flat_slab_scatter_pass(
            src_hash_scratch_bytes,
            hist_visits,
            copy_visits,
            out_records,
            dst_key_and_hash_bytes,
        );
        accounting.sync_with(self.allocated_bytes())?;
        Ok(())
    }
}

/// Per-pass counts accumulated directly at SWWC loop and flush write sites.
#[derive(Clone, Copy, Debug, Default)]
struct ScatterPassCounts {
    /// Input records visited in Pass 2 copy/scatter loops.
    copy_visits: usize,
    /// Output records written to destination slabs across burst and remainder flushes.
    output_records: usize,
    /// Logical destination key (+ carried side-hash when `!K::CHEAP_REHASH`) bytes written.
    dst_key_and_hash_bytes: usize,
}

impl ScatterPassCounts {
    /// Accumulates `other` into `self` with saturating arithmetic.
    #[inline]
    fn add_assign(&mut self, other: Self) {
        self.copy_visits = self.copy_visits.saturating_add(other.copy_visits);
        self.output_records = self.output_records.saturating_add(other.output_records);
        self.dst_key_and_hash_bytes = self
            .dst_key_and_hash_bytes
            .saturating_add(other.dst_key_and_hash_bytes);
    }
}

/// Executes the cheap-rehash (`K::CHEAP_REHASH == true`) Pass-2 SWWC scatter
/// into uninitialized destination slabs with stack-resident burst width `BURST`,
/// draining and releasing each input chunk as it completes.
///
/// # Panics
///
/// Panics if any destination slice is too short for a bucket's written range
/// `[cursors[sb]..end]` or if `spec.num_buckets > FLAT_SLAB_MAX_BUCKETS`.
#[expect(
    clippy::too_many_arguments,
    reason = "internal flat-slab SWWC driver bundling destination slabs, cursors, mask, spec, hash context, and memory accounting"
)]
fn scatter_flat_cheap_pass<K: GroupKey, const BURST: usize>(
    inp_scattered: &mut Vec<PartitionScatter<K>>,
    dst_slabs: (&mut [MaybeUninit<K>], &mut [MaybeUninit<u16>]),
    has_rle: bool,
    cursors: &mut [usize; FLAT_SLAB_MAX_BUCKETS],
    key_mask: u128,
    spec: RadixSplitSpec,
    hash_ctx: (&StrStore<'_>, &LocalByteHasher),
    accounting: &mut ScatterAccounting<'_>,
) -> ScatterPassCounts {
    let (keys_dst, run_lens_dst) = dst_slabs;
    let num_buckets = spec.num_buckets;
    let mut totals = ScatterPassCounts::default();
    if has_rle {
        let mut stage_k = [[K::ZERO; BURST]; FLAT_SLAB_MAX_BUCKETS];
        let mut stage_r = [[0u16; BURST]; FLAT_SLAB_MAX_BUCKETS];
        let mut stage_len = [0u8; FLAT_SLAB_MAX_BUCKETS];
        for sp in inp_scattered.drain(..) {
            let freed = sp.allocated_bytes();
            if !sp.keys.is_empty() {
                totals.add_assign(scatter_flat_rle_only_swwc_chunk::<K, BURST>(
                    &sp.keys,
                    &sp.run_lens,
                    (keys_dst, run_lens_dst),
                    (&mut stage_k, &mut stage_r, &mut stage_len),
                    cursors,
                    key_mask,
                    spec,
                    hash_ctx,
                ));
            }
            drop(sp);
            accounting.release_drained(freed);
        }
        for (sb, &cnt) in stage_len.iter().enumerate().take(num_buckets) {
            let n = usize::from(cnt);
            if n > 0 {
                let pos = cursors[sb];
                let end = pos + n;
                write_slice_uninit(&mut keys_dst[pos..end], &stage_k[sb][..n]);
                write_slice_uninit(&mut run_lens_dst[pos..end], &stage_r[sb][..n]);
                cursors[sb] = end;
                totals.output_records = totals.output_records.saturating_add(n);
                totals.dst_key_and_hash_bytes = totals
                    .dst_key_and_hash_bytes
                    .saturating_add(n.saturating_mul(size_of::<K>()));
            }
        }
    } else {
        let mut stage_k = [[K::ZERO; BURST]; FLAT_SLAB_MAX_BUCKETS];
        let mut stage_len = [0u8; FLAT_SLAB_MAX_BUCKETS];
        for sp in inp_scattered.drain(..) {
            let freed = sp.allocated_bytes();
            if !sp.keys.is_empty() {
                totals.add_assign(scatter_flat_keys_only_swwc_chunk::<K, BURST>(
                    &sp.keys,
                    keys_dst,
                    (&mut stage_k, &mut stage_len),
                    cursors,
                    key_mask,
                    spec,
                    hash_ctx,
                ));
            }
            drop(sp);
            accounting.release_drained(freed);
        }
        for (sb, &cnt) in stage_len.iter().enumerate().take(num_buckets) {
            let n = usize::from(cnt);
            if n > 0 {
                let pos = cursors[sb];
                let end = pos + n;
                write_slice_uninit(&mut keys_dst[pos..end], &stage_k[sb][..n]);
                cursors[sb] = end;
                totals.output_records = totals.output_records.saturating_add(n);
                totals.dst_key_and_hash_bytes = totals
                    .dst_key_and_hash_bytes
                    .saturating_add(n.saturating_mul(size_of::<K>()));
            }
        }
    }
    totals
}

/// Uninitialized destination `(keys, hashes, run_lens)` slab slices for
/// non-cheap-rehash flat-slab scatter.
type HashedDstSlabs<'a, K> = (
    &'a mut [MaybeUninit<K>],
    &'a mut [MaybeUninit<u64>],
    &'a mut [MaybeUninit<u16>],
);

/// Executes the non-cheap-rehash (`!K::CHEAP_REHASH`) Pass-2 SWWC scatter into
/// uninitialized destination key/hash/RLE slabs using precomputed `src_hashes`.
///
/// # Panics
///
/// Panics if `src_hashes` is shorter than the total scattered keys, if any
/// destination slice is too short for a bucket's written range `[cursors[sb]..end]`,
/// or if `spec.num_buckets > FLAT_SLAB_MAX_BUCKETS`.
fn scatter_flat_hashed_pass<K: GroupKey, const BURST: usize>(
    inp_scattered: &mut Vec<PartitionScatter<K>>,
    src_hashes: &[u64],
    dst_slabs: HashedDstSlabs<'_, K>,
    has_rle: bool,
    cursors: &mut [usize; FLAT_SLAB_MAX_BUCKETS],
    spec: RadixSplitSpec,
    accounting: &mut ScatterAccounting<'_>,
) -> ScatterPassCounts {
    let (keys_dst, hashes_dst, run_lens_dst) = dst_slabs;
    let num_buckets = spec.num_buckets;
    let mut hash_cursor = 0usize;
    let mut totals = ScatterPassCounts::default();
    let per_rec_bytes = size_of::<K>().saturating_add(size_of::<u64>());
    if has_rle {
        let mut stage_k = [[K::ZERO; BURST]; FLAT_SLAB_MAX_BUCKETS];
        let mut stage_h = [[0u64; BURST]; FLAT_SLAB_MAX_BUCKETS];
        let mut stage_r = [[0u16; BURST]; FLAT_SLAB_MAX_BUCKETS];
        let mut stage_len = [0u8; FLAT_SLAB_MAX_BUCKETS];
        for sp in inp_scattered.drain(..) {
            let freed = sp.allocated_bytes();
            let chunk_len = sp.keys.len();
            if chunk_len > 0 {
                let chunk_hashes = &src_hashes[hash_cursor..hash_cursor + chunk_len];
                hash_cursor += chunk_len;
                totals.add_assign(scatter_flat_rle_swwc_chunk::<K, BURST>(
                    &sp.keys,
                    chunk_hashes,
                    &sp.run_lens,
                    (keys_dst, hashes_dst, run_lens_dst),
                    (&mut stage_k, &mut stage_h, &mut stage_r, &mut stage_len),
                    cursors,
                    spec,
                ));
            }
            drop(sp);
            accounting.release_drained(freed);
        }
        for (sb, &cnt) in stage_len.iter().enumerate().take(num_buckets) {
            let n = usize::from(cnt);
            if n > 0 {
                let pos = cursors[sb];
                let end = pos + n;
                write_slice_uninit(&mut keys_dst[pos..end], &stage_k[sb][..n]);
                write_slice_uninit(&mut hashes_dst[pos..end], &stage_h[sb][..n]);
                write_slice_uninit(&mut run_lens_dst[pos..end], &stage_r[sb][..n]);
                cursors[sb] = end;
                totals.output_records = totals.output_records.saturating_add(n);
                totals.dst_key_and_hash_bytes = totals
                    .dst_key_and_hash_bytes
                    .saturating_add(n.saturating_mul(per_rec_bytes));
            }
        }
    } else {
        let mut stage_k = [[K::ZERO; BURST]; FLAT_SLAB_MAX_BUCKETS];
        let mut stage_h = [[0u64; BURST]; FLAT_SLAB_MAX_BUCKETS];
        let mut stage_len = [0u8; FLAT_SLAB_MAX_BUCKETS];
        for sp in inp_scattered.drain(..) {
            let freed = sp.allocated_bytes();
            let chunk_len = sp.keys.len();
            if chunk_len > 0 {
                let chunk_hashes = &src_hashes[hash_cursor..hash_cursor + chunk_len];
                hash_cursor += chunk_len;
                totals.add_assign(scatter_flat_keys_swwc_chunk::<K, BURST>(
                    &sp.keys,
                    chunk_hashes,
                    (keys_dst, hashes_dst),
                    (&mut stage_k, &mut stage_h, &mut stage_len),
                    cursors,
                    spec,
                ));
            }
            drop(sp);
            accounting.release_drained(freed);
        }
        for (sb, &cnt) in stage_len.iter().enumerate().take(num_buckets) {
            let n = usize::from(cnt);
            if n > 0 {
                let pos = cursors[sb];
                let end = pos + n;
                write_slice_uninit(&mut keys_dst[pos..end], &stage_k[sb][..n]);
                write_slice_uninit(&mut hashes_dst[pos..end], &stage_h[sb][..n]);
                cursors[sb] = end;
                totals.output_records = totals.output_records.saturating_add(n);
                totals.dst_key_and_hash_bytes = totals
                    .dst_key_and_hash_bytes
                    .saturating_add(n.saturating_mul(per_rec_bytes));
            }
        }
    }
    totals
}

/// Stack-staged SWWC scatter of one non-RLE key chunk into a pre-sized
/// uninitialized contiguous key slab for cheap-rehash keys
/// (`K::CHEAP_REHASH == true`), computing each key's hash in registers with
/// zero hash-slab memory traffic.
///
/// # Panics
///
/// Panics if `cursors[sb] + BURST` exceeds `keys_slab.len()` or if
/// `spec.bucket_for_hash(h) >= FLAT_SLAB_MAX_BUCKETS`.
fn scatter_flat_keys_only_swwc_chunk<K: GroupKey, const BURST: usize>(
    keys: &[K],
    keys_slab: &mut [MaybeUninit<K>],
    stage: (
        &mut [[K; BURST]; FLAT_SLAB_MAX_BUCKETS],
        &mut [u8; FLAT_SLAB_MAX_BUCKETS],
    ),
    cursors: &mut [usize; FLAT_SLAB_MAX_BUCKETS],
    key_mask: u128,
    spec: RadixSplitSpec,
    hash_ctx: (&StrStore<'_>, &LocalByteHasher),
) -> ScatterPassCounts {
    let (stage_k, stage_len) = stage;
    let (store, hasher) = hash_ctx;
    let mut counts = ScatterPassCounts::default();
    for &k in keys {
        counts.copy_visits = counts.copy_visits.saturating_add(1);
        let h = k.mask_key(key_mask).hash_key(store, hasher);
        let sb = spec.bucket_for_hash(h);
        let cur = usize::from(stage_len[sb]);
        stage_k[sb][cur] = k;
        if cur + 1 == BURST {
            let pos = cursors[sb];
            let end = pos + BURST;
            write_slice_uninit(&mut keys_slab[pos..end], &stage_k[sb]);
            cursors[sb] = end;
            stage_len[sb] = 0;
            counts.output_records = counts.output_records.saturating_add(BURST);
            counts.dst_key_and_hash_bytes = counts
                .dst_key_and_hash_bytes
                .saturating_add(BURST.saturating_mul(size_of::<K>()));
        } else {
            stage_len[sb] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }
    counts
}

/// Stack-staged SWWC scatter of one RLE `(keys, run_lens)` chunk into pre-sized
/// uninitialized contiguous slabs for cheap-rehash keys
/// (`K::CHEAP_REHASH == true`), computing each key's hash in registers with
/// zero hash-slab memory traffic.
///
/// # Panics
///
/// Panics if `cursors[sb] + BURST` exceeds `keys_slab.len()` or
/// `run_lens_slab.len()`, if `run_lens` is non-empty with length `< keys.len()`,
/// or if `spec.bucket_for_hash(h) >= FLAT_SLAB_MAX_BUCKETS`.
#[expect(
    clippy::too_many_arguments,
    reason = "internal RLE cheap-rehash SWWC helper bundling destination slabs, stage buffers, cursors, mask, spec, and hash context"
)]
fn scatter_flat_rle_only_swwc_chunk<K: GroupKey, const BURST: usize>(
    keys: &[K],
    run_lens: &[u16],
    dst_slabs: (&mut [MaybeUninit<K>], &mut [MaybeUninit<u16>]),
    stage: (
        &mut [[K; BURST]; FLAT_SLAB_MAX_BUCKETS],
        &mut [[u16; BURST]; FLAT_SLAB_MAX_BUCKETS],
        &mut [u8; FLAT_SLAB_MAX_BUCKETS],
    ),
    cursors: &mut [usize; FLAT_SLAB_MAX_BUCKETS],
    key_mask: u128,
    spec: RadixSplitSpec,
    hash_ctx: (&StrStore<'_>, &LocalByteHasher),
) -> ScatterPassCounts {
    let (keys_slab, run_lens_slab) = dst_slabs;
    let (stage_k, stage_r, stage_len) = stage;
    let (store, hasher) = hash_ctx;
    let has_run_lens = !run_lens.is_empty();
    let mut counts = ScatterPassCounts::default();
    for (i, &k) in keys.iter().enumerate() {
        counts.copy_visits = counts.copy_visits.saturating_add(1);
        let h = k.mask_key(key_mask).hash_key(store, hasher);
        let sb = spec.bucket_for_hash(h);
        let cur = usize::from(stage_len[sb]);
        stage_k[sb][cur] = k;
        stage_r[sb][cur] = if has_run_lens { run_lens[i] } else { 1 };
        if cur + 1 == BURST {
            let pos = cursors[sb];
            let end = pos + BURST;
            write_slice_uninit(&mut keys_slab[pos..end], &stage_k[sb]);
            write_slice_uninit(&mut run_lens_slab[pos..end], &stage_r[sb]);
            cursors[sb] = end;
            stage_len[sb] = 0;
            counts.output_records = counts.output_records.saturating_add(BURST);
            counts.dst_key_and_hash_bytes = counts
                .dst_key_and_hash_bytes
                .saturating_add(BURST.saturating_mul(size_of::<K>()));
        } else {
            stage_len[sb] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }
    counts
}

/// Stack-staged SWWC scatter of one non-RLE `(keys, hashes)` chunk into
/// pre-sized uninitialized contiguous slabs for up to [`FLAT_SLAB_MAX_BUCKETS`]
/// (`128`) buckets in one pass, reusing precomputed canonical hashes with zero
/// re-hashing.
///
/// # Preconditions
///
/// - `keys.len() == hashes.len()`.
/// - `spec.num_buckets` is a power of two `<= FLAT_SLAB_MAX_BUCKETS`.
/// - `dst_slabs.0` (`keys_slab`) and `dst_slabs.1` (`hashes_slab`) are pre-sized
///   to cover every bucket range `[cursors[sb]..offsets[sb + 1]]` written by
///   this chunk plus any buffered entries already in `stage`.
/// - `stage_len[sb] < BURST` for every `sb < spec.num_buckets`.
///
/// # Panics
///
/// Panics if `cursors[sb] + BURST` exceeds `keys_slab.len()` or
/// `hashes_slab.len()`, or if `spec.bucket_for_hash(h) >= FLAT_SLAB_MAX_BUCKETS`.
fn scatter_flat_keys_swwc_chunk<K: GroupKey, const BURST: usize>(
    keys: &[K],
    hashes: &[u64],
    dst_slabs: (&mut [MaybeUninit<K>], &mut [MaybeUninit<u64>]),
    stage: (
        &mut [[K; BURST]; FLAT_SLAB_MAX_BUCKETS],
        &mut [[u64; BURST]; FLAT_SLAB_MAX_BUCKETS],
        &mut [u8; FLAT_SLAB_MAX_BUCKETS],
    ),
    cursors: &mut [usize; FLAT_SLAB_MAX_BUCKETS],
    spec: RadixSplitSpec,
) -> ScatterPassCounts {
    let (keys_slab, hashes_slab) = dst_slabs;
    let (stage_k, stage_h, stage_len) = stage;
    let mut counts = ScatterPassCounts::default();
    let per_rec_bytes = size_of::<K>().saturating_add(size_of::<u64>());
    for (&k, &h) in keys.iter().zip(hashes.iter()) {
        counts.copy_visits = counts.copy_visits.saturating_add(1);
        let sb = spec.bucket_for_hash(h);
        let cur = usize::from(stage_len[sb]);
        stage_k[sb][cur] = k;
        stage_h[sb][cur] = h;
        if cur + 1 == BURST {
            let pos = cursors[sb];
            let end = pos + BURST;
            write_slice_uninit(&mut keys_slab[pos..end], &stage_k[sb]);
            write_slice_uninit(&mut hashes_slab[pos..end], &stage_h[sb]);
            cursors[sb] = end;
            stage_len[sb] = 0;
            counts.output_records = counts.output_records.saturating_add(BURST);
            counts.dst_key_and_hash_bytes = counts
                .dst_key_and_hash_bytes
                .saturating_add(BURST.saturating_mul(per_rec_bytes));
        } else {
            stage_len[sb] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }
    counts
}

/// Stack-staged SWWC scatter of one RLE `(keys, hashes, run_lens)` chunk into
/// pre-sized uninitialized contiguous slabs for up to [`FLAT_SLAB_MAX_BUCKETS`]
/// (`128`) buckets in one pass, reusing precomputed canonical hashes with zero
/// re-hashing.
///
/// # Preconditions
///
/// - `keys.len() == hashes.len()`, and `run_lens` is either empty or has
///   `run_lens.len() == keys.len()`.
/// - `spec.num_buckets` is a power of two `<= FLAT_SLAB_MAX_BUCKETS`.
/// - `dst_slabs` (`keys_slab`, `hashes_slab`, `run_lens_slab`) are pre-sized
///   to cover every bucket range `[cursors[sb]..offsets[sb + 1]]` written by
///   this chunk plus any buffered entries already in `stage`.
/// - `stage_len[sb] < BURST` for every `sb < spec.num_buckets`.
///
/// # Panics
///
/// Panics if `cursors[sb] + BURST` exceeds any destination slab
/// length, if `run_lens` is non-empty with length `< keys.len()`, or if
/// `spec.bucket_for_hash(h) >= FLAT_SLAB_MAX_BUCKETS`.
#[expect(
    clippy::type_complexity,
    reason = "internal RLE chunk SWWC helper bundling destination slabs and hoisted stage buffers"
)]
fn scatter_flat_rle_swwc_chunk<K: GroupKey, const BURST: usize>(
    keys: &[K],
    hashes: &[u64],
    run_lens: &[u16],
    dst_slabs: (
        &mut [MaybeUninit<K>],
        &mut [MaybeUninit<u64>],
        &mut [MaybeUninit<u16>],
    ),
    stage: (
        &mut [[K; BURST]; FLAT_SLAB_MAX_BUCKETS],
        &mut [[u64; BURST]; FLAT_SLAB_MAX_BUCKETS],
        &mut [[u16; BURST]; FLAT_SLAB_MAX_BUCKETS],
        &mut [u8; FLAT_SLAB_MAX_BUCKETS],
    ),
    cursors: &mut [usize; FLAT_SLAB_MAX_BUCKETS],
    spec: RadixSplitSpec,
) -> ScatterPassCounts {
    let (keys_slab, hashes_slab, run_lens_slab) = dst_slabs;
    let (stage_k, stage_h, stage_r, stage_len) = stage;
    let has_run_lens = !run_lens.is_empty();
    let mut counts = ScatterPassCounts::default();
    let per_rec_bytes = size_of::<K>().saturating_add(size_of::<u64>());
    for (i, (&k, &h)) in keys.iter().zip(hashes.iter()).enumerate() {
        counts.copy_visits = counts.copy_visits.saturating_add(1);
        let sb = spec.bucket_for_hash(h);
        let cur = usize::from(stage_len[sb]);
        stage_k[sb][cur] = k;
        stage_h[sb][cur] = h;
        stage_r[sb][cur] = if has_run_lens { run_lens[i] } else { 1 };
        if cur + 1 == BURST {
            let pos = cursors[sb];
            let end = pos + BURST;
            write_slice_uninit(&mut keys_slab[pos..end], &stage_k[sb]);
            write_slice_uninit(&mut hashes_slab[pos..end], &stage_h[sb]);
            write_slice_uninit(&mut run_lens_slab[pos..end], &stage_r[sb]);
            cursors[sb] = end;
            stage_len[sb] = 0;
            counts.output_records = counts.output_records.saturating_add(BURST);
            counts.dst_key_and_hash_bytes = counts
                .dst_key_and_hash_bytes
                .saturating_add(BURST.saturating_mul(per_rec_bytes));
        } else {
            stage_len[sb] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }
    counts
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

    let use_flat_slab = scatter_spec.cols.is_empty() && size_of::<K>() <= 32;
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

    /// Wave R2 realistic-scale regression test for carried-hash
    /// [`CompactFixed64StrKey`] and single-stream [`FlatSlabScratch`] scatter:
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

        use crate::oracle::fused::test_support::count_thread_allocation_stats;
        use crate::oracle::vortex_engine::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
        use crate::oracle::vortex_engine::german_str::{
            BYTE_HASHER_SEED, GermanStr, HashedGermanStr, SharedBorrowedDictRegistry, StrArena,
            StrStore, hash_opt_bytes,
        };
        use crate::oracle::vortex_engine::ingest::{
            FixedPlusStrLane, SegmentScratchBufs, WorkerState,
        };
        use crate::oracle::vortex_engine::key_layout::{
            CompactFixed64StrKey, FixedPlusStrOutputSlot, GroupKey, KeyLayout,
        };
        use crate::oracle::vortex_engine::memory::{IngestReservationPool, TrackedReservation};
        use crate::oracle::vortex_engine::partitions::{
            PartitionInput, PartitionScatter, RadixSplitSpec, merge_scatter_metrics_snapshot,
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

        // 2. Full ingest -> FlatSlabScratch merge for BOTH flat (`VarBinViewArray`)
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
            let FlatSlabReuseResult { batches, .. } = execute_merge_partitions_reusing_flat_slab(
                part_inputs,
                &ctx,
                &mut tracked,
                (0, MERGE_LEAF_128_THRESHOLD, usize::MAX),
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
            .expect("flat slab merge");
            let snap = merge_scatter_metrics_snapshot();
            assert_eq!(
                snap.merge_string_bytes_hashed, 0,
                "{dict_label}: merge must hash 0 string bytes"
            );
            assert_eq!(
                snap.source_hash_scratch_bytes, 0,
                "{dict_label}: carried-hash key must allocate 0 source-hash scratch bytes"
            );
            assert!(
                snap.scatter_output_records > 0,
                "{dict_label}: must exercise FlatSlabScratch scatter"
            );
            assert_eq!(
                snap.scatter_histogram_record_visits, snap.scatter_output_records,
                "{dict_label}: histogram visits must equal output records"
            );
            assert_eq!(
                snap.scatter_copy_record_visits, snap.scatter_output_records,
                "{dict_label}: copy visits must equal output records"
            );
            assert!(
                snap.destination_key_and_hash_bytes <= 32 * snap.scatter_output_records,
                "{dict_label}: destination key+hash bytes must be <= 32 * N (got {} for N={})",
                snap.destination_key_and_hash_bytes,
                snap.scatter_output_records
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

        // 3. Raw non-RLE realistic-scale FlatSlabScratch reuse across ascending,
        //    descending, and alternating partition sizes with 0 warm scratch
        //    alloc/realloc calls and bytes.
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
            let mut arena = StrArena::new();
            let mut str_handles: Vec<(GermanStr, u64)> = Vec::with_capacity(dict_strings.len());
            for s in &dict_strings {
                let gs = GermanStr::from_bytes_in_arena(s.as_bytes(), &mut arena);
                let h = hash_opt_bytes(&hasher, Some(s.as_bytes()));
                str_handles.push((gs, h));
            }
            let worker_arenas = vec![arena.into_vec()];
            let store = StrStore::new(&[], &worker_arenas);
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
            let spec = RadixSplitSpec {
                num_buckets: MERGE_SUB_BUCKETS_NARROW,
                shift: MERGE_RADIX_SHIFT,
            };

            let make_raw_non_rle_part =
                |n: usize, seed: u64| -> Vec<PartitionScatter<CompactFixed64StrKey>> {
                    let mut sp = PartitionScatter::<CompactFixed64StrKey>::new(&scatter_spec);
                    // Reserve a non-power-of-two capacity (`n + 1`) so dropping
                    // the input chunk frees directly instead of boxing a 24 B
                    // `dyn Any` handle inside `RegionDepot::put_vec`, isolating
                    // `FlatSlabScratch` allocations under `count_thread_allocation_stats`.
                    sp.keys.reserve_exact(n + 1);
                    for i in 0..n {
                        let (gs, sh) = str_handles
                            [(i * 19 + usize::try_from(seed).expect("fits")) % str_handles.len()];
                        // Unique key per row -> raw non-RLE, empty `run_lens`.
                        let fixed = (seed << 32) | (i as u64);
                        sp.keys.push(CompactFixed64StrKey::new(fixed, gs, sh));
                    }
                    debug_assert!(sp.run_lens.is_empty());
                    vec![sp]
                };

            let mut flat_slab = FlatSlabScratch::<CompactFixed64StrKey>::new();
            let mut table = MergeTable::<CompactFixed64StrKey>::new(&aggs);
            let mut tracked = TrackedReservation::new("wave_r2_orderings", &pool);

            // Warm maximum capacity once (65,536 rows).
            let max_part = 65_536usize;
            let warm_input = make_raw_non_rle_part(max_part, 0);
            flat_slab
                .scatter_single_pass(Vec::new(), warm_input, spec, 0, &ctx, &mut tracked)
                .expect("warm scatter_single_pass");
            let warm_keys_ptr = flat_slab.keys.as_ptr() as usize;
            let warm_keys_cap = flat_slab.keys.capacity();
            assert!(warm_keys_cap >= max_part);
            assert_eq!(flat_slab.hashes.capacity(), 0);
            assert_eq!(flat_slab.src_hashes.capacity(), 0);
            assert_eq!(flat_slab.flushed_hashes.capacity(), 0);

            let orderings: [(&str, [usize; 4]); 3] = [
                ("ascending", [8_192, 16_384, 32_768, 65_536]),
                ("descending", [65_536, 32_768, 16_384, 8_192]),
                ("alternating", [8_192, 65_536, 16_384, 65_536]),
            ];
            for (ord_idx, (label, sizes)) in orderings.iter().enumerate() {
                let total_n: usize = sizes.iter().sum();
                let prebuilt_inputs: Vec<Vec<PartitionScatter<CompactFixed64StrKey>>> = sizes
                    .iter()
                    .enumerate()
                    .map(|(i, &sz)| make_raw_non_rle_part(sz, ((ord_idx + 1) * 16 + i) as u64))
                    .collect();

                reset_merge_scatter_metrics();
                let mut total_merged_rows = 0u64;
                for (step, inp_scattered) in prebuilt_inputs.into_iter().enumerate() {
                    let expected_part_rows = sizes[step];
                    let base = table.allocated_bytes();
                    let (scatter_res, alloc_stats) = count_thread_allocation_stats(|| {
                        flat_slab.scatter_single_pass(
                            Vec::new(),
                            inp_scattered,
                            spec,
                            base,
                            &ctx,
                            &mut tracked,
                        )
                    });
                    scatter_res.expect("warm scatter_single_pass");
                    assert_eq!(
                        alloc_stats.alloc_calls, 0,
                        "{label}[{step}]: warm scatter must perform 0 alloc_calls (got {alloc_stats:?})"
                    );
                    assert_eq!(
                        alloc_stats.realloc_calls, 0,
                        "{label}[{step}]: warm scatter must perform 0 realloc_calls (got {alloc_stats:?})"
                    );
                    assert_eq!(
                        alloc_stats.allocated_bytes, 0,
                        "{label}[{step}]: warm scatter must allocate 0 bytes (got {alloc_stats:?})"
                    );
                    assert_eq!(
                        alloc_stats.reallocated_bytes, 0,
                        "{label}[{step}]: warm scatter must reallocate 0 bytes (got {alloc_stats:?})"
                    );
                    assert_eq!(
                        flat_slab.keys.as_ptr() as usize,
                        warm_keys_ptr,
                        "{label}[{step}]: flat_slab.keys pointer must stay stable"
                    );
                    assert_eq!(
                        flat_slab.keys.capacity(),
                        warm_keys_cap,
                        "{label}[{step}]: flat_slab.keys capacity must stay stable"
                    );
                    assert_eq!(flat_slab.hashes.capacity(), 0);
                    assert_eq!(flat_slab.src_hashes.capacity(), 0);
                    assert_eq!(flat_slab.flushed_hashes.capacity(), 0);

                    let mut part_rows = 0u64;
                    let retained = flat_slab.allocated_bytes();
                    for b in 0..spec.num_buckets {
                        table.clear();
                        let mut prev_alloc = table.allocated_bytes();
                        table
                            .merge_scattered_slice(
                                flat_slab.bucket(b),
                                &ctx,
                                &mut tracked,
                                retained,
                                &mut prev_alloc,
                            )
                            .expect("merge bucket");
                        assert_eq!(table.hashes.capacity(), 0);
                        part_rows += table.acc_words.iter().copied().sum::<u64>();
                    }
                    assert_eq!(
                        usize::try_from(part_rows).expect("fits"),
                        expected_part_rows,
                        "{label}[{step}]: exact bucket row conservation"
                    );
                    total_merged_rows += part_rows;
                }
                assert_eq!(usize::try_from(total_merged_rows).expect("fits"), total_n);

                let snap = merge_scatter_metrics_snapshot();
                assert_eq!(
                    snap.merge_string_bytes_hashed, 0,
                    "{label}: merge_string_bytes_hashed must be 0"
                );
                assert_eq!(
                    snap.source_hash_scratch_bytes, 0,
                    "{label}: source_hash_scratch_bytes must be 0"
                );
                assert_eq!(
                    snap.scatter_histogram_record_visits, total_n as u64,
                    "{label}: histogram visits must equal N"
                );
                assert_eq!(
                    snap.scatter_copy_record_visits, total_n as u64,
                    "{label}: copy visits must equal N"
                );
                assert_eq!(
                    snap.scatter_output_records, total_n as u64,
                    "{label}: output records must equal N"
                );
                assert!(
                    snap.destination_key_and_hash_bytes <= 32 * (total_n as u64),
                    "{label}: destination_key_and_hash_bytes ({}) must be <= 32 * N ({})",
                    snap.destination_key_and_hash_bytes,
                    32 * total_n
                );
            }

            drop(table);
            drop(flat_slab);
            drop(tracked);
            assert_eq!(pool.reserved(), 0);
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
            let mut flat_slab = FlatSlabScratch::<CompactFixed64StrKey>::new();
            let mut table = MergeTable::<CompactFixed64StrKey>::new(&aggs);
            let mut tracked = TrackedReservation::new("wave_r2_collision", &pool);
            let spec = RadixSplitSpec {
                num_buckets: MERGE_SUB_BUCKETS_NARROW,
                shift: MERGE_RADIX_SHIFT,
            };

            reset_merge_scatter_metrics();
            flat_slab
                .scatter_single_pass(Vec::new(), vec![sp], spec, 0, &ctx, &mut tracked)
                .expect("collision scatter");
            let mut distinct_groups = 0usize;
            let mut counts: Vec<u64> = Vec::new();
            for b in 0..spec.num_buckets {
                let slice = flat_slab.bucket(b);
                if slice.is_empty() {
                    continue;
                }
                table.clear();
                let mut prev_alloc = table.allocated_bytes();
                table
                    .merge_scattered_slice(
                        slice,
                        &ctx,
                        &mut tracked,
                        flat_slab.allocated_bytes(),
                        &mut prev_alloc,
                    )
                    .expect("collision merge");
                distinct_groups += table.keys.len();
                counts.extend_from_slice(&table.acc_words);
            }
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
            assert_eq!(snap.source_hash_scratch_bytes, 0);

            drop(table);
            drop(flat_slab);
            drop(tracked);
            assert_eq!(pool.reserved(), 0);
        }

        // 5. Positive controls proving counters are non-vacuous:
        //    (a) Calling `StrStore::hash_with` directly (or via a byte-hashing
        //        `GroupKey::hash_key`) automatically increments
        //        `merge_string_bytes_hashed` by exact byte length, and a
        //        non-cheap key increments `source_hash_scratch_bytes` by `8 * N`.
        //    (b) An extra scatter pass without counter reset doubles copy/output
        //        visits and pushes `destination_key_and_hash_bytes` above `32 * N`.
        {
            use crate::oracle::vortex_engine::german_str::mix_u64;

            #[repr(C)]
            #[derive(Clone, Copy, Debug)]
            struct ByteHashingControlKey {
                fixed: u64,
                str: GermanStr,
            }

            impl GroupKey for ByteHashingControlKey {
                const STORES_HASH: bool = true;
                const CHEAP_REHASH: bool = false;
                const ZERO: Self = Self {
                    fixed: 0,
                    str: GermanStr::NULL,
                };

                fn hash_key(self, store: &StrStore<'_>, hasher: &LocalByteHasher) -> u64 {
                    mix_u64(self.fixed) ^ store.hash_with(self.str, hasher).rotate_left(17)
                }

                fn eq_key(self, other: Self, store: &StrStore<'_>) -> bool {
                    self.fixed == other.fixed && store.eq(self.str, other.str)
                }

                fn tag_arena_id(self, worker_idx: u16) -> Self {
                    Self {
                        fixed: self.fixed,
                        str: self.str.with_arena_id(worker_idx),
                    }
                }
            }

            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
            let mut arena = StrArena::new();
            let sample_bytes = b"positive_control_string_payload_2026";
            let gs = GermanStr::from_bytes_in_arena(sample_bytes, &mut arena);
            let worker_arenas = vec![arena.into_vec()];
            let store = StrStore::new(&[], &worker_arenas);

            // Direct `StrStore::hash_with` positive control.
            reset_merge_scatter_metrics();
            let _ = store.hash_with(gs, &hasher);
            assert_eq!(
                merge_scatter_metrics_snapshot().merge_string_bytes_hashed,
                sample_bytes.len() as u64,
                "direct StrStore::hash_with call must increment merge_string_bytes_hashed by bytes.len()"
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
            let spec = RadixSplitSpec {
                num_buckets: MERGE_SUB_BUCKETS_NARROW,
                shift: MERGE_RADIX_SHIFT,
            };
            let n_ctrl = 128usize;

            // (a) Byte-hashing non-cheap key positive control.
            let mut sp_ctrl = PartitionScatter::<ByteHashingControlKey>::new(&scatter_spec);
            for i in 0..n_ctrl {
                sp_ctrl.keys.push(ByteHashingControlKey {
                    fixed: i as u64,
                    str: gs,
                });
            }
            let mut flat_ctrl = FlatSlabScratch::<ByteHashingControlKey>::new();
            let mut tracked_ctrl = TrackedReservation::new("wave_r2_ctrl_byte_hash", &pool);
            reset_merge_scatter_metrics();
            flat_ctrl
                .scatter_single_pass(Vec::new(), vec![sp_ctrl], spec, 0, &ctx, &mut tracked_ctrl)
                .expect("byte-hashing control scatter");
            let snap_ctrl = merge_scatter_metrics_snapshot();
            assert_eq!(
                snap_ctrl.merge_string_bytes_hashed,
                (n_ctrl * sample_bytes.len()) as u64,
                "byte-hashing positive control must record exact bytes hashed through StrStore::hash_with"
            );
            assert_eq!(
                snap_ctrl.source_hash_scratch_bytes,
                (n_ctrl * size_of::<u64>()) as u64,
                "non-cheap positive control must record 8 * N source-hash scratch bytes"
            );
            drop(flat_ctrl);
            drop(tracked_ctrl);

            // (b) Extra scatter pass positive control on CompactFixed64StrKey.
            let sh = hash_opt_bytes(&hasher, Some(sample_bytes));
            let make_ctrl_chunk = || {
                let mut sp = PartitionScatter::<CompactFixed64StrKey>::new(&scatter_spec);
                for i in 0..n_ctrl {
                    sp.keys.push(CompactFixed64StrKey::new(i as u64, gs, sh));
                }
                vec![sp]
            };
            let mut flat_extra = FlatSlabScratch::<CompactFixed64StrKey>::new();
            let mut tracked_extra = TrackedReservation::new("wave_r2_ctrl_extra_pass", &pool);
            reset_merge_scatter_metrics();
            flat_extra
                .scatter_single_pass(
                    Vec::new(),
                    make_ctrl_chunk(),
                    spec,
                    0,
                    &ctx,
                    &mut tracked_extra,
                )
                .expect("first pass");
            flat_extra
                .scatter_single_pass(
                    Vec::new(),
                    make_ctrl_chunk(),
                    spec,
                    0,
                    &ctx,
                    &mut tracked_extra,
                )
                .expect("extra pass");
            let snap_extra = merge_scatter_metrics_snapshot();
            assert_eq!(
                snap_extra.scatter_histogram_record_visits,
                (2 * n_ctrl) as u64
            );
            assert_eq!(snap_extra.scatter_copy_record_visits, (2 * n_ctrl) as u64);
            assert_eq!(snap_extra.scatter_output_records, (2 * n_ctrl) as u64);
            assert!(
                snap_extra.destination_key_and_hash_bytes > (32 * n_ctrl) as u64,
                "extra scatter pass must exceed 32 * N destination byte budget"
            );
            drop(flat_extra);
            drop(tracked_extra);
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
            //     ingest -> FlatSlabScratch merge across flat & front-coded dicts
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
                            let mut scratch =
                                MergeScratch::<CompactFixed64StrKey>::new(aggs_ref.len());
                            let mut table = MergeTable::<CompactFixed64StrKey>::new(aggs_ref);
                            let mut flat_slab = FlatSlabScratch::<CompactFixed64StrKey>::new();
                            let mut tracked = TrackedReservation::new(
                                format!("wave_r2_{dict_label}_m{w}"),
                                &pool,
                            );
                            let thresholds = MergeThresholds {
                                direct: 0,
                                leaf_128: MERGE_LEAF_128_THRESHOLD,
                                two_level: usize::MAX,
                            };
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
                                    thresholds,
                                    &mut tracked,
                                    &mut scratch,
                                    &mut table,
                                    &mut flat_slab,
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
                                        let sk: Vec<GermanStr> =
                                            ks.iter().map(|k| k.expect("non-null").str).collect();
                                        fps_schema.decode_keys(&fk, &sk, store_ref)
                                    },
                                )
                                .expect("u64 1M flat-slab merge");
                                assert_eq!(flat_slab.hashes.capacity(), 0);
                                assert_eq!(flat_slab.src_hashes.capacity(), 0);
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
                            drop(flat_slab);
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
                assert_eq!(
                    snap.source_hash_scratch_bytes, 0,
                    "{dict_label}: source_hash_scratch_bytes must be 0 at N=1,048,576"
                );
                assert_eq!(
                    snap.scatter_histogram_record_visits, MATRIX_N as u64,
                    "{dict_label}: histogram visits must equal 1,048,576"
                );
                assert_eq!(
                    snap.scatter_copy_record_visits, MATRIX_N as u64,
                    "{dict_label}: copy visits must equal 1,048,576"
                );
                assert_eq!(
                    snap.scatter_output_records, MATRIX_N as u64,
                    "{dict_label}: output records must equal 1,048,576"
                );
                assert!(
                    snap.destination_key_and_hash_bytes <= 32 * (MATRIX_N as u64),
                    "{dict_label}: destination_key_and_hash_bytes ({}) must be <= 32 * N ({})",
                    snap.destination_key_and_hash_bytes,
                    32 * MATRIX_N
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
                            let mut scratch =
                                MergeScratch::<(u128, HashedGermanStr)>::new(aggs_ref.len());
                            let mut table = MergeTable::<(u128, HashedGermanStr)>::new(aggs_ref);
                            let mut flat_slab = FlatSlabScratch::<(u128, HashedGermanStr)>::new();
                            let mut tracked = TrackedReservation::new(
                                format!("wave_r2_{dict_label}_m{w}"),
                                &pool,
                            );
                            let thresholds = MergeThresholds {
                                direct: 0,
                                leaf_128: MERGE_LEAF_128_THRESHOLD,
                                two_level: usize::MAX,
                            };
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
                                    thresholds,
                                    &mut tracked,
                                    &mut scratch,
                                    &mut table,
                                    &mut flat_slab,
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
                                )
                                .expect("u128 1M radix-scatter merge");
                                // Wide 48B key uses 64-way radix scatter (not flat slab)
                                // and still keeps all side hash buffers at 0 capacity.
                                assert_eq!(scratch.sb_flushed_hashes.capacity(), 0);
                                assert_eq!(scratch.sb_scattered_hashes.capacity(), 0);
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
                            drop(flat_slab);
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
                assert_eq!(
                    snap.source_hash_scratch_bytes, 0,
                    "{dict_label}: source_hash_scratch_bytes must be 0 at N=1,048,576"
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
                        let mut scratch = MergeScratch::<CompactFixed64StrKey>::new(aggs_ref.len());
                        let mut table = MergeTable::<CompactFixed64StrKey>::new(aggs_ref);
                        let mut flat_slab = FlatSlabScratch::<CompactFixed64StrKey>::new();
                        let mut tracked =
                            TrackedReservation::new(format!("wave_s4_{label}_m{w}"), &pool);
                        let thresholds = MergeThresholds {
                            direct: 0,
                            leaf_128: MERGE_LEAF_128_THRESHOLD,
                            two_level: usize::MAX,
                        };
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
                                thresholds,
                                &mut tracked,
                                &mut scratch,
                                &mut table,
                                &mut flat_slab,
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
                            )
                            .expect("s4 u64 merge");
                            assert_eq!(flat_slab.hashes.capacity(), 0);
                            assert_eq!(flat_slab.src_hashes.capacity(), 0);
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
                        drop(flat_slab);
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
                snap.source_hash_scratch_bytes, 0,
                "{label}: source_hash_scratch_bytes must be 0"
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
                        let mut scratch =
                            MergeScratch::<(u128, HashedGermanStr)>::new(aggs_ref.len());
                        let mut table = MergeTable::<(u128, HashedGermanStr)>::new(aggs_ref);
                        let mut flat_slab = FlatSlabScratch::<(u128, HashedGermanStr)>::new();
                        let mut tracked =
                            TrackedReservation::new(format!("wave_s4_{label}_m{w}"), &pool);
                        let thresholds = MergeThresholds {
                            direct: 0,
                            leaf_128: MERGE_LEAF_128_THRESHOLD,
                            two_level: usize::MAX,
                        };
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
                                thresholds,
                                &mut tracked,
                                &mut scratch,
                                &mut table,
                                &mut flat_slab,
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
                            )
                            .expect("s4 u128 merge");
                            assert_eq!(scratch.sb_flushed_hashes.capacity(), 0);
                            assert_eq!(scratch.sb_scattered_hashes.capacity(), 0);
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
                        drop(flat_slab);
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
                snap.source_hash_scratch_bytes, 0,
                "{label}: source_hash_scratch_bytes must be 0"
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
            let FlatSlabReuseResult { batches, .. } = execute_merge_partitions_reusing_flat_slab(
                part_inputs,
                &ctx,
                &mut tracked,
                (0, MERGE_LEAF_128_THRESHOLD, usize::MAX),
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
            assert_eq!(snap.source_hash_scratch_bytes, 0);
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
            let results: Vec<Arc<Vec<[u64; 2]>>> = std::thread::scope(|scope| {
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
            let FlatSlabReuseResult {
                batches: mut main_batches,
                ..
            } = execute_merge_partitions_reusing_flat_slab(
                main_inputs,
                &mix_ctx,
                &mut mix_tracked,
                (0, MERGE_LEAF_128_THRESHOLD, usize::MAX),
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
            let FlatSlabReuseResult {
                batches: mut empty_batches,
                ..
            } = execute_merge_partitions_reusing_flat_slab(
                empty_inputs,
                &mix_ctx,
                &mut mix_tracked,
                (0, MERGE_LEAF_128_THRESHOLD, usize::MAX),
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
}
