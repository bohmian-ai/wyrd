//! [`FusedDistinctRidersExec`]: fused physical aggregate operator for exact
//! `COUNT(DISTINCT)` combined with ordinary aggregate riders (`SUM`,
//! `COUNT(*)`, `COUNT(col)`, `AVG`, `MIN`, `MAX`) over [`VortexSource`],
//! executed on the bounded `oracle/engine` (`T1`, `BlockStore`, `OwnerRegion`,
//! `OwnerFold`) and `vortex_scan/prepared_lanes` core.

pub(crate) mod extract;
pub(crate) mod ingest;
pub(crate) mod merge;
pub(crate) mod metrics;
pub(crate) mod output;
pub(crate) mod plan;
pub(crate) mod r1_convert;
pub(crate) mod spec;

use std::fmt::{self, Debug, Formatter};
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};

use arrow::array::{ArrayRef, RecordBatch, StructArray, new_null_array};
#[cfg(test)]
use arrow::datatypes::Field;
use arrow::datatypes::{DataType, SchemaRef};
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
use vortex::array::arrays::dict::DictArraySlotsExt as _;
use vortex::array::arrays::extension::ExtensionArrayExt as _;
use vortex::array::arrays::primitive::PrimitiveArrayExt as _;
use vortex::array::arrays::slice::SliceArraySlotsExt as _;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
use vortex::array::arrays::{
    Chunked, Constant, Dict, Extension, Primitive, Slice, Struct as VortexStruct, VarBin,
    VarBinView,
};
use vortex::array::{
    ArrayRef as VortexArrayRef, ArrayView, ExecutionCtx, MaskFuture, VortexSessionExecute as _,
};
use vortex::arrow::ExecuteArrowExt as _;
use vortex::dtype::{DType, PType};
use vortex::encodings::fastlanes::{
    BitPacked, BitPackedArrayExt as _, BitWidthsView, Delta, DeltaArraySlotsExt as _,
    FL_CHUNK_SIZE, FoR, FoRArrayExt as _, FoRArraySlotsExt as _, FoRReferences, RLE,
    RLEArraySlotsExt as _,
};
use vortex::encodings::fsst::{FSST, FSSTArraySlotsExt as _};
use vortex::expr::root as vortex_root;
use vortex::layout::layouts::chunked::Chunked as ChunkedLayout;
use vortex::layout::layouts::dict::Dict as DictLayoutTag;
use vortex::layout::layouts::struct_::Struct as StructLayoutTag;
use vortex::layout::layouts::zoned::Zoned as ZonedLayoutTag;
use vortex::layout::{LayoutReaderContext, LayoutRef};
use vortex::mask::Mask;
use vortex::session::VortexSession;
use vortex_datafusion::{VortexAccessPlan, VortexScanBatch, VortexSource};
use vortex_onpair::{OnPair, OnPairArraySlotsExt as _};

use crate::diagnostics::{
    BYTES_READ_METRIC, DICT_SLICES_MATERIALIZED_METRIC, FILES_OPENED_METRIC,
    FULL_STRING_FALLBACK_ROWS_METRIC, GENERIC_DECODE_SPANS_METRIC, HASHES_COMPUTED_METRIC,
    INGEST_NS_METRIC, MERGE_NS_METRIC, SCANS_BUILT_METRIC, SEGMENTS_SCANNED_METRIC,
};
use crate::vortex_engine::morsel::{MorselScheduler, file_scanned_bytes};
use crate::vortex_engine::vector::unwrap_shared;

#[cfg(test)]
pub(crate) use self::metrics::DistinctMetricsSnapshot;
use self::metrics::{DistinctExecutionMetrics, FUSED_DISTINCT_RIDER_ROWS_METRIC};
use self::spec::{DistinctValKind, FusedDistinctSpec};
use super::PREPARED_TILES_CONSUMED_METRIC;
use super::memory::{
    CancelOnDropGuard, FusedReservation, RetainedBatchStream, abort_and_drain_join_set,
};
use super::merge::DistinctTopKSpec;
use super::spec::AggregateOutputMode;
use super::work_diagnostics_enabled;

