//! [`FusedDistinctRidersExec`]: fused physical aggregate operator for exact
//! `COUNT(DISTINCT)` combined with ordinary aggregate riders (`SUM`,
//! `COUNT(*)`, `COUNT(col)`, `AVG`, `MIN`, `MAX`) over [`VortexSource`].
//!
//! Each execution owns fresh [`FusedDistinctAggregator`] state governed by the
//! query's [`datafusion::execution::memory_pool::MemoryPool`]. When
//! [`super::work_diagnostics_enabled`] is `false`, zero work-diagnostic counter
//! state is allocated or registered on the operator's `MetricsSet`.

#[cfg(test)]
use std::cell::Cell;
use std::fmt::{self, Debug, Formatter};
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};

use arrow::array::{Array as _, ArrayRef, RecordBatch, StructArray, new_null_array};
use arrow::datatypes::{DataType, Field, SchemaRef};
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::{FileGroup, FileScanConfig};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::TaskContext;
use datafusion::physical_expr::EquivalenceProperties;
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::metrics::{
    BaselineMetrics, ExecutionPlanMetricsSet, MetricBuilder, MetricsSet,
};
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
    SendableRecordBatchStream,
};
use futures_util::StreamExt as _;
use object_store::ObjectStore;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::chunked::ChunkedArrayExt as _;
use vortex::array::arrays::dict::{DictArrayExt as _, DictArraySlotsExt as _};
use vortex::array::arrays::extension::ExtensionArrayExt as _;
use vortex::array::arrays::filter::FilterArraySlotsExt as _;
use vortex::array::arrays::slice::SliceArraySlotsExt as _;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
use vortex::array::arrays::{
    Chunked, Constant, Dict, Extension, Filter, Primitive, PrimitiveArray, Slice,
    Struct as VortexStruct, StructArray as VortexStructArray, VarBin, VarBinView, VarBinViewArray,
};
use vortex::array::validity::Validity;
use vortex::array::{
    ArrayRef as VortexArrayRef, ArrayView, ExecutionCtx, IntoArray as _, MaskFuture,
    VortexSessionExecute as _,
};
use vortex::arrow::ExecuteArrowExt as _;
use vortex::dtype::{DType, PType};
use vortex::encodings::fastlanes::{
    BitPacked, BitPackedArrayExt as _, BitWidthsView, Delta, DeltaArraySlotsExt as _,
    FL_CHUNK_SIZE, FastLanesChunkUnpack, FoR, FoRArrayExt as _, FoRArraySlotsExt as _,
    FoRReferences, PreparedPrimitive, PrimitiveTileScratch, RLE, RLEArraySlotsExt as _,
};
use vortex::encodings::fsst::{FSST, FSSTArraySlotsExt as _};
use vortex::expr::root as vortex_root;
use vortex::layout::layouts::chunked::Chunked as ChunkedLayout;
use vortex::layout::layouts::dict::{
    Dict as DictLayoutTag, FrontCodedDictSession, decode_front_coded_utf8_default,
};
use vortex::layout::layouts::struct_::Struct as StructLayoutTag;
use vortex::layout::layouts::zoned::Zoned as ZonedLayoutTag;
use vortex::layout::{LayoutReaderContext, LayoutRef};
use vortex::mask::Mask;
use vortex::session::{SessionExt as _, VortexSession};
use vortex_datafusion::{VortexAccessPlan, VortexScanBatch, VortexSource};
use vortex_onpair::{OnPair, OnPairArraySlotsExt as _};

use crate::oracle::profile::{
    BYTES_READ_METRIC, DICT_SLICES_MATERIALIZED_METRIC, FILES_OPENED_METRIC,
    FULL_STRING_FALLBACK_ROWS_METRIC, GENERIC_DECODE_SPANS_METRIC, HASHES_COMPUTED_METRIC,
    INGEST_NS_METRIC, MERGE_NS_METRIC, SCANS_BUILT_METRIC, SEGMENTS_SCANNED_METRIC,
};
use crate::oracle::vortex_engine::morsel::{Morsel, MorselScheduler, file_scanned_bytes};
use crate::oracle::vortex_engine::vector::{
    peel_chunked_and_slice, slice_validity, unwrap_prim_extension, unwrap_shared,
};
use crate::storage::CachedDecodedVarBinView;
use crate::storage::file_cache::{
    RetainedFlatDict, extract_retained_flat_dict, extract_retained_flat_dict_any,
};

#[cfg(test)]
use super::distinct::DistinctMetricsSnapshot;
use super::distinct::{
    DistinctExecutionMetrics, DistinctTopKSpec, DistinctValKind, FUSED_DISTINCT_RIDER_ROWS_METRIC,
    FusedDistinctAggregator, FusedDistinctSpec, MergeParallelConfig, TileColumn,
    merge_workers_parallel, merge_workers_parallel_with_metrics,
};
use super::memory::{
    CancelOnDropGuard, FusedReservation, RetainedBatchStream, abort_and_drain_join_set,
};
use super::scan::{MIN_SCRATCH_RESERVATION_BYTES, reserve_high_water};
use super::spec::AggregateOutputMode;
use super::work_diagnostics_enabled;

/// Metric name for proven full-dictionary domains admitted onto cached
/// [`crate::oracle::fused::merge::owner_runs::DictOwnerRuns`] handles.
pub(crate) const FULL_DICT_OWNER_RUN_HITS_METRIC: &str = "wyrd_full_dict_owner_run_hits";

/// Metric name for rows whose dictionary codes or raw byte values were visited
/// on the per-row global bytes distinct fallback path.
pub(crate) const ROW_CODE_VISITS_METRIC: &str = "wyrd_row_code_visits";

/// Metric name for query-arena bytes copied/allocated on global bytes distinct
/// fallback paths (zero when every slice uses cached dictionary owner runs).
pub(crate) const ARENA_COPIED_BYTES_METRIC: &str = "wyrd_arena_copied_bytes";

/// Metric name for global bytes distinct tiles/batches that fell back to
/// per-row code or raw byte ingestion instead of full-dictionary owner runs.
pub(crate) const FALLBACK_HITS_METRIC: &str = "wyrd_distinct_fallback_hits";

/// Immutable physical specification of one [`FusedDistinctRidersExec`].
#[derive(Clone)]
pub(crate) struct FusedDistinctRidersSpec {
    /// Underlying DataFusion file scan configuration.
    pub(crate) file_scan_config: FileScanConfig,
    /// Underlying Vortex file source carrying session, caches, and predicate.
    pub(crate) vortex_source: Arc<VortexSource>,
    /// Raw Arrow schema emitted by [`Self::vortex_source`].
    pub(crate) raw_schema: SchemaRef,
    /// Fused distinct + ordinary rider column specification indexed into [`Self::raw_schema`].
    pub(crate) distinct_spec: FusedDistinctSpec,
    /// Maps each column position in [`Self::output_schema`] to the column index
    /// in the batch emitted by [`FusedDistinctAggregator`].
    pub(crate) output_col_remap: Vec<usize>,
    /// Per-rider flag (parallel to `distinct_spec.riders`) indicating whether an
    /// empty global aggregate must emit SQL `NULL` instead of `0` (used for
    /// two-level `SUM(COUNT(...))` where outer SQL `SUM` is `NULL` on empty
    /// input).
    pub(crate) rider_empty_is_null: Vec<bool>,
    /// Exact Arrow output schema emitted by this operator.
    pub(crate) output_schema: SchemaRef,
    /// Whether [`Self::vortex_source`] carries a pushed-down filter predicate.
    pub(crate) has_filter: bool,
}

/// Query-local test probe recording spawned worker count and genuine
/// concurrent worker overlap (peak simultaneous in-flight workers).
#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
struct ParallelScanProbe {
    /// Number of worker tasks actually spawned for this execution.
    workers_spawned: AtomicUsize,
    /// Number of workers currently inside their scan loop.
    in_flight: AtomicUsize,
    /// Peak simultaneous workers observed inside their scan loop.
    peak_concurrent: AtomicUsize,
    /// Optional barrier synchronizing two workers to prove concurrent overlap
    /// without relying on OS scheduling jitter.
    overlap_barrier: Option<Arc<tokio::sync::Barrier>>,
    /// Number of files answered directly via full-dictionary-domain admission
    /// without reading per-row codes.
    full_dict_files_admitted: AtomicUsize,
    /// Successful batch stream opens, including repeated ranges on one path.
    scan_opens: AtomicUsize,
    /// Physical fallback files, deduplicated across concurrent range claims.
    scan_fallback_files: Mutex<std::collections::HashSet<object_store::path::Path>>,
    /// Composite grouped rows ingested across all workers.
    composite_rows: AtomicUsize,
    /// Composite grouped rows resolved from dictionary-encoded string columns.
    composite_dictionary_rows: AtomicUsize,
    /// Composite unique non-null `(group, value)` pairs folded across owners.
    composite_unique_pairs: AtomicUsize,
    /// Composite groups folded across completed prefixes.
    composite_groups_folded: AtomicUsize,
    /// Winning composite string representatives materialized at output.
    composite_winner_strings: AtomicUsize,
    /// Composite grouped rows that entered the plain-string fallback path.
    composite_fallback_rows: AtomicUsize,
    /// Global allocator calls observed during compact composite candidate visits.
    composite_candidate_allocations: AtomicUsize,
    /// Maximum worker-local compact Top-K heap length observed.
    composite_max_worker_heap_len: AtomicUsize,
    /// Maximum final compact Top-K heap length observed.
    composite_max_final_heap_len: AtomicUsize,
    /// Arena payload bytes copied across all workers.
    arena_copied_bytes: AtomicUsize,
    /// Composite grouped rows resolved directly from lazy front-coded fingerprints.
    #[cfg(test)]
    composite_front_coded_rows: AtomicUsize,
    /// Number of composite dictionary rows whose hash was overridden by `forced_composite_hash`.
    #[cfg(test)]
    forced_composite_hash_hits: AtomicUsize,
    /// Optional query-local forced composite component hash (collision tests).
    #[cfg(test)]
    forced_composite_hash: Option<u64>,
}

