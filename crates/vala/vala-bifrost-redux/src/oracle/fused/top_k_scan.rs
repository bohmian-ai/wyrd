//! General 2-phase late-materialization Top-K scan operator ([`VortexTopKScanExec`])
//! and Option-A per-part / per-granule ZoneWalk pruning for `oracle/fused/`.
//!
//! Replaces `[GlobalLimitExec(skip, fetch)] -> [ProjectionExec] -> [SortPreservingMergeExec(fetch = Some(K))] -> SortExec(fetch = Some(K))`
//! over optional `CoalescePartitionsExec` over `DataSourceExec(VortexSource)`
//! when `skip + fetch <= MAX_TOP_K_SCAN_FETCH` and all sort expressions are simple
//! comparable [`Column`] references:
//!
//! 1. **Phase 1 (narrow `[sort_cols..., #row_idx]` scan with Option-A per-part bounds):**
//!    Work-steals across `W = target_partitions` workers over the original
//!    `FileScanConfig` morsels (preserving `vortex_predicate` and
//!    `VortexAccessPlan`), maintaining a bounded per-worker max-heap
//!    (`<= skip + fetch`) tracked against DataFusion's `MemoryPool`.
//!    - Because Bifrost emits independently sorted immutable Vortex parts
//!      (Option A) whose leading-key ranges may overlap across parts,
//!      ZoneWalk and granule pruning use each part's own [`PartSortEvidence`]
//!      and [`PreparedFileIndex`] exact bounds and NEVER assume globally
//!      disjoint parts.
//!    - A granule or remaining suffix is pruned ONLY when its exact best
//!      possible leading-key value is strictly worse (`Ordering::Greater`)
//!      than the full heap's worst entry, preserving secondary sort ties,
//!      null order, floating-point `NaN` semantics, and dictionary row
//!      occurrences.
//!    - Inexact (`exact == false`) or missing/stale sort metadata declines
//!      ZoneWalk cleanly to an ordinary unpruned scan.
//!    - `LIMIT 0` short-circuits immediately with zero rows gathered.
//! 2. **Phase 2 (late materialization of `<= fetch` winning rows after `OFFSET`):**
//!    Slices the sorted `[0..skip + fetch]` winners to `[skip..]` (at most
//!    `fetch` rows), drops all non-winning file handles, groups winning
//!    `(file_idx, row_idx)` pairs by unique physical file, sorts `row_idx`
//!    strictly ascending, reuses Phase 1's retained per-winning-file
//!    `Arc<VortexFile>` handle (for footer pre-admission with zero redundant
//!    footer reads), attaches
//!    `VortexAccessPlan::default().with_selection(Selection::IncludeByIndex(...))`,
//!    executes one coalesced gather scan per winning file without redundant
//!    batch concatenation, releases all Phase-1 file handles immediately when
//!    Phase 2 finishes, and emits the single winning batch directly when already
//!    in exact rank order or interleaves into exact Top-K output order. When
//!    `work_diagnostics_enabled()` is `true`, records the exact number of
//!    gathered payload rows under [`TOPK_PAYLOAD_ROWS_GATHERED_METRIC`].

use std::any::Any;
use std::cmp::Ordering;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BinaryHeap, HashMap};
use std::fmt::{Debug, Display, Formatter};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use arrow::array::{
    Array, ArrayRef, BinaryBuilder, BinaryViewBuilder, BooleanBuilder, Date32Builder,
    Date64Builder, Float32Builder, Float64Builder, Int8Builder, Int16Builder, Int32Builder,
    Int64Builder, LargeBinaryBuilder, LargeStringBuilder, StringBuilder, StringViewBuilder,
    TimestampMicrosecondBuilder, TimestampMillisecondBuilder, TimestampNanosecondBuilder,
    TimestampSecondBuilder, UInt8Builder, UInt16Builder, UInt32Builder, UInt64Builder,
};
#[cfg(test)]
use arrow::compute::concat_batches;
use arrow::compute::{SortOptions, interleave_record_batch};
use arrow::datatypes::{DataType, SchemaRef, TimeUnit};
use arrow::record_batch::RecordBatch;
use datafusion::common::ScalarValue;
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::config::ConfigOptions;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::{FileOpener, FileScanConfig, FileSource};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::cache::cache_manager::FileMetadata;
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::logical_expr::Operator;
use datafusion::physical_expr::expressions::{
    BinaryExpr, Column, DynamicFilterPhysicalExpr, IsNullExpr, Literal,
};
use datafusion::physical_expr::projection::{ProjectionExpr, ProjectionExprs};
use datafusion::physical_expr::{
    EquivalenceProperties, LexOrdering, PhysicalExpr, PhysicalSortExpr,
};
use datafusion::physical_plan::metrics::{
    Count, ExecutionPlanMetricsSet, MetricBuilder, MetricsSet,
};
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
    execution_plan::{Boundedness, EmissionType},
};
use futures_util::StreamExt as _;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::slice::SliceArraySlotsExt as _;
use vortex::array::arrays::{Slice, VarBinViewArray};
use vortex::array::validity::Validity;
use vortex::array::{
    ArrayRef as VortexArrayRef, ExecutionCtx, IntoArray as _, VortexSessionExecute as _,
};
use vortex::buffer::Buffer;
use vortex::encodings::fastlanes::{
    BitPackedArrayExt as _, FL_CHUNK_SIZE, FastLanesChunkUnpack, FoRArraySlotsExt as _,
    PreparedPrimitive, PrimitiveTileScratch, TileValidity,
};
use vortex::mask::Mask;
use vortex::scan::selection::Selection;
use vortex::scan::strict_sorted_buffer::StrictSortedBuffer;
use vortex::session::VortexSession;
use vortex_datafusion::{CachedVortexMetadata, VortexAccessPlan, VortexSource};

use super::memory::{
    CancelOnDropGuard, FusedReservation, RetainedBatchStream, abort_and_drain_join_set,
};
use super::work_diagnostics_enabled;
use crate::oracle::profile::{
    BYTES_READ_METRIC, DECODE_NS_METRIC, FILES_OPENED_METRIC, GENERIC_DECODE_SPANS_METRIC,
    SCAN_SCHEDULE_NS_METRIC, SCANS_BUILT_METRIC, SEGMENTS_SCANNED_METRIC,
};
use crate::oracle::vortex_engine::dict_eval::{
    COMPACT_NULL_ID, CacheMap, DictFlight, optional_cache,
};
use crate::oracle::vortex_engine::morsel::{MorselScheduler, file_scanned_bytes};
use crate::oracle::vortex_engine::vector::{
    DecodedEntries, DecodedSegment, DictCodes, DictValuesCache, VortexColumn, peel_scan_batch,
    read_arrow_bytes, read_f64_col_row, read_i64_col_row, read_u64_col_row, resolve_u64_segment,
};
use crate::storage::file_cache::{
    ChargedEntry, FlatDict, GranuleStats, PreparedFileIndex, RetainedFlatDict, StatScalar,
    UncachedFlatDictReservation,
};
use crate::storage::{CachedDecodedVarBinView, DecodedOnPairCache};

/// Maximum `skip + fetch` eligible for 2-phase late-materialization [`VortexTopKScanExec`].
pub(crate) const MAX_TOP_K_SCAN_FETCH: usize = 10_000;

/// Pinned DataFusion `MetricValue::Count` name for exact payload rows gathered
/// in Phase 2 (`Selection::IncludeByIndex`) when work diagnostics are enabled.
pub(crate) const TOPK_PAYLOAD_ROWS_GATHERED_METRIC: &str = "topk_payload_rows_gathered";

/// DataFusion `MetricValue::Count` name for the exact `Selection::IncludeByIndex`
/// selected-row count inspected at the Phase 2 Vortex `FileOpener::open`
/// boundary when work diagnostics are enabled.
const TOPK_PHASE2_SELECTED_ROWS_METRIC: &str = "topk_phase2_selected_rows";

/// DataFusion `MetricValue::Count` name for Phase 1 granules pruned by Option-A
/// ZoneWalk when work diagnostics are enabled.
const TOPK_GRANULES_PRUNED_METRIC: &str = "topk_granules_pruned";

/// DataFusion `MetricValue::Count` name for Phase 1 granules/morsels claimed
/// by workers when work diagnostics are enabled.
const TOPK_GRANULES_CLAIMED_METRIC: &str = "topk_granules_claimed";

/// Column name used for the synthetic `row_index()` column in Phase 1 scans.
const ROW_INDEX_COL_NAME: &str = "__vortex_top_k_row_idx";

/// Row interval between cooperative cancellation checks inside CPU loops.
const CANCEL_POLL_ROW_MASK: usize = 0x3ff;

/// Checks `cancel` and returns a cancellation execution error if triggered.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when `cancel` is cancelled.
#[inline]
pub(super) fn check_cancelled(cancel: Option<&CancellationToken>) -> DataFusionResult<()> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    Ok(())
}

/// Estimates the auxiliary heap bytes materialized by
/// [`PreparedPrimitive::try_new`] (descriptor struct, conjoined validity
/// bitmasks, per-chunk block metadata, and any materialized RLE child buffers)
/// given a [`Validity`] ancestor.
pub(super) fn prepared_primitive_aux_bytes<T: FastLanesChunkUnpack>(
    array: &VortexArrayRef,
    ancestor: &Validity,
) -> usize {
    let ancestor_nullable = !matches!(ancestor, Validity::NonNullable | Validity::AllValid);
    prepared_primitive_aux_bytes_inner::<T>(array, ancestor_nullable)
}

/// Estimates the auxiliary heap bytes materialized by
/// [`PreparedPrimitive::try_new`] given an outer [`Mask`].
fn prepared_primitive_aux_bytes_from_mask<T: FastLanesChunkUnpack>(
    array: &VortexArrayRef,
    validity: &Mask,
) -> usize {
    let ancestor_nullable = !matches!(validity, Mask::AllTrue(_));
    prepared_primitive_aux_bytes_inner::<T>(array, ancestor_nullable)
}