/// Metric name for query-arena bytes copied/allocated on non-dictionary
/// string fallback paths.
pub(crate) const ARENA_COPIED_BYTES_METRIC: &str = "wyrd_arena_copied_bytes";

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
    #[cfg(test)]
    composite_candidate_allocations: AtomicUsize,
    /// Maximum worker-local compact Top-K heap length observed.
    composite_max_worker_heap_len: AtomicUsize,
    /// Maximum final compact Top-K heap length observed.
    composite_max_final_heap_len: AtomicUsize,
    /// Arena payload bytes copied across all workers.
    arena_copied_bytes: AtomicUsize,
    /// Composite grouped rows resolved directly from lazy front-coded fingerprints.
    #[cfg(any(test, feature = "test-support"))]
    composite_front_coded_rows: AtomicUsize,
    /// Number of composite dictionary rows whose hash was overridden by `forced_composite_hash`.
    #[cfg(any(test, feature = "test-support"))]
    forced_composite_hash_hits: AtomicUsize,
    /// Optional query-local forced composite component hash (collision tests).
    #[cfg(any(test, feature = "test-support"))]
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
pub struct FusedDistinctRidersExec {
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
    #[cfg(test)]
    #[must_use]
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
    #[cfg(test)]
    #[inline]
    #[must_use]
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
    pub fn is_scalar_aggregate(&self) -> bool {
        self.spec.distinct_spec.is_global()
    }

    /// Returns the underlying [`FileScanConfig`] for
    /// Oracle's `OracleQueryScanStats`.
    #[inline]
    #[must_use]
    pub fn file_scan_config(&self) -> &FileScanConfig {
        &self.spec.file_scan_config
    }

    /// Returns the underlying [`VortexSource`] for physical-plan cache
    /// inspection, attempt-context binding, and in-memory rebinding.
    #[inline]
    #[must_use]
    pub fn vortex_source(&self) -> &VortexSource {
        self.spec.vortex_source.as_ref()
    }