/// Returns `true` when `col_idx` in `agg_spec` is eligible for lazy
/// 16-byte-per-code front-coded fingerprint consumption (two-column composite
/// grouping column not also read as a DISTINCT argument or rider input).
#[inline]
#[must_use]
fn allow_composite_front_coded_col(agg_spec: &FusedDistinctSpec, col_idx: usize) -> bool {
    agg_spec.group_width() == 2
        && agg_spec.group_cols.iter().any(|&(g, _)| g == col_idx)
        && !agg_spec.distincts.iter().any(|d| d.col_idx == col_idx)
        && !agg_spec.riders.iter().any(|r| r.col_idx == Some(col_idx))
}

/// Proves the file-schema column IDs eligible for hash-only lazy front-coded
/// fingerprint loading in [`FusedDistinctRidersExec`].
#[must_use]
fn composite_front_coded_hash_only_col_ids(spec: &FusedDistinctRidersSpec) -> Vec<u32> {
    use datafusion::physical_expr::expressions::Column;

    if spec.distinct_spec.group_width() != 2
        || spec.has_filter
        || spec.vortex_source.predicate().is_some()
        || !spec.file_scan_config.table_partition_cols().is_empty()
    {
        return Vec::new();
    }
    let file_schema = spec.file_scan_config.file_schema();
    let num_file_cols = file_schema.fields().len();
    let proj = spec.file_scan_config.file_source().projection();
    let mut out = Vec::new();
    for &(scan_col_idx, ref dt) in &spec.distinct_spec.group_cols {
        let logical_dt = match dt {
            DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
            other => other,
        };
        if !matches!(
            logical_dt,
            DataType::Utf8
                | DataType::LargeUtf8
                | DataType::Utf8View
                | DataType::Binary
                | DataType::LargeBinary
                | DataType::BinaryView
        ) || !allow_composite_front_coded_col(&spec.distinct_spec, scan_col_idx)
        {
            continue;
        }
        let table_col_idx = match proj {
            None => scan_col_idx,
            Some(proj_exprs) => {
                let Some(pexpr) = proj_exprs.as_ref().get(scan_col_idx) else {
                    continue;
                };
                let Some(col) =
                    (pexpr.expr.as_ref() as &dyn std::any::Any).downcast_ref::<Column>()
                else {
                    continue;
                };
                let idx = col.index();
                if idx >= num_file_cols || file_schema.field(idx).name() != col.name() {
                    continue;
                }
                idx
            }
        };
        if table_col_idx < num_file_cols
            && let Ok(col_id) = u32::try_from(table_col_idx)
        {
            out.push(col_id);
        }
    }
    out
}

#[cfg(any(test, feature = "test-support"))]
impl ParallelScanProbe {
    /// Creates a probe that requires `barrier_count` workers to overlap when
    /// `barrier_count > 1`.
    #[cfg(test)]
    fn with_overlap_barrier(barrier_count: usize) -> Arc<Self> {
        Arc::new(Self {
            overlap_barrier: (barrier_count > 1)
                .then(|| Arc::new(tokio::sync::Barrier::new(barrier_count))),
            ..Self::default()
        })
    }

    /// Records one fallback file even when several workers scan its ranges.
    fn record_fallback(&self, file: &PartitionedFile) {
        self.scan_fallback_files
            .lock()
            .expect("probe lock")
            .insert(file.object_meta.location.clone());
    }

    /// Counts physical files for the dictionary-domain admission assertions.
    #[cfg(test)]
    fn fallback_file_count(&self) -> usize {
        self.scan_fallback_files.lock().expect("probe lock").len()
    }

    /// Marks one worker entering its active scan section and updates peak overlap.
    fn enter(&self) {
        let cur = self.in_flight.fetch_add(1, AtomicOrdering::SeqCst) + 1;
        self.peak_concurrent.fetch_max(cur, AtomicOrdering::SeqCst);
    }

    /// Marks one worker leaving its active scan section.
    fn leave(&self) {
        self.in_flight.fetch_sub(1, AtomicOrdering::SeqCst);
    }

    /// Returns the number of worker tasks spawned for this query.
    #[cfg(test)]
    fn workers_spawned(&self) -> usize {
        self.workers_spawned.load(AtomicOrdering::SeqCst)
    }

    /// Returns peak simultaneous in-flight workers observed for this query.
    #[cfg(test)]
    fn peak_concurrent(&self) -> usize {
        self.peak_concurrent.load(AtomicOrdering::SeqCst)
    }
}

/// Fused exact `COUNT(DISTINCT)` + ordinary aggregate rider physical operator
/// over [`VortexSource`].
///
/// Supports `Single`, `Partial` (distributed follower / remote Oracle worker),
/// and `Final` output modes with fresh per-execution state, cancellation checks
/// across async reads and batches, and governed memory settlement on drop.
pub(crate) struct FusedDistinctRidersExec {
    /// Immutable physical specification for this distinct+rider aggregate.
    spec: Arc<FusedDistinctRidersSpec>,
    /// Optional pushed-down Top-K ordering contract (`Single`/`Final` mode
    /// only; ignored in `Partial` mode).
    top_k: Option<DistinctTopKSpec>,
    /// DataFusion physical plan properties.
    properties: Arc<PlanProperties>,
    /// Per-execution metrics registry.
    metrics: ExecutionPlanMetricsSet,
    /// Per-execution distinct telemetry counters (all 14 distinct dimensions).
    exec_metrics: Arc<DistinctExecutionMetrics>,
    /// Optional unexecuted original child subtree retained ONLY when fused on a
    /// distributed Oracle worker so `datafusion-distributed` pre-order stage
    /// metric folding matches the serialized stage plan node count.
    metric_topology_child: Option<Arc<dyn ExecutionPlan>>,
    /// Optional query-local concurrency probe (tests only).
    #[cfg(any(test, feature = "test-support"))]
    scan_probe: Option<Arc<ParallelScanProbe>>,
}

impl FusedDistinctRidersExec {
    /// Constructs a new [`FusedDistinctRidersExec`] from `spec`.
    #[must_use]
    pub(crate) fn from_spec(spec: FusedDistinctRidersSpec) -> Self {
        let partition_count = match spec.distinct_spec.output_mode {
            AggregateOutputMode::Partial => spec.file_scan_config.file_groups.len().max(1),
            AggregateOutputMode::Single | AggregateOutputMode::Final => 1,
        };
        let properties = Arc::new(PlanProperties::new(
            EquivalenceProperties::new(Arc::clone(&spec.output_schema)),
            Partitioning::UnknownPartitioning(partition_count),
            EmissionType::Final,
            Boundedness::Bounded,
        ));
        Self {
            spec: Arc::new(spec),
            top_k: None,
            properties,
            metrics: ExecutionPlanMetricsSet::new(),
            exec_metrics: Arc::new(DistinctExecutionMetrics::default()),
            metric_topology_child: None,
            #[cfg(any(test, feature = "test-support"))]
            scan_probe: None,
        }
    }

    /// Configures an optional Top-K ordering contract pushed into the
    /// distinct-fold merge so each completed partition retains at most
    /// `limit + offset` winning groups and only `<= limit` winning rows are
    /// materialized into the final output batch.
    ///
    /// Ignored when `output_mode == AggregateOutputMode::Partial`.
    #[must_use]
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "wired by planner Top-K pushdown on integration")
    )]
    pub(crate) fn with_top_k(mut self, top_k: Option<DistinctTopKSpec>) -> Self {
        self.top_k = top_k;
        self
    }

    /// Clones this operator with a new [`DistinctTopKSpec`] while reusing the
    /// underlying [`Arc<FusedDistinctRidersSpec>`] and plan properties.
    #[must_use]
    pub(crate) fn with_top_k_cloned(&self, top_k: Option<DistinctTopKSpec>) -> Self {
        Self {
            spec: Arc::clone(&self.spec),
            top_k,
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            exec_metrics: Arc::new(DistinctExecutionMetrics::default()),
            metric_topology_child: self.metric_topology_child.clone(),
            #[cfg(any(test, feature = "test-support"))]
            scan_probe: self.scan_probe.clone(),
        }
    }

    /// Returns the configured optional Top-K ordering contract.
    #[inline]
    #[must_use]
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "wired by planner Top-K pushdown on integration")
    )]
    pub(crate) const fn top_k(&self) -> Option<DistinctTopKSpec> {
        self.top_k
    }

    /// Returns a point-in-time snapshot of all 14 distinct execution counters.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn distinct_metrics(&self) -> DistinctMetricsSnapshot {
        self.exec_metrics.snapshot()
    }

    /// Returns a reference to the immutable specification of this operator.
    #[inline]
    #[must_use]
    pub(crate) const fn spec(&self) -> &Arc<FusedDistinctRidersSpec> {
        &self.spec
    }

    /// Attaches a query-local [`ParallelScanProbe`] for testing concurrent
    /// worker overlap and exact worker count bounds.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    fn with_scan_probe(&self, probe: Arc<ParallelScanProbe>) -> Arc<Self> {
        Arc::new(Self {
            spec: Arc::clone(&self.spec),
            top_k: self.top_k,
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            exec_metrics: Arc::new(DistinctExecutionMetrics::default()),
            metric_topology_child: self.metric_topology_child.clone(),
            scan_probe: Some(probe),
        })
    }

    /// Retains the original unexecuted child subtree solely to preserve the
    /// pre-order node count for `datafusion-distributed` stage metric folding.
    #[must_use]
    pub(crate) fn with_metric_topology_child(mut self, child: Arc<dyn ExecutionPlan>) -> Self {
        self.metric_topology_child = Some(child);
        self
    }

    /// Returns `true` when this operator computes a global zero-group-key
    /// aggregate (emitting at most one single-row batch).
    #[inline]
    #[must_use]
    pub(crate) fn is_scalar_aggregate(&self) -> bool {
        self.spec.distinct_spec.is_global()
    }

    /// Returns the underlying [`FileScanConfig`] for
    /// [`crate::oracle::exec::OracleQueryScanStats`].
    #[inline]
    #[must_use]
    pub(crate) fn file_scan_config(&self) -> &FileScanConfig {
        &self.spec.file_scan_config
    }

    /// Returns the underlying [`VortexSource`] for physical-plan cache
    /// inspection, attempt-context binding, and in-memory rebinding.
    #[inline]
    #[must_use]
    pub(crate) fn vortex_source(&self) -> &VortexSource {
        self.spec.vortex_source.as_ref()
    }

    /// Rebinds this operator for a fresh query execution with a newly bound
    /// tenant [`VortexSource`] and an empty metrics registry.
    #[must_use]
    pub(crate) fn rebind_vortex_source(&self, bound: Arc<VortexSource>) -> Arc<Self> {
        let mut spec = (*self.spec).clone();
        spec.file_scan_config.file_source =
            Arc::clone(&bound) as Arc<dyn datafusion::datasource::physical_plan::FileSource>;
        spec.vortex_source = bound;
        Arc::new(Self {
            spec: Arc::new(spec),
            top_k: self.top_k,
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            exec_metrics: Arc::new(DistinctExecutionMetrics::default()),
            metric_topology_child: self.metric_topology_child.clone(),
            #[cfg(any(test, feature = "test-support"))]
            scan_probe: self.scan_probe.clone(),
        })
    }
}