/// Shared implementation estimating auxiliary heap bytes allocated by
/// [`PreparedPrimitive::try_new`], including validity masks, per-chunk offsets,
/// `BitPacked` transient block offsets and materialized patch buffers, and RLE
/// child buffers.
fn prepared_primitive_aux_bytes_inner<T: FastLanesChunkUnpack>(
    array: &VortexArrayRef,
    ancestor_nullable: bool,
) -> usize {
    let len = array.len();
    let mask_bytes = len.div_ceil(8);
    let mut bytes = size_of::<PreparedPrimitive<T>>();
    if ancestor_nullable {
        bytes = bytes.saturating_add(mask_bytes);
    }
    if array.dtype().is_nullable() {
        bytes = bytes.saturating_add(mask_bytes);
    }
    let num_chunks = len.div_ceil(FL_CHUNK_SIZE);
    let chunk_meta_bytes = num_chunks
        .saturating_add(1)
        .saturating_mul(size_of::<u64>());
    bytes = bytes.saturating_add(chunk_meta_bytes);
    let mut inner = array.clone();
    loop {
        if let Some(sliced) = inner.as_opt::<Slice>() {
            inner = sliced.child().clone();
        } else if let Some(for_arr) = inner.as_opt::<vortex::encodings::fastlanes::FoR>() {
            inner = for_arr.encoded().clone();
        } else {
            break;
        }
    }
    if let Some(bp) = inner.as_opt::<vortex::encodings::fastlanes::BitPacked>() {
        // Account for transient decoded block offsets + widened u64 offsets +
        // per-block bit widths inside `PreparedBitWidths::try_new`, plus
        // materialized patch indices (`u64`) and values (`T`).
        let bp_blocks = inner.len().div_ceil(FL_CHUNK_SIZE);
        let bp_meta_bytes = bp_blocks.saturating_mul(size_of::<u64>().saturating_mul(2) + 1);
        bytes = bytes.saturating_add(bp_meta_bytes);
        if let Some(patches) = bp.patches() {
            let patch_bytes = patches
                .num_patches()
                .saturating_mul(size_of::<u64>().saturating_add(size_of::<T>()));
            bytes = bytes.saturating_add(patch_bytes);
        }
    }
    if inner
        .as_opt::<vortex::encodings::fastlanes::RLE>()
        .is_some()
    {
        let rle_child_bytes = inner
            .len()
            .saturating_mul(size_of::<T>().saturating_add(size_of::<u16>()))
            .saturating_add(
                inner
                    .len()
                    .div_ceil(FL_CHUNK_SIZE)
                    .saturating_add(1)
                    .saturating_mul(size_of::<u64>()),
            );
        bytes = bytes.saturating_add(rle_child_bytes);
    }
    bytes
}

include!("top_k_scan/dictionary.rs");

include!("top_k_scan/ordering.rs");

/// One candidate row inside a bounded Top-K max-heap (`heap.peek()` is the worst).
#[derive(Clone)]
struct HeapEntry {
    /// Sort-key values aligned with `sort_options`.
    keys: Vec<SortVal>,
    /// Shared sort options for ordering comparisons.
    options: Arc<[SortOptions]>,
    /// Index into `unique_files` identifying the physical Vortex file.
    file_idx: u32,
    /// File-relative physical row index (`vortex_datafusion::row_index()`).
    row_idx: u64,
}

impl HeapEntry {
    /// Estimates heap bytes owned by this entry.
    fn heap_bytes(&self) -> usize {
        self.keys
            .capacity()
            .saturating_mul(size_of::<SortVal>())
            .saturating_add(self.keys.iter().map(SortVal::heap_bytes).sum::<usize>())
    }

    /// Compares `self` and `other` in exact SQL output order, breaking ties
    /// deterministically by `(file_idx, row_idx)`.
    #[inline]
    fn cmp_order(&self, other: &Self) -> Ordering {
        for ((a, b), &opts) in self
            .keys
            .iter()
            .zip(other.keys.iter())
            .zip(self.options.iter())
        {
            let ord = a.cmp_with(b, opts);
            if ord != Ordering::Equal {
                return ord;
            }
        }
        (self.file_idx, self.row_idx).cmp(&(other.file_idx, other.row_idx))
    }
}

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_order(other) == Ordering::Equal
    }
}

impl Eq for HeapEntry {}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_order(other)
    }
}

/// One Phase 1 work morsel paired with its deduplicated physical `file_idx`
/// and optional per-granule [`GranuleStats`] for Option-A ZoneWalk pruning.
#[derive(Clone)]
struct TopKMorsel {
    /// File group index in `FileScanConfig::file_groups`.
    group_idx: usize,
    /// Original `PartitionedFile` (preserving `range`, `VortexAccessPlan`, and optional `PartSortEvidence`).
    file: PartitionedFile,
    /// Deduplicated index into `unique_files` for Phase 2 late materialization.
    file_idx: u32,
    /// Exact granule statistics when this morsel represents one scheduled
    /// Option-A ZoneWalk granule slice.
    granule_stats: Option<GranuleStats>,
    /// `true` when this morsel belongs to the monotonically ordered Option-A
    /// ZoneWalk suffix (exact `best_possible` bound present), allowing
    /// early-stop termination of all subsequent claims once pruned.
    ordered_prunable: bool,
    /// Number of underlying granules coalesced into this morsel (for exact
    /// pruned-granule diagnostics).
    granule_count: usize,
}

/// Immutable specification for [`VortexTopKScanExec`].
#[derive(Clone)]
struct TopKScanSpec {
    /// Original full-projection [`FileScanConfig`] (also exposed to `OracleQueryScanStats`).
    file_scan_config: FileScanConfig,
    /// Narrow Phase 1 [`VortexSource`] projecting `[narrow_cols..., #row_idx]`.
    phase1_source: VortexSource,
    /// Narrow Phase 1 [`FileScanConfig`].
    phase1_config: FileScanConfig,
    /// Predicate-free Phase 2 [`VortexSource`] projected strictly to required output columns.
    phase2_source: VortexSource,
    /// Phase 2 [`FileScanConfig`] matching `phase2_source`.
    phase2_config: FileScanConfig,
    /// Optional column index remapping from `phase2_source` columns to `output_schema`
    /// when a `ProjectionExec` was folded in (handles aliases, reordering, or duplicates).
    phase2_col_remap: Option<Vec<usize>>,
    /// Source file column names of variable-length or nested columns projected
    /// in Phase 2, used to query exact `UncompressedSizeInBytes` footer bounds
    /// before materializing Phase-2 payload batches.
    phase2_varlen_col_names: Arc<[String]>,
    /// Exact projected output schema matching the replaced operator root.
    output_schema: SchemaRef,
    /// Original sort expressions over `scan_schema` (for display/debugging).
    sort_exprs: LexOrdering,
    /// Leading prefix of `sort_exprs` preserved in `output_schema` coordinates.
    output_ordering: Option<LexOrdering>,
    /// Per-sort-key `SortOptions`.
    sort_options: Arc<[SortOptions]>,
    /// For each sort expression `i`, index into Phase 1's `narrow_cols`.
    sort_narrow_indices: Vec<usize>,
    /// Data types of each Phase 1 narrow column (`0..narrow_cols.len()`).
    narrow_types: Vec<DataType>,
    /// Optional Iceberg field ID of the leading sort column for Option-A ZoneWalk.
    leading_field_id: Option<u32>,
    /// Column name of the leading sort column in the Vortex file schema (used
    /// to read per-granule `Zoned` layout bounds when `PartSortEvidence` is absent).
    leading_col_name: String,
    /// When `Some`, maps each `output_schema` column `c` to its index in `sort_exprs`
    /// so Phase 2 can be skipped completely.
    direct_emit_map: Option<Vec<usize>>,
    /// Number of leading sorted rows to skip (`OFFSET`).
    skip: usize,
    /// Maximum number of rows to return (`LIMIT`, including `0`).
    fetch: usize,
}

impl TopKScanSpec {
    /// Total rows retained by the Phase 1 Top-K heaps (`skip + fetch`).
    #[inline]
    const fn heap_limit(&self) -> usize {
        self.skip.saturating_add(self.fetch)
    }
}

/// General 2-phase late-materialization Top-K scan operator over Vortex files.
pub(crate) struct VortexTopKScanExec {
    /// Immutable operator specification.
    spec: Arc<TopKScanSpec>,
    /// DataFusion physical plan properties (1 partition by default, exact preserved ordering).
    properties: Arc<PlanProperties>,
    /// Per-execution metrics registry (populated with work diagnostics ONLY when opted in).
    metrics: ExecutionPlanMetricsSet,
    /// Optional unexecuted original child subtree retained ONLY when fused on a
    /// distributed Oracle worker so `datafusion-distributed`'s pre-order
    /// `MetricsCollector` and leader `rewrite_distributed_plan_with_metrics`
    /// observe the exact node count of the serialized stage plan.
    metric_topology_child: Option<Arc<dyn ExecutionPlan>>,
    /// Test-only signal flipped to `true` immediately upon entering Phase 2
    /// late materialization (after Phase 1 completes), enabling strict
    /// Phase-2-only barrier and cancellation-park verification.
    #[cfg(test)]
    phase2_started: Arc<AtomicBool>,
}

impl VortexTopKScanExec {
    /// Retains the original unexecuted child subtree solely to preserve the
    /// pre-order node count for `datafusion-distributed` stage metric folding.
    #[must_use]
    pub(crate) fn with_metric_topology_child(mut self, child: Arc<dyn ExecutionPlan>) -> Self {
        self.metric_topology_child = Some(child);
        self
    }

    /// Sets the declared output partition count (used on distributed workers
    /// when replacing a multi-partition `SortExec(preserve_partitioning=true)`).
    /// Partition 0 executes the Top-K scan across the worker's files; partitions
    /// `1..partition_count` emit an empty sorted batch.
    #[must_use]
    pub(crate) fn with_output_partitions(mut self, partition_count: usize) -> Self {
        let count = partition_count.max(1);
        if self.properties.partitioning.partition_count() != count {
            let mut props = (*self.properties).clone();
            props.partitioning = Partitioning::UnknownPartitioning(count);
            self.properties = Arc::new(props);
        }
        self
    }

    /// Returns the underlying Phase 1 [`VortexSource`] for physical-plan cache
    /// inspection.
    #[inline]
    #[must_use]
    pub(crate) fn phase1_vortex_source(&self) -> &VortexSource {
        &self.spec.phase1_source
    }

    /// Returns the underlying Phase 2 [`VortexSource`] for attempt-context binding.
    #[inline]
    #[must_use]
    pub(crate) fn phase2_vortex_source(&self) -> &VortexSource {
        &self.spec.phase2_source
    }

    /// Rebinds all embedded [`VortexSource`] handles (Phase 1, Phase 2, and
    /// stats `FileScanConfig`) for a fresh query execution with a fresh metrics
    /// registry.
    #[must_use]
    pub(crate) fn rebind_vortex_sources(
        &self,
        rebind: impl Fn(&VortexSource) -> Arc<VortexSource>,
    ) -> Arc<Self> {
        let mut spec = (*self.spec).clone();
        let bound_p1 = rebind(&spec.phase1_source);
        spec.phase1_source = (*bound_p1).clone();
        spec.phase1_config.file_source = Arc::clone(&bound_p1) as Arc<dyn FileSource>;
        let bound_p2 = rebind(&spec.phase2_source);
        spec.phase2_source = (*bound_p2).clone();
        spec.phase2_config.file_source = bound_p2 as Arc<dyn FileSource>;
        if let Some(orig) = (spec.file_scan_config.file_source().as_ref() as &dyn Any)
            .downcast_ref::<VortexSource>()
        {
            spec.file_scan_config.file_source = rebind(orig) as Arc<dyn FileSource>;
        }
        Arc::new(Self {
            spec: Arc::new(spec),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: self.metric_topology_child.clone(),
            #[cfg(test)]
            phase2_started: Arc::clone(&self.phase2_started),
        })
    }

