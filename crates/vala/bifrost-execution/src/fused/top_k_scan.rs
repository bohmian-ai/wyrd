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
use std::cmp::{Ordering, Reverse};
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
    CancelOnDropGuard, FusedReservation, RetainedBatchStream, RetainedBatches,
    abort_and_drain_join_set,
};
use super::work_diagnostics_enabled;
use crate::diagnostics::{
    BYTES_READ_METRIC, DECODE_NS_METRIC, FILES_OPENED_METRIC, GENERIC_DECODE_SPANS_METRIC,
    SCAN_SCHEDULE_NS_METRIC, SCANS_BUILT_METRIC, SEGMENTS_SCANNED_METRIC,
};
use crate::storage::file_cache::{
    ChargedEntry, FlatDict, GranuleStats, PreparedFileIndex, RetainedFlatDict, StatScalar,
    UncachedFlatDictReservation,
};
use crate::storage::{CachedDecodedVarBinView, DecodedOnPairCache};
use crate::vortex_scan::dict_eval::{COMPACT_NULL_ID, CacheMap, DictFlight, optional_cache};
use crate::vortex_scan::morsel::{MorselScheduler, file_scanned_bytes};
use crate::vortex_scan::prepared_lanes::df_vortex_err;
use crate::vortex_scan::vector::{
    DecodedEntries, DecodedSegment, DictCodes, DictValuesCache, VortexColumn, peel_scan_batch,
    read_arrow_bytes, read_f64_col_row, read_i64_col_row, read_u64_col_row, resolve_u64_segment,
};

/// Maximum `skip + fetch` eligible for 2-phase late-materialization [`VortexTopKScanExec`].
pub const MAX_TOP_K_SCAN_FETCH: usize = 10_000;

pub(crate) use crate::diagnostics::TOPK_PAYLOAD_ROWS_GATHERED_METRIC;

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

include!("top_k_scan/row_filter.rs");

include!("top_k_scan/deferred_heads.rs");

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
pub(super) struct TopKMorsel {
    /// File group index in `FileScanConfig::file_groups`.
    pub(super) group_idx: usize,
    /// Original `PartitionedFile` (preserving `range`, `VortexAccessPlan`, and optional `PartSortEvidence`).
    pub(super) file: PartitionedFile,
    /// Deduplicated index into `unique_files` for Phase 2 late materialization.
    pub(super) file_idx: u32,
    /// Exact granule statistics when this morsel represents one scheduled
    /// Option-A ZoneWalk granule slice.
    pub(super) granule_stats: Option<GranuleStats>,
    /// `true` when this morsel belongs to the monotonically ordered Option-A
    /// ZoneWalk suffix (exact `best_possible` bound present), allowing
    /// early-stop termination of all subsequent claims once pruned.
    pub(super) ordered_prunable: bool,
    /// Number of underlying granules coalesced into this morsel (for exact
    /// pruned-granule diagnostics).
    pub(super) granule_count: usize,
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
    /// Dictionary-head work counters of this execution's workers.
    #[cfg(test)]
    head_work: Arc<DictHeadWork>,
}

impl TopKScanSpec {
    /// Total rows retained by the Phase 1 Top-K heaps (`skip + fetch`).
    #[inline]
    const fn heap_limit(&self) -> usize {
        self.skip.saturating_add(self.fetch)
    }
}

/// General 2-phase late-materialization Top-K scan operator over Vortex files.
pub struct VortexTopKScanExec {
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
    pub fn phase1_vortex_source(&self) -> &VortexSource {
        &self.spec.phase1_source
    }

    /// Returns this operator's live [`ExecutionPlanMetricsSet`] so query-level
    /// scan statistics can observe its emitted `output_rows` after execution.
    #[inline]
    #[must_use]
    pub const fn metrics_set(&self) -> &ExecutionPlanMetricsSet {
        &self.metrics
    }