impl Debug for FusedDistinctRidersExec {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("FusedDistinctRidersExec")
            .field("mode", &self.spec.distinct_spec.output_mode)
            .field("grouped", &(!self.spec.distinct_spec.is_global()))
            .field("group_width", &self.spec.distinct_spec.group_width())
            .field("distincts", &self.spec.distinct_spec.distincts.len())
            .field("riders", &self.spec.distinct_spec.riders.len())
            .field("has_filter", &self.spec.has_filter)
            .field("top_k", &self.top_k)
            .finish_non_exhaustive()
    }
}

impl DisplayAs for FusedDistinctRidersExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "FusedDistinctRidersExec: mode={:?}, grouped={}, distincts={}, riders={}, filter={}",
            self.spec.distinct_spec.output_mode,
            !self.spec.distinct_spec.is_global(),
            self.spec.distinct_spec.distincts.len(),
            self.spec.distinct_spec.riders.len(),
            self.spec.has_filter,
        )?;
        if let Some(tk) = self.top_k {
            write!(f, ", top_k=limit:{}", tk.limit)?;
            if tk.offset > 0 {
                write!(f, "+offset:{}", tk.offset)?;
            }
        }
        Ok(())
    }
}

impl ExecutionPlan for FusedDistinctRidersExec {
    fn name(&self) -> &'static str {
        "FusedDistinctRidersExec"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn apply_expressions(
        &self,
        _f: &mut dyn FnMut(
            &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
        ) -> DataFusionResult<TreeNodeRecursion>,
    ) -> DataFusionResult<TreeNodeRecursion> {
        Ok(TreeNodeRecursion::Continue)
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        self.metric_topology_child.as_ref().into_iter().collect()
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
                return Err(DataFusionError::Internal(format!(
                    "FusedDistinctRidersExec expected {expected} children, got {actual}"
                )));
            }
        };
        Ok(Arc::new(Self {
            spec: Arc::clone(&self.spec),
            top_k: self.top_k,
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            exec_metrics: Arc::new(DistinctExecutionMetrics::default()),
            metric_topology_child,
            #[cfg(any(test, feature = "test-support"))]
            scan_probe: self.scan_probe.clone(),
        }))
    }

    fn reset_state(self: Arc<Self>) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self {
            spec: Arc::clone(&self.spec),
            top_k: self.top_k,
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            exec_metrics: Arc::new(DistinctExecutionMetrics::default()),
            metric_topology_child: self.metric_topology_child.clone(),
            #[cfg(any(test, feature = "test-support"))]
            scan_probe: self.scan_probe.clone(),
        }))
    }

    fn metrics(&self) -> Option<MetricsSet> {
        Some(self.metrics.clone_inner())
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> DataFusionResult<SendableRecordBatchStream> {
        let partition_count = self.properties.partitioning.partition_count();
        if partition >= partition_count {
            return Err(DataFusionError::Internal(format!(
                "FusedDistinctRidersExec partition {partition} out of bounds for {partition_count} partitions"
            )));
        }

        let spec = Arc::clone(&self.spec);
        let top_k = self.top_k;
        let schema = Arc::clone(&spec.output_schema);
        let baseline = BaselineMetrics::new(&self.metrics, partition);
        let partition_filter =
            (spec.distinct_spec.output_mode == AggregateOutputMode::Partial).then_some(partition);

        // Allocate REQ-011 work-diagnostic counter ONLY when explicitly opted
        // in via `WYRD_ORACLE_WORK_DIAGNOSTICS=1`.
        let diag_enabled = work_diagnostics_enabled();
        let diag_rider_rows = diag_enabled.then(|| {
            MetricBuilder::new(&self.metrics).counter(FUSED_DISTINCT_RIDER_ROWS_METRIC, partition)
        });
        if diag_enabled {
            let _ =
                MetricBuilder::new(&self.metrics).counter(GENERIC_DECODE_SPANS_METRIC, partition);
            let _ = MetricBuilder::new(&self.metrics)
                .counter(FULL_STRING_FALLBACK_ROWS_METRIC, partition);
        }
        let substrate = DistinctSubstrateMetrics {
            input_rows: MetricBuilder::new(&self.metrics).counter("input_rows", partition),
            files_opened: MetricBuilder::new(&self.metrics).counter(FILES_OPENED_METRIC, partition),
            scans_built: MetricBuilder::new(&self.metrics).counter(SCANS_BUILT_METRIC, partition),
            segments_scanned: MetricBuilder::new(&self.metrics)
                .counter(SEGMENTS_SCANNED_METRIC, partition),
            bytes_read: MetricBuilder::new(&self.metrics).counter(BYTES_READ_METRIC, partition),
            hashes_computed: MetricBuilder::new(&self.metrics)
                .counter(HASHES_COMPUTED_METRIC, partition),
            dict_slices_materialized: MetricBuilder::new(&self.metrics)
                .counter(DICT_SLICES_MATERIALIZED_METRIC, partition),
            full_dict_owner_run_hits: MetricBuilder::new(&self.metrics)
                .counter(FULL_DICT_OWNER_RUN_HITS_METRIC, partition),
            row_code_visits: MetricBuilder::new(&self.metrics)
                .counter(ROW_CODE_VISITS_METRIC, partition),
            arena_copied_bytes: MetricBuilder::new(&self.metrics)
                .counter(ARENA_COPIED_BYTES_METRIC, partition),
            fallback_hits: MetricBuilder::new(&self.metrics)
                .counter(FALLBACK_HITS_METRIC, partition),
            ingest_ns: diag_enabled
                .then(|| MetricBuilder::new(&self.metrics).counter(INGEST_NS_METRIC, partition)),
            merge_ns: diag_enabled
                .then(|| MetricBuilder::new(&self.metrics).counter(MERGE_NS_METRIC, partition)),
            exec_metrics: Arc::clone(&self.exec_metrics),
        };

        #[cfg(any(test, feature = "test-support"))]
        let scan_probe = self.scan_probe.clone();

        let fut = async move {
            let _timer = baseline.elapsed_compute().timer();
            let (batch, output_reservation) = execute_distinct_riders_scan(
                spec,
                top_k,
                context,
                partition_filter,
                diag_rider_rows,
                substrate,
                #[cfg(any(test, feature = "test-support"))]
                scan_probe,
            )
            .await?;
            baseline.record_output(batch.num_rows());
            Ok((batch, output_reservation))
        };

        Ok(Box::pin(RetainedBatchStream::from_single_optional(
            schema, fut,
        )))
    }
}

#[cfg(test)]
thread_local! {
    /// Thread-local counter incremented right before `execute_arrow` in
    /// [`PreparedDistinctCol::materialize_fallback_chunk`] so expansion-sensitive
    /// OOM tests prove refusal strictly precedes Arrow materialization.
    static EXECUTE_ARROW_ENTRIES: Cell<usize> = const { Cell::new(0) };
}

/// Resets the test-only `execute_arrow` entry counter on the current thread.
#[cfg(test)]
fn reset_execute_arrow_entries() {
    EXECUTE_ARROW_ENTRIES.with(|c| c.set(0));
}

/// Returns the test-only `execute_arrow` entry count on the current thread.
#[cfg(test)]
fn execute_arrow_entries() -> usize {
    EXECUTE_ARROW_ENTRIES.with(Cell::get)
}

include!("distinct_exec/scan.rs");

include!("distinct_exec/tiles.rs");

/// Prepares one column span from `struct_arr` using [`PreparedPrimitive`] for
/// integer/temporal columns, [`extract_retained_flat_dict`] /
/// [`CachedDecodedVarBinView`] + [`PreparedPrimitive`] codes for
/// dictionary-encoded string/binary columns (including `Filter(Dict)`), and
/// generic Arrow fallback only for unsupported encodings.
///
/// Borrowed preparation context shared across columns in one Vortex span.
struct SpanPrepareCtx<'a> {
    /// Span start offset within each field array.
    base_off: usize,
    /// Span row length.
    base_len: usize,
    /// Ancestor struct validity for this span.
    ancestor: &'a Validity,
    /// Base scratch bytes retained across columns.
    live_base_bytes: usize,
    /// Running auxiliary prepared bytes for this span.
    prepared_aux_total: &'a mut usize,
    /// Query-governed scratch reservation.
    scratch_res: &'a mut FusedReservation,
    /// Vortex execution context.
    ctx: &'a mut ExecutionCtx,
    /// Optional cancellation token.
    cancel: Option<&'a CancellationToken>,
}

impl SpanPrepareCtx<'_> {
    /// Pre-admits and prepares a primitive span using [`try_prepare_primitive_admitted`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::External`] if Vortex preparation fails.
    fn try_prepare_primitive<T: FastLanesChunkUnpack>(
        &mut self,
        span: &VortexArrayRef,
    ) -> DataFusionResult<Option<PreparedPrimitive<T>>> {
        try_prepare_primitive_admitted::<T>(
            span,
            self.ancestor,
            self.live_base_bytes,
            self.prepared_aux_total,
            self.scratch_res,
            self.ctx,
        )
    }

    /// Pre-admits and prepares dictionary codes using [`prepare_dict_codes_admitted`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::External`] if Vortex preparation fails.
    fn prepare_dict_codes<T: FastLanesChunkUnpack>(
        &mut self,
        codes_span: &VortexArrayRef,
    ) -> DataFusionResult<Option<PreparedPrimitive<T>>> {
        prepare_dict_codes_admitted::<T>(
            codes_span,
            self.ancestor,
            self.live_base_bytes,
            self.prepared_aux_total,
            self.scratch_res,
            self.ctx,
        )
    }

    /// Resolves a dictionary value table backing under this span's memory budget.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
    /// [`DataFusionError::Execution`] on cancellation, or
    /// [`DataFusionError::External`] if Vortex decoding fails.
    fn resolve_dict_backing(
        &mut self,
        values: &VortexArrayRef,
        target_field: &arrow::datatypes::Field,
        allow_front_coded: bool,
    ) -> DataFusionResult<Option<ResolvedDictBacking>> {
        resolve_dict_values_backing(
            values,
            target_field,
            &mut DictBackingBudget {
                live_base_bytes: self.live_base_bytes,
                prepared_aux_total: self.prepared_aux_total,
                scratch_res: self.scratch_res,
            },
            self.ctx,
            self.cancel,
            allow_front_coded,
        )
    }
}