    /// Attempts to construct a [`VortexTopKScanExec`] replacing `SortExec(fetch)`
    /// (plus optional `OFFSET` and optional folded `ProjectionExec`) over a
    /// Vortex-backed `FileScanConfig`.
    ///
    /// Supports `LIMIT 0` (emitting an empty batch with zero rows gathered),
    /// `OFFSET` (`skip`), and late payload materialization whenever at least
    /// one non-sort payload column exists (including `output_col_count == sort_exprs.len() + 1`,
    /// such as 3 output columns `(key, secondary, id)` with 2 sort columns).
    ///
    /// Returns `None` when `skip + fetch > MAX_TOP_K_SCAN_FETCH`,
    /// `table_partition_cols` is non-empty, `sort_exprs` is empty, any sort
    /// expression is not a simple comparable [`Column`], or Phase 1/2
    /// projection pushdown is rejected.
    #[must_use]
    pub(crate) fn try_new(
        sort_exprs: LexOrdering,
        skip: usize,
        fetch: usize,
        file_scan_config: FileScanConfig,
        vortex_source: VortexSource,
        scan_schema: SchemaRef,
        output_projection: Option<(SchemaRef, Vec<usize>)>,
    ) -> Option<Self> {
        let heap_limit = skip.checked_add(fetch)?;
        if heap_limit > MAX_TOP_K_SCAN_FETCH {
            return None;
        }
        if !file_scan_config.table_partition_cols().is_empty() {
            return None;
        }
        if sort_exprs.is_empty() {
            return None;
        }

        let has_folded_projection = output_projection.is_some();
        let (output_schema, output_col_indices) =
            if let Some((out_schema, indices)) = output_projection {
                if out_schema.fields().len() != indices.len() || indices.is_empty() {
                    return None;
                }
                for (out_pos, &scan_idx) in indices.iter().enumerate() {
                    let scan_field = scan_schema.fields().get(scan_idx)?;
                    if out_schema.field(out_pos).data_type() != scan_field.data_type() {
                        return None;
                    }
                }
                (out_schema, indices)
            } else {
                let indices = (0..scan_schema.fields().len()).collect();
                (Arc::clone(&scan_schema), indices)
            };

        // Map each sort expression to its column index in `scan_schema` and
        // deduplicate narrow Phase 1 columns.
        let mut narrow_scan_cols: Vec<usize> = Vec::with_capacity(sort_exprs.len());
        let mut narrow_types: Vec<DataType> = Vec::with_capacity(sort_exprs.len());
        let mut sort_narrow_indices: Vec<usize> = Vec::with_capacity(sort_exprs.len());
        let mut sort_options: Vec<SortOptions> = Vec::with_capacity(sort_exprs.len());
        let mut sort_scan_indices: Vec<usize> = Vec::with_capacity(sort_exprs.len());

        for se in &sort_exprs {
            let col = (se.expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
            let scan_idx = col.index();
            let field = scan_schema.fields().get(scan_idx)?;
            let dt = field.data_type();
            if !is_supported_sort_type(dt) {
                return None;
            }
            let narrow_idx = if let Some(pos) = narrow_scan_cols.iter().position(|&c| c == scan_idx)
            {
                pos
            } else {
                let pos = narrow_scan_cols.len();
                narrow_scan_cols.push(scan_idx);
                narrow_types.push(dt.clone());
                pos
            };
            sort_narrow_indices.push(narrow_idx);
            sort_options.push(se.options);
            sort_scan_indices.push(scan_idx);
        }

        let leading_field_id = scan_schema
            .fields()
            .get(sort_scan_indices[0])
            .and_then(|f| f.metadata().get("PARQUET:field_id"))
            .and_then(|raw| raw.parse::<u32>().ok());
        let leading_col_name = scan_schema.field(sort_scan_indices[0]).name().clone();

        // Check if every projected output column is covered by a sort key (skip Phase 2!).
        let mut direct_map = Vec::with_capacity(output_col_indices.len());
        let mut can_skip_phase2 = true;
        for &scan_idx in &output_col_indices {
            if let Some(sort_pos) = sort_scan_indices.iter().position(|&s| s == scan_idx) {
                direct_map.push(sort_pos);
            } else {
                can_skip_phase2 = false;
                break;
            }
        }
        let direct_emit_map = can_skip_phase2.then_some(direct_map);

        // Build Phase 1 narrow projection: `[sort_cols...]` when direct-emitting
        // (Phase 2 is skipped so row indices are never needed), or
        // `[sort_cols..., row_index()]` when Phase 2 late materialization runs.
        let mut proj_exprs: Vec<ProjectionExpr> =
            Vec::with_capacity(narrow_scan_cols.len() + usize::from(direct_emit_map.is_none()));
        for &scan_idx in &narrow_scan_cols {
            let field = scan_schema.field(scan_idx);
            proj_exprs.push(ProjectionExpr::new(
                Arc::new(Column::new(field.name(), scan_idx)),
                field.name().clone(),
            ));
        }
        if direct_emit_map.is_none() {
            proj_exprs.push(ProjectionExpr::new(
                vortex_datafusion::row_index(),
                ROW_INDEX_COL_NAME,
            ));
        }
        let narrow_proj = ProjectionExprs::from(proj_exprs);
        let phase1_file_source = vortex_source.try_pushdown_projection(&narrow_proj).ok()??;
        let phase1_source = phase1_file_source.downcast_ref::<VortexSource>()?.clone();

        let mut phase1_config = file_scan_config.clone();
        phase1_config.file_source = Arc::new(phase1_source.clone());

        // Build predicate-free Phase 2 source projected strictly to the output columns.
        let base_phase2_source = vortex_source.without_predicates();
        let is_varlen_or_nested = |dt: &DataType| {
            matches!(
                dt,
                DataType::Utf8
                    | DataType::LargeUtf8
                    | DataType::Utf8View
                    | DataType::Binary
                    | DataType::LargeBinary
                    | DataType::BinaryView
            ) || (!matches!(dt, DataType::Boolean | DataType::FixedSizeBinary(_))
                && dt.primitive_width().is_none())
        };
        let (phase2_source, phase2_config, phase2_col_remap, phase2_varlen_col_names) =
            if has_folded_projection && direct_emit_map.is_none() {
                let mut unique_out_scan_cols: Vec<usize> =
                    Vec::with_capacity(output_col_indices.len());
                let mut remap: Vec<usize> = Vec::with_capacity(output_col_indices.len());
                for &scan_idx in &output_col_indices {
                    let pos = if let Some(existing) =
                        unique_out_scan_cols.iter().position(|&c| c == scan_idx)
                    {
                        existing
                    } else {
                        let p = unique_out_scan_cols.len();
                        unique_out_scan_cols.push(scan_idx);
                        p
                    };
                    remap.push(pos);
                }
                let varlen_names: Vec<String> = unique_out_scan_cols
                    .iter()
                    .filter_map(|&scan_idx| {
                        let field = scan_schema.field(scan_idx);
                        is_varlen_or_nested(field.data_type()).then(|| field.name().clone())
                    })
                    .collect();
                let p2_exprs: Vec<ProjectionExpr> = unique_out_scan_cols
                    .iter()
                    .map(|&scan_idx| {
                        let field = scan_schema.field(scan_idx);
                        ProjectionExpr::new(
                            Arc::new(Column::new(field.name(), scan_idx)),
                            field.name().clone(),
                        )
                    })
                    .collect();
                let p2_proj = ProjectionExprs::from(p2_exprs);
                let p2_file_source = base_phase2_source
                    .try_pushdown_projection(&p2_proj)
                    .ok()??;
                let p2_source = p2_file_source.downcast_ref::<VortexSource>()?.clone();
                let mut p2_config = file_scan_config.clone();
                p2_config.file_source = Arc::new(p2_source.clone());
                (
                    p2_source,
                    p2_config,
                    Some(remap),
                    Arc::<[String]>::from(varlen_names),
                )
            } else {
                let varlen_names: Vec<String> = output_schema
                    .fields()
                    .iter()
                    .filter(|field| is_varlen_or_nested(field.data_type()))
                    .map(|field| field.name().clone())
                    .collect();
                let mut p2_config = file_scan_config.clone();
                p2_config.file_source = Arc::new(base_phase2_source.clone());
                (
                    base_phase2_source,
                    p2_config,
                    None,
                    Arc::<[String]>::from(varlen_names),
                )
            };

        // Preserve only the leading prefix of `sort_exprs` still present in `output_schema`.
        let output_ordering = if has_folded_projection {
            let mut remapped_sort = Vec::with_capacity(sort_exprs.len());
            for (se, &scan_idx) in sort_exprs.iter().zip(&sort_scan_indices) {
                if let Some(out_pos) = output_col_indices.iter().position(|&c| c == scan_idx) {
                    let out_name = output_schema.field(out_pos).name();
                    remapped_sort.push(PhysicalSortExpr::new(
                        Arc::new(Column::new(out_name, out_pos)),
                        se.options,
                    ));
                } else {
                    break;
                }
            }
            LexOrdering::new(remapped_sort)
        } else {
            Some(sort_exprs.clone())
        };

        let eq_props = match &output_ordering {
            Some(ord) => {
                EquivalenceProperties::new_with_orderings(Arc::clone(&output_schema), [ord.clone()])
            }
            None => EquivalenceProperties::new(Arc::clone(&output_schema)),
        };
        let properties = Arc::new(PlanProperties::new(
            eq_props,
            Partitioning::UnknownPartitioning(1),
            EmissionType::Final,
            Boundedness::Bounded,
        ));

        let spec = Arc::new(TopKScanSpec {
            file_scan_config,
            phase1_source,
            phase1_config,
            phase2_source,
            phase2_config,
            phase2_col_remap,
            phase2_varlen_col_names,
            output_schema,
            sort_exprs,
            output_ordering,
            sort_options: Arc::from(sort_options),
            sort_narrow_indices,
            narrow_types,
            leading_field_id,
            leading_col_name,
            direct_emit_map,
            skip,
            fetch,
        });

        Some(Self {
            spec,
            properties,
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: None,
            #[cfg(test)]
            phase2_started: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Returns a handle to the test-only Phase 2 entry signal so tests can
    /// arm Phase-2-specific overlap barriers and park gates strictly after
    /// Phase 1 finishes.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn phase2_started_signal(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.phase2_started)
    }

    /// Returns the underlying [`FileScanConfig`] so `OracleQueryScanStats`
    /// captures scan telemetry identically to `DataSourceExec`.
    #[must_use]
    pub(crate) fn file_scan_config(&self) -> &FileScanConfig {
        &self.spec.file_scan_config
    }

    /// Returns `true` when all output columns are covered by the sort keys and
    /// Phase 2 late materialization is skipped completely.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn skips_phase2(&self) -> bool {
        self.spec.direct_emit_map.is_some()
    }

    /// Executes Phase 1 (parallel narrow Top-K scan with `heap_limit = skip + fetch`)
    /// and Phase 2 (late materialization of `[skip..skip + fetch]` winning rows,
    /// skipped when `fetch == 0` or `direct_emit_map` covers all projected columns).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if object-store resolution, Vortex scan
    /// execution, memory reservation, or Phase 2 batch interleaving fails.
    async fn run_top_k(
        spec: Arc<TopKScanSpec>,
        context: Arc<TaskContext>,
        metrics: ExecutionPlanMetricsSet,
        #[cfg(test)] phase2_started: Arc<AtomicBool>,
    ) -> DataFusionResult<(RecordBatch, Option<FusedReservation>)> {
        let diag_enabled = work_diagnostics_enabled();
        let payload_rows_metric = diag_enabled
            .then(|| MetricBuilder::new(&metrics).counter(TOPK_PAYLOAD_ROWS_GATHERED_METRIC, 0));
        let phase2_selected_rows_metric = diag_enabled
            .then(|| MetricBuilder::new(&metrics).counter(TOPK_PHASE2_SELECTED_ROWS_METRIC, 0));
        let granules_pruned_metric = diag_enabled
            .then(|| MetricBuilder::new(&metrics).counter(TOPK_GRANULES_PRUNED_METRIC, 0));
        let granules_claimed_metric = diag_enabled
            .then(|| MetricBuilder::new(&metrics).counter(TOPK_GRANULES_CLAIMED_METRIC, 0));
        let substrate = TopKSubstrateMetrics {
            files_opened: MetricBuilder::new(&metrics).counter(FILES_OPENED_METRIC, 0),
            scans_built: MetricBuilder::new(&metrics).counter(SCANS_BUILT_METRIC, 0),
            segments_scanned: MetricBuilder::new(&metrics).counter(SEGMENTS_SCANNED_METRIC, 0),
            bytes_read: MetricBuilder::new(&metrics).counter(BYTES_READ_METRIC, 0),
            scan_schedule_ns: diag_enabled
                .then(|| MetricBuilder::new(&metrics).counter(SCAN_SCHEDULE_NS_METRIC, 0)),
            decode_ns: diag_enabled
                .then(|| MetricBuilder::new(&metrics).counter(DECODE_NS_METRIC, 0)),
        };
        if diag_enabled {
            let _ = MetricBuilder::new(&metrics).counter(GENERIC_DECODE_SPANS_METRIC, 0);
        }

        // `LIMIT 0`: zero files opened, zero payload rows gathered.
        if spec.fetch == 0 {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
            ));
        }

        let pool = context.memory_pool();
        let attempt_cancel = crate::oracle::bindings::bindings_for_task(&context)
            .ok()
            .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()));
        let worker_cancel = attempt_cancel
            .as_ref()
            .map_or_else(CancellationToken::new, CancellationToken::child_token);
        let _worker_cancel_guard = CancelOnDropGuard(worker_cancel.clone());
        let phase2_cancel = attempt_cancel
            .as_ref()
            .map_or_else(CancellationToken::new, CancellationToken::child_token);
        let _phase2_cancel_guard = CancelOnDropGuard(phase2_cancel.clone());
        crate::oracle::vortex_scan::bind_source_attempt_context(
            &spec.phase1_source,
            Some(worker_cancel.clone()),
            Some(Arc::clone(pool)),
        );
        crate::oracle::vortex_scan::bind_source_attempt_context(
            &spec.phase2_source,
            Some(phase2_cancel.clone()),
            Some(Arc::clone(pool)),
        );
        let decoded_onpair_cache = context
            .session_config()
            .get_extension::<DecodedOnPairCache>();
        let object_store = context
            .runtime_env()
            .object_store(&spec.file_scan_config.object_store_url)?;
        let target_partitions = context.session_config().target_partitions().max(1);

        // Pre-admit scheduling morsel vectors and deduplication tables against
        // `FusedReservation` BEFORE allocating or populating them.
        let schedule_start = substrate
            .scan_schedule_ns
            .as_ref()
            .map(|_| std::time::Instant::now());
        let (total_raw_files, raw_sched_bytes) =
            estimate_raw_schedule_bytes(&spec.file_scan_config);
        if total_raw_files == 0 {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
            ));
        }
        let mut sched_res = FusedReservation::new("VortexTopKScanExec[morsel_schedule]", pool);
        sched_res.sync_exact(raw_sched_bytes)?;

        // Deduplicate physical files across file_groups/ranges for Phase 2 and share one
        // query-scoped `ScanCache` per physical file across its Phase 1 morsels.
        // Coalesce repartitioned contiguous `0..size` byte-range slices back into
        // unsliced `PartitionedFile`s (`range: None`) so Option-A ZoneWalk and
        // `Zoned` granule pruning unlock on repartitioned scans without widening
        // any partial genuine byte-range subsets.
        let coalesced_files = coalesce_full_file_ranges(&spec.file_scan_config.file_groups);
        let mut unique_files: Vec<PartitionedFile> = Vec::with_capacity(coalesced_files.len());
        let mut file_caches: Vec<vortex::layout::scan::v2::ScanCache> =
            Vec::with_capacity(coalesced_files.len());
        let mut path_to_idx: HashMap<String, u32> = HashMap::with_capacity(coalesced_files.len());
        let mut raw_morsels: Vec<TopKMorsel> = Vec::with_capacity(coalesced_files.len());
        for (group_idx, mut morsel_file) in coalesced_files {
            let loc = morsel_file.object_meta.location.to_string();
            let file_idx = if let Some(&idx) = path_to_idx.get(&loc) {
                idx
            } else {
                let idx = u32::try_from(unique_files.len())
                    .map_err(|_| DataFusionError::Execution("file count exceeds u32".to_owned()))?;
                let mut clean = morsel_file.clone();
                clean.range = None;
                let _ = std::mem::take(&mut clean.extensions);
                unique_files.push(clean);
                file_caches.push(vortex::layout::scan::v2::ScanCache::with_retained_bytes(0));
                path_to_idx.insert(loc, idx);
                idx
            };
            morsel_file
                .extensions
                .insert(file_caches[file_idx as usize].clone());
            raw_morsels.push(TopKMorsel {
                group_idx,
                file: morsel_file,
                file_idx,
                granule_stats: None,
                ordered_prunable: false,
                granule_count: 1,
            });
        }

        if raw_morsels.is_empty() {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
            ));
        }

        // Option-A ZoneWalk: when the leading sort column has a known Iceberg
        // field ID and at least one unsliced part carries `PartSortEvidence`
        // with a `PreparedFileIndex`, order eligible granules by best leading
        // bound and slice each granule via `VortexAccessPlan::with_row_range`.
        // Outside ZoneWalk, split coarse `PartitionedFile`s via `MorselScheduler`
        // so a single large file runs in parallel across `target_partitions`.
        let mut opened_files: Vec<Option<Arc<vortex::file::VortexFile>>> =
            vec![None; unique_files.len()];
        let opened_file_flags: Arc<Vec<AtomicBool>> = Arc::new(
            (0..unique_files.len())
                .map(|_| AtomicBool::new(false))
                .collect(),
        );
        let unique_files_owned_bytes: usize = unique_files
            .iter()
            .map(partitioned_file_owned_bytes)
            .fold(0_usize, usize::saturating_add);
        let unique_files_bytes = unique_files
            .capacity()
            .saturating_mul(size_of::<PartitionedFile>())
            .saturating_add(unique_files_owned_bytes);
        let mut retained_file_handles_bytes = unique_files_bytes
            .saturating_add(
                opened_files
                    .capacity()
                    .saturating_mul(size_of::<Option<Arc<vortex::file::VortexFile>>>()),
            )
            .saturating_add(
                opened_file_flags
                    .capacity()
                    .saturating_mul(size_of::<AtomicBool>()),
            );
        let (scheduled_morsels, scheduled_owned_bytes): (Vec<TopKMorsel>, usize) =
            if let Some(leading_field_id) = spec.leading_field_id
                && raw_morsels.iter().any(|m| {
                    m.file.range.is_none()
                        && m.file.extensions.get::<VortexAccessPlan>().is_none()
                        && m.file
                            .extensions
                            .get::<PartSortEvidence>()
                            .is_some_and(|ev| ev.prepared_index.is_some())
                })
            {
                let primary_dt = &spec.narrow_types[spec.sort_narrow_indices[0]];
                let primary_opts = spec.sort_options[0];
                let (est_planned_granules, est_expanded_owned_bytes) =
                    raw_morsels
                        .iter()
                        .fold((0_usize, 0_usize), |(granules, owned), m| {
                            let count = if m.file.range.is_none()
                                && m.file.extensions.get::<VortexAccessPlan>().is_none()
                                && let Some(ev) = m.file.extensions.get::<PartSortEvidence>()
                                && let Some(idx) = &ev.prepared_index
                                && let Some(col) =
                                    idx.columns.iter().find(|c| c.col_id == leading_field_id)
                            {
                                col.granules.len().max(1)
                            } else {
                                1
                            };
                            let file_owned = partitioned_file_owned_bytes(&m.file);
                            (
                                granules.saturating_add(count),
                                owned.saturating_add(count.saturating_mul(file_owned)),
                            )
                        });
                let zone_walk_transient_bytes = raw_morsels
                    .len()
                    .saturating_mul(size_of::<PartSortEvidence>())
                    .saturating_add(est_planned_granules.saturating_mul(
                        size_of::<PlannedGranule>().saturating_add(size_of::<TopKMorsel>()),
                    ))
                    .saturating_add(est_expanded_owned_bytes);
                sched_res.sync_exact(raw_sched_bytes.saturating_add(zone_walk_transient_bytes))?;
                let parts: Vec<PartSortEvidence> = raw_morsels
                    .iter()
                    .map(|m| {
                        if m.file.range.is_none()
                            && m.file.extensions.get::<VortexAccessPlan>().is_none()
                            && let Some(ev) = m.file.extensions.get::<PartSortEvidence>()
                        {
                            ev.clone()
                        } else {
                            PartSortEvidence {
                                sort_columns: Vec::new(),
                                prepared_index: None,
                            }
                        }
                    })
                    .collect();
                let planned =
                    plan_option_a_granule_order(&parts, leading_field_id, primary_dt, primary_opts);
                let planned_owned_bytes: usize = planned
                    .iter()
                    .map(|pg| partitioned_file_owned_bytes(&raw_morsels[pg.part_idx].file))
                    .fold(0_usize, usize::saturating_add);
                let actual_expanded_bytes = planned
                    .len()
                    .saturating_mul(size_of::<TopKMorsel>())
                    .saturating_add(planned_owned_bytes);
                sched_res.sync_exact(
                    raw_sched_bytes
                        .saturating_add(
                            parts
                                .capacity()
                                .saturating_mul(size_of::<PartSortEvidence>()),
                        )
                        .saturating_add(
                            planned
                                .capacity()
                                .saturating_mul(size_of::<PlannedGranule>()),
                        )
                        .saturating_add(actual_expanded_bytes),
                )?;
                let mut expanded = Vec::with_capacity(planned.len());
                let mut expanded_owned_bytes = 0_usize;
                for pg in planned {
                    let base = &raw_morsels[pg.part_idx];
                    if pg.eligible_sorted
                        && let Some((start, end)) = pg.row_range
                    {
                        if start >= end {
                            continue;
                        }
                        let granule_stats = parts[pg.part_idx]
                            .prepared_index
                            .as_ref()
                            .and_then(|idx| {
                                idx.columns
                                    .iter()
                                    .find(|col| col.col_id == leading_field_id)
                            })
                            .and_then(|col| col.granules.get(pg.granule_idx))
                            .cloned();
                        let ordered_prunable =
                            pg.best_possible.is_some() && granule_stats.is_some();
                        let mut file = base.file.clone();
                        file.extensions
                            .insert(VortexAccessPlan::default().with_row_range(start..end));
                        expanded_owned_bytes = expanded_owned_bytes
                            .saturating_add(partitioned_file_owned_bytes(&file));
                        expanded.push(TopKMorsel {
                            group_idx: base.group_idx,
                            file,
                            file_idx: base.file_idx,
                            granule_stats,
                            ordered_prunable,
                            granule_count: 1,
                        });
                    } else {
                        expanded_owned_bytes = expanded_owned_bytes
                            .saturating_add(partitioned_file_owned_bytes(&base.file));
                        expanded.push(base.clone());
                    }
                }
                (expanded, expanded_owned_bytes)
            } else {
                let scheduler = MorselScheduler::try_new_reserved(
                    &spec.file_scan_config,
                    target_partitions,
                    0,
                    &mut sched_res,
                )?;
                let scheduler_bytes =
                    MorselScheduler::estimated_bytes(&spec.file_scan_config, target_partitions);
                let live_base_bytes = raw_sched_bytes.saturating_add(scheduler_bytes);
                let max_morsel_owned_bytes = raw_morsels
                    .iter()
                    .map(|m| partitioned_file_owned_bytes(&m.file))
                    .max()
                    .unwrap_or(0);
                let (split_morsels, split_owned_bytes) = expand_split_morsels(
                    &scheduler,
                    &path_to_idx,
                    live_base_bytes,
                    max_morsel_owned_bytes,
                    &mut sched_res,
                )?;
                drop(scheduler);
                let caller_live_bytes = raw_sched_bytes
                    .saturating_add(
                        split_morsels
                            .capacity()
                            .saturating_mul(size_of::<TopKMorsel>()),
                    )
                    .saturating_add(split_owned_bytes);
                let primary_dt = &spec.narrow_types[spec.sort_narrow_indices[0]];
                let primary_opts = spec.sort_options[0];
                let has_predicate = spec.phase1_source.predicate().is_some();
                if let Some((zoned_morsels, zoned_owned_bytes, pre_pruned_granules)) =
                    try_expand_zoned_granule_morsels(
                        &raw_morsels,
                        spec.phase1_source.vortex_session(),
                        &object_store,
                        &spec.leading_col_name,
                        primary_dt,
                        primary_opts,
                        spec.heap_limit(),
                        has_predicate,
                        caller_live_bytes,
                        &mut sched_res,
                        Some(&mut opened_files),
                        &worker_cancel,
                    )
                    .await?
                {
                    if pre_pruned_granules > 0
                        && let Some(counter) = &granules_pruned_metric
                    {
                        counter.add(pre_pruned_granules);
                    }
                    drop(split_morsels);
                    (zoned_morsels, zoned_owned_bytes)
                } else {
                    (split_morsels, split_owned_bytes)
                }
            };
        drop(raw_morsels);
        drop(file_caches);
        drop(path_to_idx);
        let opened_files_retained_bytes: usize = opened_files
            .iter()
            .flatten()
            .map(|vxf| retained_vortex_file_bytes(vxf))
            .fold(0_usize, usize::saturating_add);
        let morsels_sched_bytes = scheduled_morsels
            .capacity()
            .saturating_mul(size_of::<TopKMorsel>())
            .saturating_add(scheduled_owned_bytes);
        let primary_dt = &spec.narrow_types[spec.sort_narrow_indices[0]];
        let worker_headroom_bytes = spec
            .heap_limit()
            .saturating_add(1)
            .saturating_mul(std::mem::size_of::<HeapEntry>())
            .saturating_add(TopKPrimaryScratch::required_bytes_for_data_type(primary_dt))
            .saturating_mul(target_partitions.saturating_add(1));
        if opened_files_retained_bytes > 0
            && sched_res
                .sync_exact(
                    retained_file_handles_bytes
                        .saturating_add(opened_files_retained_bytes)
                        .saturating_add(morsels_sched_bytes)
                        .saturating_add(worker_headroom_bytes),
                )
                .is_ok()
        {
            retained_file_handles_bytes =
                retained_file_handles_bytes.saturating_add(opened_files_retained_bytes);
            sched_res
                .sync_exact(retained_file_handles_bytes.saturating_add(morsels_sched_bytes))?;
        } else {
            // Tight Phase-1 memory ceiling: drop optional retained `VortexFile`
            // footers so Phase-1 workers retain full heap + tile scratch headroom.
            opened_files.fill(None);
            sched_res
                .sync_exact(retained_file_handles_bytes.saturating_add(morsels_sched_bytes))?;
        }
        if let (Some(start), Some(counter)) = (schedule_start, substrate.scan_schedule_ns.as_ref())
        {
            counter.add(usize::try_from(start.elapsed().as_nanos()).unwrap_or(usize::MAX));
        }

        if scheduled_morsels.is_empty() {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
            ));
        }

        let enable_cross_worker = target_partitions > 1 && spec.phase1_source.predicate().is_some();
        let (phase1_scan, shared_bound) = build_phase1_scan_and_shared_bound(
            &spec,
            if enable_cross_worker {
                target_partitions.saturating_add(1)
            } else {
                0
            },
            &worker_cancel,
            pool,
        );
        let shared_dicts = Arc::new(SharedProbeDictCache::new(
            pool,
            decoded_onpair_cache,
            Some(worker_cancel.clone()),
        ));
        let needed_cols: Arc<[usize]> = if spec.direct_emit_map.is_some() {
            Arc::from((0..spec.narrow_types.len()).collect::<Vec<_>>())
        } else {
            Arc::from((0..=spec.narrow_types.len()).collect::<Vec<_>>())
        };

        // Pre-admit the global merge heap BEFORE running startup or spawning
        // Phase 1 workers so an early OOM failure never leaves detached workers
        // running.
        let heap_limit = spec.heap_limit();
        let mut global_res = FusedReservation::new("VortexTopKScanExec[global_heap]", pool);
        let initial_global_backing = heap_limit
            .saturating_add(1)
            .saturating_mul(std::mem::size_of::<HeapEntry>());
        global_res.sync_exact(initial_global_backing)?;
        let mut global_heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(heap_limit + 1);
        let mut global_bytes = 0usize;

        let prepared_tiles_metric = work_diagnostics_enabled()
            .then(|| MetricBuilder::new(&metrics).counter("prepared_tiles_consumed", 0));

        let mut total_granules_claimed = 0usize;
        let mut remaining_morsels = scheduled_morsels;
        let mut remaining_owned_bytes = scheduled_owned_bytes;

        // Startup 1-granule bound-establishment width policy: when ordered zone
        // stats lead the walk and multiple workers would be spawned, run one
        // bounded granule first to establish a tight initial Top-K bound and
        // prune strictly worse tail granules BEFORE widening to parallel
        // workers.
        let use_startup_bound = target_partitions > 1
            && remaining_morsels.len() > 1
            && remaining_morsels[0].ordered_prunable;
        if use_startup_bound {
            let tail_count = remaining_morsels.len().saturating_sub(1);
            sched_res.sync_exact(
                retained_file_handles_bytes
                    .saturating_add(
                        remaining_morsels
                            .capacity()
                            .saturating_mul(size_of::<TopKMorsel>()),
                    )
                    .saturating_add(tail_count.saturating_mul(size_of::<TopKMorsel>()))
                    .saturating_add(size_of::<std::sync::Mutex<Option<TopKMorsel>>>())
                    .saturating_add(remaining_owned_bytes),
            )?;
            let mut iter = remaining_morsels.into_iter();
            let first_morsel = iter.next().expect("remaining_morsels.len() > 1");
            let mut tail_morsels: Vec<TopKMorsel> = iter.collect();
            sched_res.sync_exact(
                retained_file_handles_bytes
                    .saturating_add(
                        tail_morsels
                            .capacity()
                            .saturating_mul(size_of::<TopKMorsel>()),
                    )
                    .saturating_add(size_of::<std::sync::Mutex<Option<TopKMorsel>>>())
                    .saturating_add(remaining_owned_bytes),
            )?;

            let startup_morsels = Arc::new(vec![std::sync::Mutex::new(Some(first_morsel))]);
            let startup_cursor = Arc::new(AtomicUsize::new(0));
            let startup_stop = Arc::new(AtomicBool::new(false));
            let (startup_entries, startup_bytes, startup_res) = run_phase1_worker(
                Arc::clone(&spec),
                Arc::clone(&phase1_scan),
                0,
                startup_morsels,
                startup_cursor,
                startup_stop,
                Arc::clone(&object_store),
                Arc::clone(&needed_cols),
                Arc::clone(pool),
                Arc::clone(&shared_dicts),
                Arc::clone(&shared_bound),
                granules_pruned_metric.clone(),
                prepared_tiles_metric.clone(),
                Arc::clone(&opened_file_flags),
                substrate.clone(),
                worker_cancel.clone(),
            )
            .await?;
            total_granules_claimed = total_granules_claimed.saturating_add(1);
            merge_worker_entries_into_global_heap(
                startup_entries,
                startup_bytes,
                startup_res,
                heap_limit,
                &mut global_heap,
                &mut global_bytes,
                &mut global_res,
                &shared_bound,
            )?;

            if let Some(first_pruned_idx) = tail_morsels.iter().position(|m| {
                m.ordered_prunable
                    && can_prune_morsel_by_bounds(m, &spec, &global_heap, &shared_bound)
            }) {
                let pruned_tail: usize = tail_morsels[first_pruned_idx..]
                    .iter()
                    .map(|m| m.granule_count)
                    .sum();
                if let Some(counter) = &granules_pruned_metric {
                    counter.add(pruned_tail);
                }
                tail_morsels.truncate(first_pruned_idx);
            }
            remaining_morsels = tail_morsels;
            remaining_owned_bytes = morsels_owned_bytes(&remaining_morsels);
            sched_res.sync_exact(
                retained_file_handles_bytes
                    .saturating_add(
                        remaining_morsels
                            .capacity()
                            .saturating_mul(size_of::<TopKMorsel>()),
                    )
                    .saturating_add(remaining_owned_bytes),
            )?;
        }

        if !remaining_morsels.is_empty() {
            let morsel_count = remaining_morsels.len();
            sched_res.sync_exact(
                retained_file_handles_bytes
                    .saturating_add(
                        remaining_morsels
                            .capacity()
                            .saturating_mul(size_of::<TopKMorsel>()),
                    )
                    .saturating_add(
                        morsel_count
                            .saturating_mul(size_of::<std::sync::Mutex<Option<TopKMorsel>>>()),
                    )
                    .saturating_add(remaining_owned_bytes),
            )?;
            let morsels: Vec<std::sync::Mutex<Option<TopKMorsel>>> = remaining_morsels
                .into_iter()
                .map(|m| std::sync::Mutex::new(Some(m)))
                .collect();
            sched_res.sync_exact(
                retained_file_handles_bytes
                    .saturating_add(
                        morsels
                            .capacity()
                            .saturating_mul(size_of::<std::sync::Mutex<Option<TopKMorsel>>>()),
                    )
                    .saturating_add(remaining_owned_bytes),
            )?;
            let worker_count = target_partitions.min(morsel_count);
            let morsels = Arc::new(morsels);
            let cursor = Arc::new(AtomicUsize::new(0));
            let stop_claiming = Arc::new(AtomicBool::new(false));

            // Structured cancellation: on early error or query cancellation, the
            // merge cleanup below cancels `worker_cancel`, aborts, and drains all
            // sibling Phase 1 workers.
            let mut join_set = tokio::task::JoinSet::new();
            for worker_slot in 1..=worker_count {
                let spec_w = Arc::clone(&spec);
                let scan_w = Arc::clone(&phase1_scan);
                let morsels_w = Arc::clone(&morsels);
                let cursor_w = Arc::clone(&cursor);
                let stop_w = Arc::clone(&stop_claiming);
                let store_w = Arc::clone(&object_store);
                let needed_w = Arc::clone(&needed_cols);
                let pool_w = Arc::clone(pool);
                let shared_dicts_w = Arc::clone(&shared_dicts);
                let bound_w = Arc::clone(&shared_bound);
                let pruned_w = granules_pruned_metric.clone();
                let prepared_w = prepared_tiles_metric.clone();
                let opened_flags_w = Arc::clone(&opened_file_flags);
                let substrate_w = substrate.clone();
                let cancel_w = worker_cancel.clone();
                join_set.spawn(async move {
                    run_phase1_worker(
                        spec_w,
                        scan_w,
                        worker_slot,
                        morsels_w,
                        cursor_w,
                        stop_w,
                        store_w,
                        needed_w,
                        pool_w,
                        shared_dicts_w,
                        bound_w,
                        pruned_w,
                        prepared_w,
                        opened_flags_w,
                        substrate_w,
                        cancel_w,
                    )
                    .await
                });
            }

            // Merge per-worker bounded heaps into one global Top-K heap sized to `skip + fetch`.
            // Ownership of each moved entry's key allocation transfers from `worker_res`
            // to `global_res` one entry at a time so moving winners never double-charges.
            let merge_result: DataFusionResult<()> = async {
                while let Some(joined) = join_set.join_next().await {
                    let (worker_entries, worker_heap_bytes, worker_res) =
                        joined.map_err(|e| {
                            DataFusionError::Execution(format!("top-k worker join error: {e}"))
                        })??;
                    merge_worker_entries_into_global_heap(
                        worker_entries,
                        worker_heap_bytes,
                        worker_res,
                        heap_limit,
                        &mut global_heap,
                        &mut global_bytes,
                        &mut global_res,
                        &shared_bound,
                    )?;
                }
                Ok(())
            }
            .await;
            if let Err(err) = merge_result {
                worker_cancel.cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(err);
            }

            let claimed_parallel = cursor.load(AtomicOrdering::Acquire).min(morsel_count);
            total_granules_claimed = total_granules_claimed.saturating_add(claimed_parallel);
            if stop_claiming.load(AtomicOrdering::Acquire) {
                let tail_skipped: usize = morsels[claimed_parallel..]
                    .iter()
                    .filter_map(|slot| {
                        slot.lock()
                            .ok()
                            .and_then(|g| g.as_ref().map(|m| m.granule_count))
                    })
                    .sum();
                if tail_skipped > 0
                    && let Some(counter) = &granules_pruned_metric
                {
                    counter.add(tail_skipped);
                }
            }
        }

        if let Some(counter) = &granules_claimed_metric {
            counter.add(total_granules_claimed);
        }
        // Phase 1 morsel slots are dropped; keep `unique_files`, `opened_files`,
        // and `opened_file_flags` charged until Phase 2 compacts to winning files
        // (or direct-emit drops them).
        sched_res.sync_exact(retained_file_handles_bytes)?;

        let all_winners = global_heap.into_sorted_vec();
        let winners_total = global_bytes.saturating_add(
            all_winners
                .capacity()
                .saturating_mul(std::mem::size_of::<HeapEntry>()),
        );
        global_res.sync_exact(winners_total)?;

        if all_winners.len() <= spec.skip {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
            ));
        }
        let winners = &all_winners[spec.skip..];
        if winners.is_empty() {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
            ));
        }

        // Skip Phase 2 when projected_cols ⊆ sort_cols!
        if let Some(direct_map) = &spec.direct_emit_map {
            drop(opened_files);
            drop(opened_file_flags);
            drop(unique_files);
            drop(sched_res);
            let mut emit_res = FusedReservation::new("VortexTopKScanExec[direct_emit]", pool);
            let est_bytes = estimate_direct_emit_bytes(winners, direct_map, &spec.output_schema);
            emit_res.sync_exact(est_bytes)?;
            let batch = emit_direct_from_winners(winners, direct_map, &spec.output_schema)?;
            emit_res.sync_exact(batch.get_array_memory_size())?;
            drop(all_winners);
            drop(global_res);
            return Ok((batch, Some(emit_res)));
        }

        // Phase 2: pre-admit and sort winning `(file_idx, row_idx, rank_pos)`
        // requests by `(file_idx, row_idx)`, group by touched physical file,
        // and gather ONLY the `<= fetch` winning rows in `[skip..skip + fetch]`
        // concurrently (bounded by `target_partitions`).
        #[cfg(test)]
        phase2_started.store(true, AtomicOrdering::Release);
        check_cancelled(Some(&phase2_cancel))?;
        let winners_len = winners.len();
        let mut phase2_res = FusedReservation::new("VortexTopKScanExec[phase2_fetch]", pool);
        let requests_bytes = winners_len.saturating_mul(size_of::<(u32, u64, usize)>());
        phase2_res.sync_exact(requests_bytes)?;
        let mut requests: Vec<(u32, u64, usize)> = Vec::with_capacity(winners_len);
        for (rank_pos, entry) in winners.iter().enumerate() {
            requests.push((entry.file_idx, entry.row_idx, rank_pos));
        }
        drop(all_winners);
        drop(global_res);
        requests.sort_unstable_by_key(|&(file_idx, row_idx, _)| (file_idx, row_idx));

        // Count distinct touched files in one zero-allocation pass so we can
        // pre-admit `file_tasks` and all per-file `row_ranks` buffers BEFORE
        // allocating them.
        let mut num_files = 0usize;
        let mut scan_pos = 0usize;
        while scan_pos < requests.len() {
            let file_idx = requests[scan_pos].0;
            num_files += 1;
            while scan_pos < requests.len() && requests[scan_pos].0 == file_idx {
                scan_pos += 1;
            }
        }
        let file_tasks_vec_bytes = num_files.saturating_mul(size_of::<Phase2FileTask>());
        let all_row_ranks_bytes = winners_len.saturating_mul(size_of::<(u64, usize)>());
        let tasks_bytes = file_tasks_vec_bytes.saturating_add(all_row_ranks_bytes);
        phase2_res.sync_exact(requests_bytes.saturating_add(tasks_bytes))?;

        // Pre-admit compacted winning-handle vectors on `sched_res` BEFORE
        // allocating them while originals are still live, then drop originals
        // and shrink `sched_res` to exact winning-file bytes.
        let compaction_vecs_bytes = unique_files
            .len()
            .saturating_mul(size_of::<Option<PartitionedFile>>())
            .saturating_add(
                num_files.saturating_mul(
                    size_of::<PartitionedFile>()
                        .saturating_add(size_of::<Option<Arc<vortex::file::VortexFile>>>())
                        .saturating_add(size_of::<AtomicBool>()),
                ),
            );
        sched_res.sync_exact(retained_file_handles_bytes.saturating_add(compaction_vecs_bytes))?;

        let mut file_tasks: Vec<Phase2FileTask> = Vec::with_capacity(num_files);
        let mut winning_files: Vec<PartitionedFile> = Vec::with_capacity(num_files);
        let mut winning_opened: Vec<Option<Arc<vortex::file::VortexFile>>> =
            Vec::with_capacity(num_files);
        let mut winning_flags: Vec<AtomicBool> = Vec::with_capacity(num_files);
        let mut unique_files_opt: Vec<Option<PartitionedFile>> =
            unique_files.into_iter().map(Some).collect();
        let mut req_pos = 0usize;
        while req_pos < requests.len() {
            let file_idx = requests[req_pos].0;
            let start = req_pos;
            while req_pos < requests.len() && requests[req_pos].0 == file_idx {
                req_pos += 1;
            }
            let win_idx = winning_files.len();
            let f_idx = file_idx as usize;
            winning_files.push(
                unique_files_opt[f_idx]
                    .take()
                    .expect("distinct winning file_idx"),
            );
            winning_opened.push(opened_files[f_idx].take());
            winning_flags.push(AtomicBool::new(
                opened_file_flags[f_idx].load(AtomicOrdering::Acquire),
            ));
            let mut row_ranks = Vec::with_capacity(req_pos - start);
            for &(_, row_idx, rank_pos) in &requests[start..req_pos] {
                row_ranks.push((row_idx, rank_pos));
            }
            file_tasks.push(Phase2FileTask { win_idx, row_ranks });
        }
        // Immediately drop all non-winning files' handles and `VortexFile`
        // footers before Phase 2 starts, then bind `sched_res` (synced to exact
        // winning-file retained bytes) into `Phase2FileHandles` so handles
        // always drop BEFORE the reservation.
        drop(unique_files_opt);
        drop(opened_files);
        drop(opened_file_flags);
        let winning_handles_bytes = winning_files
            .capacity()
            .saturating_mul(size_of::<PartitionedFile>())
            .saturating_add(
                winning_files
                    .iter()
                    .map(partitioned_file_owned_bytes)
                    .fold(0_usize, usize::saturating_add),
            )
            .saturating_add(
                winning_opened
                    .capacity()
                    .saturating_mul(size_of::<Option<Arc<vortex::file::VortexFile>>>()),
            )
            .saturating_add(
                winning_opened
                    .iter()
                    .flatten()
                    .map(|vxf| retained_vortex_file_bytes(vxf))
                    .fold(0_usize, usize::saturating_add),
            )
            .saturating_add(
                winning_flags
                    .capacity()
                    .saturating_mul(size_of::<AtomicBool>()),
            );
        sched_res.sync_exact(winning_handles_bytes)?;
        let phase2_handles = Arc::new(Phase2FileHandles {
            winning_files,
            opened_files: winning_opened,
            opened_file_flags: winning_flags,
            _reservation: Arc::new(sched_res),
        });

        let fetched_vec_bytes = num_files.saturating_mul(size_of::<RecordBatch>());
        let interleave_bytes = winners_len.saturating_mul(size_of::<(usize, usize)>());
        let gather_concurrency = target_partitions.min(file_tasks.len()).max(1);
        let retain_requests_for_serial_retry = gather_concurrency > 1;
        let active_requests_bytes = if retain_requests_for_serial_retry {
            requests_bytes
        } else {
            drop(requests);
            requests = Vec::new();
            0
        };
        let mut retained_bytes = tasks_bytes
            .saturating_add(fetched_vec_bytes)
            .saturating_add(interleave_bytes)
            .saturating_add(active_requests_bytes);
        phase2_res.sync_exact(retained_bytes)?;

        let opener = spec.phase2_source.create_file_opener(
            Arc::clone(&object_store),
            &spec.phase2_config,
            0,
        )?;
        let phase2_vortex_session = spec.phase2_source.vortex_session().clone();

        let mut fetched_batches: Vec<RecordBatch> = Vec::with_capacity(num_files);
        let mut fetched_vec_cap_bytes = fetched_batches
            .capacity()
            .saturating_mul(size_of::<RecordBatch>());
        if fetched_vec_cap_bytes != fetched_vec_bytes {
            retained_bytes = retained_bytes
                .saturating_sub(fetched_vec_bytes)
                .saturating_add(fetched_vec_cap_bytes);
            phase2_res.sync_exact(retained_bytes)?;
        }
        let mut interleave_idx: Vec<(usize, usize)> = vec![(0, 0); winners_len];

        let mut total_payload_rows_gathered = 0usize;
        let mut worker_reservations: Vec<FusedReservation> = Vec::new();
        if gather_concurrency == 1 {
            for task in file_tasks {
                let rank_bytes = task
                    .row_ranks
                    .capacity()
                    .saturating_mul(size_of::<(u64, usize)>());
                let win_idx = task.win_idx;
                let p2_file = &phase2_handles.winning_files[win_idx];
                if !phase2_handles.opened_file_flags[win_idx].swap(true, AtomicOrdering::AcqRel) {
                    substrate.files_opened.add(1);
                }
                substrate.scans_built.add(1);
                substrate.bytes_read.add(file_scanned_bytes(p2_file));
                let fetched = fetch_phase2_file(
                    &opener,
                    &object_store,
                    &phase2_vortex_session,
                    p2_file,
                    phase2_handles.opened_files[win_idx].as_ref(),
                    task.row_ranks,
                    &spec.output_schema,
                    spec.phase2_col_remap.as_deref(),
                    &spec.phase2_varlen_col_names,
                    phase2_selected_rows_metric.as_ref(),
                    &substrate.files_opened,
                    &mut phase2_res,
                    retained_bytes,
                    &phase2_cancel,
                )
                .await?;
                let Phase2FetchedFile {
                    batches: file_batches,
                    row_ranks,
                    batch_bytes,
                    batches_vec_bytes: file_batches_vec_bytes,
                } = fetched;
                let needed_batches = fetched_batches.len().saturating_add(file_batches.len());
                if needed_batches > fetched_batches.capacity() {
                    let target_cap =
                        needed_batches.max(fetched_batches.capacity().saturating_mul(2));
                    let new_vec_bytes = target_cap.saturating_mul(size_of::<RecordBatch>());
                    let next_retained = retained_bytes
                        .saturating_sub(fetched_vec_cap_bytes)
                        .saturating_add(new_vec_bytes)
                        .saturating_add(batch_bytes)
                        .saturating_add(file_batches_vec_bytes);
                    phase2_res.sync_exact(next_retained)?;
                    fetched_batches.reserve(needed_batches.saturating_sub(fetched_batches.len()));
                    let actual_vec_bytes = fetched_batches
                        .capacity()
                        .saturating_mul(size_of::<RecordBatch>());
                    retained_bytes = retained_bytes
                        .saturating_sub(fetched_vec_cap_bytes)
                        .saturating_add(actual_vec_bytes);
                    fetched_vec_cap_bytes = actual_vec_bytes;
                }
                let mut rank_offset = 0usize;
                for batch in file_batches {
                    let n = batch.num_rows();
                    let batch_idx = fetched_batches.len();
                    for local_row in 0..n {
                        let rank_pos = row_ranks[rank_offset + local_row].1;
                        interleave_idx[rank_pos] = (batch_idx, local_row);
                    }
                    rank_offset = rank_offset.saturating_add(n);
                    total_payload_rows_gathered = total_payload_rows_gathered.saturating_add(n);
                    fetched_batches.push(batch);
                }
                drop(row_ranks);
                retained_bytes = retained_bytes
                    .saturating_sub(rank_bytes)
                    .saturating_add(batch_bytes);
                phase2_res.sync_exact(retained_bytes)?;
            }
            retained_bytes = retained_bytes.saturating_sub(file_tasks_vec_bytes);
            phase2_res.sync_exact(retained_bytes)?;
        } else {
            let shared_slots_bytes =
                num_files.saturating_mul(size_of::<std::sync::Mutex<Option<Phase2FileTask>>>());
            let worker_res_vec_bytes =
                gather_concurrency.saturating_mul(size_of::<FusedReservation>());
            phase2_res.sync_exact(
                retained_bytes
                    .saturating_add(shared_slots_bytes)
                    .saturating_add(worker_res_vec_bytes),
            )?;
            worker_reservations.reserve_exact(gather_concurrency);
            let mut slots = Vec::with_capacity(num_files);
            for task in file_tasks {
                slots.push(std::sync::Mutex::new(Some(task)));
            }
            // Ownership of `file_tasks` moved into `slots`; adjust coordinator
            // charge from `file_tasks_vec_bytes` to `shared_slots_bytes` +
            // `worker_res_vec_bytes`.
            retained_bytes = retained_bytes
                .saturating_sub(file_tasks_vec_bytes)
                .saturating_add(shared_slots_bytes)
                .saturating_add(worker_res_vec_bytes);
            phase2_res.sync_exact(retained_bytes)?;

            let shared_tasks: Arc<Vec<std::sync::Mutex<Option<Phase2FileTask>>>> = Arc::new(slots);
            let p2_cursor = Arc::new(AtomicUsize::new(0));
            let mut p2_join_set = tokio::task::JoinSet::new();
            for _ in 0..gather_concurrency {
                let opener_w = Arc::clone(&opener);
                let store_w = Arc::clone(&object_store);
                let vx_session_w = phase2_vortex_session.clone();
                let handles_w = Arc::clone(&phase2_handles);
                let tasks_w = Arc::clone(&shared_tasks);
                let cursor_w = Arc::clone(&p2_cursor);
                let schema_w = Arc::clone(&spec.output_schema);
                let remap_w = spec.phase2_col_remap.clone();
                let varlen_cols_w = Arc::clone(&spec.phase2_varlen_col_names);
                let selected_metric_w = phase2_selected_rows_metric.clone();
                let substrate_w = substrate.clone();
                let pool_w = Arc::clone(pool);
                let cancel_w = phase2_cancel.clone();
                p2_join_set.spawn(async move {
                    run_phase2_gather_worker(
                        opener_w,
                        store_w,
                        vx_session_w,
                        handles_w,
                        tasks_w,
                        cursor_w,
                        schema_w,
                        remap_w,
                        varlen_cols_w,
                        selected_metric_w,
                        substrate_w,
                        pool_w,
                        cancel_w,
                    )
                    .await
                });
            }

            // Retain each worker's `FusedReservation` inside `worker_reservations`
            // so fetched batch payloads stay continuously charged with zero gap
            // and zero 2x double-charging until `fetched_batches` drops.
            let gather_result: DataFusionResult<()> = async {
                while let Some(joined) = p2_join_set.join_next().await {
                    let (worker_batches, mut worker_retained_bytes, mut worker_res) = joined
                        .map_err(|e| {
                            DataFusionError::Execution(format!(
                                "top-k phase2 gather worker join error: {e}"
                            ))
                        })??;
                    for (file_batches, row_ranks) in worker_batches {
                        let rank_bytes = row_ranks
                            .capacity()
                            .saturating_mul(size_of::<(u64, usize)>());
                        let file_batches_vec_bytes = file_batches
                            .capacity()
                            .saturating_mul(size_of::<RecordBatch>());
                        let needed_batches =
                            fetched_batches.len().saturating_add(file_batches.len());
                        if needed_batches > fetched_batches.capacity() {
                            let target_cap =
                                needed_batches.max(fetched_batches.capacity().saturating_mul(2));
                            let new_vec_bytes = target_cap.saturating_mul(size_of::<RecordBatch>());
                            phase2_res.sync_exact(
                                retained_bytes
                                    .saturating_sub(fetched_vec_cap_bytes)
                                    .saturating_add(new_vec_bytes),
                            )?;
                            fetched_batches
                                .reserve(needed_batches.saturating_sub(fetched_batches.len()));
                            let actual_vec_bytes = fetched_batches
                                .capacity()
                                .saturating_mul(size_of::<RecordBatch>());
                            retained_bytes = retained_bytes
                                .saturating_sub(fetched_vec_cap_bytes)
                                .saturating_add(actual_vec_bytes);
                            fetched_vec_cap_bytes = actual_vec_bytes;
                        }
                        let mut rank_offset = 0usize;
                        for batch in file_batches {
                            let n = batch.num_rows();
                            let batch_idx = fetched_batches.len();
                            for local_row in 0..n {
                                let rank_pos = row_ranks[rank_offset + local_row].1;
                                interleave_idx[rank_pos] = (batch_idx, local_row);
                            }
                            rank_offset = rank_offset.saturating_add(n);
                            total_payload_rows_gathered =
                                total_payload_rows_gathered.saturating_add(n);
                            fetched_batches.push(batch);
                        }
                        drop(row_ranks);
                        worker_retained_bytes = worker_retained_bytes
                            .saturating_sub(rank_bytes)
                            .saturating_sub(file_batches_vec_bytes);
                        retained_bytes = retained_bytes.saturating_sub(rank_bytes);
                        phase2_res.sync_exact(retained_bytes)?;
                    }
                    // `worker_batches` container is now dropped; shrink `worker_res`
                    // to the exact retained payload bytes of its fetched batches.
                    worker_res.sync_exact(worker_retained_bytes)?;
                    worker_reservations.push(worker_res);
                }
                Ok(())
            }
            .await;
            if let Err(err) = gather_result {
                phase2_cancel.cancel();
                abort_and_drain_join_set(&mut p2_join_set).await;
                let can_retry_serial =
                    matches!(
                        err,
                        DataFusionError::ResourcesExhausted(ref msg)
                            if !msg.contains("lacks exact UncompressedSizeInBytes")
                    ) && attempt_cancel.as_ref().is_none_or(|t| !t.is_cancelled());
                if !can_retry_serial {
                    return Err(err);
                }
                // Concurrent whole-file Phase-2 footer pre-admission exceeded
                // the query memory ceiling across `gather_concurrency` parallel
                // files (e.g. wide `SELECT *` touching many large files). Drop
                // all parallel state and retry serially (one file pre-admitted
                // and shrunk to actual selected-row bytes at a time) under the
                // exact same strict `UncompressedSizeInBytes` upper bound.
                drop(shared_tasks);
                fetched_batches.clear();
                worker_reservations.clear();
                total_payload_rows_gathered = 0;
                interleave_idx.fill((0, 0));

                let serial_cancel = attempt_cancel
                    .as_ref()
                    .map_or_else(CancellationToken::new, CancellationToken::child_token);
                let _serial_cancel_guard = CancelOnDropGuard(serial_cancel.clone());
                crate::oracle::vortex_scan::bind_source_attempt_context(
                    &spec.phase2_source,
                    Some(serial_cancel.clone()),
                    Some(Arc::clone(pool)),
                );

                retained_bytes = tasks_bytes
                    .saturating_add(fetched_vec_cap_bytes)
                    .saturating_add(interleave_bytes)
                    .saturating_add(active_requests_bytes);
                phase2_res.sync_exact(retained_bytes)?;
                let mut serial_tasks: Vec<Phase2FileTask> = Vec::with_capacity(num_files);
                let mut s_pos = 0usize;
                let mut win_idx = 0usize;
                while s_pos < requests.len() {
                    let file_idx = requests[s_pos].0;
                    let start = s_pos;
                    while s_pos < requests.len() && requests[s_pos].0 == file_idx {
                        s_pos += 1;
                    }
                    let mut row_ranks = Vec::with_capacity(s_pos - start);
                    for &(_, row_idx, rank_pos) in &requests[start..s_pos] {
                        row_ranks.push((row_idx, rank_pos));
                    }
                    serial_tasks.push(Phase2FileTask { win_idx, row_ranks });
                    win_idx = win_idx.saturating_add(1);
                }
                drop(requests);
                retained_bytes = retained_bytes.saturating_sub(active_requests_bytes);
                phase2_res.sync_exact(retained_bytes)?;

                for task in serial_tasks {
                    let rank_bytes =
                        task.row_ranks
                            .capacity()
                            .saturating_mul(size_of::<(u64, usize)>());
                    let win_idx = task.win_idx;
                    let p2_file = &phase2_handles.winning_files[win_idx];
                    if !phase2_handles.opened_file_flags[win_idx].swap(true, AtomicOrdering::AcqRel)
                    {
                        substrate.files_opened.add(1);
                    }
                    substrate.scans_built.add(1);
                    substrate.bytes_read.add(file_scanned_bytes(p2_file));
                    let fetched = fetch_phase2_file(
                        &opener,
                        &object_store,
                        &phase2_vortex_session,
                        p2_file,
                        phase2_handles.opened_files[win_idx].as_ref(),
                        task.row_ranks,
                        &spec.output_schema,
                        spec.phase2_col_remap.as_deref(),
                        &spec.phase2_varlen_col_names,
                        phase2_selected_rows_metric.as_ref(),
                        &substrate.files_opened,
                        &mut phase2_res,
                        retained_bytes,
                        &serial_cancel,
                    )
                    .await?;
                    let Phase2FetchedFile {
                        batches: file_batches,
                        row_ranks,
                        batch_bytes,
                        batches_vec_bytes: file_batches_vec_bytes,
                    } = fetched;
                    let needed_batches = fetched_batches.len().saturating_add(file_batches.len());
                    if needed_batches > fetched_batches.capacity() {
                        let target_cap =
                            needed_batches.max(fetched_batches.capacity().saturating_mul(2));
                        let new_vec_bytes = target_cap.saturating_mul(size_of::<RecordBatch>());
                        phase2_res.sync_exact(
                            retained_bytes
                                .saturating_sub(fetched_vec_cap_bytes)
                                .saturating_add(new_vec_bytes)
                                .saturating_add(batch_bytes)
                                .saturating_add(file_batches_vec_bytes),
                        )?;
                        fetched_batches
                            .reserve(needed_batches.saturating_sub(fetched_batches.len()));
                        let actual_vec_bytes = fetched_batches
                            .capacity()
                            .saturating_mul(size_of::<RecordBatch>());
                        retained_bytes = retained_bytes
                            .saturating_sub(fetched_vec_cap_bytes)
                            .saturating_add(actual_vec_bytes);
                        fetched_vec_cap_bytes = actual_vec_bytes;
                    }
                    let mut rank_offset = 0usize;
                    for batch in file_batches {
                        let n = batch.num_rows();
                        let batch_idx = fetched_batches.len();
                        for local_row in 0..n {
                            let rank_pos = row_ranks[rank_offset + local_row].1;
                            interleave_idx[rank_pos] = (batch_idx, local_row);
                        }
                        rank_offset = rank_offset.saturating_add(n);
                        total_payload_rows_gathered = total_payload_rows_gathered.saturating_add(n);
                        fetched_batches.push(batch);
                    }
                    drop(row_ranks);
                    retained_bytes = retained_bytes
                        .saturating_sub(rank_bytes)
                        .saturating_add(batch_bytes);
                    phase2_res.sync_exact(retained_bytes)?;
                }
                retained_bytes = retained_bytes.saturating_sub(file_tasks_vec_bytes);
                phase2_res.sync_exact(retained_bytes)?;
            } else {
                drop(shared_tasks);
                drop(requests);
                retained_bytes = retained_bytes
                    .saturating_sub(shared_slots_bytes)
                    .saturating_sub(active_requests_bytes);
                phase2_res.sync_exact(retained_bytes)?;
            }
        }
        drop(phase2_handles);

        if let Some(counter) = payload_rows_metric {
            counter.add(total_payload_rows_gathered);
        }

        // Fast path: when all winners came from a single batch already in exact
        // output rank order, avoid `interleave_record_batch` copy and 2x peak memory.
        let single_identity = fetched_batches.len() == 1
            && interleave_idx
                .iter()
                .enumerate()
                .all(|(i, &(b, r))| b == 0 && r == i);
        if single_identity {
            let interleaved = fetched_batches.pop().expect("single fetched batch");
            drop(fetched_batches);
            drop(interleave_idx);
            let result = if let Some(remap) = &spec.phase2_col_remap {
                let cols: Vec<ArrayRef> = remap
                    .iter()
                    .map(|&idx| Arc::clone(interleaved.column(idx)))
                    .collect();
                RecordBatch::try_new(Arc::clone(&spec.output_schema), cols)
                    .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?
            } else {
                interleaved
            };
            if let Some(mut out_res) = worker_reservations.pop() {
                drop(worker_reservations);
                drop(phase2_res);
                out_res.sync_exact(result.get_array_memory_size())?;
                return Ok((result, Some(out_res)));
            }
            phase2_res.sync_exact(result.get_array_memory_size())?;
            return Ok((result, Some(phase2_res)));
        }

        // Pre-charge peak memory for `batch_refs` and interleaved output
        // alongside `fetched_batches` (whose bytes are held in `phase2_res`
        // for `gather_concurrency == 1` or in `worker_reservations` for
        // `gather_concurrency > 1`).
        let total_fetched_bytes: usize = fetched_batches
            .iter()
            .map(RecordBatch::get_array_memory_size)
            .sum();
        let batch_refs_bytes = fetched_batches
            .len()
            .saturating_mul(size_of::<&RecordBatch>());
        phase2_res.sync_exact(
            retained_bytes
                .saturating_add(total_fetched_bytes)
                .saturating_add(batch_refs_bytes),
        )?;
        let batch_refs: Vec<&RecordBatch> = fetched_batches.iter().collect();
        let interleaved = interleave_record_batch(&batch_refs, &interleave_idx)?;
        drop(fetched_batches);
        drop(worker_reservations);
        drop(interleave_idx);
        let result = if let Some(remap) = &spec.phase2_col_remap {
            let cols: Vec<ArrayRef> = remap
                .iter()
                .map(|&idx| Arc::clone(interleaved.column(idx)))
                .collect();
            RecordBatch::try_new(Arc::clone(&spec.output_schema), cols)
                .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?
        } else {
            interleaved
        };
        phase2_res.sync_exact(result.get_array_memory_size())?;
        Ok((result, Some(phase2_res)))
    }
}