    /// Reports whether this operator selects the specialized single-sort
    /// deferred-payload Q23 late-materialization branch.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn uses_q23_late_mat(&self) -> bool {
        resolve_q23_payload_plan(&self.spec).is_some()
    }

    /// Test-only forwarding constructor exposing [`Self::try_new`] to downstream
    /// Oracle execution tests without altering production fusion planning.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn try_new_for_test(
        sort_exprs: LexOrdering,
        skip: usize,
        fetch: usize,
        file_scan_config: FileScanConfig,
        vortex_source: VortexSource,
        scan_schema: SchemaRef,
        output_projection: Option<(SchemaRef, Vec<usize>)>,
    ) -> Option<Self> {
        Self::try_new(
            sort_exprs,
            skip,
            fetch,
            file_scan_config,
            vortex_source,
            scan_schema,
            output_projection,
        )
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
    pub fn rebind_vortex_sources(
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
    /// Dynamic filters the replaced `SortExec` pushed into `vortex_source` are
    /// dropped ([`without_orphaned_dynamic_filters`]): nothing updates them
    /// once this exec takes its place.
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
        let vortex_source = without_orphaned_dynamic_filters(vortex_source);
        let mut file_scan_config = file_scan_config;
        file_scan_config.file_source = Arc::new(vortex_source.clone());
        if heap_limit > MAX_TOP_K_SCAN_FETCH
            || !file_scan_config.table_partition_cols().is_empty()
            || sort_exprs.is_empty()
        {
            return None;
        }

        let has_folded_projection = output_projection.is_some();
        let (output_schema, output_col_indices) =
            resolve_top_k_output_projection(&scan_schema, output_projection)?;
        let narrow = extract_narrow_sort_columns(&sort_exprs, &scan_schema)?;
        let leading_field_id = scan_schema
            .fields()
            .get(narrow.sort_scan_indices[0])
            .and_then(|f| f.metadata().get("PARQUET:field_id"))
            .and_then(|raw| raw.parse::<u32>().ok());
        let leading_col_name = scan_schema
            .field(narrow.sort_scan_indices[0])
            .name()
            .clone();
        let direct_emit_map =
            derive_direct_emit_map(&output_col_indices, &narrow.sort_scan_indices);

        let (phase1_source, phase1_config) = build_phase1_projection_source(
            &vortex_source,
            &file_scan_config,
            &scan_schema,
            &narrow.narrow_scan_cols,
            direct_emit_map.is_none(),
        )?;
        let (phase2_source, phase2_config, phase2_col_remap, phase2_varlen_col_names) =
            build_phase2_projection_source(
                vortex_source,
                &file_scan_config,
                &scan_schema,
                &output_col_indices,
                has_folded_projection && direct_emit_map.is_none(),
            )?;

        let output_ordering = derive_top_k_output_ordering(
            &sort_exprs,
            &narrow.sort_scan_indices,
            &output_schema,
            &output_col_indices,
            has_folded_projection,
        );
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
            sort_options: Arc::from(narrow.sort_options),
            sort_narrow_indices: narrow.sort_narrow_indices,
            narrow_types: narrow.narrow_types,
            leading_field_id,
            leading_col_name,
            direct_emit_map,
            skip,
            fetch,
            #[cfg(test)]
            head_work: Arc::default(),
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
    pub fn file_scan_config(&self) -> &FileScanConfig {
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
    ) -> DataFusionResult<RetainedBatches> {
        let run_metrics = TopKRunMetrics::new(&metrics);
        if spec.fetch == 0 {
            return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
        }

        let pool = context.memory_pool();
        let (
            attempt_cancel,
            worker_cancel,
            _worker_cancel_guard,
            phase2_cancel,
            _phase2_cancel_guard,
        ) = bind_top_k_cancellation_tokens(&spec, &context, pool);
        let decoded_onpair_cache = context
            .session_config()
            .get_extension::<DecodedOnPairCache>();
        let object_store = context
            .runtime_env()
            .object_store(&spec.file_scan_config.object_store_url)?;
        let target_partitions = context.session_config().target_partitions().max(1);

        let Some(mut schedule) = build_top_k_schedule(
            &spec,
            &object_store,
            pool,
            target_partitions,
            &run_metrics,
            &worker_cancel,
        )
        .await?
        else {
            return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
        };

        if let Some(retained) = whole_dict_heads::try_execute_whole_dict_heads(
            &spec,
            &mut schedule,
            (pool, target_partitions, &worker_cancel),
            &run_metrics,
        )
        .await?
        {
            drop(schedule);
            return Ok(retained);
        }

        let (all_winners, global_res) = execute_phase1_scan(
            &spec,
            &mut schedule,
            (
                &object_store,
                pool,
                target_partitions,
                decoded_onpair_cache,
                worker_cancel,
            ),
            &run_metrics,
        )
        .await?;
        if all_winners.len() <= spec.skip {
            run_metrics.record_v2_settled(0);
            return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
        }

        if let Some(direct_map) = &spec.direct_emit_map {
            drop(schedule);
            let emitted_count = all_winners.len().saturating_sub(spec.skip);
            let retained = emit_direct_winners_in_batches(
                &all_winners[spec.skip..],
                direct_map,
                &spec.output_schema,
                pool,
            )?;
            run_metrics.record_v2_settled(emitted_count);
            drop(all_winners);
            drop(global_res);
            return Ok(retained);
        }

        #[cfg(test)]
        phase2_started.store(true, AtomicOrdering::Release);
        execute_phase2_payload_gather(
            &spec,
            all_winners,
            global_res,
            (
                schedule.unique_files,
                schedule.opened_files,
                schedule.opened_file_flags,
                schedule.retained_file_handles_bytes,
                schedule.sched_res,
            ),
            (
                &object_store,
                pool,
                target_partitions,
                attempt_cancel.as_ref(),
                phase2_cancel,
            ),
            &run_metrics,
        )
        .await
    }
}

/// Deduplicated narrow sort-column metadata derived during [`VortexTopKScanExec::try_new`].
struct NarrowSortColumns {
    /// Deduplicated scan-schema column indices required for Phase 1 sorting.
    narrow_scan_cols: Vec<usize>,
    /// Data types of `narrow_scan_cols`.
    narrow_types: Vec<DataType>,
    /// Mapping from each sort expression position to its index in `narrow_scan_cols`.
    sort_narrow_indices: Vec<usize>,
    /// Per-sort-expression [`SortOptions`].
    sort_options: Vec<SortOptions>,
    /// Per-sort-expression scan-schema column indices.
    sort_scan_indices: Vec<usize>,
}

/// Validates and resolves the optional folded output projection against `scan_schema`.
fn resolve_top_k_output_projection(
    scan_schema: &SchemaRef,
    output_projection: Option<(SchemaRef, Vec<usize>)>,
) -> Option<(SchemaRef, Vec<usize>)> {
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
        Some((out_schema, indices))
    } else {
        let indices = (0..scan_schema.fields().len()).collect();
        Some((Arc::clone(scan_schema), indices))
    }
}