/// Pre-admits [`prepared_aux_bytes`] against `scratch_res` via
/// [`reserve_high_water`] BEFORE [`PreparedPrimitive::try_new`] allocates any
/// auxiliary buffers.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if pre-admitting
/// preparation buffers exceeds the query memory pool, or
/// [`DataFusionError::External`] if Vortex slicing or preparation fails.
#[cfg(test)]
fn prepare_column_span(
    field_arr: &VortexArrayRef,
    target_field: &arrow::datatypes::Field,
    prep_ctx: &mut SpanPrepareCtx<'_>,
) -> DataFusionResult<PreparedDistinctCol> {
    prepare_column_span_with_cancel(field_arr, target_field, prep_ctx, false)
}

/// Extracts `(values, codes_span)` from a direct `Dict` or `Filter(Dict)` leaf
/// over `leaf_off..leaf_off + leaf_len`, preserving zero-copy dictionary
/// identity without string expansion.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if Vortex filtering or slicing fails.
fn extract_dict_codes_span(
    unwrapped: &VortexArrayRef,
    leaf_off: usize,
    leaf_len: usize,
) -> DataFusionResult<Option<(VortexArrayRef, VortexArrayRef)>> {
    let slice_span = |raw: VortexArrayRef| -> DataFusionResult<VortexArrayRef> {
        if leaf_off == 0 && leaf_len == raw.len() {
            Ok(raw)
        } else {
            raw.slice(leaf_off..leaf_off + leaf_len)
                .map_err(|e| DataFusionError::External(Box::new(e)))
        }
    };
    if let Some(dict) = unwrapped.as_opt::<Dict>() {
        let values = unwrap_shared(dict.values().clone());
        let codes_raw = unwrap_shared(dict.codes().clone());
        return Ok(Some((values, slice_span(codes_raw)?)));
    }
    if let Some(filtered) = unwrapped.as_opt::<Filter>() {
        let child = unwrap_shared(filtered.child().clone());
        if let Some(dict) = child.as_opt::<Dict>() {
            let values = unwrap_shared(dict.values().clone());
            let filtered_codes = dict
                .codes()
                .filter(filtered.filter_mask().clone())
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            return Ok(Some((values, slice_span(filtered_codes)?)));
        }
    }
    Ok(None)
}

/// Attempts to prepare a dictionary-encoded leaf column (`Dict` or
/// `Filter(Dict)`) into a zero-copy [`PreparedDistinctCol`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM, cancellation, or Vortex decoding failure.
fn prepare_dict_column_span(
    unwrapped: &VortexArrayRef,
    leaf_off: usize,
    leaf_len: usize,
    target_field: &arrow::datatypes::Field,
    prep_ctx: &mut SpanPrepareCtx<'_>,
    allow_front_coded: bool,
) -> DataFusionResult<Option<PreparedDistinctCol>> {
    let Some((values, codes_span)) = extract_dict_codes_span(unwrapped, leaf_off, leaf_len)? else {
        return Ok(None);
    };
    let DType::Primitive(ptype @ (PType::U32 | PType::U16 | PType::U8), _) = codes_span.dtype()
    else {
        return Ok(None);
    };
    let Some(backing) = prep_ctx.resolve_dict_backing(&values, target_field, allow_front_coded)?
    else {
        return Ok(None);
    };
    match ptype {
        PType::U32 => {
            Ok(prep_ctx
                .prepare_dict_codes::<u32>(&codes_span)?
                .map(|codes| match backing {
                    ResolvedDictBacking::Flat(dict) => {
                        PreparedDistinctCol::DictFlatU32 { dict, codes }
                    }
                    ResolvedDictBacking::VarBinView { dict, validity } => {
                        PreparedDistinctCol::DictVarBinViewU32 {
                            dict,
                            validity,
                            codes,
                        }
                    }
                    ResolvedDictBacking::FrontCoded(dict) => {
                        PreparedDistinctCol::DictFrontCodedU32 { dict, codes }
                    }
                }))
        }
        PType::U16 => {
            Ok(prep_ctx
                .prepare_dict_codes::<u16>(&codes_span)?
                .map(|codes| match backing {
                    ResolvedDictBacking::Flat(dict) => {
                        PreparedDistinctCol::DictFlatU16 { dict, codes }
                    }
                    ResolvedDictBacking::VarBinView { dict, validity } => {
                        PreparedDistinctCol::DictVarBinViewU16 {
                            dict,
                            validity,
                            codes,
                        }
                    }
                    ResolvedDictBacking::FrontCoded(dict) => {
                        PreparedDistinctCol::DictFrontCodedU16 { dict, codes }
                    }
                }))
        }
        PType::U8 => {
            Ok(prep_ctx
                .prepare_dict_codes::<u8>(&codes_span)?
                .map(|codes| match backing {
                    ResolvedDictBacking::Flat(dict) => {
                        PreparedDistinctCol::DictFlatU8 { dict, codes }
                    }
                    ResolvedDictBacking::VarBinView { dict, validity } => {
                        PreparedDistinctCol::DictVarBinViewU8 {
                            dict,
                            validity,
                            codes,
                        }
                    }
                    ResolvedDictBacking::FrontCoded(dict) => {
                        PreparedDistinctCol::DictFrontCodedU8 { dict, codes }
                    }
                }))
        }
        _ => Ok(None),
    }
}

/// Attempts to prepare an integer/temporal primitive leaf column via
/// [`PreparedPrimitive`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM or Vortex slicing/preparation failure.
fn prepare_primitive_column_span(
    unwrapped: &VortexArrayRef,
    leaf_off: usize,
    leaf_len: usize,
    prep_ctx: &mut SpanPrepareCtx<'_>,
) -> DataFusionResult<Option<PreparedDistinctCol>> {
    let prim_unwrapped = unwrap_prim_extension(unwrapped.clone());
    let prim_span = if leaf_off == 0 && leaf_len == prim_unwrapped.len() {
        prim_unwrapped
    } else {
        prim_unwrapped
            .slice(leaf_off..leaf_off + leaf_len)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };
    let DType::Primitive(ptype, _) = prim_span.dtype() else {
        return Ok(None);
    };
    match ptype {
        PType::I8 => Ok(prep_ctx
            .try_prepare_primitive::<i8>(&prim_span)?
            .map(PreparedDistinctCol::I8)),
        PType::I16 => Ok(prep_ctx
            .try_prepare_primitive::<i16>(&prim_span)?
            .map(PreparedDistinctCol::I16)),
        PType::I32 => Ok(prep_ctx
            .try_prepare_primitive::<i32>(&prim_span)?
            .map(PreparedDistinctCol::I32)),
        PType::I64 => Ok(prep_ctx
            .try_prepare_primitive::<i64>(&prim_span)?
            .map(PreparedDistinctCol::I64)),
        PType::U8 => Ok(prep_ctx
            .try_prepare_primitive::<u8>(&prim_span)?
            .map(PreparedDistinctCol::U8)),
        PType::U16 => Ok(prep_ctx
            .try_prepare_primitive::<u16>(&prim_span)?
            .map(PreparedDistinctCol::U16)),
        PType::U32 => Ok(prep_ctx
            .try_prepare_primitive::<u32>(&prim_span)?
            .map(PreparedDistinctCol::U32)),
        PType::U64 => Ok(prep_ctx
            .try_prepare_primitive::<u64>(&prim_span)?
            .map(PreparedDistinctCol::U64)),
        _ => Ok(None),
    }
}

/// Cancellation-aware implementation of [`prepare_column_span`].
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
/// [`DataFusionError::Execution`] on cancellation, or
/// [`DataFusionError::External`] if Vortex slicing or preparation fails.
fn prepare_column_span_with_cancel(
    field_arr: &VortexArrayRef,
    target_field: &arrow::datatypes::Field,
    prep_ctx: &mut SpanPrepareCtx<'_>,
    allow_front_coded: bool,
) -> DataFusionResult<PreparedDistinctCol> {
    let mut peeled = Vec::new();
    peel_chunked_and_slice(
        field_arr,
        prep_ctx.base_off,
        prep_ctx.base_len,
        0,
        &mut peeled,
    );

    if peeled.len() == 1 {
        let (leaf, leaf_off, leaf_len, _) = peeled.pop().expect("len checked to be 1");
        let unwrapped = unwrap_shared(leaf);

        if let Some(dict_col) = prepare_dict_column_span(
            &unwrapped,
            leaf_off,
            leaf_len,
            target_field,
            prep_ctx,
            allow_front_coded,
        )? {
            return Ok(dict_col);
        }

        if let Some(prim_col) =
            prepare_primitive_column_span(&unwrapped, leaf_off, leaf_len, prep_ctx)?
        {
            return Ok(prim_col);
        }

        // Fallback for unsupported encodings on this single leaf: retain the
        // lazy Vortex slice and convert in `<= FL_CHUNK_SIZE` tiles.
        return Ok(PreparedDistinctCol::ArrowFallback {
            array: unwrapped,
            base_offset: leaf_off,
            target_field: target_field.clone(),
        });
    }

    // Multi-chunk field fallback: retain lazy slice and convert per tile.
    Ok(PreparedDistinctCol::ArrowFallback {
        array: field_arr.clone(),
        base_offset: prep_ctx.base_off,
        target_field: target_field.clone(),
    })
}

/// Maximum rows materialized per Arrow fallback chunk in
/// [`consume_distinct_scan_batch`], matching Vortex Pco page granularity so
/// Pco-encoded columns decode once per chunk instead of 64x per 1,024-row tile.
const FALLBACK_CHUNK_ROWS: usize = 65_536;