include!("top_k_scan/planning.rs");

include!("top_k_scan/zoned.rs");

include!("top_k_scan/gather.rs");

include!("top_k_scan/scan.rs");

include!("top_k_scan/candidates.rs");

impl Debug for VortexTopKScanExec {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VortexTopKScanExec")
            .field("skip", &self.spec.skip)
            .field("fetch", &self.spec.fetch)
            .field("sort_exprs", &self.spec.sort_exprs)
            .field("skip_phase2", &self.spec.direct_emit_map.is_some())
            .finish_non_exhaustive()
    }
}

impl DisplayAs for VortexTopKScanExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "VortexTopKScanExec: skip={}, fetch={}, sort=[{}], skip_phase2={}",
            self.spec.skip,
            self.spec.fetch,
            self.spec.sort_exprs,
            self.spec.direct_emit_map.is_some()
        )
    }
}

impl Display for VortexTopKScanExec {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.fmt_as(DisplayFormatType::Default, f)
    }
}

impl ExecutionPlan for VortexTopKScanExec {
    fn name(&self) -> &'static str {
        "VortexTopKScanExec"
    }

    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.spec.output_schema)
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        self.metric_topology_child.as_ref().into_iter().collect()
    }

    fn metrics(&self) -> Option<MetricsSet> {
        Some(self.metrics.clone_inner())
    }

    fn apply_expressions(
        &self,
        f: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> DataFusionResult<TreeNodeRecursion>,
    ) -> DataFusionResult<TreeNodeRecursion> {
        if let Some(ord) = &self.spec.output_ordering {
            for se in ord {
                if f(&se.expr)? == TreeNodeRecursion::Stop {
                    return Ok(TreeNodeRecursion::Stop);
                }
            }
        }
        Ok(TreeNodeRecursion::Continue)
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        let metric_topology_child = match (self.metric_topology_child.is_some(), children.len()) {
            (false, 0) => None,
            (true, 1) => Some(children.into_iter().next().expect("length checked to be 1")),
            (expected_child, actual) => {
                let expected = usize::from(expected_child);
                return Err(DataFusionError::Plan(format!(
                    "VortexTopKScanExec expects {expected} children, got {actual}"
                )));
            }
        };
        Ok(Arc::new(Self {
            spec: Arc::clone(&self.spec),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child,
            #[cfg(test)]
            phase2_started: Arc::clone(&self.phase2_started),
        }))
    }

    fn reset_state(self: Arc<Self>) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self {
            spec: Arc::clone(&self.spec),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: self.metric_topology_child.clone(),
            #[cfg(test)]
            phase2_started: Arc::new(AtomicBool::new(false)),
        }))
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> DataFusionResult<SendableRecordBatchStream> {
        let partition_count = self.properties.partitioning.partition_count();
        if partition >= partition_count {
            return Err(DataFusionError::Execution(format!(
                "VortexTopKScanExec partition {partition} out of bounds for {partition_count} partitions"
            )));
        }
        let schema = Arc::clone(&self.spec.output_schema);
        if partition > 0 {
            return Ok(Box::pin(RetainedBatchStream::empty(schema)));
        }
        let spec = Arc::clone(&self.spec);
        let metrics = self.metrics.clone();
        #[cfg(test)]
        let phase2_started = Arc::clone(&self.phase2_started);
        let fut = async move {
            Self::run_top_k(
                spec,
                context,
                metrics,
                #[cfg(test)]
                phase2_started,
            )
            .await
        };
        Ok(Box::pin(RetainedBatchStream::from_single_optional(
            schema, fut,
        )))
    }
}

#[cfg(test)]
mod tests;