/// Extracts and deduplicates narrow Phase 1 sort columns from `sort_exprs`.
fn extract_narrow_sort_columns(
    sort_exprs: &LexOrdering,
    scan_schema: &SchemaRef,
) -> Option<NarrowSortColumns> {
    let mut narrow_scan_cols: Vec<usize> = Vec::with_capacity(sort_exprs.len());
    let mut narrow_types: Vec<DataType> = Vec::with_capacity(sort_exprs.len());
    let mut sort_narrow_indices: Vec<usize> = Vec::with_capacity(sort_exprs.len());
    let mut sort_options: Vec<SortOptions> = Vec::with_capacity(sort_exprs.len());
    let mut sort_scan_indices: Vec<usize> = Vec::with_capacity(sort_exprs.len());
    for se in sort_exprs {
        let col = (se.expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
        let scan_idx = col.index();
        let field = scan_schema.fields().get(scan_idx)?;
        let dt = field.data_type();
        if !is_supported_sort_type(dt) {
            return None;
        }
        let narrow_idx = if let Some(pos) = narrow_scan_cols.iter().position(|&c| c == scan_idx) {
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
    Some(NarrowSortColumns {
        narrow_scan_cols,
        narrow_types,
        sort_narrow_indices,
        sort_options,
        sort_scan_indices,
    })
}

/// Returns `Some(map)` when every output column is covered by a sort key so
/// Phase 2 late materialization can be skipped completely.
fn derive_direct_emit_map(
    output_col_indices: &[usize],
    sort_scan_indices: &[usize],
) -> Option<Vec<usize>> {
    let mut direct_map = Vec::with_capacity(output_col_indices.len());
    for &scan_idx in output_col_indices {
        let sort_pos = sort_scan_indices.iter().position(|&s| s == scan_idx)?;
        direct_map.push(sort_pos);
    }
    Some(direct_map)
}

/// Builds the narrow Phase 1 [`VortexSource`] and [`FileScanConfig`] with
/// optional trailing `row_index()` projection.
fn build_phase1_projection_source(
    vortex_source: &VortexSource,
    file_scan_config: &FileScanConfig,
    scan_schema: &SchemaRef,
    narrow_scan_cols: &[usize],
    include_row_index: bool,
) -> Option<(VortexSource, FileScanConfig)> {
    let mut proj_exprs: Vec<ProjectionExpr> =
        Vec::with_capacity(narrow_scan_cols.len() + usize::from(include_row_index));
    for &scan_idx in narrow_scan_cols {
        let field = scan_schema.field(scan_idx);
        proj_exprs.push(ProjectionExpr::new(
            Arc::new(Column::new(field.name(), scan_idx)),
            field.name().clone(),
        ));
    }
    if include_row_index {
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
    Some((phase1_source, phase1_config))
}

/// Returns `true` when `dt` is variable-length or nested and requires footer
/// `UncompressedSizeInBytes` pre-admission in Phase 2.
fn is_phase2_varlen_or_nested(dt: &DataType) -> bool {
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
}

/// Phase 2 [`VortexSource`], [`FileScanConfig`], optional folded-projection
/// remap, and projected variable-length column names.
type Phase2ProjectionSpec = (
    VortexSource,
    FileScanConfig,
    Option<Vec<usize>>,
    Arc<[String]>,
);

/// Builds the predicate-free Phase 2 [`VortexSource`], [`FileScanConfig`],
/// optional folded-projection remap, and projected variable-length column list.
fn build_phase2_projection_source(
    vortex_source: VortexSource,
    file_scan_config: &FileScanConfig,
    scan_schema: &SchemaRef,
    output_col_indices: &[usize],
    fold_projection: bool,
) -> Option<Phase2ProjectionSpec> {
    let base_phase2_source = vortex_source.without_predicates();
    // Phase-2 footer pre-admission looks up variable-length/nested column names
    // in the physical Vortex file footer. Decline fusion when `DataSourceExec`
    // carries pushed computed expressions or renamed scan outputs (including a
    // pushed expression aliased to an existing physical column name, e.g.
    // `to_char(window_start, '%H:%M') AS verdict`) rather than direct physical
    // column projections matching `file_schema`.
    let file_schema = file_scan_config.file_schema();
    if let Some(pushed_proj) =
        datafusion::datasource::physical_plan::FileSource::projection(&base_phase2_source)
    {
        let proj_exprs: Vec<_> = pushed_proj.iter().collect();
        let all_direct_physical = output_col_indices.iter().all(|&scan_idx| {
            let Some(pexpr) = proj_exprs.get(scan_idx) else {
                return false;
            };
            let Some(col) = (pexpr.expr.as_ref() as &dyn std::any::Any)
                .downcast_ref::<datafusion::physical_expr::expressions::Column>()
            else {
                return false;
            };
            file_schema.fields().get(col.index()).is_some_and(|phys| {
                phys.name() == col.name()
                    && phys.name() == &pexpr.alias
                    && scan_schema
                        .fields()
                        .get(scan_idx)
                        .is_some_and(|scan_field| scan_field.name() == phys.name())
            })
        });
        if !all_direct_physical {
            return None;
        }
    } else if !output_col_indices.iter().all(|&scan_idx| {
        scan_schema
            .fields()
            .get(scan_idx)
            .is_some_and(|field| file_schema.index_of(field.name()).is_ok())
    }) {
        return None;
    }
    if !fold_projection {
        let varlen_names: Vec<String> = output_col_indices
            .iter()
            .filter_map(|&scan_idx| {
                let field = scan_schema.field(scan_idx);
                is_phase2_varlen_or_nested(field.data_type()).then(|| field.name().clone())
            })
            .collect();
        let mut p2_config = file_scan_config.clone();
        p2_config.file_source = Arc::new(base_phase2_source.clone());
        return Some((
            base_phase2_source,
            p2_config,
            None,
            Arc::<[String]>::from(varlen_names),
        ));
    }
    let mut unique_out_scan_cols: Vec<usize> = Vec::with_capacity(output_col_indices.len());
    let mut remap: Vec<usize> = Vec::with_capacity(output_col_indices.len());
    for &scan_idx in output_col_indices {
        let pos = if let Some(existing) = unique_out_scan_cols.iter().position(|&c| c == scan_idx) {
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
            is_phase2_varlen_or_nested(field.data_type()).then(|| field.name().clone())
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
    Some((
        p2_source,
        p2_config,
        Some(remap),
        Arc::<[String]>::from(varlen_names),
    ))
}

/// Preserves only the leading prefix of `sort_exprs` still present in `output_schema`.
fn derive_top_k_output_ordering(
    sort_exprs: &LexOrdering,
    sort_scan_indices: &[usize],
    output_schema: &SchemaRef,
    output_col_indices: &[usize],
    has_folded_projection: bool,
) -> Option<LexOrdering> {
    if !has_folded_projection {
        return Some(sort_exprs.clone());
    }
    let mut remapped_sort = Vec::with_capacity(sort_exprs.len());
    for (se, &scan_idx) in sort_exprs.iter().zip(sort_scan_indices) {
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
}

include!("top_k_scan/execution.rs");

include!("top_k_scan/planning.rs");

include!("top_k_scan/zoned.rs");

include!("top_k_scan/gather.rs");

include!("top_k_scan/scan.rs");

include!("top_k_scan/candidates.rs");

#[path = "top_k_scan/whole_dict_heads.rs"]
mod whole_dict_heads;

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
    fn fmt_as(&self, t: DisplayFormatType, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "VortexTopKScanExec: skip={}, fetch={}, sort=[{}], skip_phase2={}",
            self.spec.skip,
            self.spec.fetch,
            self.spec.sort_exprs,
            self.spec.direct_emit_map.is_some()
        )?;
        self.spec.phase1_source.fmt_extra(t, f)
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
        Ok(Box::pin(RetainedBatchStream::new(schema, fut)))
    }
}

#[cfg(test)]
mod tests;