/// One verified full-dictionary-domain slice discovered in a Vortex file's
/// column layout tree.
struct FullDictSlice {
    /// Child layout storing the dictionary value table.
    values_layout: LayoutRef,
    /// Total rows covered by this dictionary slice (`codes.row_count()`).
    row_count: usize,
    /// Whether `values_layout` is stored front-coded (`DictLayout::is_front_coded`).
    is_front_coded: bool,
}

/// Outcome of whole-file full-dictionary-domain admission before opening a
/// standard `VortexSource::open_scan_batches` stream.
#[derive(Debug)]
enum FullDictFileAdmission {
    /// Every slice in the file was ingested directly from its dictionary value
    /// layout without opening row-code streams.
    Admitted {
        /// Number of dictionary slices ingested.
        slices: usize,
    },
    /// The file footer proved every non-empty slice of the target column is a
    /// `DictLayout` with `has_all_values_referenced() == true` and non-nullable
    /// ancestor structs, but the session uses `CachedSegments` provenance
    /// (`FrontCodedDictSession` / `ImmutableFileCache` / `DecodedOnPairCache`)
    /// so the file must open through `VortexSource::open_scan_batches` while
    /// carrying the footer proof forward to [`consume_distinct_scan_batch_inner`].
    ProvenWholeFileScan,
    /// Full-dictionary-domain proof could not be established from the file
    /// footer (partial byte range, `VortexAccessPlan`, flat layout, unproven
    /// `all_values_referenced`, or nullable ancestor struct).
    Declined {
        /// Whether the file was opened to inspect its footer.
        opened_file: bool,
    },
}

#[cfg(test)]
impl FullDictFileAdmission {
    /// Returns `true` when the file was directly admitted without opening scan
    /// batches.
    #[must_use]
    fn is_admitted(&self) -> bool {
        matches!(self, Self::Admitted { .. })
    }
}

/// Recursively verifies that every non-empty leaf in a column's layout subtree
/// is a [`DictLayoutTag`] proving `has_all_values_referenced() == true` over a
/// `Utf8` or `Binary` dictionary value table.
///
/// Returns `false` conservatively if any slice has `all_values_referenced ==
/// false`/absent, is flat-encoded, or uses an unrecognized layout wrapper so
/// the caller falls back to full code scanning without mutating aggregator
/// state.
fn collect_field_full_dict_slices(layout: &LayoutRef, out: &mut Vec<FullDictSlice>) -> bool {
    let row_count_u64 = layout.row_count();
    if row_count_u64 == 0 {
        return true;
    }
    if let Some(dict) = layout.as_opt::<DictLayoutTag>() {
        if !dict.has_all_values_referenced() {
            return false;
        }
        let Ok(children) = layout.children() else {
            return false;
        };
        let Some(values_layout) = children.first() else {
            return false;
        };
        if children.len() < 2 || !matches!(values_layout.dtype(), DType::Utf8(_) | DType::Binary(_))
        {
            return false;
        }
        let Ok(row_count) = usize::try_from(row_count_u64) else {
            return false;
        };
        out.push(FullDictSlice {
            values_layout: values_layout.clone(),
            row_count,
            is_front_coded: dict.is_front_coded(),
        });
        return true;
    }
    if layout.is::<ChunkedLayout>() {
        let Ok(children) = layout.children() else {
            return false;
        };
        for child in children {
            if child.row_count() > 0 && !collect_field_full_dict_slices(&child, out) {
                return false;
            }
        }
        return true;
    }
    if layout.is::<ZonedLayoutTag>() {
        let Ok(children) = layout.children() else {
            return false;
        };
        let Some(data_child) = children.first() else {
            return false;
        };
        return collect_field_full_dict_slices(data_child, out);
    }
    false
}

/// Walks a file's root layout to locate `col_name` and verify that no ancestor
/// struct/wrapper is nullable and every row in the file's column is covered by
/// eligible [`FullDictSlice`]s.
///
/// Returns `false` conservatively whenever ancestor nullability, missing field
/// metadata, or non-dictionary slices prevent proving complete coverage.
fn collect_column_full_dict_slices(
    root: &LayoutRef,
    col_name: &str,
    out: &mut Vec<FullDictSlice>,
) -> bool {
    if root.row_count() == 0 {
        return true;
    }
    if root.dtype().is_nullable() {
        return false;
    }
    if root.is::<StructLayoutTag>() {
        let Some(struct_fields) = root.dtype().as_struct_fields_opt() else {
            return false;
        };
        let Some(field_idx) = struct_fields.find(col_name) else {
            return false;
        };
        let Ok(children) = root.children() else {
            return false;
        };
        let Some(field_layout) = children.get(field_idx) else {
            return false;
        };
        return collect_field_full_dict_slices(field_layout, out);
    }
    if root.is::<ChunkedLayout>() {
        let Ok(children) = root.children() else {
            return false;
        };
        for child in children {
            if child.row_count() > 0 && !collect_column_full_dict_slices(&child, col_name, out) {
                return false;
            }
        }
        return true;
    }
    if root.is::<ZonedLayoutTag>() {
        let Ok(children) = root.children() else {
            return false;
        };
        let Some(data_child) = children.first() else {
            return false;
        };
        return collect_column_full_dict_slices(data_child, col_name, out);
    }
    false
}