    /// Rebinds this operator for a fresh query execution with a newly bound
    /// tenant [`VortexSource`] and an empty metrics registry.
    #[must_use]
    pub fn rebind_vortex_source(&self, bound: Arc<VortexSource>) -> Arc<Self> {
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

    /// Returns whether this plan chooses group-colocated routing under its
    /// configured target partition width (for unit/contract tests).
    #[cfg(test)]
    pub(crate) fn is_group_routed_for_test(&self) -> bool {
        let target_parts = self
            .properties
            .output_partitioning()
            .partition_count()
            .max(1);
        self.is_group_routed_for_target_partitions(target_parts)
    }

    /// Returns whether this plan chooses group-colocated routing for a given
    /// `target_partitions` session parallelism (for unit/contract tests).
    #[cfg(test)]
    pub(crate) fn is_group_routed_for_target_partitions(&self, target_partitions: usize) -> bool {
        let top_k = if self.spec.distinct_spec.output_mode.is_partial() {
            None
        } else {
            self.top_k
        };
        let target_parts = target_partitions.max(1);
        let est_rows = self
            .spec
            .file_scan_config
            .statistics()
            .num_rows
            .get_value()
            .map_or(0_u64, |&n| u64::try_from(n).unwrap_or(u64::MAX));
        let (est_groups, top_q16, dense_domain) =
            estimate_group_shape_for_spec(&self.spec, est_rows);
        build_routed_layout_for_spec(
            &self.spec,
            top_k,
            target_parts,
            (est_rows, est_groups, top_q16),
            dense_domain,
        )
        .is_ok_and(|l| l.group_words > 0 && l.fold.record.route_words == l.group_words)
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
        let prepared_tiles_consumed = diag_enabled.then(|| {
            MetricBuilder::new(&self.metrics).counter(PREPARED_TILES_CONSUMED_METRIC, partition)
        });
        let generic_decode_spans = diag_enabled.then(|| {
            MetricBuilder::new(&self.metrics).counter(GENERIC_DECODE_SPANS_METRIC, partition)
        });
        let full_string_fallback_rows = diag_enabled.then(|| {
            MetricBuilder::new(&self.metrics).counter(FULL_STRING_FALLBACK_ROWS_METRIC, partition)
        });
        let substrate = DistinctSubstrateMetrics {
            input_rows: MetricBuilder::new(&self.metrics).counter("input_rows", partition),
            files_opened: MetricBuilder::new(&self.metrics).counter(FILES_OPENED_METRIC, partition),
            scans_built: MetricBuilder::new(&self.metrics).counter(SCANS_BUILT_METRIC, partition),
            segments_scanned: MetricBuilder::new(&self.metrics)
                .counter(SEGMENTS_SCANNED_METRIC, partition),
            bytes_read: MetricBuilder::new(&self.metrics).counter(BYTES_READ_METRIC, partition),
            hashes_computed: MetricBuilder::new(&self.metrics)
                .counter(HASHES_COMPUTED_METRIC, partition),
            dict_slices: MetricBuilder::new(&self.metrics)
                .counter(DICT_SLICES_MATERIALIZED_METRIC, partition),
            arena_copied_bytes: MetricBuilder::new(&self.metrics)
                .counter(ARENA_COPIED_BYTES_METRIC, partition),
            prepared_tiles_consumed,
            generic_decode_spans,
            full_string_fallback_rows,
            ingest_ns: diag_enabled
                .then(|| MetricBuilder::new(&self.metrics).counter(INGEST_NS_METRIC, partition)),
            merge_ns: diag_enabled
                .then(|| MetricBuilder::new(&self.metrics).counter(MERGE_NS_METRIC, partition)),
            diag_counters: diag_enabled
                .then(|| DistinctDiagCounters::register(&self.metrics, partition)),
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

include!("distinct_exec/scan.rs");

/// One verified full-dictionary-domain slice discovered in a Vortex file's
/// column layout tree.
pub(crate) struct FullDictSlice {
    /// Child layout storing the dictionary value table.
    pub(crate) values_layout: LayoutRef,
    /// Child layout storing per-row dictionary codes (used by multiplicity tally).
    pub(crate) codes_layout: LayoutRef,
    /// Exact number of dictionary entries (`values_layout.row_count()`).
    pub(crate) values_len: usize,
    /// Total rows covered by this dictionary slice (`codes.row_count()`).
    pub(crate) row_count: usize,
    /// Whether `values_layout` is stored front-coded (`DictLayout::is_front_coded`).
    pub(crate) is_front_coded: bool,
    /// Whether `values_layout` is strictly lexicographically sorted (`DictLayout::is_sorted`).
    pub(crate) is_sorted: bool,
    /// The front-coded dictionary located by its layout in the inspected
    /// file, through which its resident fingerprint runs are reached; `None`
    /// before inspection, for a dictionary not front-coded, or without a
    /// bound front-coded cache.
    dictionary: Option<crate::vortex_scan::FullDomainDictionary>,
}

/// The dictionary value array read for one [`FullDictSlice`], with the
/// slice's layout-located front-coded dictionary.
pub(crate) struct FullDictValues {
    /// Raw dictionary value array.
    array: VortexArrayRef,
    /// Layout-located front-coded dictionary of `array`, if any.
    dictionary: Option<crate::vortex_scan::FullDomainDictionary>,
}

impl FullDictValues {
    /// Consumes `self`, returning the raw dictionary value array.
    pub(crate) fn into_array(self) -> VortexArrayRef {
        self.array
    }
}

impl From<&FullDictValues> for FullDictValues {
    /// Shares `values`' array and dictionary handles.
    fn from(values: &FullDictValues) -> Self {
        Self {
            array: values.array.clone(),
            dictionary: values.dictionary.clone(),
        }
    }
}

impl From<&VortexArrayRef> for FullDictValues {
    /// Wraps a bare dictionary value array with no located dictionary.
    fn from(array: &VortexArrayRef) -> Self {
        Self {
            array: array.clone(),
            dictionary: None,
        }
    }
}

/// Outcome of whole-file full-dictionary-domain admission before opening a
/// standard `VortexSource::open_scan_batches` stream.
#[cfg(test)]
#[derive(Debug)]
enum FullDictFileAdmission {
    /// Every slice in the file was ingested directly from its dictionary value
    /// layout without opening row-code streams.
    Admitted,
    /// Full-dictionary-domain proof could not be established from the file
    /// footer (partial byte range, `VortexAccessPlan`, flat layout, unproven
    /// `all_values_referenced`, or nullable ancestor struct).
    Declined,
}

#[cfg(test)]
impl FullDictFileAdmission {
    /// Returns `true` when the file was directly admitted without opening scan
    /// batches.
    #[must_use]
    fn is_admitted(&self) -> bool {
        matches!(self, Self::Admitted)
    }
}

/// Recursively verifies that every non-empty leaf in a column's layout subtree
/// is a [`DictLayoutTag`] proving `has_all_values_referenced() == true` over a
/// `Utf8` or `Binary` dictionary value table.
///
/// When `res` is `Some`, each slice's backing capacity is pre-admitted via
/// [`FusedReservation::reserve_list`] before pushing into `out`.
///
/// Returns `Ok(false)` conservatively if any slice has `all_values_referenced ==
/// false`/absent, is flat-encoded, or uses an unrecognized layout wrapper so
/// the caller falls back to full code scanning without mutating aggregator
/// state.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `res` cannot admit the
/// next slice slot before pushing into `out`.
fn collect_field_full_dict_slices(
    layout: &LayoutRef,
    out: &mut Vec<FullDictSlice>,
    res: Option<&mut FusedReservation>,
) -> DataFusionResult<bool> {
    let row_count_u64 = layout.row_count();
    if row_count_u64 == 0 {
        return Ok(true);
    }
    if let Some(dict) = layout.as_opt::<DictLayoutTag>() {
        if !dict.has_all_values_referenced() {
            return Ok(false);
        }
        let Ok(children) = layout.children() else {
            return Ok(false);
        };
        let (Some(values_layout), Some(codes_layout)) = (children.first(), children.get(1)) else {
            return Ok(false);
        };
        if !matches!(values_layout.dtype(), DType::Utf8(_) | DType::Binary(_))
            || codes_layout.row_count() != row_count_u64
        {
            return Ok(false);
        }
        let (Ok(values_len), Ok(row_count)) = (
            usize::try_from(values_layout.row_count()),
            usize::try_from(row_count_u64),
        ) else {
            return Ok(false);
        };
        if let Some(res) = res {
            res.reserve_list(out, 1)?;
        }
        out.push(FullDictSlice {
            values_layout: values_layout.clone(),
            codes_layout: codes_layout.clone(),
            values_len,
            row_count,
            is_front_coded: dict.is_front_coded(),
            is_sorted: dict.is_sorted(),
            dictionary: None,
        });
        return Ok(true);
    }
    if layout.is::<ChunkedLayout>() {
        let Ok(children) = layout.children() else {
            return Ok(false);
        };
        let mut res = res;
        for child in children {
            if child.row_count() > 0
                && !collect_field_full_dict_slices(&child, out, res.as_deref_mut())?
            {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    if layout.is::<ZonedLayoutTag>() {
        let Ok(children) = layout.children() else {
            return Ok(false);
        };
        let Some(data_child) = children.first() else {
            return Ok(false);
        };
        return collect_field_full_dict_slices(data_child, out, res);
    }
    Ok(false)
}

/// Walks a file's root layout to locate `col_name` and verify that no ancestor
/// struct/wrapper is nullable and every row in the file's column is covered by
/// eligible [`FullDictSlice`]s.
///
/// When `res` is `Some`, each slice's backing capacity is pre-admitted via
/// [`FusedReservation::reserve_list`] before pushing into `out`.
///
/// Returns `Ok(false)` conservatively whenever ancestor nullability, missing
/// field metadata, or non-dictionary slices prevent proving complete coverage.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `res` cannot admit the
/// next slice slot before pushing into `out`.
pub(crate) fn collect_column_full_dict_slices(
    root: &LayoutRef,
    col_name: &str,
    out: &mut Vec<FullDictSlice>,
    res: Option<&mut FusedReservation>,
) -> DataFusionResult<bool> {
    if root.row_count() == 0 {
        return Ok(true);
    }
    if root.dtype().is_nullable() {
        return Ok(false);
    }
    if root.is::<StructLayoutTag>() {
        let Some(struct_fields) = root.dtype().as_struct_fields_opt() else {
            return Ok(false);
        };
        let Some(field_idx) = struct_fields.find(col_name) else {
            return Ok(false);
        };
        let Ok(children) = root.children() else {
            return Ok(false);
        };
        let Some(field_layout) = children.get(field_idx) else {
            return Ok(false);
        };
        return collect_field_full_dict_slices(field_layout, out, res);
    }
    if root.is::<ChunkedLayout>() {
        let Ok(children) = root.children() else {
            return Ok(false);
        };
        let mut res = res;
        for child in children {
            if child.row_count() > 0
                && !collect_column_full_dict_slices(&child, col_name, out, res.as_deref_mut())?
            {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    if root.is::<ZonedLayoutTag>() {
        let Ok(children) = root.children() else {
            return Ok(false);
        };
        let Some(data_child) = children.first() else {
            return Ok(false);
        };
        return collect_column_full_dict_slices(data_child, col_name, out, res);
    }
    Ok(false)
}

/// Reads the raw dictionary value array for one [`FullDictSlice`] from an
/// already-opened Vortex file segment source, honoring `cancel`, paired with
/// the slice's layout-located dictionary.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or
/// [`DataFusionError::External`] if Vortex layout reading fails.
pub(crate) async fn read_full_dict_slice_values(
    slice: &FullDictSlice,
    col_name: &str,
    segment_source: Arc<dyn vortex::layout::segments::SegmentSource>,
    session: &VortexSession,
    reader_ctx: &LayoutReaderContext,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<FullDictValues> {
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
    let array = match cancel {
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
    }?;
    Ok(FullDictValues {
        array,
        dictionary: slice.dictionary.clone(),
    })
}

/// Independently readable full-dictionary-domain work item scheduled across
/// parallel scan workers.
struct FullDictSliceTask {
    /// Column name in the Vortex file struct layout.
    col_name: Arc<str>,
    /// Verified `DictLayout` values slice and row count.
    slice: FullDictSlice,
    /// Shared segment source of the already-opened Vortex file.
    segment_source: Arc<dyn vortex::layout::segments::SegmentSource>,
}

/// Footer inspection result for a candidate whole file under full-dictionary
/// admission.
enum InspectedWholeDictFile {
    /// File proved full dictionary coverage over `slices` (`0` for empty file).
    Proven {
        slices: Vec<FullDictSlice>,
        segment_source: Arc<dyn vortex::layout::segments::SegmentSource>,
    },
    /// File could not prove full dictionary coverage and must return to the
    /// parallel morsel scheduler.
    Declined,
}

/// Opens `file` and verifies from its footer whether every non-empty slice of
/// `col_name` is a `Dict` layout with `has_all_values_referenced() == true` and
/// non-nullable ancestor structs.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or Vortex file-open failure.
async fn inspect_file_full_dict_slices(
    file: &PartitionedFile,
    col_name: &str,
    object_store: &Arc<dyn ObjectStore>,
    session: &VortexSession,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<InspectedWholeDictFile> {
    if file.range.is_some() || file.extensions.get::<VortexAccessPlan>().is_some() {
        return Ok(InspectedWholeDictFile::Declined);
    }
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let open_fut = crate::vortex_scan::open_session_vortex_file(session, object_store, file);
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
        return Ok(InspectedWholeDictFile::Proven {
            slices: Vec::new(),
            segment_source: opened.segment_source(),
        });
    }
    let mut slices = Vec::new();
    if !collect_column_full_dict_slices(opened.footer().layout(), col_name, &mut slices, None)? {
        return Ok(InspectedWholeDictFile::Declined);
    }
    for slice in slices.iter_mut().filter(|slice| slice.is_front_coded) {
        slice.dictionary =
            crate::vortex_scan::FullDomainDictionary::resolve(session, file, &slice.values_layout);
    }
    Ok(InspectedWholeDictFile::Proven {
        slices,
        segment_source: opened.segment_source(),
    })
}

/// Attempts full-dictionary-domain admission for an unfiltered global single-
/// column `COUNT(DISTINCT bytes)` file, independent of execution-batch
/// boundaries (`8K–65K` rows vs `1M`-row dictionary slices).
///
/// Opens `file` through [`crate::vortex_scan::open_session_vortex_file`],
/// verifies there is no partial byte range, no [`VortexAccessPlan`] row
/// selection, no nullable ancestor struct, and that every column slice is a
/// `Dict` layout with `has_all_values_referenced() == true`. When eligible,
/// reads each slice's dictionary value set once and ingests it directly into
/// `worker` without reading per-row codes.
///
/// Returns [`FullDictFileAdmission::Declined`] without mutating `worker`
/// whenever eligibility cannot be proven.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, Vortex I/O or decoding
/// failure, or query memory-pool exhaustion.
#[cfg(test)]
async fn try_ingest_file_full_dict_domain(
    file: &PartitionedFile,
    col_field: &Field,
    object_store: &Arc<dyn ObjectStore>,
    worker: &mut ingest::EngineIngestWorker,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<FullDictFileAdmission> {
    let session = ctx.session().clone();
    let (slices, segment_source) =
        match inspect_file_full_dict_slices(file, col_field.name(), object_store, &session, cancel)
            .await?
        {
            InspectedWholeDictFile::Proven {
                slices,
                segment_source,
            } => (slices, segment_source),
            InspectedWholeDictFile::Declined => {
                return Ok(FullDictFileAdmission::Declined);
            }
        };
    let reader_ctx = LayoutReaderContext::default();

    for slice in slices {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        if slice.values_layout.row_count() == 0 {
            worker.add_empty_input_rows(slice.row_count);
            continue;
        }
        let raw_values = read_full_dict_slice_values(
            &slice,
            col_field.name(),
            Arc::clone(&segment_source),
            &session,
            &reader_ctx,
            cancel,
        )
        .await?;
        worker
            .ingest_full_dict_domain_values(&raw_values, slice.row_count, slice.is_front_coded, ctx)
            .await?;
    }

    Ok(FullDictFileAdmission::Admitted)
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