/// Reads the raw dictionary value array for one [`FullDictSlice`] from an
/// already-opened Vortex file segment source, honoring `cancel`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or
/// [`DataFusionError::External`] if Vortex layout reading fails.
async fn read_full_dict_slice_values(
    slice: &FullDictSlice,
    col_name: &str,
    segment_source: Arc<dyn vortex::layout::segments::SegmentSource>,
    session: &VortexSession,
    reader_ctx: &LayoutReaderContext,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<VortexArrayRef> {
    let values_len_u64 = slice.values_layout.row_count();
    let values_len = usize::try_from(values_len_u64).map_err(|_| {
        DataFusionError::Internal(format!(
            "dictionary values length {values_len_u64} exceeds usize::MAX"
        ))
    })?;
    let values_reader = slice
        .values_layout
        .new_reader(
            Arc::from(format!("{col_name}.values")),
            segment_source,
            session,
            reader_ctx,
        )
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let root_expr = vortex_root()
        .bind(values_reader.dtype())
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let eval_fut = values_reader
        .projection_evaluation(
            &(0..values_len_u64),
            &root_expr,
            MaskFuture::ready(Mask::new_true(values_len)),
        )
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    match cancel {
        Some(token) => tokio::select! {
            biased;
            () = token.cancelled() => {
                Err(DataFusionError::Execution("query cancelled".to_owned()))
            }
            res = eval_fut => res.map_err(|e| DataFusionError::External(Box::new(e))),
        },
        None => eval_fut
            .await
            .map_err(|e| DataFusionError::External(Box::new(e))),
    }
}

/// Decodes front-coded dictionary values when `slice.is_front_coded`, honoring
/// both `FrontCodedDictSession` and query-memory-admitted local decoding.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, memory-pool exhaustion, or
/// Vortex front-coded decoding failure.
async fn decode_full_dict_slice_values(
    raw_values: VortexArrayRef,
    is_front_coded: bool,
    col_field: &Field,
    scratch_res: &mut FusedReservation,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<VortexArrayRef> {
    if !is_front_coded {
        return Ok(raw_values);
    }
    let session = ctx.session().clone();
    if let Some(dict_session) = session.get_opt::<FrontCodedDictSession>() {
        let cache = Arc::clone(dict_session.cache());
        drop(dict_session);
        let decode_fut = cache.decode_front_coded_async(raw_values, &session);
        return match cancel {
            Some(token) => tokio::select! {
                biased;
                () = token.cancelled() => {
                    Err(DataFusionError::Execution("query cancelled".to_owned()))
                }
                res = decode_fut => res.map_err(|e| DataFusionError::External(Box::new(e))),
            },
            None => decode_fut
                .await
                .map_err(|e| DataFusionError::External(Box::new(e))),
        };
    }
    let est =
        estimate_vortex_decoded_array_bytes(&raw_values, col_field.data_type(), raw_values.len())
            .max(MIN_SCRATCH_RESERVATION_BYTES);
    reserve_high_water(scratch_res, est)?;
    decode_front_coded_utf8_default(raw_values, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))
}

/// Ingests one decoded full-dictionary value array into `aggregator`,
/// preferring retained flat handles, then the session `DecodedOnPairCache`, and
/// finally an admitted uncached `VarBinViewArray` decode.
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM, cancellation, or Vortex decoding failure.
fn ingest_full_dict_slice_values(
    values_arr: VortexArrayRef,
    row_count: usize,
    col_field: &Field,
    scratch_res: &mut FusedReservation,
    aggregator: &mut FusedDistinctAggregator,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let values_arr = unwrap_shared(values_arr);
    let values_len = values_arr.len();
    if let Some(retained) = extract_retained_flat_dict_any(&values_arr) {
        return aggregator.ingest_global_full_dict(0, &retained, row_count);
    }
    let onpair_cache = crate::oracle::vortex_scan::session_decoded_onpair_cache(ctx.session());
    let prior_scratch = scratch_res.reserved();
    let est = estimate_vortex_decoded_array_bytes(&values_arr, col_field.data_type(), values_len)
        .max(MIN_SCRATCH_RESERVATION_BYTES);
    // Unconditionally pre-admit decoded payload bytes BEFORE decoding
    // (avoiding any TOCTOU eviction race between a non-pinning peek and
    // `get_or_decode_varbinview_with_context`), then release the temporary
    // pre-admission immediately when the cache owns the charge, or retain the
    // actual uncached charge through ingestion until `cached` is dropped.
    reserve_high_water(scratch_res, est)?;
    if let Some(ref cache) = onpair_cache {
        let cached = cache.get_or_decode_varbinview_with_context(&values_arr, ctx, None, cancel)?;
        if cached.is_cache_charged() {
            scratch_res.sync_exact(prior_scratch)?;
        } else {
            let actual = cached
                .retained_flat_dict()
                .map_or_else(
                    || usize::try_from(cached.array().nbytes()).unwrap_or(usize::MAX),
                    |r| r.flat().retained_bytes(),
                )
                .max(est);
            reserve_high_water(scratch_res, actual)?;
        }
        if let Some(retained) = cached.retained_flat_dict() {
            aggregator.ingest_global_full_dict(0, retained, row_count)?;
        } else {
            let validity = cached.validity_mask(ctx)?;
            let (entry_hashes, precomputed_hashes) = cache.entry_hashes_or_init(&cached, &validity);
            aggregator.ingest_global_full_cached_varbinview(
                0,
                &cached,
                &validity,
                entry_hashes,
                precomputed_hashes,
                row_count,
            )?;
        }
        drop(cached);
    } else {
        let vbv = values_arr
            .execute::<VarBinViewArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let validity = vbv
            .validity()
            .and_then(|v| v.execute_mask(vbv.len(), ctx))
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let cached = Arc::new(crate::storage::CachedDecodedVarBinView::new_uncached(vbv));
        aggregator
            .ingest_global_full_cached_varbinview(0, &cached, &validity, None, 0, row_count)?;
        drop(cached);
    }
    scratch_res.sync_exact(prior_scratch)
}

/// Attempts full-dictionary-domain admission for an unfiltered global single-
/// column `COUNT(DISTINCT bytes)` file, independent of execution-batch
/// boundaries (`8K–65K` rows vs `1M`-row dictionary slices).
///
/// Opens `file` through [`crate::oracle::vortex_scan::open_session_vortex_file`],
/// verifies there is no partial byte range, no [`VortexAccessPlan`] row
/// selection, no nullable ancestor struct, and that every column slice is a
/// `Dict` layout with `has_all_values_referenced() == true`. When eligible,
/// reads each slice's dictionary value set once (reusing `FrontCodedDictSession`
/// / `DecodedOnPairCache` / `RetainedFlatDict::entry_hashes()`) and ingests it
/// directly into `aggregator` without reading per-row codes.
///
/// Returns [`FullDictFileAdmission::Declined`] without mutating `aggregator`
/// whenever eligibility cannot be proven, or
/// [`FullDictFileAdmission::ProvenWholeFileScan`] when the footer proves full
/// dictionary coverage and the session carries `FrontCodedDictSession` /
/// `CachedSegments` provenance so `open_scan_batches` attaches cached
/// [`RetainedFlatDict`] / [`CachedDecodedVarBinView`] handles for O(1)
/// [`crate::oracle::fused::merge::owner_runs::DictOwnerRunCache`] reuse.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, Vortex I/O or decoding
/// failure, or query memory-pool exhaustion.
async fn try_ingest_file_full_dict_domain(
    file: &PartitionedFile,
    col_field: &Field,
    object_store: &Arc<dyn ObjectStore>,
    scratch_res: &mut FusedReservation,
    aggregator: &mut FusedDistinctAggregator,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<FullDictFileAdmission> {
    if file.range.is_some() || file.extensions.get::<VortexAccessPlan>().is_some() {
        return Ok(FullDictFileAdmission::Declined { opened_file: false });
    }
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let session = ctx.session().clone();
    let open_fut =
        crate::oracle::vortex_scan::open_session_vortex_file(&session, object_store, file);
    let opened = match cancel {
        Some(token) => tokio::select! {
            biased;
            () = token.cancelled() => {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            res = open_fut => res?,
        },
        None => open_fut.await?,
    };

    if opened.row_count() == 0 {
        return Ok(FullDictFileAdmission::Admitted { slices: 0 });
    }

    let mut slices = Vec::new();
    if !collect_column_full_dict_slices(opened.footer().layout(), col_field.name(), &mut slices) {
        return Ok(FullDictFileAdmission::Declined { opened_file: true });
    }
    // `open_session_vortex_file` opens without `CachedSegments` / `SegmentIdentity`
    // provenance, so decoding cached dictionaries here would miss
    // `ImmutableFileCache` / `DecodedOnPairCache` and therefore `DictOwnerRunCache`.
    // Hand proven files back to `vortex_source.open_scan_batches` WITH
    // `FullDictFileAdmission::ProvenWholeFileScan` so the scan attaches
    // `CachedSegments`, hits warm `RetainedFlatDict` / `CachedDecodedVarBinView`
    // handles + `DictOwnerRunCache` in O(1), and ingests each slice once
    // without visiting per-row codes even across multi-split 64K-row batches.
    if session.get_opt::<FrontCodedDictSession>().is_some() {
        return Ok(FullDictFileAdmission::ProvenWholeFileScan);
    }
    let slice_count = slices.len();
    let reader_ctx = LayoutReaderContext::default();

    for slice in slices {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        if slice.values_layout.row_count() == 0 {
            aggregator.record_empty_global_rows(slice.row_count);
            continue;
        }
        let raw_values = read_full_dict_slice_values(
            &slice,
            col_field.name(),
            opened.segment_source(),
            &session,
            &reader_ctx,
            cancel,
        )
        .await?;
        let values_arr = decode_full_dict_slice_values(
            raw_values,
            slice.is_front_coded,
            col_field,
            scratch_res,
            ctx,
            cancel,
        )
        .await?;
        ingest_full_dict_slice_values(
            values_arr,
            slice.row_count,
            col_field,
            scratch_res,
            aggregator,
            ctx,
            cancel,
        )?;
    }

    Ok(FullDictFileAdmission::Admitted {
        slices: slice_count,
    })
}

/// Verified full-dictionary leaves extracted from a single scan span together
/// with the pre-admitted byte reservation covering both leaf-staging vectors.
struct ExtractedFullDictLeaves {
    /// Extracted `(values_array, leaf_row_count)` pairs for every non-empty
    /// dictionary leaf in the span.
    leaves: Vec<(VortexArrayRef, usize)>,
    /// Combined byte capacity pre-admitted on the worker scratch reservation
    /// for both [`Self::leaves`] and the caller's resolved-backings `Vec`.
    staging_bytes: usize,
}

/// Attempts to extract the dictionary `(values, leaf_len)` pairs from one or
/// more unmasked Vortex [`Dict`] leaves covering `base_off..base_off + base_len`
/// whose layout guarantees every dictionary entry is referenced by at least one
/// valid code in the query's unfiltered domain.
///
/// When `proven_whole_file_all_values_referenced` is `true`, the file footer
/// (`collect_column_full_dict_slices`) has already proven that every non-empty
/// leaf of this column in the whole unfiltered file is a `DictLayout` with
/// `has_all_values_referenced() == true`, even when `DictLayoutReader` clears
/// `DictArray::has_all_values_referenced()` on individual 64K-row scan splits.
///
/// When `proven_whole_file_all_values_referenced` is `false`, every peeled leaf
/// must carry `dict.has_all_values_referenced() == true` and cover its full
/// code domain (unless `whole_unfiltered_file` is `true`), and must not have
/// `Validity::AllInvalid` codes over a non-empty value table. Nullable codes
/// (`Validity::Array(_)`) are admitted because SQL `COUNT(DISTINCT)` ignores
/// NULLs and Vortex's `all_values_referenced` invariant guarantees every entry
/// in `values` is referenced by at least one valid code.
///
/// Returns `Ok(None)` without side effects (and restores `scratch_res` to
/// `prior_scratch`) if any leaf cannot be proven complete.
///
/// Pre-admits the simultaneous capacity of both the extracted-leaves `Vec` and
/// the caller's resolved-backings `Vec` against `scratch_res` before allocating
/// either buffer, returning `(leaves, staging_bytes)` on success.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if pre-admitting the
/// leaf-staging buffers exceeds the query memory pool.
fn try_extract_full_referenced_dict_leaves(
    field_arr: &VortexArrayRef,
    base_off: usize,
    base_len: usize,
    whole_unfiltered_file: bool,
    proven_whole_file_all_values_referenced: bool,
    prior_scratch: usize,
    scratch_res: &mut FusedReservation,
) -> DataFusionResult<Option<ExtractedFullDictLeaves>> {
    let mut peeled = Vec::new();
    peel_chunked_and_slice(field_arr, base_off, base_len, 0, &mut peeled);
    if peeled.is_empty() {
        return Ok(None);
    }
    let staging_bytes = peeled.len().saturating_mul(
        size_of::<(VortexArrayRef, usize)>()
            .saturating_add(size_of::<(ResolvedDictBacking, usize)>()),
    );
    reserve_high_water(
        scratch_res,
        prior_scratch
            .saturating_add(staging_bytes)
            .max(MIN_SCRATCH_RESERVATION_BYTES),
    )?;
    let mut out = Vec::with_capacity(peeled.len());
    for (leaf, leaf_off, leaf_len, _) in peeled {
        if leaf_len == 0 {
            continue;
        }
        let unwrapped = unwrap_shared(leaf);
        let Some(dict) = unwrapped.as_opt::<Dict>() else {
            drop(out);
            scratch_res.sync_exact(prior_scratch)?;
            return Ok(None);
        };
        let values = unwrap_shared(dict.values().clone());
        if !proven_whole_file_all_values_referenced {
            if !dict.has_all_values_referenced() {
                drop(out);
                scratch_res.sync_exact(prior_scratch)?;
                return Ok(None);
            }
            let codes_raw = unwrap_shared(dict.codes().clone());
            if !whole_unfiltered_file && (leaf_off != 0 || leaf_len != codes_raw.len()) {
                drop(out);
                scratch_res.sync_exact(prior_scratch)?;
                return Ok(None);
            }
            let Ok(codes_validity) = codes_raw.validity() else {
                drop(out);
                scratch_res.sync_exact(prior_scratch)?;
                return Ok(None);
            };
            if matches!(codes_validity, Validity::AllInvalid) && !values.is_empty() {
                drop(out);
                scratch_res.sync_exact(prior_scratch)?;
                return Ok(None);
            }
        }
        out.push((values, leaf_len));
    }
    if out.is_empty() {
        drop(out);
        scratch_res.sync_exact(prior_scratch)?;
        return Ok(None);
    }
    Ok(Some(ExtractedFullDictLeaves {
        leaves: out,
        staging_bytes,
    }))
}

/// Governs when a scan batch may take the unfiltered global single-column
/// full-dictionary value-set fast path without decoding per-row codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FullDictFastPathMode {
    /// Fast path disabled (filtered query or predicate attached).
    Disabled,
    /// Unfiltered scan over a partial span: every leaf must carry
    /// `has_all_values_referenced() == true` and cover its full code array.
    StrictSpanOnly,
    /// Unfiltered scan over a whole file: sliced batches may admit dictionary
    /// leaves carrying `has_all_values_referenced() == true`.
    WholeUnfilteredFile,
    /// Whole unfiltered file whose footer already proved every column leaf is
    /// a fully-referenced `DictLayout`.
    ProvenWholeFileFooter,
}

impl FullDictFastPathMode {
    /// Derives the admissible full-dictionary fast-path mode for one scan
    /// stream from filter status, whole-file coverage, and footer proof.
    #[must_use]
    const fn for_scan(unfiltered: bool, whole_file: bool, proven_whole_file_footer: bool) -> Self {
        if !unfiltered {
            Self::Disabled
        } else if proven_whole_file_footer {
            Self::ProvenWholeFileFooter
        } else if whole_file {
            Self::WholeUnfilteredFile
        } else {
            Self::StrictSpanOnly
        }
    }
}

/// Borrowed per-worker scratch, reservation, aggregator, and execution context
/// driving [`VortexScanBatch`] tile ingestion.
struct DistinctBatchDriver<'a> {
    /// Per-column reusable tile decode scratch buffers.
    col_scratches: &'a mut [ColTileScratch],
    /// Reusable per-tile lane vector.
    tile_cols: &'a mut TileColsScratch,
    /// Query-governed worker scratch reservation.
    scratch_res: &'a mut FusedReservation,
    /// Worker distinct aggregator receiving ingested tiles/domains.
    aggregator: &'a mut FusedDistinctAggregator,
    /// Vortex execution context for array decoding.
    ctx: &'a mut ExecutionCtx,
    /// Optional cooperative cancellation token.
    cancel: Option<&'a CancellationToken>,
}

/// Computes sorted, deduplicated sub-spans `(span_off, span_len, local_start)`
/// across `base_off..base_off + base_len` aligned to multi-chunk `Dict` /
/// `Filter(Dict)` boundaries so every sub-span stays on the zero-copy
/// dictionary path instead of materializing `ArrowFallback` string views.
fn collect_dict_sub_spans(
    struct_arr: &VortexStructArray,
    needed_cols: &[usize],
    base_off: usize,
    base_len: usize,
) -> Vec<(usize, usize, usize)> {
    let mut boundaries: Vec<usize> = Vec::new();
    for &col_idx in needed_cols {
        let mut col_peeled = Vec::new();
        peel_chunked_and_slice(
            struct_arr.unmasked_field(col_idx),
            base_off,
            base_len,
            0,
            &mut col_peeled,
        );
        if col_peeled.len() > 1
            && col_peeled.iter().any(|(leaf, _, _, _)| {
                let u = unwrap_shared(leaf.clone());
                u.as_opt::<Dict>().is_some()
                    || u.as_opt::<Filter>().is_some_and(|f| {
                        unwrap_shared(f.child().clone()).as_opt::<Dict>().is_some()
                    })
            })
        {
            if boundaries.is_empty() {
                boundaries.push(0);
                boundaries.push(base_len);
            }
            for (_, _, slen, local_start) in col_peeled {
                if slen > 0 {
                    boundaries.push(local_start);
                    boundaries.push(local_start.saturating_add(slen).min(base_len));
                }
            }
        }
    }
    if boundaries.is_empty() {
        return vec![(base_off, base_len, 0)];
    }
    boundaries.sort_unstable();
    boundaries.dedup();
    boundaries
        .windows(2)
        .filter_map(|w| {
            let len = w[1].saturating_sub(w[0]);
            (len > 0).then_some((base_off + w[0], len, w[0]))
        })
        .collect()
}

/// Decodes one prepared column into `lanes[*col_idx]` for
/// `tile_start..tile_start + tile_len`, honoring the test-only hot-loop
/// allocation guard scope.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if tile decoding fails.
fn decode_prepared_col_into_lane<'a>(
    col_idx: usize,
    prep: &'a PreparedDistinctCol,
    scratch: &'a mut ColTileScratch,
    tile_range: (usize, usize, usize),
    ancestor_mask: Option<&'a Mask>,
    lanes: &mut [Option<TileColumn<'a>>],
) -> DataFusionResult<()> {
    let (tile_start, tile_len, chunk_start) = tile_range;
    #[cfg(any(test, feature = "test-support"))]
    if matches!(prep, PreparedDistinctCol::ArrowFallback { .. }) {
        let tc = prep.decode_tile(tile_start, tile_len, chunk_start, scratch, ancestor_mask)?;
        lanes[col_idx] = Some(tc);
        return Ok(());
    }
    #[cfg(any(test, feature = "test-support"))]
    return super::worker_span::run_in_worker_hot_loop_scope(|| -> DataFusionResult<()> {
        let tc = prep.decode_tile(tile_start, tile_len, chunk_start, scratch, ancestor_mask)?;
        lanes[col_idx] = Some(tc);
        Ok(())
    });
    #[cfg(not(any(test, feature = "test-support")))]
    {
        let tc = prep.decode_tile(tile_start, tile_len, chunk_start, scratch, ancestor_mask)?;
        lanes[col_idx] = Some(tc);
        Ok(())
    }
}

impl DistinctBatchDriver<'_> {
    /// Consumes one [`VortexScanBatch`] into `self.aggregator` using
    /// [`PreparedPrimitive`] tiles (`<= 1,024` rows) and dictionary owners,
    /// falling back per-column to Arrow only for unsupported encodings.
    ///
    /// Always conjoins ancestor `StructArray` validity onto every column and
    /// checks `self.cancel` between spans and tiles.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on cancellation, Vortex decoding failure,
    /// Arrow fallback failure, or memory pool exhaustion.
    fn consume_batch(
        &mut self,
        batch: VortexScanBatch,
        raw_schema: &SchemaRef,
        needed_cols: &[usize],
        mode: FullDictFastPathMode,
    ) -> DataFusionResult<()> {
        if self.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        match batch {
            VortexScanBatch::Arrow(rb) => {
                if rb.num_rows() > 0 {
                    self.aggregator.ingest_batch_with_cancel(&rb, self.cancel)?;
                }
                Ok(())
            }
            VortexScanBatch::Vortex(chunk) => {
                if chunk.is_empty() {
                    return Ok(());
                }
                let initial_scratch_floor = estimate_tile_scratch_bytes(needed_cols, raw_schema);
                let mut outer_spans = Vec::new();
                peel_chunked_and_slice(&chunk, 0, chunk.len(), 0, &mut outer_spans);

                for (leaf, base_off, base_len, _) in outer_spans {
                    if base_len == 0 {
                        continue;
                    }
                    if self.cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    self.consume_outer_span(
                        leaf,
                        (base_off, base_len),
                        raw_schema,
                        needed_cols,
                        initial_scratch_floor,
                        mode,
                    )?;
                }
                Ok(())
            }
        }
    }

    /// Consumes one peeled outer `StructArray` span, taking the unfiltered
    /// global full-dictionary fast path when admissible and otherwise driving
    /// aligned sub-span tile ingestion.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on cancellation, decoding failure, or OOM.
    fn consume_outer_span(
        &mut self,
        leaf: VortexArrayRef,
        span: (usize, usize),
        raw_schema: &SchemaRef,
        needed_cols: &[usize],
        initial_scratch_floor: usize,
        mode: FullDictFastPathMode,
    ) -> DataFusionResult<()> {
        let (base_off, base_len) = span;
        let struct_arr = leaf
            .execute::<VortexStructArray>(self.ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let struct_validity = struct_arr
            .as_ref()
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let base_ancestor = if base_off == 0 && base_len == struct_arr.len() {
            struct_validity
        } else {
            slice_validity(&struct_validity, base_off, base_len)?
        };

        if mode != FullDictFastPathMode::Disabled
            && matches!(base_ancestor, Validity::NonNullable | Validity::AllValid)
            && self.try_ingest_span_full_dict(&struct_arr, span, raw_schema, mode)?
        {
            return Ok(());
        }

        let sub_spans = collect_dict_sub_spans(&struct_arr, needed_cols, base_off, base_len);
        for (span_off, span_len, local_start) in sub_spans {
            let span_ancestor = if local_start == 0 && span_len == base_len {
                base_ancestor.clone()
            } else {
                slice_validity(&base_ancestor, local_start, span_len)?
            };
            self.consume_sub_span(
                &struct_arr,
                (span_off, span_len),
                &span_ancestor,
                raw_schema,
                needed_cols,
                initial_scratch_floor,
            )?;
        }
        Ok(())
    }

    /// Ingests already-resolved full-dictionary backings into `self.aggregator`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on unsupported front-coded backings or OOM.
    fn ingest_resolved_full_dict_leaves(
        &mut self,
        resolved_leaves: Vec<(ResolvedDictBacking, usize)>,
    ) -> DataFusionResult<()> {
        let onpair_cache =
            crate::oracle::vortex_scan::session_decoded_onpair_cache(self.ctx.session());
        for (backing, leaf_len) in resolved_leaves {
            match backing {
                ResolvedDictBacking::Flat(retained) => {
                    self.aggregator
                        .ingest_global_full_dict(0, &retained, leaf_len)?;
                }
                ResolvedDictBacking::VarBinView { dict, validity } => {
                    let (entry_hashes, precomputed_hashes) =
                        onpair_cache.as_ref().map_or((None, 0), |cache| {
                            cache.entry_hashes_or_init(&dict, &validity)
                        });
                    self.aggregator.ingest_global_full_cached_varbinview(
                        0,
                        &dict,
                        &validity,
                        entry_hashes,
                        precomputed_hashes,
                        leaf_len,
                    )?;
                }
                ResolvedDictBacking::FrontCoded(_) => {
                    return Err(DataFusionError::Internal(
                        "front-coded dictionary not supported in whole-dict global path".to_owned(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Attempts the unfiltered global single-column `COUNT(DISTINCT bytes)`
    /// full-dictionary fast path on `struct_arr`, returning `Ok(true)` when
    /// ingested without visiting per-row codes.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on OOM, cancellation, or decoding failure.
    fn try_ingest_span_full_dict(
        &mut self,
        struct_arr: &VortexStructArray,
        span: (usize, usize),
        raw_schema: &SchemaRef,
        mode: FullDictFastPathMode,
    ) -> DataFusionResult<bool> {
        let Some(d_col_idx) = self.aggregator.is_global_single_bytes_distinct() else {
            return Ok(false);
        };
        let (base_off, base_len) = span;
        let prior_scratch = self.scratch_res.reserved();
        let whole_unfiltered_file = matches!(
            mode,
            FullDictFastPathMode::WholeUnfilteredFile | FullDictFastPathMode::ProvenWholeFileFooter
        );
        let proven_whole_file = mode == FullDictFastPathMode::ProvenWholeFileFooter;
        let Some(ExtractedFullDictLeaves {
            leaves: dict_leaves,
            staging_bytes,
        }) = try_extract_full_referenced_dict_leaves(
            struct_arr.unmasked_field(d_col_idx),
            base_off,
            base_len,
            whole_unfiltered_file,
            proven_whole_file,
            prior_scratch,
            self.scratch_res,
        )?
        else {
            return Ok(false);
        };

        let mut prepared_aux_total = staging_bytes;
        let col_field = raw_schema.field(d_col_idx);
        let mut resolved_leaves = Vec::with_capacity(dict_leaves.len());
        let mut all_resolved = true;
        for (values_arr, leaf_len) in dict_leaves {
            if let Some(retained) = extract_retained_flat_dict_any(&values_arr) {
                resolved_leaves.push((ResolvedDictBacking::Flat(retained), leaf_len));
            } else if let Some(backing) = resolve_dict_values_backing(
                &values_arr,
                col_field,
                &mut DictBackingBudget {
                    live_base_bytes: prior_scratch,
                    prepared_aux_total: &mut prepared_aux_total,
                    scratch_res: self.scratch_res,
                },
                self.ctx,
                self.cancel,
                false,
            )? {
                resolved_leaves.push((backing, leaf_len));
            } else {
                all_resolved = false;
                break;
            }
        }
        if !all_resolved {
            drop(resolved_leaves);
            self.scratch_res.sync_exact(prior_scratch)?;
            return Ok(false);
        }

        self.ingest_resolved_full_dict_leaves(resolved_leaves)?;
        self.scratch_res.sync_exact(prior_scratch)?;
        Ok(true)
    }

    /// Pre-admits and materializes the ancestor validity mask when at least one
    /// column in the sub-span uses `ArrowFallback`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on OOM or Vortex validity mask execution failure.
    fn materialize_fallback_ancestor_mask(
        &mut self,
        span_ancestor: &Validity,
        span_len: usize,
        any_arrow_fallback: bool,
        base_plus_aux: usize,
    ) -> DataFusionResult<(Option<Mask>, usize)> {
        if !any_arrow_fallback {
            return Ok((None, 0));
        }
        let mask_bytes = if matches!(span_ancestor, Validity::Array(_)) {
            span_len.div_ceil(8)
        } else {
            0
        };
        if mask_bytes > 0 {
            reserve_high_water(
                self.scratch_res,
                base_plus_aux
                    .saturating_add(mask_bytes)
                    .max(MIN_SCRATCH_RESERVATION_BYTES),
            )?;
        }
        let mask = match span_ancestor {
            Validity::NonNullable | Validity::AllValid => None,
            Validity::AllInvalid => Some(Mask::new_false(span_len)),
            Validity::Array(_) => Some(
                span_ancestor
                    .execute_mask(span_len, self.ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?,
            ),
        };
        Ok((mask, mask_bytes))
    }

    /// Prepares all `needed_cols` over one aligned sub-span and streams tiles
    /// into `self.aggregator` in `<= FALLBACK_CHUNK_ROWS` / `<= FL_CHUNK_SIZE`
    /// increments.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on cancellation, OOM, or decoding failure.
    fn consume_sub_span(
        &mut self,
        struct_arr: &VortexStructArray,
        span: (usize, usize),
        span_ancestor: &Validity,
        raw_schema: &SchemaRef,
        needed_cols: &[usize],
        initial_scratch_floor: usize,
    ) -> DataFusionResult<()> {
        let (span_off, span_len) = span;
        let base_scratch = self
            .col_scratches
            .iter()
            .map(ColTileScratch::allocated_bytes)
            .sum::<usize>()
            .max(initial_scratch_floor);
        let mut prepared_aux_total = 0usize;
        let mut prepared_cols = Vec::with_capacity(needed_cols.len());
        let mut any_arrow_fallback = false;
        for &col_idx in needed_cols {
            let allow_front_coded =
                allow_composite_front_coded_col(self.aggregator.spec(), col_idx);
            let mut prep_ctx = SpanPrepareCtx {
                base_off: span_off,
                base_len: span_len,
                ancestor: span_ancestor,
                live_base_bytes: base_scratch,
                prepared_aux_total: &mut prepared_aux_total,
                scratch_res: self.scratch_res,
                ctx: self.ctx,
                cancel: self.cancel,
            };
            let prep = prepare_column_span_with_cancel(
                struct_arr.unmasked_field(col_idx),
                raw_schema.field(col_idx),
                &mut prep_ctx,
                allow_front_coded,
            )?;
            if matches!(prep, PreparedDistinctCol::ArrowFallback { .. }) {
                any_arrow_fallback = true;
            }
            prepared_cols.push((col_idx, prep));
        }

        let (ancestor_mask, ancestor_mask_bytes) = self.materialize_fallback_ancestor_mask(
            span_ancestor,
            span_len,
            any_arrow_fallback,
            base_scratch.saturating_add(prepared_aux_total),
        )?;

        let chunk_budget = (
            initial_scratch_floor,
            prepared_aux_total,
            ancestor_mask_bytes,
            raw_schema.fields().len(),
        );
        let mut chunk_start = 0usize;
        while chunk_start < span_len {
            if self.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let chunk_len = if any_arrow_fallback {
                (span_len - chunk_start).min(FALLBACK_CHUNK_ROWS)
            } else {
                span_len - chunk_start
            };
            self.consume_prepared_chunk(
                &prepared_cols,
                (chunk_start, chunk_len),
                ancestor_mask.as_ref(),
                any_arrow_fallback,
                chunk_budget,
            )?;
            chunk_start += chunk_len;
        }
        Ok(())
    }

    /// Materializes any Arrow-fallback columns for `chunk_start..chunk_start +
    /// chunk_len` and decodes/ingests `<= FL_CHUNK_SIZE` tiles.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on cancellation, OOM, or tile decode error.
    fn consume_prepared_chunk(
        &mut self,
        prepared_cols: &[(usize, PreparedDistinctCol)],
        chunk: (usize, usize),
        ancestor_mask: Option<&Mask>,
        any_arrow_fallback: bool,
        budget: (usize, usize, usize, usize),
    ) -> DataFusionResult<()> {
        let (chunk_start, chunk_len) = chunk;
        let (initial_scratch_floor, prepared_aux_total, ancestor_mask_bytes, num_raw_cols) = budget;
        let chunk_end = chunk_start + chunk_len;
        if any_arrow_fallback {
            let pre_chunk_scratch = self
                .col_scratches
                .iter()
                .map(ColTileScratch::allocated_bytes)
                .sum::<usize>()
                .max(initial_scratch_floor);
            let est_fallback_bytes: usize = prepared_cols
                .iter()
                .map(|(_, prep)| prep.estimate_fallback_tile_bytes(chunk_len))
                .sum();
            let pre_admit_bytes = pre_chunk_scratch
                .saturating_add(prepared_aux_total)
                .saturating_add(est_fallback_bytes)
                .saturating_add(ancestor_mask_bytes)
                .max(MIN_SCRATCH_RESERVATION_BYTES);
            reserve_high_water(self.scratch_res, pre_admit_bytes)?;
            for ((_, prep), scratch) in prepared_cols.iter().zip(self.col_scratches.iter_mut()) {
                prep.materialize_fallback_chunk(chunk_start, chunk_len, scratch, self.ctx)?;
            }
            let post_chunk_scratch = self
                .col_scratches
                .iter()
                .map(ColTileScratch::allocated_bytes)
                .sum::<usize>()
                .saturating_add(prepared_aux_total)
                .saturating_add(ancestor_mask_bytes)
                .max(MIN_SCRATCH_RESERVATION_BYTES);
            reserve_high_water(self.scratch_res, post_chunk_scratch)?;
        }

        for ((_, prep), scratch) in prepared_cols.iter().zip(self.col_scratches.iter_mut()) {
            prep.ensure_scratch(scratch);
        }

        let mut tile_start = chunk_start;
        while tile_start < chunk_end {
            if self.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let tile_len = (chunk_end - tile_start).min(FL_CHUNK_SIZE);
            self.tile_cols
                .with_lanes(num_raw_cols, |lanes| -> DataFusionResult<()> {
                    for ((col_idx, prep), scratch) in
                        prepared_cols.iter().zip(self.col_scratches.iter_mut())
                    {
                        decode_prepared_col_into_lane(
                            *col_idx,
                            prep,
                            scratch,
                            (tile_start, tile_len, chunk_start),
                            ancestor_mask,
                            lanes,
                        )?;
                    }
                    self.aggregator.ingest_tile(tile_len, lanes)
                })?;
            tile_start += tile_len;
        }

        if any_arrow_fallback {
            for s in self.col_scratches.iter_mut() {
                s.fallback_arrow = None;
            }
        }
        Ok(())
    }
}

/// Consumes one [`VortexScanBatch`] into `driver.aggregator` under
/// [`FullDictFastPathMode::StrictSpanOnly`] (test entry point).
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, Vortex decoding failure,
/// Arrow fallback failure, or memory pool exhaustion.
#[cfg(test)]
fn consume_distinct_scan_batch(
    driver: &mut DistinctBatchDriver<'_>,
    batch: VortexScanBatch,
    raw_schema: &SchemaRef,
    needed_cols: &[usize],
) -> DataFusionResult<()> {
    driver.consume_batch(
        batch,
        raw_schema,
        needed_cols,
        FullDictFastPathMode::StrictSpanOnly,
    )
}

#[cfg(feature = "test-support")]
mod test_support_entry;
#[cfg(feature = "test-support")]
pub use test_support_entry::{
    CompositeDistinctObservation, TopKMultiRunMergeObservation, observe_composite_distinct_topk,
    observe_top_k_multi_run_merge, observe_top_k_scan_plan_admission,
    warm_composite_distinct_fixtures,
};

#[cfg(test)]
mod tests;
