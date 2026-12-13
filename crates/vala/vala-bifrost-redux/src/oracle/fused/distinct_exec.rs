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
#[cfg(test)]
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
    ArrayRef as VortexArrayRef, ExecutionCtx, IntoArray as _, MaskFuture, VortexSessionExecute as _,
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

use super::distinct::{
    DistinctTopKSpec, DistinctValKind, FUSED_DISTINCT_RIDER_ROWS_METRIC, FusedDistinctAggregator,
    FusedDistinctSpec, TileColumn, merge_workers_parallel,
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
#[cfg(test)]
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
    /// Number of files that fell back to normal `open_scan_batches` code scan.
    scan_fallback_files: AtomicUsize,
}

#[cfg(test)]
impl ParallelScanProbe {
    /// Creates a probe that requires `barrier_count` workers to overlap when
    /// `barrier_count > 1`.
    fn with_overlap_barrier(barrier_count: usize) -> Arc<Self> {
        Arc::new(Self {
            overlap_barrier: (barrier_count > 1)
                .then(|| Arc::new(tokio::sync::Barrier::new(barrier_count))),
            ..Self::default()
        })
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
    fn workers_spawned(&self) -> usize {
        self.workers_spawned.load(AtomicOrdering::SeqCst)
    }

    /// Returns peak simultaneous in-flight workers observed for this query.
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
    /// Optional unexecuted original child subtree retained ONLY when fused on a
    /// distributed Oracle worker so `datafusion-distributed` pre-order stage
    /// metric folding matches the serialized stage plan node count.
    metric_topology_child: Option<Arc<dyn ExecutionPlan>>,
    /// Optional query-local concurrency probe (tests only).
    #[cfg(test)]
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
            metric_topology_child: None,
            #[cfg(test)]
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
            metric_topology_child: self.metric_topology_child.clone(),
            #[cfg(test)]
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

    /// Returns a reference to the immutable specification of this operator.
    #[inline]
    #[must_use]
    pub(crate) const fn spec(&self) -> &Arc<FusedDistinctRidersSpec> {
        &self.spec
    }

    /// Attaches a query-local [`ParallelScanProbe`] for testing concurrent
    /// worker overlap and exact worker count bounds.
    #[cfg(test)]
    #[must_use]
    fn with_scan_probe(&self, probe: Arc<ParallelScanProbe>) -> Arc<Self> {
        Arc::new(Self {
            spec: Arc::clone(&self.spec),
            top_k: self.top_k,
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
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
        self.spec.distinct_spec.group_col.is_none()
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
            metric_topology_child: self.metric_topology_child.clone(),
            #[cfg(test)]
            scan_probe: self.scan_probe.clone(),
        })
    }
}

impl Debug for FusedDistinctRidersExec {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("FusedDistinctRidersExec")
            .field("mode", &self.spec.distinct_spec.output_mode)
            .field("grouped", &self.spec.distinct_spec.group_col.is_some())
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
            self.spec.distinct_spec.group_col.is_some(),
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
            metric_topology_child,
            #[cfg(test)]
            scan_probe: self.scan_probe.clone(),
        }))
    }

    fn reset_state(self: Arc<Self>) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self {
            spec: Arc::clone(&self.spec),
            top_k: self.top_k,
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: self.metric_topology_child.clone(),
            #[cfg(test)]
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
        };

        #[cfg(test)]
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
                #[cfg(test)]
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

/// Returns the decoded byte width of a fixed-width Arrow [`DataType`], or
/// `None` for variable-width / nested types.
fn arrow_fixed_byte_width(dt: &DataType) -> Option<usize> {
    match dt {
        DataType::Int8 | DataType::UInt8 => Some(1),
        DataType::Int16 | DataType::UInt16 | DataType::Float16 => Some(2),
        DataType::Int32
        | DataType::UInt32
        | DataType::Float32
        | DataType::Date32
        | DataType::Time32(_) => Some(4),
        DataType::Int64
        | DataType::UInt64
        | DataType::Float64
        | DataType::Date64
        | DataType::Time64(_)
        | DataType::Timestamp(_, _)
        | DataType::Duration(_) => Some(8),
        DataType::Decimal128(_, _) | DataType::Interval(_) => Some(16),
        DataType::Decimal256(_, _) => Some(32),
        DataType::FixedSizeBinary(w) => usize::try_from(*w).ok(),
        _ => None,
    }
}

/// Extracts a non-negative `usize` from a primitive Vortex [`vortex::scalar::Scalar`].
fn scalar_as_usize(scalar: &vortex::scalar::Scalar) -> Option<usize> {
    let prim = scalar.as_primitive_opt()?;
    match prim.ptype() {
        PType::U8 => prim.as_::<u8>().map(usize::from),
        PType::U16 => prim.as_::<u16>().map(usize::from),
        PType::U32 => prim.as_::<u32>().and_then(|v| usize::try_from(v).ok()),
        PType::U64 => prim.as_::<u64>().and_then(|v| usize::try_from(v).ok()),
        PType::I8 => prim.as_::<i8>().and_then(|v| usize::try_from(v).ok()),
        PType::I16 => prim.as_::<i16>().and_then(|v| usize::try_from(v).ok()),
        PType::I32 => prim.as_::<i32>().and_then(|v| usize::try_from(v).ok()),
        PType::I64 => prim.as_::<i64>().and_then(|v| usize::try_from(v).ok()),
        _ => None,
    }
}

/// Computes an `O(len)` (or `O(1)` for `BitPacked`/`FoR`/`Constant`) upper
/// bound on the maximum non-negative integer value stored in `arr`, without
/// decoding the array.
///
/// Returns `None` when `arr` uses an unsupported encoding.
fn max_vortex_uint_value(arr: &VortexArrayRef) -> Option<usize> {
    if arr.is_empty() {
        return Some(0);
    }
    let unwrapped = unwrap_shared(arr.clone());
    if let Some(prim) = unwrapped.as_opt::<Primitive>() {
        return match prim.ptype() {
            PType::U8 => Some(
                prim.as_slice::<u8>()
                    .iter()
                    .copied()
                    .max()
                    .map_or(0, usize::from),
            ),
            PType::U16 => Some(
                prim.as_slice::<u16>()
                    .iter()
                    .copied()
                    .max()
                    .map_or(0, usize::from),
            ),
            PType::U32 => Some(
                prim.as_slice::<u32>()
                    .iter()
                    .copied()
                    .max()
                    .map_or(0, |v| usize::try_from(v).unwrap_or(usize::MAX)),
            ),
            PType::U64 => Some(
                prim.as_slice::<u64>()
                    .iter()
                    .copied()
                    .max()
                    .map_or(0, |v| usize::try_from(v).unwrap_or(usize::MAX)),
            ),
            PType::I8 => Some(
                prim.as_slice::<i8>()
                    .iter()
                    .copied()
                    .max()
                    .map_or(0, |v| usize::try_from(v.max(0)).unwrap_or(0)),
            ),
            PType::I16 => Some(
                prim.as_slice::<i16>()
                    .iter()
                    .copied()
                    .max()
                    .map_or(0, |v| usize::try_from(v.max(0)).unwrap_or(0)),
            ),
            PType::I32 => Some(
                prim.as_slice::<i32>()
                    .iter()
                    .copied()
                    .max()
                    .map_or(0, |v| usize::try_from(v.max(0)).unwrap_or(0)),
            ),
            PType::I64 => Some(
                prim.as_slice::<i64>()
                    .iter()
                    .copied()
                    .max()
                    .map_or(0, |v| usize::try_from(v.max(0)).unwrap_or(0)),
            ),
            _ => None,
        };
    }
    if let Some(constant) = unwrapped.as_opt::<Constant>() {
        return scalar_as_usize(constant.scalar());
    }
    if let Some(bp) = unwrapped.as_opt::<BitPacked>() {
        let bw = match bp.bit_widths() {
            BitWidthsView::Global(w) => usize::from(w),
            BitWidthsView::Blocked(block_ends) => {
                // Each 1,024-element block of bit width `w` occupies `w * 128` bytes.
                let bytes_per_bit = FL_CHUNK_SIZE / 8;
                let max_block_bytes = match unwrap_shared(block_ends.clone()).as_opt::<Primitive>()
                {
                    Some(prim) if prim.ptype() == PType::U32 => prim
                        .as_slice::<u32>()
                        .windows(2)
                        .map(|w| usize::try_from(w[1].saturating_sub(w[0])).unwrap_or(usize::MAX))
                        .max()
                        .unwrap_or(0),
                    Some(prim) if prim.ptype() == PType::U64 => prim
                        .as_slice::<u64>()
                        .windows(2)
                        .map(|w| usize::try_from(w[1].saturating_sub(w[0])).unwrap_or(usize::MAX))
                        .max()
                        .unwrap_or(0),
                    _ => return None,
                };
                max_block_bytes.div_ceil(bytes_per_bit)
            }
        };
        let unpatched_max = if bw == 0 {
            0
        } else if bw >= usize::BITS as usize {
            usize::MAX
        } else {
            (1usize << bw) - 1
        };
        if let Some(patches) = bp.patches() {
            let patch_max = max_vortex_uint_value(patches.values())?;
            return Some(unpatched_max.max(patch_max));
        }
        return Some(unpatched_max);
    }
    if let Some(for_arr) = unwrapped.as_opt::<FoR>() {
        let ref_val = match for_arr.references() {
            FoRReferences::Global(scalar) => scalar_as_usize(scalar)?,
            FoRReferences::Blocked(refs_arr) => max_vortex_uint_value(refs_arr)?,
        };
        let enc_max = max_vortex_uint_value(for_arr.encoded())?;
        return Some(ref_val.saturating_add(enc_max));
    }
    if let Some(rle) = unwrapped.as_opt::<RLE>() {
        return max_vortex_uint_value(rle.values());
    }
    if let Some(dict) = unwrapped.as_opt::<Dict>() {
        return max_vortex_uint_value(dict.values());
    }
    if let Some(slice) = unwrapped.as_opt::<Slice>() {
        return max_vortex_uint_value(slice.child());
    }
    if let Some(ext) = unwrapped.as_opt::<Extension>() {
        return max_vortex_uint_value(ext.storage_array());
    }
    if let Some(chunked) = unwrapped.as_opt::<Chunked>() {
        let mut max_val = 0usize;
        for chunk in chunked.chunks() {
            max_val = max_val.max(max_vortex_uint_value(&chunk)?);
        }
        return Some(max_val);
    }
    None
}

/// Computes a strict upper bound on the maximum consecutive difference
/// `offsets[i + 1] - offsets[i]` of a monotonically non-decreasing integer
/// offset array without decoding it.
///
/// Handles `Primitive`, global-reference `FoR`, `Constant`, `Slice`, and
/// FastLanes `Delta` (combining `deltas()` for within-stripe steps and
/// `max_vortex_offset_diff(bases())` for stripe/chunk boundaries).
fn max_vortex_offset_diff(offsets: &VortexArrayRef) -> Option<usize> {
    if offsets.len() < 2 {
        return Some(0);
    }
    let unwrapped = unwrap_shared(offsets.clone());
    if let Some(slice) = unwrapped.as_opt::<Slice>() {
        return max_vortex_offset_diff(slice.child());
    }
    if let Some(for_arr) = unwrapped.as_opt::<FoR>()
        && for_arr.references().is_global()
    {
        return max_vortex_offset_diff(for_arr.encoded());
    }
    if unwrapped.as_opt::<Constant>().is_some() {
        return Some(0);
    }
    if let Some(prim) = unwrapped.as_opt::<Primitive>() {
        return match prim.ptype() {
            PType::U8 => Some(
                prim.as_slice::<u8>()
                    .windows(2)
                    .map(|w| usize::from(w[1].saturating_sub(w[0])))
                    .max()
                    .unwrap_or(0),
            ),
            PType::U16 => Some(
                prim.as_slice::<u16>()
                    .windows(2)
                    .map(|w| usize::from(w[1].saturating_sub(w[0])))
                    .max()
                    .unwrap_or(0),
            ),
            PType::U32 => Some(
                prim.as_slice::<u32>()
                    .windows(2)
                    .map(|w| usize::try_from(w[1].saturating_sub(w[0])).unwrap_or(usize::MAX))
                    .max()
                    .unwrap_or(0),
            ),
            PType::U64 => Some(
                prim.as_slice::<u64>()
                    .windows(2)
                    .map(|w| usize::try_from(w[1].saturating_sub(w[0])).unwrap_or(usize::MAX))
                    .max()
                    .unwrap_or(0),
            ),
            PType::I32 => Some(
                prim.as_slice::<i32>()
                    .windows(2)
                    .map(|w| usize::try_from(w[1].saturating_sub(w[0]).max(0)).unwrap_or(0))
                    .max()
                    .unwrap_or(0),
            ),
            PType::I64 => Some(
                prim.as_slice::<i64>()
                    .windows(2)
                    .map(|w| usize::try_from(w[1].saturating_sub(w[0]).max(0)).unwrap_or(0))
                    .max()
                    .unwrap_or(0),
            ),
            _ => None,
        };
    }
    if let Some(delta) = unwrapped.as_opt::<Delta>() {
        let max_delta = max_vortex_uint_value(delta.deltas())?;
        let max_base_diff = max_vortex_offset_diff(delta.bases())?;
        return Some(max_delta.max(max_base_diff));
    }
    None
}

/// Computes a strict `O(dict_len)` upper bound on the maximum single-element
/// decoded payload width (in bytes) across `values`.
///
/// Used by [`estimate_vortex_decoded_array_bytes`] when expanding a Vortex
/// `Dict` into a flat Arrow column so skewed dictionaries (for example,
/// 65,536 rows selecting mostly one 4 KiB entry out of 256) never under-admit
/// before `execute_arrow`.
///
/// For `VarBinView`, `VarBin`, `FSST`, `OnPair`, `Constant`, `Slice`,
/// `Extension`, nested `Dict`, and `Chunked` value arrays this inspects
/// per-entry lengths directly without decoding or allocating. For truly opaque
/// value encodings where per-entry lengths cannot be read without decoding, it
/// falls back to `vals_decoded`, which is a mathematical upper bound on any
/// single entry.
fn max_vortex_value_bytes(
    values: &VortexArrayRef,
    target_dt: &DataType,
    vals_decoded: usize,
) -> usize {
    if values.is_empty() {
        return 0;
    }
    if let Some(w) = arrow_fixed_byte_width(target_dt) {
        return w;
    }
    if matches!(target_dt, DataType::Boolean) {
        return 1;
    }
    let unwrapped = unwrap_shared(values.clone());
    if let Some(slice) = unwrapped.as_opt::<Slice>() {
        return max_vortex_value_bytes(slice.child(), target_dt, vals_decoded);
    }
    if let Some(ext) = unwrapped.as_opt::<Extension>() {
        return max_vortex_value_bytes(ext.storage_array(), target_dt, vals_decoded);
    }
    if let Some(inner_dict) = unwrapped.as_opt::<Dict>() {
        return max_vortex_value_bytes(inner_dict.values(), target_dt, vals_decoded);
    }
    if let Some(vbv) = unwrapped.as_opt::<VarBinView>() {
        return vbv
            .views()
            .iter()
            .map(|v| usize::try_from(v.len()).unwrap_or(usize::MAX))
            .max()
            .unwrap_or(0);
    }
    if let Some(fsst) = unwrapped.as_opt::<FSST>()
        && let Some(max_len) = max_vortex_uint_value(fsst.uncompressed_lengths())
    {
        return max_len;
    }
    if let Some(onpair) = unwrapped.as_opt::<OnPair>()
        && let Some(max_len) = max_vortex_uint_value(onpair.uncompressed_lengths())
    {
        return max_len;
    }
    if let Some(vb) = unwrapped.as_opt::<VarBin>()
        && let Some(max_diff) = max_vortex_offset_diff(vb.offsets())
    {
        return max_diff;
    }
    if let Some(constant) = unwrapped.as_opt::<Constant>() {
        let scalar = constant.scalar();
        return match target_dt {
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => scalar
                .as_utf8_opt()
                .and_then(|s| s.value())
                .map_or(0, |v| v.len()),
            DataType::Binary | DataType::LargeBinary | DataType::BinaryView => scalar
                .as_binary_opt()
                .and_then(|b| b.value())
                .map_or(0, vortex::buffer::Buffer::len),
            _ => vals_decoded,
        };
    }
    if let Some(chunked) = unwrapped.as_opt::<Chunked>() {
        return chunked
            .chunks()
            .iter()
            .map(|c| {
                let c_decoded = estimate_vortex_decoded_array_bytes(c, target_dt, c.len());
                max_vortex_value_bytes(c, target_dt, c_decoded)
            })
            .max()
            .unwrap_or(0);
    }
    vals_decoded
}

/// Estimates a conservative decoded Arrow buffer upper bound in bytes for a
/// single Vortex array converted to `target_dt` over `row_count` rows, BEFORE
/// `execute_arrow` allocates.
///
/// Accounts for compressed encodings whose encoded `nbytes()` is far smaller
/// than their decoded Arrow representation (`Constant`, `Dict`, `BitPacked`,
/// `RLE`, `FoR`, `FSST`, `Chunked`, `Struct`), returning at least
/// `array.nbytes()`.
pub(super) fn estimate_vortex_decoded_array_bytes(
    array: &VortexArrayRef,
    target_dt: &DataType,
    row_count: usize,
) -> usize {
    let unwrapped = unwrap_shared(array.clone());
    let encoded_bytes = usize::try_from(unwrapped.nbytes()).unwrap_or(usize::MAX);
    let validity_bytes = row_count.div_ceil(8);

    if let Some(chunked) = unwrapped.as_opt::<Chunked>() {
        let mut total = 0usize;
        for chunk in chunked.chunks() {
            let chunk_rows = chunk.len().min(row_count);
            total = total.saturating_add(estimate_vortex_decoded_array_bytes(
                &chunk, target_dt, chunk_rows,
            ));
        }
        return total.max(encoded_bytes);
    }

    if let Some(struct_arr) = unwrapped.as_opt::<VortexStruct>()
        && let DataType::Struct(fields) = target_dt
    {
        let mut total = validity_bytes;
        for (field_arr, field) in struct_arr.iter_unmasked_fields().zip(fields.iter()) {
            total = total.saturating_add(estimate_vortex_decoded_array_bytes(
                field_arr,
                field.data_type(),
                row_count,
            ));
        }
        return total.max(encoded_bytes);
    }

    if let Some(constant) = unwrapped.as_opt::<Constant>() {
        let scalar = constant.scalar();
        let payload = if let Some(w) = arrow_fixed_byte_width(target_dt) {
            row_count.saturating_mul(w)
        } else if matches!(target_dt, DataType::Boolean) {
            row_count.div_ceil(8)
        } else {
            let elem_bytes = match target_dt {
                DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => scalar
                    .as_utf8_opt()
                    .and_then(|s| s.value())
                    .map_or(0, |v| v.len()),
                DataType::Binary | DataType::LargeBinary | DataType::BinaryView => scalar
                    .as_binary_opt()
                    .and_then(|b| b.value())
                    .map_or(0, vortex::buffer::Buffer::len),
                _ => 16,
            };
            row_count
                .saturating_mul(elem_bytes)
                .saturating_add(row_count.saturating_mul(16))
        };
        return payload.saturating_add(validity_bytes).max(encoded_bytes);
    }

    if let Some(dict) = unwrapped.as_opt::<Dict>() {
        let codes = dict.codes();
        let values = dict.values();
        if let DataType::Dictionary(key_dt, val_dt) = target_dt {
            let codes_bytes = estimate_vortex_decoded_array_bytes(codes, key_dt, row_count);
            let vals_bytes = estimate_vortex_decoded_array_bytes(values, val_dt, values.len());
            return codes_bytes
                .saturating_add(vals_bytes)
                .saturating_add(validity_bytes)
                .max(encoded_bytes);
        }
        // Expanding a dictionary into a flat Arrow column can materialize up
        // to `row_count * max_value_bytes` payload bytes plus Arrow
        // view/offset buffers and validity bitmap.
        let vals_decoded = estimate_vortex_decoded_array_bytes(values, target_dt, values.len());
        if let Some(w) = arrow_fixed_byte_width(target_dt) {
            return row_count
                .saturating_mul(w)
                .saturating_add(validity_bytes)
                .max(vals_decoded)
                .max(encoded_bytes);
        }
        if matches!(target_dt, DataType::Boolean) {
            return row_count
                .div_ceil(8)
                .saturating_add(validity_bytes)
                .max(vals_decoded)
                .max(encoded_bytes);
        }
        // Arrow `Utf8View` / `BinaryView` shares `dict.values()` data buffers
        // zero-copy via `take_varbinview` and only allocates 16 B/row views
        // plus validity, never duplicating payload bytes per row.
        if matches!(target_dt, DataType::Utf8View | DataType::BinaryView) {
            return vals_decoded
                .saturating_add(row_count.saturating_mul(16))
                .saturating_add(validity_bytes)
                .max(encoded_bytes);
        }
        let max_val_bytes = max_vortex_value_bytes(values, target_dt, vals_decoded);
        return row_count
            .saturating_mul(max_val_bytes)
            .saturating_add(row_count.saturating_mul(16))
            .saturating_add(validity_bytes)
            .max(vals_decoded)
            .max(encoded_bytes);
    }

    let logical_dt = match target_dt {
        DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
        other => other,
    };
    if let Some(w) = arrow_fixed_byte_width(logical_dt) {
        return row_count
            .saturating_mul(w)
            .saturating_add(validity_bytes)
            .max(encoded_bytes);
    }
    match logical_dt {
        DataType::Boolean => row_count
            .div_ceil(8)
            .saturating_add(validity_bytes)
            .max(encoded_bytes),
        DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView => encoded_bytes
            .saturating_mul(8)
            .saturating_add(row_count.saturating_mul(16))
            .saturating_add(validity_bytes),
        _ => encoded_bytes
            .max(row_count.saturating_mul(16))
            .saturating_add(validity_bytes),
    }
}

/// Converts one [`VortexScanBatch`] into an Arrow [`RecordBatch`] matching
/// `raw_schema`, returning `Ok(None)` for empty batches.
///
/// Callers must pre-admit a decoded-size upper bound against
/// [`FusedReservation`] before calling this helper and reconcile the live
/// reservation to `batch.get_array_memory_size()` while the returned batch
/// remains alive.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if Vortex Arrow execution or batch
/// construction fails.
pub(super) fn scan_batch_to_record_batch(
    batch: VortexScanBatch,
    raw_schema: &SchemaRef,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<Option<RecordBatch>> {
    match batch {
        VortexScanBatch::Arrow(rb) => Ok((rb.num_rows() > 0).then_some(rb)),
        VortexScanBatch::Vortex(arr) => {
            if arr.is_empty() {
                return Ok(None);
            }
            let target_field = arrow::datatypes::Field::new(
                "root",
                DataType::Struct(raw_schema.fields().clone()),
                false,
            );
            let arrow_arr = arr
                .execute_arrow(Some(&target_field), ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let struct_arr = arrow_arr
                .as_any()
                .downcast_ref::<StructArray>()
                .ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "expected StructArray from Vortex scan batch, got {:?}",
                        arrow_arr.data_type()
                    ))
                })?;
            let rb = RecordBatch::try_new(Arc::clone(raw_schema), struct_arr.columns().to_vec())
                .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
            Ok((rb.num_rows() > 0).then_some(rb))
        }
    }
}

/// Per-partition substrate diagnostic counter handles emitted by
/// [`FusedDistinctRidersExec`].
#[derive(Clone)]
struct DistinctSubstrateMetrics {
    /// Storage files opened across workers.
    files_opened: datafusion::physical_plan::metrics::Count,
    /// Physical scans built across workers.
    scans_built: datafusion::physical_plan::metrics::Count,
    /// Column segments scanned across workers.
    segments_scanned: datafusion::physical_plan::metrics::Count,
    /// Scheduled storage bytes scanned across workers.
    bytes_read: datafusion::physical_plan::metrics::Count,
    /// Key/distinct hashes computed across workers.
    hashes_computed: datafusion::physical_plan::metrics::Count,
    /// Dictionary slices materialized/bound across workers.
    dict_slices_materialized: datafusion::physical_plan::metrics::Count,
    /// Proven full-dictionary domains admitted onto cached owner runs across workers.
    full_dict_owner_run_hits: datafusion::physical_plan::metrics::Count,
    /// Rows whose dictionary codes or raw bytes were visited on fallback paths.
    row_code_visits: datafusion::physical_plan::metrics::Count,
    /// Query-arena bytes copied/allocated on fallback paths across workers.
    arena_copied_bytes: datafusion::physical_plan::metrics::Count,
    /// Global bytes distinct fallback tiles/batches across workers.
    fallback_hits: datafusion::physical_plan::metrics::Count,
    /// Nanoseconds spent in ingest (allocated only when `work_diagnostics_enabled()`).
    ingest_ns: Option<datafusion::physical_plan::metrics::Count>,
    /// Nanoseconds spent in merge (allocated only when `work_diagnostics_enabled()`).
    merge_ns: Option<datafusion::physical_plan::metrics::Count>,
}

/// Estimates conservative heap bytes needed for `coalesce_full_file_ranges`
/// temporary tables, coalesced output `PartitionedFile` clones, and per-group
/// routing vectors so [`execute_distinct_riders_scan`] pre-admits on the query
/// `MemoryPool` before allocating.
fn estimate_distinct_coalesce_sched_bytes(file_groups: &[FileGroup]) -> usize {
    let mut total_files = 0_usize;
    let mut owned_bytes = 0_usize;
    for fg in file_groups {
        for f in fg.files() {
            total_files = total_files.saturating_add(1);
            owned_bytes = owned_bytes
                .saturating_add(f.object_meta.location.as_ref().len())
                .saturating_add(f.object_meta.e_tag.as_ref().map_or(0, String::len))
                .saturating_add(f.object_meta.version.as_ref().map_or(0, String::len))
                .saturating_add(f.partition_values.len().saturating_mul(
                    size_of::<datafusion::scalar::ScalarValue>().saturating_add(32),
                ));
        }
    }
    let entries_bytes = total_files.saturating_mul(size_of::<(usize, usize)>());
    let by_path_bytes = total_files.saturating_mul(
        size_of::<&str>()
            .saturating_add(size_of::<Vec<usize>>())
            .saturating_add(size_of::<usize>())
            .saturating_add(24),
    );
    let actions_bytes = total_files;
    let out_bytes = total_files
        .saturating_mul(size_of::<(usize, PartitionedFile)>())
        .saturating_add(owned_bytes);
    let routing_outer_bytes = file_groups
        .len()
        .saturating_mul(size_of::<Vec<PartitionedFile>>());
    let routing_inner_bytes = total_files
        .saturating_mul(2)
        .saturating_mul(size_of::<(usize, PartitionedFile)>());
    entries_bytes
        .saturating_add(by_path_bytes)
        .saturating_add(actions_bytes)
        .saturating_add(out_bytes)
        .saturating_add(routing_outer_bytes)
        .saturating_add(routing_inner_bytes)
}

/// Estimates retained heap bytes for a `Vec<(usize, PartitionedFile)>` queue
/// (backing capacity plus owned `PartitionedFile` metadata).
fn estimate_retained_file_queue_bytes(
    files: &[(usize, PartitionedFile)],
    capacity: usize,
) -> usize {
    let owned_bytes: usize =
        files.iter().fold(0_usize, |acc, (_, f)| {
            acc.saturating_add(f.object_meta.location.as_ref().len())
                .saturating_add(f.object_meta.e_tag.as_ref().map_or(0, String::len))
                .saturating_add(f.object_meta.version.as_ref().map_or(0, String::len))
                .saturating_add(f.partition_values.len().saturating_mul(
                    size_of::<datafusion::scalar::ScalarValue>().saturating_add(32),
                ))
        });
    capacity
        .saturating_mul(size_of::<(usize, PartitionedFile)>())
        .saturating_add(owned_bytes)
}

/// Executes the fused distinct+rider scan across all files (or only
/// `partition_filter`'s file group in `Partial` mode) using bounded parallel
/// `MorselScheduler` + `tokio::task::JoinSet` workers (`W = min(target_partitions, morsels)`)
/// and emits a single [`RecordBatch`] matching `spec.output_schema` paired with
/// its live output [`FusedReservation`] to retain in stream state until
/// emitted or dropped.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, object-store/Vortex scan
/// error, memory pool exhaustion, or Arrow batch construction error.
async fn execute_distinct_riders_scan(
    spec: Arc<FusedDistinctRidersSpec>,
    top_k: Option<DistinctTopKSpec>,
    context: Arc<TaskContext>,
    partition_filter: Option<usize>,
    diag_rider_rows: Option<datafusion::physical_plan::metrics::Count>,
    substrate: DistinctSubstrateMetrics,
    #[cfg(test)] scan_probe: Option<Arc<ParallelScanProbe>>,
) -> DataFusionResult<(RecordBatch, Option<FusedReservation>)> {
    let pool = Arc::clone(context.memory_pool());
    let attempt_cancel = crate::oracle::bindings::bindings_for_task(&context)
        .ok()
        .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()));

    crate::oracle::vortex_scan::bind_source_attempt_context(
        &spec.vortex_source,
        attempt_cancel.clone(),
        Some(Arc::clone(&pool)),
    );

    let filtered_fsc = partition_filter.map(|p| {
        let mut fsc = spec.file_scan_config.clone();
        fsc.file_groups = spec
            .file_scan_config
            .file_groups
            .get(p)
            .cloned()
            .into_iter()
            .collect();
        fsc
    });
    let effective_fsc = filtered_fsc.as_ref().unwrap_or(&spec.file_scan_config);
    let target_partitions = context.session_config().target_partitions().max(1);
    let merge_mode = spec.distinct_spec.output_mode;
    let effective_top_k = if merge_mode.is_partial() { None } else { top_k };

    if let Some(tk) = effective_top_k
        && tk.limit == 0
    {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
        ));
    }

    let mut coalesce_res = FusedReservation::new("FusedDistinctRidersExec[coalesce]", &pool);
    coalesce_res.sync_exact(estimate_distinct_coalesce_sched_bytes(
        &effective_fsc.file_groups,
    ))?;
    let coalesced_files = super::top_k_scan::coalesce_full_file_ranges(&effective_fsc.file_groups);
    let total_files = coalesced_files.len();

    let full_dict_col_idx = (!spec.has_filter
        && spec.distinct_spec.group_col.is_none()
        && spec.distinct_spec.riders.is_empty()
        && spec.distinct_spec.distincts.len() == 1
        && spec.distinct_spec.distincts[0].val_kind == DistinctValKind::Bytes)
        .then(|| spec.distinct_spec.distincts[0].col_idx);

    let mut whole_dict_files: Vec<(usize, PartitionedFile)> = Vec::new();
    let mut morsel_groups: Vec<Vec<PartitionedFile>> =
        vec![Vec::new(); effective_fsc.file_groups.len()];
    let mut morsel_file_count = 0usize;
    for (group_idx, file) in coalesced_files {
        if full_dict_col_idx.is_some()
            && file.range.is_none()
            && file.extensions.get::<VortexAccessPlan>().is_none()
        {
            whole_dict_files.push((group_idx, file));
        } else if let Some(slot) = morsel_groups.get_mut(group_idx) {
            slot.push(file);
            morsel_file_count = morsel_file_count.saturating_add(1);
        }
    }
    // Reverse so `.pop()` dispatches whole files in deterministic original order.
    whole_dict_files.reverse();
    whole_dict_files.shrink_to_fit();

    let mut scheduler_res = FusedReservation::new("FusedDistinctRidersExec[scheduler]", &pool);
    let (scheduler, mut seeded_morsels) = if morsel_file_count > 0 {
        let mut coalesced_fsc = effective_fsc.clone();
        coalesced_fsc.file_groups = morsel_groups.into_iter().map(FileGroup::new).collect();
        let seed_bytes = target_partitions.saturating_mul(size_of::<(usize, Morsel)>());
        let sched = Arc::new(MorselScheduler::try_new_reserved(
            &coalesced_fsc,
            target_partitions,
            seed_bytes,
            &mut scheduler_res,
        )?);
        let mut seeded = Vec::with_capacity(target_partitions);
        for worker_idx in 0..target_partitions {
            match sched.next_for_worker(worker_idx) {
                Some(first_morsel) => seeded.push(first_morsel),
                None => break,
            }
        }
        (Some(sched), seeded)
    } else {
        drop(morsel_groups);
        (None, Vec::new())
    };
    coalesce_res.sync_exact(estimate_retained_file_queue_bytes(
        &whole_dict_files,
        whole_dict_files.capacity(),
    ))?;

    let whole_dict_count = whole_dict_files.len();
    // Never cap below `seeded_morsels.len()`: a single multi-morsel file
    // (`total_files == 1`) can produce up to `target_partitions` seeded
    // morsels, and every seed must be handed to a worker.
    let worker_count = target_partitions.min(whole_dict_count.max(seeded_morsels.len()));

    let (raw_batch, mut output_res) = if total_files == 0 || worker_count == 0 {
        drop(whole_dict_files);
        drop(coalesce_res);
        drop(scheduler);
        drop(scheduler_res);
        merge_workers_parallel(
            spec.distinct_spec.clone(),
            Vec::new(),
            merge_mode,
            Arc::clone(&pool),
            target_partitions,
            attempt_cancel.as_ref(),
            effective_top_k,
        )
        .await?
    } else {
        let estimated_records = spec
            .file_scan_config
            .statistics()
            .num_rows
            .get_value()
            .map_or(0u64, |&n| u64::try_from(n).unwrap_or(u64::MAX));
        let share_bytes = match pool.memory_limit() {
            datafusion::execution::memory_pool::MemoryLimit::Finite(limit) => {
                let avail = limit.saturating_sub(pool.reserved());
                let divisor = worker_count.max(1).saturating_mul(2);
                u64::try_from((avail / divisor).min(crate::oracle::memory::MAX_OWNER_REGION_BYTES))
                    .unwrap_or(u64::MAX)
            }
            datafusion::execution::memory_pool::MemoryLimit::Infinite
            | datafusion::execution::memory_pool::MemoryLimit::Unknown => 0,
        };
        let whole_dict_queue = Arc::new(Mutex::new(whole_dict_files));
        let needed_cols: Arc<Vec<usize>> = Arc::new(collect_needed_columns(&spec.distinct_spec));
        let scratch_bytes = estimate_tile_scratch_bytes(&needed_cols, &spec.raw_schema);
        let object_store = context
            .runtime_env()
            .object_store(&spec.file_scan_config.object_store_url)?;
        let vx_session = spec.vortex_source.vortex_session().clone();

        #[cfg(test)]
        if let Some(ref probe) = scan_probe {
            probe
                .workers_spawned
                .store(worker_count, AtomicOrdering::SeqCst);
        }

        let invocation_cancel = match &attempt_cancel {
            Some(parent) => parent.child_token(),
            None => CancellationToken::new(),
        };
        let _cancel_on_drop = CancelOnDropGuard(invocation_cancel.clone());
        let ingest_start = substrate
            .ingest_ns
            .as_ref()
            .map(|_| std::time::Instant::now());
        let mut join_set: tokio::task::JoinSet<DataFusionResult<FusedDistinctAggregator>> =
            tokio::task::JoinSet::new();

        seeded_morsels.reverse();
        for worker_idx in 0..worker_count {
            let first_morsel = seeded_morsels.pop();
            let sched = scheduler.clone();
            let whole_queue = Arc::clone(&whole_dict_queue);
            let spec_w = Arc::clone(&spec);
            let needed_w = Arc::clone(&needed_cols);
            let store_w = Arc::clone(&object_store);
            let pool_w = Arc::clone(&pool);
            let sess_w = vx_session.clone();
            let cancel_w = Some(invocation_cancel.clone());
            let diag_w = diag_rider_rows.clone();
            let files_opened_w = substrate.files_opened.clone();
            let scans_built_w = substrate.scans_built.clone();
            let segments_scanned_w = substrate.segments_scanned.clone();
            let bytes_read_w = substrate.bytes_read.clone();
            let hashes_computed_w = substrate.hashes_computed.clone();
            let dict_slices_w = substrate.dict_slices_materialized.clone();
            let full_dict_owner_run_hits_w = substrate.full_dict_owner_run_hits.clone();
            let row_code_visits_w = substrate.row_code_visits.clone();
            let arena_copied_bytes_w = substrate.arena_copied_bytes.clone();
            let fallback_hits_w = substrate.fallback_hits.clone();
            #[cfg(test)]
            let probe_w = scan_probe.clone();

            join_set.spawn(async move {
                let worker_id = u32::try_from(worker_idx).map_err(|_| {
                    DataFusionError::Internal(format!(
                        "worker index {worker_idx} exceeds u32::MAX"
                    ))
                })?;
                let mut aggregator = FusedDistinctAggregator::for_estimate(
                    spec_w.distinct_spec.clone(),
                    Arc::clone(&pool_w),
                    diag_w,
                    worker_id, estimated_records, worker_count.max(target_partitions), share_bytes,
                );
                if let Some(onpair_cache) =
                    crate::oracle::vortex_scan::session_decoded_onpair_cache(&sess_w)
                {
                    aggregator.set_owner_run_cache(Arc::clone(onpair_cache.owner_run_cache()));
                }
                let mut scratch_res = FusedReservation::new(
                    format!("FusedDistinctRidersExec::tile_scratch[{worker_idx}]"),
                    &pool_w,
                );
                scratch_res.sync_exact(scratch_bytes)?;
                let mut col_scratches: Vec<ColTileScratch> =
                    needed_w.iter().map(|_| ColTileScratch::default()).collect();
                let mut tile_cols = TileColsScratch::with_capacity(spec_w.raw_schema.fields().len());
                let mut ctx = sess_w.create_execution_ctx();
                let mut w_files_opened = 0usize;
                let mut w_scans_built = 0usize;
                let mut w_segments_scanned = 0usize;
                let mut w_bytes_read = 0usize;

                #[cfg(test)]
                if let Some(ref probe) = probe_w {
                    probe.enter();
                    if let Some(ref barrier) = probe.overlap_barrier {
                        barrier.wait().await;
                    }
                }

                let pop_whole_file = |queue: &Mutex<Vec<(usize, PartitionedFile)>>| {
                    queue.lock().ok().and_then(|mut guard| guard.pop())
                };

                let scan_res: DataFusionResult<()> = async {
                    // Phase 1: attempt full-dictionary-domain admission on
                    // whole coalesced files before any byte-range splitting.
                    while let Some((group_idx, file)) = pop_whole_file(&whole_queue) {
                        if cancel_w
                            .as_ref()
                            .is_some_and(CancellationToken::is_cancelled)
                        {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        let mut proven_whole_file_all_values_referenced = false;
                        if let Some(d_col_idx) = full_dict_col_idx {
                            let col_field = spec_w.raw_schema.field(d_col_idx);
                            match try_ingest_file_full_dict_domain(
                                &file,
                                col_field,
                                &sess_w,
                                &store_w,
                                &mut scratch_res,
                                &mut aggregator,
                                &mut ctx,
                                cancel_w.as_ref(),
                            )
                            .await?
                            {
                                FullDictFileAdmission::Admitted { slices } => {
                                    w_files_opened = w_files_opened.saturating_add(1);
                                    w_scans_built = w_scans_built.saturating_add(1);
                                    w_segments_scanned = w_segments_scanned.saturating_add(slices);
                                    w_bytes_read =
                                        w_bytes_read.saturating_add(file_scanned_bytes(&file));
                                    #[cfg(test)]
                                    if let Some(ref probe) = probe_w {
                                        probe
                                            .full_dict_files_admitted
                                            .fetch_add(1, AtomicOrdering::SeqCst);
                                    }
                                    continue;
                                }
                                FullDictFileAdmission::ProvenWholeFileScan => {
                                    w_files_opened = w_files_opened.saturating_add(1);
                                    proven_whole_file_all_values_referenced = true;
                                }
                                FullDictFileAdmission::Declined { opened_file } => {
                                    if opened_file {
                                        w_files_opened = w_files_opened.saturating_add(1);
                                    }
                                }
                            }
                        }
                        // Open via `VortexSource::open_scan_batches`. When
                        // `proven_whole_file_all_values_referenced` is `true`,
                        // the file footer already proved every column slice is
                        // a fully-referenced `DictLayout` and `open_scan_batches`
                        // supplies `CachedSegments` / `SegmentIdentity` so
                        // `ImmutableFileCache` and `DictOwnerRunCache` hit in O(1).
                        #[cfg(test)]
                        if let Some(ref probe) = probe_w {
                            if proven_whole_file_all_values_referenced {
                                probe
                                    .full_dict_files_admitted
                                    .fetch_add(1, AtomicOrdering::SeqCst);
                            } else {
                                probe
                                    .scan_fallback_files
                                    .fetch_add(1, AtomicOrdering::SeqCst);
                            }
                        }
                        w_files_opened = w_files_opened.saturating_add(1);
                        w_scans_built = w_scans_built.saturating_add(1);
                        w_bytes_read = w_bytes_read.saturating_add(file_scanned_bytes(&file));
                        let actual_group_idx = partition_filter.unwrap_or(group_idx);
                        let open_fut = spec_w.vortex_source.open_scan_batches(
                            Arc::clone(&store_w),
                            &spec_w.file_scan_config,
                            actual_group_idx,
                            file,
                        )?;
                        let mut batch_stream = match &cancel_w {
                            Some(token) => tokio::select! {
                                biased;
                                () = token.cancelled() => {
                                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                                }
                                res = open_fut => res?,
                            },
                            None => open_fut.await?,
                        };
                        loop {
                            let next_item = match &cancel_w {
                                Some(token) => tokio::select! {
                                    biased;
                                    () = token.cancelled() => {
                                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                                    }
                                    item = batch_stream.next() => item,
                                },
                                None => batch_stream.next().await,
                            };
                            let Some(item) = next_item else {
                                break;
                            };
                            let scan_batch = item?;
                            w_segments_scanned = w_segments_scanned.saturating_add(1);
                            consume_distinct_scan_batch_inner(
                                scan_batch,
                                &spec_w.raw_schema,
                                &needed_w,
                                &mut col_scratches,
                                &mut tile_cols,
                                &mut scratch_res,
                                &mut aggregator,
                                &mut ctx,
                                cancel_w.as_ref(),
                                !spec_w.has_filter && spec_w.vortex_source.predicate().is_none(),
                                !spec_w.has_filter && spec_w.vortex_source.predicate().is_none(),
                                proven_whole_file_all_values_referenced
                                    && !spec_w.has_filter
                                    && spec_w.vortex_source.predicate().is_none(),
                            )?;
                        }
                    }

                    // Phase 2: scan morsel-scheduled files (partial byte ranges,
                    // access-planned files, filtered queries, and non-full-dict
                    // distinct queries).
                    let mut next_morsel = first_morsel.or_else(|| {
                        sched
                            .as_ref()
                            .and_then(|s| s.next_for_worker(worker_idx))
                    });
                    while let Some(morsel) = next_morsel {
                        if cancel_w
                            .as_ref()
                            .is_some_and(CancellationToken::is_cancelled)
                        {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        #[cfg(test)]
                        if let Some(ref probe) = probe_w {
                            probe
                                .scan_fallback_files
                                .fetch_add(1, AtomicOrdering::SeqCst);
                        }
                        w_files_opened = w_files_opened.saturating_add(1);
                        w_scans_built = w_scans_built.saturating_add(1);
                        w_bytes_read =
                            w_bytes_read.saturating_add(file_scanned_bytes(&morsel.file));
                        let morsel_is_whole_file = morsel.file.range.is_none()
                            && morsel.file.extensions.get::<VortexAccessPlan>().is_none();
                        let actual_group_idx = partition_filter.unwrap_or(morsel.group_idx);
                        let open_fut = spec_w.vortex_source.open_scan_batches(
                            Arc::clone(&store_w),
                            &spec_w.file_scan_config,
                            actual_group_idx,
                            morsel.file,
                        )?;
                        let mut batch_stream = match &cancel_w {
                            Some(token) => tokio::select! {
                                biased;
                                () = token.cancelled() => {
                                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                                }
                                res = open_fut => res?,
                            },
                            None => open_fut.await?,
                        };
                        loop {
                            let next_item = match &cancel_w {
                                Some(token) => tokio::select! {
                                    biased;
                                    () = token.cancelled() => {
                                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                                    }
                                    item = batch_stream.next() => item,
                                },
                                None => batch_stream.next().await,
                            };
                            let Some(item) = next_item else {
                                break;
                            };
                            let scan_batch = item?;
                            w_segments_scanned = w_segments_scanned.saturating_add(1);
                            consume_distinct_scan_batch_inner(
                                scan_batch,
                                &spec_w.raw_schema,
                                &needed_w,
                                &mut col_scratches,
                                &mut tile_cols,
                                &mut scratch_res,
                                &mut aggregator,
                                &mut ctx,
                                cancel_w.as_ref(),
                                !spec_w.has_filter && spec_w.vortex_source.predicate().is_none(),
                                !spec_w.has_filter
                                    && spec_w.vortex_source.predicate().is_none()
                                    && morsel_is_whole_file,
                                false,
                            )?;
                        }
                        next_morsel = sched
                            .as_ref()
                            .and_then(|s| s.next_for_worker(worker_idx));
                    }
                    Ok(())
                }
                .await;

                #[cfg(test)]
                if let Some(ref probe) = probe_w {
                    probe.leave();
                }

                aggregator.unbind_dict_caches();
                drop(tile_cols);
                drop(col_scratches);
                drop(scratch_res);
                scan_res?;
                files_opened_w.add(w_files_opened);
                scans_built_w.add(w_scans_built);
                segments_scanned_w.add(w_segments_scanned);
                bytes_read_w.add(w_bytes_read);
                hashes_computed_w.add(aggregator.hashes_computed());
                dict_slices_w.add(aggregator.dict_slices_materialized());
                full_dict_owner_run_hits_w.add(aggregator.full_dict_owner_run_hits());
                row_code_visits_w.add(aggregator.row_code_visits());
                arena_copied_bytes_w.add(aggregator.arena_copied_bytes());
                fallback_hits_w.add(aggregator.fallback_hits());
                Ok(aggregator)
            });
        }

        let mut workers = Vec::with_capacity(worker_count);
        while let Some(joined) = match &attempt_cancel {
            Some(token) => tokio::select! {
                biased;
                () = token.cancelled() => {
                    invocation_cancel.cancel();
                    abort_and_drain_join_set(&mut join_set).await;
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                res = join_set.join_next() => res,
            },
            None => join_set.join_next().await,
        } {
            match joined {
                Ok(Ok(agg)) => workers.push(agg),
                Ok(Err(err)) => {
                    invocation_cancel.cancel();
                    abort_and_drain_join_set(&mut join_set).await;
                    return Err(err);
                }
                Err(join_err) => {
                    invocation_cancel.cancel();
                    abort_and_drain_join_set(&mut join_set).await;
                    return Err(DataFusionError::Execution(format!(
                        "FusedDistinctRidersExec worker task failed: {join_err}"
                    )));
                }
            }
        }
        debug_assert!(
            seeded_morsels.is_empty(),
            "every seeded morsel must be dispatched to a worker"
        );
        drop(whole_dict_queue);
        drop(coalesce_res);
        drop(scheduler);
        drop(scheduler_res);
        if let (Some(start), Some(counter)) = (ingest_start, substrate.ingest_ns.as_ref()) {
            counter.add(usize::try_from(start.elapsed().as_nanos()).unwrap_or(usize::MAX));
        }

        let merge_start = substrate
            .merge_ns
            .as_ref()
            .map(|_| std::time::Instant::now());
        let merged = merge_workers_parallel(
            spec.distinct_spec.clone(),
            workers,
            merge_mode,
            Arc::clone(&pool),
            target_partitions,
            Some(&invocation_cancel),
            effective_top_k,
        )
        .await?;
        if let (Some(start), Some(counter)) = (merge_start, substrate.merge_ns.as_ref()) {
            counter.add(usize::try_from(start.elapsed().as_nanos()).unwrap_or(usize::MAX));
        }
        merged
    };

    if raw_batch.num_rows() == 0
        && spec.distinct_spec.group_col.is_none()
        && !spec.distinct_spec.output_mode.is_partial()
        && !effective_top_k.is_some_and(|tk| tk.limit == 0 || tk.offset >= 1)
    {
        let batch = emit_empty_global_distinct_batch(&spec)?;
        output_res.sync_exact(batch.get_array_memory_size())?;
        return Ok((batch, Some(output_res)));
    }

    let mut ordered_cols: Vec<ArrayRef> = Vec::with_capacity(spec.output_col_remap.len());
    for &src_idx in &spec.output_col_remap {
        let col = raw_batch.columns().get(src_idx).ok_or_else(|| {
            DataFusionError::Internal(format!(
                "FusedDistinctRidersExec remap index {src_idx} out of bounds for {} columns",
                raw_batch.num_columns()
            ))
        })?;
        ordered_cols.push(Arc::clone(col));
    }

    let out_batch = RecordBatch::try_new(Arc::clone(&spec.output_schema), ordered_cols)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    output_res.sync_exact(out_batch.get_array_memory_size())?;
    Ok((out_batch, Some(output_res)))
}

/// Emits the SQL-standard single-row result for a global (zero-group-key)
/// `COUNT(DISTINCT)` + rider aggregate over zero input rows: `0` for every
/// `COUNT` / `COUNT(DISTINCT)` column and `NULL` for `SUM`/`AVG`/`MIN`/`MAX`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if Arrow batch construction fails.
fn emit_empty_global_distinct_batch(
    spec: &FusedDistinctRidersSpec,
) -> DataFusionResult<RecordBatch> {
    let num_distincts = spec.distinct_spec.distincts.len();
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(spec.output_schema.fields().len());
    for (out_idx, &src_idx) in spec.output_col_remap.iter().enumerate() {
        let field = spec.output_schema.field(out_idx);
        let is_zero_count = if src_idx < num_distincts {
            true
        } else {
            let rider_idx = src_idx - num_distincts;
            let empty_is_null = spec
                .rider_empty_is_null
                .get(rider_idx)
                .copied()
                .unwrap_or(false);
            !empty_is_null
                && spec.distinct_spec.riders.get(rider_idx).is_some_and(|r| {
                    matches!(
                        r.kind,
                        super::merge::RiderKind::CountStar | super::merge::RiderKind::Count { .. }
                    )
                })
        };
        if is_zero_count {
            columns.push(Arc::new(arrow::array::Int64Array::from(vec![0_i64])));
        } else {
            columns.push(new_null_array(field.data_type(), 1));
        }
    }
    RecordBatch::try_new(Arc::clone(&spec.output_schema), columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
}

/// Reusable per-column `<= 1,024`-row tile scratch buffers for prepared
/// primitive columns and dictionary code tiles.
#[derive(Default)]
struct ColTileScratch {
    /// Scratch for `i8` primitive tiles.
    i8: Option<Box<PrimitiveTileScratch<i8>>>,
    /// Scratch for `i16` primitive tiles.
    i16: Option<Box<PrimitiveTileScratch<i16>>>,
    /// Scratch for `i32` primitive tiles (and `Date32`).
    i32: Option<Box<PrimitiveTileScratch<i32>>>,
    /// Scratch for `i64` primitive tiles (and `Date64` / `Timestamp`).
    i64: Option<Box<PrimitiveTileScratch<i64>>>,
    /// Scratch for `u8` primitive or dictionary code tiles.
    u8: Option<Box<PrimitiveTileScratch<u8>>>,
    /// Scratch for `u16` primitive or dictionary code tiles.
    u16: Option<Box<PrimitiveTileScratch<u16>>>,
    /// Scratch for `u32` primitive or dictionary code tiles.
    u32: Option<Box<PrimitiveTileScratch<u32>>>,
    /// Scratch for `u64` primitive tiles.
    u64: Option<Box<PrimitiveTileScratch<u64>>>,
    /// Tile-bounded (`<= FL_CHUNK_SIZE` rows) Arrow fallback array for
    /// unsupported encodings, explicitly charged against `scratch_res`.
    fallback_arrow: Option<ArrayRef>,
}

impl ColTileScratch {
    /// Returns heap bytes currently allocated by this column's scratch buffers
    /// (including any active tile-bounded Arrow fallback array).
    fn allocated_bytes(&self) -> usize {
        let mut bytes = 0usize;
        if self.i8.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<i8>>());
        }
        if self.i16.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<i16>>());
        }
        if self.i32.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<i32>>());
        }
        if self.i64.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<i64>>());
        }
        if self.u8.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<u8>>());
        }
        if self.u16.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<u16>>());
        }
        if self.u32.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<u32>>());
        }
        if self.u64.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<u64>>());
        }
        if let Some(ref arr) = self.fallback_arrow {
            bytes = bytes.saturating_add(arr.get_array_memory_size());
        }
        bytes
    }
}

/// Reusable lane storage for `<= 1,024`-row decoded [`TileColumn`] slices,
/// allocated once per worker outside the tile loop so every tile decodes
/// with zero per-tile `Vec<Option<TileColumn>>` heap allocation.
struct TileColsScratch {
    /// Empty backing allocation recycled across tile lifetimes via
    /// `std::vec::IntoIter` in-place collection.
    storage: Vec<Option<TileColumn<'static>>>,
    /// Number of tile iterations served (tests only).
    #[cfg(test)]
    reuses: usize,
    /// Number of times the backing heap pointer changed after initial sizing
    /// (tests only; must remain 0).
    #[cfg(test)]
    reallocs: usize,
    /// Test-only fault-injection hook that performs a small heap allocation
    /// during lane recycling to verify [`super::test_support::WorkerAllocScope`]
    /// catches recycling allocations.
    #[cfg(test)]
    inject_recycle_alloc: bool,
}

impl TileColsScratch {
    /// Allocates reusable tile-lane storage sized for `num_raw_cols` columns.
    #[must_use]
    fn with_capacity(num_raw_cols: usize) -> Self {
        Self {
            storage: Vec::with_capacity(num_raw_cols),
            #[cfg(test)]
            reuses: 0,
            #[cfg(test)]
            reallocs: 0,
            #[cfg(test)]
            inject_recycle_alloc: false,
        }
    }

    /// Enables test-only allocation injection during lane recycling.
    #[cfg(test)]
    #[must_use]
    const fn with_recycle_alloc_injection(mut self) -> Self {
        self.inject_recycle_alloc = true;
        self
    }

    /// Prepares the `num_raw_cols`-element lane vector in place from
    /// [`Self::storage`] without reallocating when capacity is sufficient.
    fn take_lanes<'a>(&mut self, num_raw_cols: usize) -> Vec<Option<TileColumn<'a>>> {
        #[cfg(test)]
        let (ptr_before, cap_before) = (self.storage.as_ptr(), self.storage.capacity());

        let empty = std::mem::take(&mut self.storage);
        debug_assert!(empty.is_empty());
        let mut lanes: Vec<Option<TileColumn<'a>>> = empty.into_iter().map(|_| None).collect();
        lanes.resize_with(num_raw_cols, || None);

        #[cfg(test)]
        {
            self.reuses = self.reuses.saturating_add(1);
            if cap_before >= num_raw_cols
                && (lanes.as_ptr().addr() != ptr_before.addr() || lanes.capacity() != cap_before)
            {
                self.reallocs = self.reallocs.saturating_add(1);
            }
        }

        lanes
    }

    /// Clears `lanes` and recycles its backing allocation into [`Self::storage`]
    /// without freeing or reallocating.
    fn recycle_lanes(&mut self, mut lanes: Vec<Option<TileColumn<'_>>>) {
        lanes.clear();
        self.storage = lanes.into_iter().map(|_| None).collect();
        #[cfg(test)]
        if self.inject_recycle_alloc {
            let _ = std::hint::black_box(Vec::<u8>::with_capacity(64));
        }
    }

    /// Borrows a zero-allocation `num_raw_cols`-element lane slice initialized
    /// to `None` for the duration of one tile, then clears and recycles the
    /// backing allocation in place without freeing it.
    ///
    /// Under `#[cfg(test)]`, both lane setup ([`Self::take_lanes`]) and lane
    /// recycling ([`Self::recycle_lanes`]) execute inside
    /// [`super::test_support::run_in_worker_hot_loop_scope`] while `f` owns
    /// any legitimate aggregator state growth outside the scope.
    fn with_lanes<'a, R>(
        &mut self,
        num_raw_cols: usize,
        f: impl FnOnce(&mut [Option<TileColumn<'a>>]) -> R,
    ) -> R {
        #[cfg(test)]
        let mut lanes: Vec<Option<TileColumn<'a>>> =
            super::test_support::run_in_worker_hot_loop_scope(|| self.take_lanes(num_raw_cols));
        #[cfg(not(test))]
        let mut lanes: Vec<Option<TileColumn<'a>>> = self.take_lanes(num_raw_cols);

        let res = f(&mut lanes);

        #[cfg(test)]
        super::test_support::run_in_worker_hot_loop_scope(|| self.recycle_lanes(lanes));
        #[cfg(not(test))]
        self.recycle_lanes(lanes);

        res
    }

    /// Returns the raw backing pointer of the recycled lane buffer (tests only).
    #[cfg(test)]
    fn as_ptr(&self) -> *const Option<TileColumn<'static>> {
        self.storage.as_ptr()
    }

    /// Returns the retained capacity of the recycled lane buffer (tests only).
    #[cfg(test)]
    fn capacity(&self) -> usize {
        self.storage.capacity()
    }

    /// Returns the number of tile iterations served (tests only).
    #[cfg(test)]
    const fn reuses(&self) -> usize {
        self.reuses
    }

    /// Returns the number of unexpected backing reallocations observed (tests only).
    #[cfg(test)]
    const fn reallocs(&self) -> usize {
        self.reallocs
    }
}

/// Prepared column representation over one peeled Vortex `StructArray` span.
///
/// Consumes Journey 2 [`PreparedPrimitive`] tiles for supported integer/temporal
/// columns and Journey 3 [`RetainedFlatDict`] + [`PreparedPrimitive`] codes for
/// dictionary-encoded string/binary columns, falling back to Arrow only for
/// unsupported encodings.
enum PreparedDistinctCol {
    /// Prepared `i8` primitive column.
    I8(PreparedPrimitive<i8>),
    /// Prepared `i16` primitive column.
    I16(PreparedPrimitive<i16>),
    /// Prepared `i32` primitive column (`Int32`, `Date32`).
    I32(PreparedPrimitive<i32>),
    /// Prepared `i64` primitive column (`Int64`, `Date64`, `Timestamp`).
    I64(PreparedPrimitive<i64>),
    /// Prepared `u8` primitive column.
    U8(PreparedPrimitive<u8>),
    /// Prepared `u16` primitive column.
    U16(PreparedPrimitive<u16>),
    /// Prepared `u32` primitive column.
    U32(PreparedPrimitive<u32>),
    /// Prepared `u64` primitive column.
    U64(PreparedPrimitive<u64>),
    /// Dictionary-encoded string/binary column with retained [`RetainedFlatDict`]
    /// and prepared `u32` codes.
    DictFlatU32 {
        /// Retained flat dictionary owner.
        dict: RetainedFlatDict,
        /// Prepared `u32` codes with ancestor validity conjoined.
        codes: PreparedPrimitive<u32>,
    },
    /// Dictionary-encoded string/binary column with retained [`RetainedFlatDict`]
    /// and prepared `u16` codes.
    DictFlatU16 {
        /// Retained flat dictionary owner.
        dict: RetainedFlatDict,
        /// Prepared `u16` codes with ancestor validity conjoined.
        codes: PreparedPrimitive<u16>,
    },
    /// Dictionary-encoded string/binary column with retained [`RetainedFlatDict`]
    /// and prepared `u8` codes.
    DictFlatU8 {
        /// Retained flat dictionary owner.
        dict: RetainedFlatDict,
        /// Prepared `u8` codes with ancestor validity conjoined.
        codes: PreparedPrimitive<u8>,
    },
    /// Dictionary-encoded string/binary column backed by a shared
    /// [`CachedDecodedVarBinView`] and prepared `u32` codes.
    DictVarBinViewU32 {
        /// Shared decoded `VarBinView` dictionary owner.
        dict: Arc<CachedDecodedVarBinView>,
        /// Pre-executed validity mask for dictionary entries.
        validity: Mask,
        /// Prepared `u32` codes with ancestor validity conjoined.
        codes: PreparedPrimitive<u32>,
    },
    /// Dictionary-encoded string/binary column backed by a shared
    /// [`CachedDecodedVarBinView`] and prepared `u16` codes.
    DictVarBinViewU16 {
        /// Shared decoded `VarBinView` dictionary owner.
        dict: Arc<CachedDecodedVarBinView>,
        /// Pre-executed validity mask for dictionary entries.
        validity: Mask,
        /// Prepared `u16` codes with ancestor validity conjoined.
        codes: PreparedPrimitive<u16>,
    },
    /// Dictionary-encoded string/binary column backed by a shared
    /// [`CachedDecodedVarBinView`] and prepared `u8` codes.
    DictVarBinViewU8 {
        /// Shared decoded `VarBinView` dictionary owner.
        dict: Arc<CachedDecodedVarBinView>,
        /// Pre-executed validity mask for dictionary entries.
        validity: Mask,
        /// Prepared `u8` codes with ancestor validity conjoined.
        codes: PreparedPrimitive<u8>,
    },
    /// Generic Arrow fallback for unsupported encodings or floating-point
    /// columns, tiled into `<= FL_CHUNK_SIZE`-row Arrow slices so fallback
    /// conversion never materializes a whole span outside scratch accounting.
    ArrowFallback {
        /// Underlying Vortex array covering `base_offset..base_offset + span_len`.
        array: VortexArrayRef,
        /// Starting row offset inside `array`.
        base_offset: usize,
        /// Target Arrow field for `execute_arrow`.
        target_field: arrow::datatypes::Field,
    },
}

impl PreparedDistinctCol {
    /// Estimates an upper bound on Arrow fallback buffer bytes for one
    /// `<= FL_CHUNK_SIZE` tile so callers can pre-admit fallback memory BEFORE
    /// invoking `execute_arrow`, returning `0` for prepared primitive/dict
    /// columns.
    fn estimate_fallback_tile_bytes(&self, tile_len: usize) -> usize {
        let Self::ArrowFallback {
            array,
            target_field,
            ..
        } = self
        else {
            return 0;
        };
        estimate_vortex_decoded_array_bytes(array, target_field.data_type(), tile_len)
    }

    /// Pre-materializes the reusable [`PrimitiveTileScratch`] slot in `scratch`
    /// for prepared columns once per span (already pre-admitted against
    /// `scratch_res`) so the per-tile [`Self::decode_tile`] hot loop performs
    /// zero heap allocations.
    fn ensure_scratch(&self, scratch: &mut ColTileScratch) {
        match self {
            Self::I8(_) => {
                let _ = scratch.i8.get_or_insert_with(Box::default);
            }
            Self::I16(_) => {
                let _ = scratch.i16.get_or_insert_with(Box::default);
            }
            Self::I32(_) => {
                let _ = scratch.i32.get_or_insert_with(Box::default);
            }
            Self::I64(_) => {
                let _ = scratch.i64.get_or_insert_with(Box::default);
            }
            Self::U8(_) | Self::DictFlatU8 { .. } | Self::DictVarBinViewU8 { .. } => {
                let _ = scratch.u8.get_or_insert_with(Box::default);
            }
            Self::U16(_) | Self::DictFlatU16 { .. } | Self::DictVarBinViewU16 { .. } => {
                let _ = scratch.u16.get_or_insert_with(Box::default);
            }
            Self::U32(_) | Self::DictFlatU32 { .. } | Self::DictVarBinViewU32 { .. } => {
                let _ = scratch.u32.get_or_insert_with(Box::default);
            }
            Self::U64(_) => {
                let _ = scratch.u64.get_or_insert_with(Box::default);
            }
            Self::ArrowFallback { .. } => {}
        }
    }

    /// Decodes `tile_start..tile_start + tile_len` into a borrowed
    /// [`TileColumn`] using `scratch`.
    ///
    /// For [`Self::ArrowFallback`], the caller has already materialized the
    /// enclosing `<= 65_536`-row fallback chunk into `scratch.fallback_arrow`
    /// (pre-admitted against `scratch_res`), so `decode_tile` borrows a
    /// zero-copy offset slice at `tile_start - fallback_chunk_start` without
    /// re-decoding Pco/FSST pages per 1,024-row tile.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if Vortex tile decoding fails.
    fn decode_tile<'a>(
        &'a self,
        tile_start: usize,
        tile_len: usize,
        fallback_chunk_start: usize,
        scratch: &'a mut ColTileScratch,
        ancestor_mask: Option<&'a Mask>,
    ) -> DataFusionResult<TileColumn<'a>> {
        let range = tile_start..tile_start + tile_len;
        let map_err = |e: vortex::error::VortexError| DataFusionError::External(Box::new(e));
        match self {
            Self::I8(p) => {
                let buf = scratch.i8.get_or_insert_with(Box::default);
                Ok(TileColumn::I8(p.decode_tile(range, buf).map_err(map_err)?))
            }
            Self::I16(p) => {
                let buf = scratch.i16.get_or_insert_with(Box::default);
                Ok(TileColumn::I16(p.decode_tile(range, buf).map_err(map_err)?))
            }
            Self::I32(p) => {
                let buf = scratch.i32.get_or_insert_with(Box::default);
                Ok(TileColumn::I32(p.decode_tile(range, buf).map_err(map_err)?))
            }
            Self::I64(p) => {
                let buf = scratch.i64.get_or_insert_with(Box::default);
                Ok(TileColumn::I64(p.decode_tile(range, buf).map_err(map_err)?))
            }
            Self::U8(p) => {
                let buf = scratch.u8.get_or_insert_with(Box::default);
                Ok(TileColumn::U8(p.decode_tile(range, buf).map_err(map_err)?))
            }
            Self::U16(p) => {
                let buf = scratch.u16.get_or_insert_with(Box::default);
                Ok(TileColumn::U16(p.decode_tile(range, buf).map_err(map_err)?))
            }
            Self::U32(p) => {
                let buf = scratch.u32.get_or_insert_with(Box::default);
                Ok(TileColumn::U32(p.decode_tile(range, buf).map_err(map_err)?))
            }
            Self::U64(p) => {
                let buf = scratch.u64.get_or_insert_with(Box::default);
                Ok(TileColumn::U64(p.decode_tile(range, buf).map_err(map_err)?))
            }
            Self::DictFlatU32 { dict, codes } => {
                let buf = scratch.u32.get_or_insert_with(Box::default);
                Ok(TileColumn::DictFlatU32 {
                    dict,
                    codes: codes.decode_tile(range, buf).map_err(map_err)?,
                })
            }
            Self::DictFlatU16 { dict, codes } => {
                let buf = scratch.u16.get_or_insert_with(Box::default);
                Ok(TileColumn::DictFlatU16 {
                    dict,
                    codes: codes.decode_tile(range, buf).map_err(map_err)?,
                })
            }
            Self::DictFlatU8 { dict, codes } => {
                let buf = scratch.u8.get_or_insert_with(Box::default);
                Ok(TileColumn::DictFlatU8 {
                    dict,
                    codes: codes.decode_tile(range, buf).map_err(map_err)?,
                })
            }
            Self::DictVarBinViewU32 {
                dict,
                validity,
                codes,
            } => {
                let buf = scratch.u32.get_or_insert_with(Box::default);
                Ok(TileColumn::DictVarBinViewU32 {
                    dict,
                    validity,
                    entry_hashes: None,
                    codes: codes.decode_tile(range, buf).map_err(map_err)?,
                })
            }
            Self::DictVarBinViewU16 {
                dict,
                validity,
                codes,
            } => {
                let buf = scratch.u16.get_or_insert_with(Box::default);
                Ok(TileColumn::DictVarBinViewU16 {
                    dict,
                    validity,
                    entry_hashes: None,
                    codes: codes.decode_tile(range, buf).map_err(map_err)?,
                })
            }
            Self::DictVarBinViewU8 {
                dict,
                validity,
                codes,
            } => {
                let buf = scratch.u8.get_or_insert_with(Box::default);
                Ok(TileColumn::DictVarBinViewU8 {
                    dict,
                    validity,
                    entry_hashes: None,
                    codes: codes.decode_tile(range, buf).map_err(map_err)?,
                })
            }
            Self::ArrowFallback { .. } => {
                let arr_ref: &'a ArrayRef = scratch.fallback_arrow.as_ref().ok_or_else(|| {
                    DataFusionError::Internal(
                        "ArrowFallback chunk not materialized before decode_tile".to_owned(),
                    )
                })?;
                Ok(TileColumn::Arrow {
                    array: arr_ref.as_ref(),
                    offset: tile_start - fallback_chunk_start,
                    mask_offset: tile_start,
                    ancestor_mask,
                })
            }
        }
    }

    /// Materializes `chunk_start..chunk_start + chunk_len` once into
    /// `scratch.fallback_arrow` when `self` is [`Self::ArrowFallback`],
    /// avoiding 64x per-tile Pco/FSST re-decompression.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if Vortex slicing or Arrow conversion fails.
    fn materialize_fallback_chunk(
        &self,
        chunk_start: usize,
        chunk_len: usize,
        scratch: &mut ColTileScratch,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        let Self::ArrowFallback {
            array,
            base_offset,
            target_field,
        } = self
        else {
            return Ok(());
        };
        let map_err = |e: vortex::error::VortexError| DataFusionError::External(Box::new(e));
        let abs_start = base_offset + chunk_start;
        let abs_end = abs_start + chunk_len;
        let slice_arr = if abs_start == 0 && abs_end == array.len() {
            array.clone()
        } else {
            array.slice(abs_start..abs_end).map_err(map_err)?
        };
        #[cfg(test)]
        EXECUTE_ARROW_ENTRIES.with(|c| c.set(c.get().saturating_add(1)));
        let arrow_arr = slice_arr
            .execute_arrow(Some(target_field), ctx)
            .map_err(map_err)?;
        scratch.fallback_arrow = Some(arrow_arr);
        Ok(())
    }
}

/// Collects the deduplicated, sorted list of raw scan column indices referenced
/// by `spec`.
fn collect_needed_columns(spec: &FusedDistinctSpec) -> Vec<usize> {
    let mut cols = Vec::new();
    if let Some((g_idx, _)) = spec.group_col {
        cols.push(g_idx);
    }
    for d in &spec.distincts {
        cols.push(d.col_idx);
    }
    for r in &spec.riders {
        if let Some(c) = r.col_idx {
            cols.push(c);
        }
    }
    cols.sort_unstable();
    cols.dedup();
    cols
}

/// Estimates reusable tile scratch reservation bytes for `needed_cols` so
/// memory is reserved before scanning begins.
fn estimate_tile_scratch_bytes(needed_cols: &[usize], raw_schema: &SchemaRef) -> usize {
    let mut bytes = 0usize;
    for &col_idx in needed_cols {
        let dt = raw_schema.field(col_idx).data_type();
        let col_bytes = match dt {
            DataType::Int8 => size_of::<PrimitiveTileScratch<i8>>(),
            DataType::Int16 => size_of::<PrimitiveTileScratch<i16>>(),
            DataType::Int32 | DataType::Date32 => size_of::<PrimitiveTileScratch<i32>>(),
            DataType::Int64 | DataType::Date64 | DataType::Timestamp(_, _) => {
                size_of::<PrimitiveTileScratch<i64>>()
            }
            DataType::UInt8 => size_of::<PrimitiveTileScratch<u8>>(),
            DataType::UInt16 => size_of::<PrimitiveTileScratch<u16>>(),
            DataType::UInt32
            | DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
            | DataType::Dictionary(_, _) => size_of::<PrimitiveTileScratch<u32>>(),
            DataType::UInt64 => size_of::<PrimitiveTileScratch<u64>>(),
            _ => 0,
        };
        bytes = bytes.saturating_add(col_bytes);
    }
    bytes.max(MIN_SCRATCH_RESERVATION_BYTES)
}

/// Peels any outer [`Slice`] wrappers from `array`, returning a reference to
/// the underlying encoded array.
fn peel_slices(mut array: &VortexArrayRef) -> &VortexArrayRef {
    while let Some(sliced) = array.as_opt::<Slice>() {
        array = sliced.child();
    }
    array
}

/// Estimates auxiliary heap bytes materialized when preparing a [`BitPacked`]
/// array (per-block bit-width metadata, transient decoded block offsets and
/// widened `Buffer<u64>` held simultaneously during preparation, plus
/// host-materialized patch indices and values when patches are present).
fn estimate_bitpacked_aux_bytes<T: FastLanesChunkUnpack>(
    bp: &vortex::array::ArrayView<'_, BitPacked>,
) -> usize {
    let num_chunks = bp.len().div_ceil(FL_CHUNK_SIZE);
    let mut bytes = num_chunks
        .saturating_add(1)
        .saturating_mul(2 * size_of::<u64>())
        .saturating_add(num_chunks);
    if let Some(patches) = bp.patches() {
        let idx_width = match patches.indices().dtype() {
            DType::Primitive(ptype, _) => ptype.byte_width(),
            _ => size_of::<u64>(),
        };
        let patch_indices_bytes = patches.indices().len().saturating_mul(idx_width);
        let patch_values_bytes = patches.values().len().saturating_mul(size_of::<T>());
        bytes = bytes
            .saturating_add(patch_indices_bytes)
            .saturating_add(patch_values_bytes);
    }
    bytes
}

/// Estimates the auxiliary heap bytes materialized by
/// [`PreparedPrimitive::try_new`] for `array` and `ancestor` (descriptor
/// struct, validity bitmasks including conjunction peak, per-block
/// bit-width/offset metadata, materialized patch children, blocked FoR
/// references, and RLE run values/offsets/indices) so they are pre-admitted
/// against [`FusedReservation`] BEFORE preparation allocates them.
fn prepared_aux_bytes<T: FastLanesChunkUnpack>(
    array: &VortexArrayRef,
    ancestor: &Validity,
) -> usize {
    let len = array.len();
    let mask_bytes = len.div_ceil(8);
    let ancestor_mixed = !matches!(ancestor, Validity::NonNullable | Validity::AllValid);
    let array_nullable = array.dtype().is_nullable();
    let mut bytes = size_of::<PreparedPrimitive<T>>();
    if ancestor_mixed {
        bytes = bytes.saturating_add(mask_bytes);
    }
    if array_nullable {
        bytes = bytes.saturating_add(mask_bytes);
    }
    if ancestor_mixed && array_nullable {
        bytes = bytes.saturating_add(mask_bytes);
    }

    let inner = peel_slices(array);
    if let Some(bp) = inner.as_opt::<BitPacked>() {
        bytes = bytes.saturating_add(estimate_bitpacked_aux_bytes::<T>(&bp));
    } else if let Some(for_arr) = inner.as_opt::<FoR>() {
        if let FoRReferences::Blocked(refs_arr) = for_arr.references() {
            bytes = bytes.saturating_add(refs_arr.len().saturating_mul(size_of::<T>()));
        }
        let encoded = peel_slices(for_arr.encoded());
        if let Some(bp) = encoded.as_opt::<BitPacked>() {
            bytes = bytes.saturating_add(estimate_bitpacked_aux_bytes::<T>(&bp));
        }
    } else if let Some(rle) = inner.as_opt::<RLE>() {
        let values_bytes = rle.values().len().saturating_mul(size_of::<T>());
        let raw_offset_width = match rle.values_idx_offsets().dtype() {
            DType::Primitive(ptype, _) => ptype.byte_width(),
            _ => size_of::<u64>(),
        };
        let offsets_bytes = rle
            .values_idx_offsets()
            .len()
            .saturating_mul(size_of::<u64>().saturating_add(raw_offset_width));
        let indices_raw = peel_slices(rle.indices());
        let indices_bytes = if let Some(bp) = indices_raw.as_opt::<BitPacked>()
            && bp.offset() == 0
            && bp.patches().is_none()
            && bp.packed().is_on_host()
            && matches!(bp.dtype().as_ptype(), PType::U8 | PType::U16)
        {
            let idx_chunks = bp.len().div_ceil(FL_CHUNK_SIZE);
            idx_chunks
                .saturating_add(1)
                .saturating_mul(2 * size_of::<u64>())
                .saturating_add(idx_chunks)
        } else {
            let idx_width = match indices_raw.dtype() {
                DType::Primitive(ptype, _) => ptype.byte_width(),
                _ => size_of::<u16>(),
            };
            indices_raw.len().saturating_mul(idx_width)
        };
        let indices_validity_bytes = if indices_raw.dtype().is_nullable() {
            indices_raw.len().div_ceil(8)
        } else {
            0
        };
        bytes = bytes
            .saturating_add(values_bytes)
            .saturating_add(offsets_bytes)
            .saturating_add(indices_bytes)
            .saturating_add(indices_validity_bytes);
    }
    bytes
}

#[cfg(test)]
thread_local! {
    /// Thread-local counter incremented right before [`PreparedPrimitive::try_new`]
    /// (after pre-admission succeeds in [`try_prepare_primitive_admitted`]) so
    /// boundary-OOM tests prove refusal strictly precedes preparation allocation.
    static PREPARED_ENTRIES: Cell<usize> = const { Cell::new(0) };
}

/// Resets the test-only [`PreparedPrimitive::try_new`] entry counter on the
/// current thread.
#[cfg(test)]
fn reset_prepared_entries() {
    PREPARED_ENTRIES.with(|c| c.set(0));
}

/// Returns the test-only [`PreparedPrimitive::try_new`] entry count on the
/// current thread.
#[cfg(test)]
fn prepared_entries() -> usize {
    PREPARED_ENTRIES.with(Cell::get)
}

/// Pre-admits [`prepared_aux_bytes`] against `scratch_res` via
/// [`reserve_high_water`] BEFORE calling [`PreparedPrimitive::try_new`], and
/// accumulates retained auxiliary bytes into `prepared_aux_total` when
/// preparation succeeds.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if admitting the auxiliary
/// preparation buffers exceeds the query memory pool, or
/// [`DataFusionError::External`] if Vortex preparation fails.
fn try_prepare_primitive_admitted<T: FastLanesChunkUnpack>(
    span: &VortexArrayRef,
    ancestor: &Validity,
    live_base_bytes: usize,
    prepared_aux_total: &mut usize,
    scratch_res: &mut FusedReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<PreparedPrimitive<T>>> {
    let aux = prepared_aux_bytes::<T>(span, ancestor);
    let needed = live_base_bytes
        .saturating_add(*prepared_aux_total)
        .saturating_add(aux)
        .max(MIN_SCRATCH_RESERVATION_BYTES);
    reserve_high_water(scratch_res, needed)?;
    #[cfg(test)]
    PREPARED_ENTRIES.with(|c| c.set(c.get().saturating_add(1)));
    let prepared =
        PreparedPrimitive::<T>::try_new(span.clone(), std::slice::from_ref(ancestor), ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
    if prepared.is_some() {
        *prepared_aux_total = prepared_aux_total.saturating_add(aux);
    }
    Ok(prepared)
}

/// Resolved dictionary value backing for [`prepare_column_span_with_cancel`].
enum ResolvedDictBacking {
    /// Retained flat dictionary (`RetainedFlatDict`).
    Flat(RetainedFlatDict),
    /// Shared cached or uncached decoded `VarBinViewArray` dictionary + validity.
    VarBinView {
        /// Shared decoded `VarBinView` dictionary owner.
        dict: Arc<CachedDecodedVarBinView>,
        /// Pre-executed validity mask for dictionary entries.
        validity: Mask,
    },
}

/// Resolves a Vortex `Dict` array's string/binary `values` table into either a
/// [`RetainedFlatDict`] or a shared [`CachedDecodedVarBinView`] once per span,
/// pre-admitting any uncached decode bytes against `scratch_res`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on memory pool OOM,
/// [`DataFusionError::Execution`] on cancellation, or
/// [`DataFusionError::External`] on Vortex decode failure.
fn resolve_dict_values_backing(
    values: &VortexArrayRef,
    target_field: &arrow::datatypes::Field,
    live_base_bytes: usize,
    prepared_aux_total: &mut usize,
    scratch_res: &mut FusedReservation,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<Option<ResolvedDictBacking>> {
    if let Some(retained) = extract_retained_flat_dict(values)
        && !retained.has_nulls()
    {
        return Ok(Some(ResolvedDictBacking::Flat(retained)));
    }
    if !matches!(values.dtype(), DType::Utf8(_) | DType::Binary(_)) {
        return Ok(None);
    }
    let values_len = values.len();
    if let Some(onpair_cache) =
        crate::oracle::vortex_scan::session_decoded_onpair_cache(ctx.session())
    {
        let est = estimate_vortex_decoded_array_bytes(values, target_field.data_type(), values_len);
        let needed = live_base_bytes
            .saturating_add(*prepared_aux_total)
            .saturating_add(est)
            .max(MIN_SCRATCH_RESERVATION_BYTES);
        reserve_high_water(scratch_res, needed)?;
        let cached =
            onpair_cache.get_or_decode_varbinview_with_context(values, ctx, None, cancel)?;
        if let Some(retained) = cached.retained_flat_dict()
            && !retained.has_nulls()
        {
            return Ok(Some(ResolvedDictBacking::Flat(retained.clone())));
        }
        let validity = cached.validity_mask(ctx)?;
        if !cached.is_cache_charged() {
            let actual = cached.retained_bytes().max(est);
            *prepared_aux_total = prepared_aux_total.saturating_add(actual);
            let post_needed = live_base_bytes
                .saturating_add(*prepared_aux_total)
                .max(MIN_SCRATCH_RESERVATION_BYTES);
            reserve_high_water(scratch_res, post_needed)?;
        }
        return Ok(Some(ResolvedDictBacking::VarBinView {
            dict: cached,
            validity,
        }));
    }
    let est = estimate_vortex_decoded_array_bytes(values, target_field.data_type(), values_len);
    let needed = live_base_bytes
        .saturating_add(*prepared_aux_total)
        .saturating_add(est)
        .max(MIN_SCRATCH_RESERVATION_BYTES);
    reserve_high_water(scratch_res, needed)?;
    let vbv = values
        .clone()
        .execute::<VarBinViewArray>(ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let validity = vbv
        .validity()
        .and_then(|v| v.execute_mask(vbv.len(), ctx))
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let cached = Arc::new(CachedDecodedVarBinView::new_uncached(vbv));
    let actual = cached.retained_bytes().max(est);
    *prepared_aux_total = prepared_aux_total.saturating_add(actual);
    let post_needed = live_base_bytes
        .saturating_add(*prepared_aux_total)
        .max(MIN_SCRATCH_RESERVATION_BYTES);
    reserve_high_water(scratch_res, post_needed)?;
    Ok(Some(ResolvedDictBacking::VarBinView {
        dict: cached,
        validity,
    }))
}

/// Prepares `codes_span` as a [`PreparedPrimitive<T>`], materializing
/// unsupported code encodings (such as `Filter`, `Chunked`, `Pco`, or `Sparse`)
/// into a compact canonical `PrimitiveArray` (1–4 bytes/row) instead of falling
/// back to full string expansion.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on memory pool OOM or
/// [`DataFusionError::External`] if Vortex execution fails.
fn prepare_dict_codes_admitted<T: FastLanesChunkUnpack>(
    codes_span: &VortexArrayRef,
    ancestor: &Validity,
    live_base_bytes: usize,
    prepared_aux_total: &mut usize,
    scratch_res: &mut FusedReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<PreparedPrimitive<T>>> {
    if let Some(codes) = try_prepare_primitive_admitted::<T>(
        codes_span,
        ancestor,
        live_base_bytes,
        prepared_aux_total,
        scratch_res,
        ctx,
    )? {
        return Ok(Some(codes));
    }
    // Walk any outer `Filter` / `Slice` / `Shared` wrappers to capture the
    // transient peak row count before `execute::<PrimitiveArray>` allocates
    // an unfiltered intermediate buffer, then reconcile back down to the
    // retained filtered output size after execution completes.
    let mut peak_rows = codes_span.len();
    let mut cur = unwrap_shared(codes_span.clone());
    loop {
        if let Some(filtered) = cur.as_opt::<Filter>() {
            let child = unwrap_shared(filtered.child().clone());
            peak_rows = peak_rows.max(child.len());
            cur = child;
            continue;
        }
        if let Some(sliced) = cur.as_opt::<Slice>() {
            let child = unwrap_shared(sliced.child().clone());
            peak_rows = peak_rows.max(child.len());
            cur = child;
            continue;
        }
        break;
    }
    let peak_bytes = peak_rows
        .saturating_mul(size_of::<T>())
        .saturating_add(peak_rows.div_ceil(8));
    let prim_bytes = codes_span
        .len()
        .saturating_mul(size_of::<T>())
        .saturating_add(codes_span.len().div_ceil(8));
    // When filtering/slicing a larger child, both the decoded unfiltered child
    // (`peak_bytes`) and the filtered output (`prim_bytes`) are live
    // simultaneously during execution.
    let transient_peak_bytes = if peak_rows > codes_span.len() {
        peak_bytes.saturating_add(prim_bytes)
    } else {
        prim_bytes
    };
    let prior_reserved = scratch_res.reserved();
    let peak_needed = live_base_bytes
        .saturating_add(*prepared_aux_total)
        .saturating_add(transient_peak_bytes)
        .max(MIN_SCRATCH_RESERVATION_BYTES);
    reserve_high_water(scratch_res, peak_needed)?;
    let materialized = codes_span
        .clone()
        .execute::<PrimitiveArray>(ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .into_array();
    *prepared_aux_total = prepared_aux_total.saturating_add(prim_bytes);
    let settled_needed = prior_reserved.max(
        live_base_bytes
            .saturating_add(*prepared_aux_total)
            .max(MIN_SCRATCH_RESERVATION_BYTES),
    );
    if scratch_res.reserved() > settled_needed {
        scratch_res.sync_exact(settled_needed)?;
    }
    try_prepare_primitive_admitted::<T>(
        &materialized,
        ancestor,
        live_base_bytes,
        prepared_aux_total,
        scratch_res,
        ctx,
    )
}

/// Prepares one column span from `struct_arr` using [`PreparedPrimitive`] for
/// integer/temporal columns, [`extract_retained_flat_dict`] /
/// [`CachedDecodedVarBinView`] + [`PreparedPrimitive`] codes for
/// dictionary-encoded string/binary columns (including `Filter(Dict)`), and
/// generic Arrow fallback only for unsupported encodings.
///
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
#[expect(
    clippy::too_many_arguments,
    reason = "internal span preparation helper passing field array, slice bounds, ancestor validity, target field, live scratch accounting, reservation, and execution context"
)]
fn prepare_column_span(
    field_arr: &VortexArrayRef,
    base_off: usize,
    base_len: usize,
    ancestor: &Validity,
    target_field: &arrow::datatypes::Field,
    live_base_bytes: usize,
    prepared_aux_total: &mut usize,
    scratch_res: &mut FusedReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<PreparedDistinctCol> {
    prepare_column_span_with_cancel(
        field_arr,
        base_off,
        base_len,
        ancestor,
        target_field,
        live_base_bytes,
        prepared_aux_total,
        scratch_res,
        ctx,
        None,
    )
}

/// Cancellation-aware implementation of [`prepare_column_span`].
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
/// [`DataFusionError::Execution`] on cancellation, or
/// [`DataFusionError::External`] if Vortex slicing or preparation fails.
#[expect(
    clippy::too_many_arguments,
    reason = "internal span preparation helper passing field array, slice bounds, ancestor validity, target field, live scratch accounting, reservation, execution context, and cancel token"
)]
fn prepare_column_span_with_cancel(
    field_arr: &VortexArrayRef,
    base_off: usize,
    base_len: usize,
    ancestor: &Validity,
    target_field: &arrow::datatypes::Field,
    live_base_bytes: usize,
    prepared_aux_total: &mut usize,
    scratch_res: &mut FusedReservation,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<PreparedDistinctCol> {
    let mut peeled = Vec::new();
    peel_chunked_and_slice(field_arr, base_off, base_len, 0, &mut peeled);

    if peeled.len() == 1 {
        let (leaf, leaf_off, leaf_len, _) = peeled.pop().expect("len checked to be 1");
        let unwrapped = unwrap_shared(leaf);

        // 1. Dictionary-encoded string/binary column (direct `Dict` or
        //    `Filter(Dict)` where filtering only the compact codes preserves
        //    zero-copy dictionary identity without string expansion).
        let dict_with_codes: Option<(VortexArrayRef, VortexArrayRef)> =
            if let Some(dict) = unwrapped.as_opt::<Dict>() {
                let values = unwrap_shared(dict.values().clone());
                let codes_raw = unwrap_shared(dict.codes().clone());
                let codes_span = if leaf_off == 0 && leaf_len == codes_raw.len() {
                    codes_raw
                } else {
                    codes_raw
                        .slice(leaf_off..leaf_off + leaf_len)
                        .map_err(|e| DataFusionError::External(Box::new(e)))?
                };
                Some((values, codes_span))
            } else if let Some(filtered) = unwrapped.as_opt::<Filter>() {
                let child = unwrap_shared(filtered.child().clone());
                if let Some(dict) = child.as_opt::<Dict>() {
                    let values = unwrap_shared(dict.values().clone());
                    let filtered_codes = dict
                        .codes()
                        .filter(filtered.filter_mask().clone())
                        .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    let codes_span = if leaf_off == 0 && leaf_len == filtered_codes.len() {
                        filtered_codes
                    } else {
                        filtered_codes
                            .slice(leaf_off..leaf_off + leaf_len)
                            .map_err(|e| DataFusionError::External(Box::new(e)))?
                    };
                    Some((values, codes_span))
                } else {
                    None
                }
            } else {
                None
            };

        if let Some((values, codes_span)) = dict_with_codes
            && let DType::Primitive(ptype @ (PType::U32 | PType::U16 | PType::U8), _) =
                codes_span.dtype()
            && let Some(backing) = resolve_dict_values_backing(
                &values,
                target_field,
                live_base_bytes,
                prepared_aux_total,
                scratch_res,
                ctx,
                cancel,
            )?
        {
            match ptype {
                PType::U32 => {
                    if let Some(codes) = prepare_dict_codes_admitted::<u32>(
                        &codes_span,
                        ancestor,
                        live_base_bytes,
                        prepared_aux_total,
                        scratch_res,
                        ctx,
                    )? {
                        return Ok(match backing {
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
                        });
                    }
                }
                PType::U16 => {
                    if let Some(codes) = prepare_dict_codes_admitted::<u16>(
                        &codes_span,
                        ancestor,
                        live_base_bytes,
                        prepared_aux_total,
                        scratch_res,
                        ctx,
                    )? {
                        return Ok(match backing {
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
                        });
                    }
                }
                PType::U8 => {
                    if let Some(codes) = prepare_dict_codes_admitted::<u8>(
                        &codes_span,
                        ancestor,
                        live_base_bytes,
                        prepared_aux_total,
                        scratch_res,
                        ctx,
                    )? {
                        return Ok(match backing {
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
                        });
                    }
                }
                _ => {}
            }
        }

        // 2. Integer / temporal primitive column via Journey 2 PreparedPrimitive<T>.
        let prim_unwrapped = unwrap_prim_extension(unwrapped.clone());
        let prim_span = if leaf_off == 0 && leaf_len == prim_unwrapped.len() {
            prim_unwrapped
        } else {
            prim_unwrapped
                .slice(leaf_off..leaf_off + leaf_len)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        };
        if let DType::Primitive(ptype, _) = prim_span.dtype() {
            match ptype {
                PType::I8 => {
                    if let Some(p) = try_prepare_primitive_admitted::<i8>(
                        &prim_span,
                        ancestor,
                        live_base_bytes,
                        prepared_aux_total,
                        scratch_res,
                        ctx,
                    )? {
                        return Ok(PreparedDistinctCol::I8(p));
                    }
                }
                PType::I16 => {
                    if let Some(p) = try_prepare_primitive_admitted::<i16>(
                        &prim_span,
                        ancestor,
                        live_base_bytes,
                        prepared_aux_total,
                        scratch_res,
                        ctx,
                    )? {
                        return Ok(PreparedDistinctCol::I16(p));
                    }
                }
                PType::I32 => {
                    if let Some(p) = try_prepare_primitive_admitted::<i32>(
                        &prim_span,
                        ancestor,
                        live_base_bytes,
                        prepared_aux_total,
                        scratch_res,
                        ctx,
                    )? {
                        return Ok(PreparedDistinctCol::I32(p));
                    }
                }
                PType::I64 => {
                    if let Some(p) = try_prepare_primitive_admitted::<i64>(
                        &prim_span,
                        ancestor,
                        live_base_bytes,
                        prepared_aux_total,
                        scratch_res,
                        ctx,
                    )? {
                        return Ok(PreparedDistinctCol::I64(p));
                    }
                }
                PType::U8 => {
                    if let Some(p) = try_prepare_primitive_admitted::<u8>(
                        &prim_span,
                        ancestor,
                        live_base_bytes,
                        prepared_aux_total,
                        scratch_res,
                        ctx,
                    )? {
                        return Ok(PreparedDistinctCol::U8(p));
                    }
                }
                PType::U16 => {
                    if let Some(p) = try_prepare_primitive_admitted::<u16>(
                        &prim_span,
                        ancestor,
                        live_base_bytes,
                        prepared_aux_total,
                        scratch_res,
                        ctx,
                    )? {
                        return Ok(PreparedDistinctCol::U16(p));
                    }
                }
                PType::U32 => {
                    if let Some(p) = try_prepare_primitive_admitted::<u32>(
                        &prim_span,
                        ancestor,
                        live_base_bytes,
                        prepared_aux_total,
                        scratch_res,
                        ctx,
                    )? {
                        return Ok(PreparedDistinctCol::U32(p));
                    }
                }
                PType::U64 => {
                    if let Some(p) = try_prepare_primitive_admitted::<u64>(
                        &prim_span,
                        ancestor,
                        live_base_bytes,
                        prepared_aux_total,
                        scratch_res,
                        ctx,
                    )? {
                        return Ok(PreparedDistinctCol::U64(p));
                    }
                }
                _ => {}
            }
        }

        // 3. Fallback for unsupported encodings on this single leaf: retain
        //    the lazy Vortex slice and convert in `<= FL_CHUNK_SIZE` tiles.
        return Ok(PreparedDistinctCol::ArrowFallback {
            array: unwrapped,
            base_offset: leaf_off,
            target_field: target_field.clone(),
        });
    }

    // Multi-chunk field fallback: retain lazy slice and convert per tile.
    Ok(PreparedDistinctCol::ArrowFallback {
        array: field_arr.clone(),
        base_offset: base_off,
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
#[expect(
    clippy::too_many_arguments,
    reason = "file-level full-dict admission binds file, field, session, object store, scratch reservation, aggregator, execution ctx, and cancel token"
)]
async fn try_ingest_file_full_dict_domain(
    file: &PartitionedFile,
    col_field: &Field,
    session: &VortexSession,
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

    let open_fut =
        crate::oracle::vortex_scan::open_session_vortex_file(session, object_store, file);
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
    let onpair_cache = crate::oracle::vortex_scan::session_decoded_onpair_cache(session);

    for slice in slices {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let values_len_u64 = slice.values_layout.row_count();
        if values_len_u64 == 0 {
            aggregator.record_empty_global_rows(slice.row_count);
            continue;
        }
        let values_len = usize::try_from(values_len_u64).map_err(|_| {
            DataFusionError::Internal(format!(
                "dictionary values length {values_len_u64} exceeds usize::MAX"
            ))
        })?;
        let values_reader = slice
            .values_layout
            .new_reader(
                Arc::from(format!("{}.values", col_field.name())),
                opened.segment_source(),
                session,
                &reader_ctx,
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
        let raw_values = match cancel {
            Some(token) => tokio::select! {
                biased;
                () = token.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                res = eval_fut => res.map_err(|e| DataFusionError::External(Box::new(e)))?,
            },
            None => eval_fut
                .await
                .map_err(|e| DataFusionError::External(Box::new(e)))?,
        };

        let values_arr = if slice.is_front_coded {
            if let Some(dict_session) = session.get_opt::<FrontCodedDictSession>() {
                let cache = Arc::clone(dict_session.cache());
                drop(dict_session);
                let decode_fut = cache.decode_front_coded_async(raw_values, session);
                match cancel {
                    Some(token) => tokio::select! {
                        biased;
                        () = token.cancelled() => {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        res = decode_fut => res.map_err(|e| DataFusionError::External(Box::new(e)))?,
                    },
                    None => decode_fut
                        .await
                        .map_err(|e| DataFusionError::External(Box::new(e)))?,
                }
            } else {
                let est = estimate_vortex_decoded_array_bytes(
                    &raw_values,
                    col_field.data_type(),
                    values_len,
                )
                .max(MIN_SCRATCH_RESERVATION_BYTES);
                reserve_high_water(scratch_res, est)?;
                decode_front_coded_utf8_default(raw_values, ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            }
        } else {
            raw_values
        };

        let values_arr = unwrap_shared(values_arr);
        if let Some(retained) = extract_retained_flat_dict_any(&values_arr) {
            aggregator.ingest_global_full_dict(0, &retained, slice.row_count)?;
        } else if let Some(ref cache) = onpair_cache {
            let prior_scratch = scratch_res.reserved();
            let est =
                estimate_vortex_decoded_array_bytes(&values_arr, col_field.data_type(), values_len)
                    .max(MIN_SCRATCH_RESERVATION_BYTES);
            // Unconditionally pre-admit decoded payload bytes BEFORE decoding
            // (avoiding any TOCTOU eviction race between a non-pinning peek
            // and `get_or_decode_varbinview_with_context`), then release the
            // temporary pre-admission immediately when the cache owns the
            // charge, or retain the actual uncached charge through ingestion
            // until `cached` is dropped.
            reserve_high_water(scratch_res, est)?;
            let cached =
                cache.get_or_decode_varbinview_with_context(&values_arr, ctx, None, cancel)?;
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
                aggregator.ingest_global_full_dict(0, retained, slice.row_count)?;
            } else {
                let validity = cached.validity_mask(ctx)?;
                let (entry_hashes, precomputed_hashes) =
                    cache.entry_hashes_or_init(&cached, &validity);
                aggregator.ingest_global_full_cached_varbinview(
                    0,
                    &cached,
                    &validity,
                    entry_hashes,
                    precomputed_hashes,
                    slice.row_count,
                )?;
            }
            drop(cached);
            scratch_res.sync_exact(prior_scratch)?;
        } else {
            let prior_scratch = scratch_res.reserved();
            let est =
                estimate_vortex_decoded_array_bytes(&values_arr, col_field.data_type(), values_len)
                    .max(MIN_SCRATCH_RESERVATION_BYTES);
            reserve_high_water(scratch_res, est)?;
            let vbv = values_arr
                .execute::<VarBinViewArray>(ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let validity = vbv
                .validity()
                .and_then(|v| v.execute_mask(vbv.len(), ctx))
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let cached = Arc::new(crate::storage::CachedDecodedVarBinView::new_uncached(vbv));
            aggregator.ingest_global_full_cached_varbinview(
                0,
                &cached,
                &validity,
                None,
                0,
                slice.row_count,
            )?;
            drop(cached);
            scratch_res.sync_exact(prior_scratch)?;
        }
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

/// Consumes one [`VortexScanBatch`] into `aggregator` using Journey 2
/// [`PreparedPrimitive`] tiles (`<= 1,024` rows) and Journey 3
/// [`extract_retained_flat_dict`] dictionary owners, falling back per-column
/// to Arrow only for unsupported encodings.
///
/// Always conjoins ancestor `StructArray` validity onto every column and
/// checks `cancel` between spans and tiles.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, Vortex decoding failure,
/// Arrow fallback failure, or memory pool exhaustion.
#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "internal scan driver passing borrowed scratch, reservation, aggregator, and Vortex execution context"
)]
fn consume_distinct_scan_batch(
    batch: VortexScanBatch,
    raw_schema: &SchemaRef,
    needed_cols: &[usize],
    col_scratches: &mut [ColTileScratch],
    tile_cols: &mut TileColsScratch,
    scratch_res: &mut FusedReservation,
    aggregator: &mut FusedDistinctAggregator,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    consume_distinct_scan_batch_inner(
        batch,
        raw_schema,
        needed_cols,
        col_scratches,
        tile_cols,
        scratch_res,
        aggregator,
        ctx,
        cancel,
        true,
        false,
        false,
    )
}

/// Internal scan-batch consumer supporting the unfiltered full-dictionary
/// value-set fast path when `allow_full_dict_fast_path` is `true` and the
/// underlying Vortex `Dict` guarantees all values are referenced without nulls.
///
/// When `whole_unfiltered_file` is `true`, sliced batches emitted from a whole
/// unfiltered file with `dict.has_all_values_referenced() == true` can also
/// ingest each dictionary slice once without decoding per-row codes.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, Vortex decoding failure,
/// Arrow fallback failure, or memory pool exhaustion.
#[expect(
    clippy::too_many_arguments,
    reason = "internal scan driver passing borrowed scratch, reservation, aggregator, Vortex execution context, and filter/file flags"
)]
fn consume_distinct_scan_batch_inner(
    batch: VortexScanBatch,
    raw_schema: &SchemaRef,
    needed_cols: &[usize],
    col_scratches: &mut [ColTileScratch],
    tile_cols: &mut TileColsScratch,
    scratch_res: &mut FusedReservation,
    aggregator: &mut FusedDistinctAggregator,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
    allow_full_dict_fast_path: bool,
    whole_unfiltered_file: bool,
    proven_whole_file_all_values_referenced: bool,
) -> DataFusionResult<()> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    match batch {
        VortexScanBatch::Arrow(rb) => {
            if rb.num_rows() > 0 {
                aggregator.ingest_batch_with_cancel(&rb, cancel)?;
            }
            Ok(())
        }
        VortexScanBatch::Vortex(chunk) => {
            if chunk.is_empty() {
                return Ok(());
            }
            let num_raw_cols = raw_schema.fields().len();
            let initial_scratch_floor = estimate_tile_scratch_bytes(needed_cols, raw_schema);
            let mut outer_spans = Vec::new();
            peel_chunked_and_slice(&chunk, 0, chunk.len(), 0, &mut outer_spans);

            for (leaf, base_off, base_len, _) in outer_spans {
                if base_len == 0 {
                    continue;
                }
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let struct_arr = leaf
                    .execute::<VortexStructArray>(ctx)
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

                // Unfiltered global single-column `COUNT(DISTINCT str)` fast path:
                // when the Vortex `Dict` layout guarantees every dictionary entry
                // is referenced and ancestor validity is all-valid over the span,
                // read each dictionary leaf's value set directly (both
                // `RetainedFlatDict` and `CachedDecodedVarBinView`, respecting
                // dictionary value nullability) without preparing or decoding
                // per-row codes.
                if allow_full_dict_fast_path
                    && matches!(base_ancestor, Validity::NonNullable | Validity::AllValid)
                    && let Some(d_col_idx) = aggregator.is_global_single_bytes_distinct()
                {
                    let prior_scratch = scratch_res.reserved();
                    if let Some(ExtractedFullDictLeaves {
                        leaves: dict_leaves,
                        staging_bytes,
                    }) = try_extract_full_referenced_dict_leaves(
                        struct_arr.unmasked_field(d_col_idx),
                        base_off,
                        base_len,
                        whole_unfiltered_file,
                        proven_whole_file_all_values_referenced,
                        prior_scratch,
                        scratch_res,
                    )? {
                        let mut prepared_aux_total = staging_bytes;
                        let col_field = raw_schema.field(d_col_idx);
                        let mut resolved_leaves = Vec::with_capacity(dict_leaves.len());
                        let mut all_resolved = true;
                        for (values_arr, leaf_len) in dict_leaves {
                            if let Some(retained) = extract_retained_flat_dict_any(&values_arr) {
                                resolved_leaves
                                    .push((ResolvedDictBacking::Flat(retained), leaf_len));
                            } else if let Some(backing) = resolve_dict_values_backing(
                                &values_arr,
                                col_field,
                                prior_scratch,
                                &mut prepared_aux_total,
                                scratch_res,
                                ctx,
                                cancel,
                            )? {
                                resolved_leaves.push((backing, leaf_len));
                            } else {
                                all_resolved = false;
                                break;
                            }
                        }
                        if all_resolved {
                            let onpair_cache =
                                crate::oracle::vortex_scan::session_decoded_onpair_cache(
                                    ctx.session(),
                                );
                            for (backing, leaf_len) in resolved_leaves {
                                match backing {
                                    ResolvedDictBacking::Flat(retained) => {
                                        aggregator
                                            .ingest_global_full_dict(0, &retained, leaf_len)?;
                                    }
                                    ResolvedDictBacking::VarBinView { dict, validity } => {
                                        let (entry_hashes, precomputed_hashes) =
                                            onpair_cache.as_ref().map_or((None, 0), |cache| {
                                                cache.entry_hashes_or_init(&dict, &validity)
                                            });
                                        aggregator.ingest_global_full_cached_varbinview(
                                            0,
                                            &dict,
                                            &validity,
                                            entry_hashes,
                                            precomputed_hashes,
                                            leaf_len,
                                        )?;
                                    }
                                }
                            }
                            scratch_res.sync_exact(prior_scratch)?;
                            continue;
                        }
                        drop(resolved_leaves);
                        scratch_res.sync_exact(prior_scratch)?;
                    }
                }

                // If any needed columns are multi-chunk `Dict` / `Filter(Dict)`
                // inside this `StructArray` leaf, collect the sorted,
                // deduplicated union of chunk boundaries across ALL such
                // columns so every sub-span peels to a single `Dict` leaf and
                // stays on the zero-copy dictionary path instead of
                // materializing `ArrowFallback` string views.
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
                let sub_spans: Vec<(usize, usize, usize)> = if boundaries.is_empty() {
                    vec![(base_off, base_len, 0)]
                } else {
                    boundaries.sort_unstable();
                    boundaries.dedup();
                    boundaries
                        .windows(2)
                        .filter_map(|w| {
                            let len = w[1].saturating_sub(w[0]);
                            (len > 0).then_some((base_off + w[0], len, w[0]))
                        })
                        .collect()
                };

                for (span_off, span_len, local_start) in sub_spans {
                    let span_ancestor = if local_start == 0 && span_len == base_len {
                        base_ancestor.clone()
                    } else {
                        slice_validity(&base_ancestor, local_start, span_len)?
                    };
                    let base_scratch = col_scratches
                        .iter()
                        .map(ColTileScratch::allocated_bytes)
                        .sum::<usize>()
                        .max(initial_scratch_floor);
                    let mut prepared_aux_total = 0usize;
                    let mut prepared_cols = Vec::with_capacity(needed_cols.len());
                    let mut any_arrow_fallback = false;
                    for &col_idx in needed_cols {
                        let prep = prepare_column_span_with_cancel(
                            struct_arr.unmasked_field(col_idx),
                            span_off,
                            span_len,
                            &span_ancestor,
                            raw_schema.field(col_idx),
                            base_scratch,
                            &mut prepared_aux_total,
                            scratch_res,
                            ctx,
                            cancel,
                        )?;
                        if matches!(prep, PreparedDistinctCol::ArrowFallback { .. }) {
                            any_arrow_fallback = true;
                        }
                        prepared_cols.push((col_idx, prep));
                    }

                    let ancestor_mask_bytes =
                        if any_arrow_fallback && matches!(span_ancestor, Validity::Array(_)) {
                            span_len.div_ceil(8)
                        } else {
                            0
                        };
                    if ancestor_mask_bytes > 0 {
                        reserve_high_water(
                            scratch_res,
                            base_scratch
                                .saturating_add(prepared_aux_total)
                                .saturating_add(ancestor_mask_bytes)
                                .max(MIN_SCRATCH_RESERVATION_BYTES),
                        )?;
                    }

                    let ancestor_mask: Option<Mask> = if any_arrow_fallback {
                        match &span_ancestor {
                            Validity::NonNullable | Validity::AllValid => None,
                            Validity::AllInvalid => Some(Mask::new_false(span_len)),
                            Validity::Array(_) => Some(
                                span_ancestor
                                    .execute_mask(span_len, ctx)
                                    .map_err(|e| DataFusionError::External(Box::new(e)))?,
                            ),
                        }
                    } else {
                        None
                    };

                    let mut chunk_start = 0usize;
                    while chunk_start < span_len {
                        if cancel.is_some_and(CancellationToken::is_cancelled) {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        let chunk_len = if any_arrow_fallback {
                            (span_len - chunk_start).min(FALLBACK_CHUNK_ROWS)
                        } else {
                            span_len - chunk_start
                        };
                        let chunk_end = chunk_start + chunk_len;
                        if any_arrow_fallback {
                            let pre_chunk_scratch = col_scratches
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
                            reserve_high_water(scratch_res, pre_admit_bytes)?;
                            for ((_, prep), scratch) in
                                prepared_cols.iter().zip(col_scratches.iter_mut())
                            {
                                prep.materialize_fallback_chunk(
                                    chunk_start,
                                    chunk_len,
                                    scratch,
                                    ctx,
                                )?;
                            }
                            let post_chunk_scratch = col_scratches
                                .iter()
                                .map(ColTileScratch::allocated_bytes)
                                .sum::<usize>()
                                .saturating_add(prepared_aux_total)
                                .saturating_add(ancestor_mask_bytes)
                                .max(MIN_SCRATCH_RESERVATION_BYTES);
                            reserve_high_water(scratch_res, post_chunk_scratch)?;
                        }

                        for ((_, prep), scratch) in
                            prepared_cols.iter().zip(col_scratches.iter_mut())
                        {
                            prep.ensure_scratch(scratch);
                        }

                        let mut tile_start = chunk_start;
                        while tile_start < chunk_end {
                            if cancel.is_some_and(CancellationToken::is_cancelled) {
                                return Err(DataFusionError::Execution(
                                    "query cancelled".to_owned(),
                                ));
                            }
                            let tile_len = (chunk_end - tile_start).min(FL_CHUNK_SIZE);
                            tile_cols.with_lanes(
                                num_raw_cols,
                                |lanes| -> DataFusionResult<()> {
                                    for ((col_idx, prep), scratch) in
                                        prepared_cols.iter().zip(col_scratches.iter_mut())
                                    {
                                        #[cfg(test)]
                                        if matches!(prep, PreparedDistinctCol::ArrowFallback { .. })
                                        {
                                            let tc = prep.decode_tile(
                                                tile_start,
                                                tile_len,
                                                chunk_start,
                                                scratch,
                                                ancestor_mask.as_ref(),
                                            )?;
                                            super::test_support::run_in_worker_hot_loop_scope(
                                                || {
                                                    lanes[*col_idx] = Some(tc);
                                                },
                                            );
                                        } else {
                                            super::test_support::run_in_worker_hot_loop_scope(
                                                || -> DataFusionResult<()> {
                                                    let tc = prep.decode_tile(
                                                        tile_start,
                                                        tile_len,
                                                        chunk_start,
                                                        scratch,
                                                        ancestor_mask.as_ref(),
                                                    )?;
                                                    lanes[*col_idx] = Some(tc);
                                                    Ok(())
                                                },
                                            )?;
                                        }
                                        #[cfg(not(test))]
                                        {
                                            let tc = prep.decode_tile(
                                                tile_start,
                                                tile_len,
                                                chunk_start,
                                                scratch,
                                                ancestor_mask.as_ref(),
                                            )?;
                                            lanes[*col_idx] = Some(tc);
                                        }
                                    }
                                    aggregator.ingest_tile(tile_len, lanes)
                                },
                            )?;
                            tile_start += tile_len;
                        }

                        if any_arrow_fallback {
                            for s in col_scratches.iter_mut() {
                                s.fallback_arrow = None;
                            }
                        }
                        chunk_start = chunk_end;
                    }
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use arrow::array::{Array as _, ArrayRef, Int64Array, RecordBatch, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::array::arrays::struct_::StructArrayExt as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray as VortexStructArray};
    use vortex::array::validity::Validity;
    use vortex::array::{IntoArray as _, VortexSessionExecute as _};
    use vortex::buffer::Buffer;
    use vortex::dtype::{DType, FieldNames, Nullability};
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::session::VortexSession;
    use vortex_datafusion::VortexScanBatch;

    use crate::oracle::fused::distinct::{
        DistinctColSpec, DistinctValKind, FusedDistinctAggregator, FusedDistinctSpec, RiderColSpec,
    };
    use crate::oracle::fused::memory::FusedReservation;
    use crate::oracle::fused::merge::RiderKind;
    use crate::oracle::fused::spec::AggregateOutputMode;
    use crate::storage::file_cache::{
        FlatDict, RetainedFlatDict, UncachedFlatDictReservation,
        varbin_array_from_retained_flat_dict,
    };

    use super::{
        ColTileScratch, FusedDistinctRidersExec, ParallelScanProbe, PreparedDistinctCol,
        TileColsScratch, collect_needed_columns, consume_distinct_scan_batch,
        estimate_tile_scratch_bytes, prepare_column_span,
    };

    #[test]
    fn prepared_tile_and_retained_flat_dict_consume_vortex_batch() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let vx_session = VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();

        // 1,500 rows (> FL_CHUNK_SIZE = 1,024) spanning 2 tiles.
        let n = 1_500usize;
        let flat = FlatDict {
            offsets: Buffer::from_iter([0u32, 1, 2]),
            bytes: b"ab".to_vec(),
            is_binary: false,
            is_sorted: true,
            empty_code: None,
        };
        let retained = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
            flat,
            reservation: None,
        }));
        let dict_values =
            varbin_array_from_retained_flat_dict(retained, DType::Utf8(Nullability::NonNullable));
        let codes: Vec<u32> = (0..n)
            .map(|i| u32::try_from(i % 2).expect("0 or 1"))
            .collect();
        let codes_arr = PrimitiveArray::new(Buffer::from_iter(codes), Validity::NonNullable);
        let grp_dict = DictArray::try_new(codes_arr.into_array(), dict_values)
            .expect("dict array")
            .into_array();

        // Distinct key: i64 with 5 distinct values per group (0..5).
        let dist_vals: Vec<i64> = (0..n)
            .map(|i| i64::try_from((i / 2) % 5).expect("0..5"))
            .collect();
        let dist_arr =
            PrimitiveArray::new(Buffer::from_iter(dist_vals), Validity::NonNullable).into_array();

        // Rider value: constant 10i32.
        let rider_vals: Vec<i32> = vec![10i32; n];
        let rider_arr =
            PrimitiveArray::new(Buffer::from_iter(rider_vals), Validity::NonNullable).into_array();

        // Ancestor StructArray validity masks out row 0 (group "a").
        let mut struct_valid = vec![true; n];
        struct_valid[0] = false;
        let struct_validity = Validity::from_iter(struct_valid);

        let struct_arr = VortexStructArray::try_new(
            FieldNames::from(["grp", "k", "v"]),
            vec![grp_dict, dist_arr, rider_arr],
            n,
            struct_validity.clone(),
        )
        .expect("vortex struct array");

        let raw_schema = Arc::new(Schema::new(vec![
            Field::new("grp", DataType::Utf8, true),
            Field::new("k", DataType::Int64, true),
            Field::new("v", DataType::Int32, true),
        ]));

        // Confirm prepare_column_span uses DictFlatU32 and PreparedPrimitive<i64>/<i32>
        // (NOT Arrow fallback!).
        let mut prep_res = FusedReservation::new("test_prep_check", &pool);
        let mut prep_aux = 0usize;
        let p_grp = prepare_column_span(
            struct_arr.unmasked_field(0),
            0,
            n,
            &struct_validity,
            raw_schema.field(0),
            0,
            &mut prep_aux,
            &mut prep_res,
            &mut ctx,
        )
        .expect("prepare grp");
        assert!(
            matches!(p_grp, PreparedDistinctCol::DictFlatU32 { .. }),
            "dictionary-encoded string column must use RetainedFlatDict + PreparedPrimitive<u32>"
        );
        let p_k = prepare_column_span(
            struct_arr.unmasked_field(1),
            0,
            n,
            &struct_validity,
            raw_schema.field(1),
            0,
            &mut prep_aux,
            &mut prep_res,
            &mut ctx,
        )
        .expect("prepare k");
        assert!(
            matches!(p_k, PreparedDistinctCol::I64(_)),
            "i64 column must use PreparedPrimitive<i64>"
        );
        let p_v = prepare_column_span(
            struct_arr.unmasked_field(2),
            0,
            n,
            &struct_validity,
            raw_schema.field(2),
            0,
            &mut prep_aux,
            &mut prep_res,
            &mut ctx,
        )
        .expect("prepare v");
        assert!(
            matches!(p_v, PreparedDistinctCol::I32(_)),
            "i32 column must use PreparedPrimitive<i32>"
        );
        drop(p_grp);
        drop(p_k);
        drop(p_v);
        drop(prep_res);

        let spec = FusedDistinctSpec {
            group_col: Some((0, DataType::Utf8)),
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            }],
            riders: vec![
                RiderColSpec {
                    col_idx: Some(2),
                    kind: RiderKind::Sum {
                        input_type: DataType::Int32,
                        output_type: DataType::Int64,
                    },
                },
                RiderColSpec {
                    col_idx: None,
                    kind: RiderKind::CountStar,
                },
            ],
            output_mode: AggregateOutputMode::Single,
        };

        let needed_cols = collect_needed_columns(&spec);
        let scratch_bytes = estimate_tile_scratch_bytes(&needed_cols, &raw_schema);
        let mut scratch_res = FusedReservation::new("test_tile_scratch", &pool);
        scratch_res
            .sync_exact(scratch_bytes)
            .expect("reserve scratch");
        let mut col_scratches: Vec<ColTileScratch> = needed_cols
            .iter()
            .map(|_| ColTileScratch::default())
            .collect();
        let mut tile_cols = TileColsScratch::with_capacity(raw_schema.fields().len());

        let mut agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
        consume_distinct_scan_batch(
            VortexScanBatch::Vortex(struct_arr.into_array()),
            &raw_schema,
            &needed_cols,
            &mut col_scratches,
            &mut tile_cols,
            &mut scratch_res,
            &mut agg,
            &mut ctx,
            None,
        )
        .expect("consume vortex scan batch");
        drop(tile_cols);
        drop(col_scratches);
        drop(scratch_res);

        let out = agg.finish_final().expect("finish");
        let grps = out
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("grp");
        let dists = out
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("dist");
        let sums = out
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("sum");
        let cnts = out
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt");

        let mut by_grp: HashMap<Option<String>, (i64, Option<i64>, i64)> = HashMap::new();
        for r in 0..out.num_rows() {
            let key = (!grps.is_null(r)).then(|| grps.value(r).to_owned());
            let sum = (!sums.is_null(r)).then(|| sums.value(r));
            by_grp.insert(key, (dists.value(r), sum, cnts.value(r)));
        }

        // Row 0 had ancestor StructArray null -> group NULL gets (0 distinct, NULL sum, 1 COUNT(*)).
        assert_eq!(by_grp.get(&None), Some(&(0, None, 1)));
        // Group "a" gets 749 valid rows -> 5 distinct keys, sum = 7490, count = 749.
        assert_eq!(
            by_grp.get(&Some("a".to_owned())),
            Some(&(5, Some(7_490), 749))
        );
        // Group "b" gets 750 valid rows -> 5 distinct keys, sum = 7500, count = 750.
        assert_eq!(
            by_grp.get(&Some("b".to_owned())),
            Some(&(5, Some(7_500), 750))
        );
        assert_eq!(pool.reserved(), 0);
    }

    /// Rewrites ONLY `AggregateMode::Partial` subtrees in `plan` via
    /// [`crate::oracle::fused::planner::fuse_worker_vortex_plans`], leaving
    /// DataFusion's `AggregateMode::Final` / `FinalPartitioned` consumer intact
    /// above the fused worker stage.
    fn fuse_partial_worker_stages(
        plan: Arc<dyn datafusion::physical_plan::ExecutionPlan>,
    ) -> Arc<dyn datafusion::physical_plan::ExecutionPlan> {
        use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode};
        if let Some(agg) = plan.downcast_ref::<AggregateExec>()
            && matches!(agg.mode(), AggregateMode::Partial)
        {
            return crate::oracle::fused::planner::fuse_worker_vortex_plans(plan);
        }
        let children: Vec<_> = plan
            .children()
            .into_iter()
            .map(|c| fuse_partial_worker_stages(Arc::clone(c)))
            .collect();
        if children.is_empty() {
            plan
        } else {
            plan.replace_children(
                children,
                datafusion::physical_plan::ReplaceChildrenOptions::new(
                    datafusion::physical_plan::ChildrenPropertiesMode::Recompute,
                ),
            )
            .expect("reattach fused partial worker stage")
        }
    }

    /// Helper returning `true` when `plan` or any descendant is a
    /// [`FusedDistinctRidersExec`] configured with `mode`.
    fn plan_contains_fused_distinct_mode(
        plan: &Arc<dyn datafusion::physical_plan::ExecutionPlan>,
        mode: AggregateOutputMode,
    ) -> bool {
        if let Some(exec) = plan.downcast_ref::<FusedDistinctRidersExec>()
            && exec.spec.distinct_spec.output_mode == mode
        {
            return true;
        }
        plan.children()
            .into_iter()
            .any(|c| plan_contains_fused_distinct_mode(c, mode))
    }

    /// Helper returning `true` when `plan` or any descendant is a
    /// [`FusedDistinctRidersExec`].
    fn plan_contains_fused_distinct(
        plan: &Arc<dyn datafusion::physical_plan::ExecutionPlan>,
    ) -> bool {
        if plan.name() == "FusedDistinctRidersExec" {
            return true;
        }
        plan.children()
            .into_iter()
            .any(plan_contains_fused_distinct)
    }

    /// Attaches `probe` to any [`FusedDistinctRidersExec`] node in `plan`.
    fn attach_scan_probe(
        plan: Arc<dyn datafusion::physical_plan::ExecutionPlan>,
        probe: &Arc<ParallelScanProbe>,
    ) -> Arc<dyn datafusion::physical_plan::ExecutionPlan> {
        if let Some(exec) = plan.downcast_ref::<FusedDistinctRidersExec>() {
            return exec.with_scan_probe(Arc::clone(probe));
        }
        let children: Vec<_> = plan
            .children()
            .into_iter()
            .map(|c| attach_scan_probe(Arc::clone(c), probe))
            .collect();
        if children.is_empty() {
            plan
        } else {
            plan.replace_children(
                children,
                datafusion::physical_plan::ReplaceChildrenOptions::new(
                    datafusion::physical_plan::ChildrenPropertiesMode::Recompute,
                ),
            )
            .expect("reattach children")
        }
    }

    /// Proves Class A admission/decline (`Q04`/`Q09` admitted, `Q11`/`Q22`
    /// declined), Class B genuine concurrent overlap (`peak_concurrent >= 2`)
    /// and exact worker bound (`W = min(target_partitions, morsels)`), width-
    /// invariance across `W = 1, 2, 4`, and real fused `Partial -> Final`
    /// execution parity with `Single` mode.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn plan_admission_and_live_parallel_morsel_scan_width_invariance() {
        use arrow::array::Float64Array;
        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::physical_plan::collect;
        use datafusion::prelude::{SessionConfig, SessionContext};
        use object_store::ObjectStore;
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use url::Url;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::io::object_store::ObjectStoreWrite;
        use vortex_datafusion::VortexFormat;

        use crate::oracle::fused::planner::fuse_vortex_plans;

        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let schema = Arc::new(Schema::new(vec![
            Field::new("region", DataType::Int64, false),
            Field::new("uid", DataType::Int64, true),
            Field::new("val", DataType::Int64, false),
            Field::new("phrase", DataType::Utf8, true),
        ]));

        // Write 4 separate Vortex files so MorselScheduler distributes >= 4 morsels.
        for file_idx in 0..4usize {
            let n = 500usize;
            let mut regions = Vec::with_capacity(n);
            let mut uids = Vec::with_capacity(n);
            let mut vals = Vec::with_capacity(n);
            let mut phrases = Vec::with_capacity(n);
            for i in 0..n {
                let g = i64::try_from(i % 6).expect("0..6");
                regions.push(g);
                if g == 5 {
                    uids.push(None);
                } else {
                    uids.push(Some(i64::try_from((file_idx * 17 + i) % 40).expect("fits")));
                }
                vals.push(i64::try_from((i % 11) + 1).expect("1..11"));
                phrases.push(Some(format!("p_{}", (file_idx + i) % 15)));
            }
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(regions)) as ArrayRef,
                    Arc::new(Int64Array::from(uids)) as ArrayRef,
                    Arc::new(Int64Array::from(vals)) as ArrayRef,
                    Arc::new(StringArray::from(phrases)) as ArrayRef,
                ],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from(format!("distinct_exec/part-{file_idx}.vortex"));
            let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
                .await
                .expect("open writer");
            session
                .write_options()
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown");
        }

        let make_ctx = |width: usize| {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
            let runtime = RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build_arc()
                .expect("runtime");
            runtime.register_object_store(
                &Url::parse("memory://dist-exec/").expect("url"),
                Arc::clone(&store),
            );
            let ctx = SessionContext::new_with_config_rt(
                SessionConfig::new().with_target_partitions(width),
                runtime,
            );
            let format = Arc::new(VortexFormat::new(session.clone()));
            let opts = ListingOptions::new(format).with_file_extension(".vortex");
            let table_url =
                ListingTableUrl::parse("memory://dist-exec/distinct_exec/").expect("url");
            let table = Arc::new(
                ListingTable::try_new(
                    ListingTableConfig::new(table_url)
                        .with_listing_options(opts)
                        .with_schema(Arc::clone(&schema)),
                )
                .expect("table"),
            );
            ctx.register_table("t", table).expect("register");
            (ctx, pool)
        };

        // Class A: Positive admission (Q04 global & Q09 grouped+riders) AND
        // negative rejection (Q11 2-group-cols & Q22 string MIN rider).
        let (ctx_a, _) = make_ctx(4);
        let q04_plan = ctx_a
            .sql("SELECT COUNT(DISTINCT uid) FROM t")
            .await
            .expect("q04 sql")
            .create_physical_plan()
            .await
            .expect("q04 plan");
        assert!(
            plan_contains_fused_distinct(&fuse_vortex_plans(q04_plan)),
            "Q04 global distinct must be admitted by FusedDistinctRidersExec"
        );

        let q09_plan = ctx_a
            .sql("SELECT region, COUNT(DISTINCT uid), SUM(val), COUNT(*), AVG(val) FROM t GROUP BY region")
            .await
            .expect("q09 sql")
            .create_physical_plan()
            .await
            .expect("q09 plan");
        assert!(
            plan_contains_fused_distinct(&fuse_vortex_plans(q09_plan)),
            "Q09 grouped distinct with numeric riders must be admitted by FusedDistinctRidersExec"
        );

        let q11_plan = ctx_a
            .sql("SELECT region, uid, COUNT(DISTINCT phrase) FROM t GROUP BY region, uid")
            .await
            .expect("q11 sql")
            .create_physical_plan()
            .await
            .expect("q11 plan");
        assert!(
            !plan_contains_fused_distinct(&fuse_vortex_plans(q11_plan)),
            "Q11 two-group-column distinct must be declined by FusedDistinctRidersExec"
        );

        let q22_plan = ctx_a
            .sql("SELECT region, COUNT(DISTINCT uid), MIN(phrase) FROM t GROUP BY region")
            .await
            .expect("q22 sql")
            .create_physical_plan()
            .await
            .expect("q22 plan");
        assert!(
            !plan_contains_fused_distinct(&fuse_vortex_plans(q22_plan)),
            "Q22 string MIN rider must be declined by FusedDistinctRidersExec"
        );

        // Independent oracle computed directly from the 4 files' raw rows
        // (never relying solely on W=1 self-comparison).
        let mut expected_oracle: HashMap<i64, (i64, i64, i64, u64)> = HashMap::new();
        {
            let mut distinct_sets: HashMap<i64, std::collections::HashSet<i64>> = HashMap::new();
            let mut sums: HashMap<i64, (i64, i64)> = HashMap::new();
            for file_idx in 0..4usize {
                for i in 0..500usize {
                    let g = i64::try_from(i % 6).expect("0..6");
                    let v = i64::try_from((i % 11) + 1).expect("1..11");
                    let entry = sums.entry(g).or_insert((0, 0));
                    entry.0 += v;
                    entry.1 += 1;
                    if g != 5 {
                        distinct_sets
                            .entry(g)
                            .or_default()
                            .insert(i64::try_from((file_idx * 17 + i) % 40).expect("fits"));
                    }
                }
            }
            for (g, (sum, cnt)) in sums {
                let d = distinct_sets
                    .get(&g)
                    .map_or(0, |s| i64::try_from(s.len()).expect("fits"));
                let avg_bits = ((sum as f64) / (cnt as f64)).to_bits();
                expected_oracle.insert(g, (d, sum, cnt, avg_bits));
            }
        }

        // Class B: Live multi-worker concurrency (genuine overlap via barrier)
        // & width-invariance across W = 1, 2, 4 against the independent oracle.
        for width in [1usize, 2, 4] {
            let (ctx, pool) = make_ctx(width);
            let plan = ctx
                .sql("SELECT region, COUNT(DISTINCT uid), SUM(val), COUNT(*), AVG(val) FROM t GROUP BY region")
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = fuse_vortex_plans(plan);
            assert!(plan_contains_fused_distinct(&fused));
            let probe = ParallelScanProbe::with_overlap_barrier(if width == 4 { 2 } else { 0 });
            let probed = attach_scan_probe(fused, &probe);
            let batches = collect(probed, ctx.task_ctx())
                .await
                .expect("execute fused distinct");
            assert_eq!(
                pool.reserved(),
                0,
                "pool must settle to 0 for width={width}"
            );

            if width == 4 {
                assert!(
                    probe.peak_concurrent() >= 2,
                    "W=4 over 4 Vortex files must prove genuine concurrent worker overlap (peak={})",
                    probe.peak_concurrent()
                );
            }

            let mut results = HashMap::new();
            for batch in batches {
                let grp_col = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("region");
                let dist_col = batch
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("dist");
                let sum_col = batch
                    .column(2)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("sum");
                let cnt_col = batch
                    .column(3)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("cnt");
                let avg_col = batch
                    .column(4)
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .expect("avg");
                for row in 0..batch.num_rows() {
                    let avg_bits = avg_col.value(row).to_bits();
                    results.insert(
                        grp_col.value(row),
                        (
                            dist_col.value(row),
                            sum_col.value(row),
                            cnt_col.value(row),
                            avg_bits,
                        ),
                    );
                }
            }
            assert_eq!(results.len(), 6);
            assert_eq!(
                results.get(&5).map(|v| v.0),
                Some(0),
                "all-null distinct group 5 must be preserved with count 0"
            );
            assert_eq!(
                results, expected_oracle,
                "width={width} must match independent oracle"
            );
        }

        // Real fused Partial -> Final execution: fuse ONLY the worker-stage
        // subtree below DataFusion's top-level `AggregateExec(Final)` (just as
        // distributed workers invoke `fuse_worker_vortex_plans`), then execute
        // `AggregateExec(Final) -> ... -> FusedDistinctRidersExec(mode=Partial)`
        // and assert exact parity with `Single` mode.
        let (ctx_pf, pool_pf) = make_ctx(4);
        let plan_pf = ctx_pf
            .sql("SELECT region, COUNT(DISTINCT uid), SUM(val), COUNT(*), AVG(val) FROM t GROUP BY region")
            .await
            .expect("pf sql")
            .create_physical_plan()
            .await
            .expect("pf plan");
        let fused_pf = fuse_partial_worker_stages(plan_pf);
        assert!(
            plan_contains_fused_distinct_mode(&fused_pf, AggregateOutputMode::Partial),
            "worker fusion must fuse Partial AggregateExec into FusedDistinctRidersExec(mode=Partial)"
        );
        assert!(
            !plan_contains_fused_distinct_mode(&fused_pf, AggregateOutputMode::Final)
                && !plan_contains_fused_distinct_mode(&fused_pf, AggregateOutputMode::Single),
            "worker fusion must leave DataFusion Final AggregateExec above Partial FusedDistinctRidersExec"
        );
        let pf_batches = collect(fused_pf, ctx_pf.task_ctx())
            .await
            .expect("execute fused Partial->Final");
        assert_eq!(pool_pf.reserved(), 0);
        let mut pf_results = HashMap::new();
        for batch in pf_batches {
            let grp_col = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("region");
            let dist_col = batch
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("dist");
            let sum_col = batch
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("sum");
            let cnt_col = batch
                .column(3)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("cnt");
            let avg_col = batch
                .column(4)
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("avg");
            for row in 0..batch.num_rows() {
                let avg_bits = avg_col.value(row).to_bits();
                pf_results.insert(
                    grp_col.value(row),
                    (
                        dist_col.value(row),
                        sum_col.value(row),
                        cnt_col.value(row),
                        avg_bits,
                    ),
                );
            }
        }
        assert_eq!(
            pf_results, expected_oracle,
            "fused Partial->Final execution must match independent oracle identically"
        );

        // Class C: Q08/Q09 SQL with ORDER BY / LIMIT wrappers, Q11/Q22 fallback
        // execution parity, and empty-input nested SUM(COUNT(...)) NULL semantics.
        let (ctx_sql, pool_sql) = make_ctx(4);
        let run_parity = |sql: &'static str, expect_fused: bool| {
            let ctx_ref = &ctx_sql;
            async move {
                let base_plan = ctx_ref
                    .sql(sql)
                    .await
                    .expect("base sql")
                    .create_physical_plan()
                    .await
                    .expect("base plan");
                let fused_plan = fuse_vortex_plans(Arc::clone(&base_plan));
                assert_eq!(
                    plan_contains_fused_distinct(&fused_plan),
                    expect_fused,
                    "unexpected fusion admission for SQL: {sql}\nbase plan:\n{}",
                    datafusion::physical_plan::displayable(base_plan.as_ref()).indent(true)
                );
                let expected = collect(base_plan, ctx_ref.task_ctx())
                    .await
                    .expect("collect unfused");
                let actual = collect(fused_plan, ctx_ref.task_ctx())
                    .await
                    .expect("collect fused");
                let exp_fmt = arrow::util::pretty::pretty_format_batches(&expected)
                    .expect("format expected")
                    .to_string();
                let act_fmt = arrow::util::pretty::pretty_format_batches(&actual)
                    .expect("format actual")
                    .to_string();
                assert_eq!(act_fmt, exp_fmt, "exact ordered output mismatch for: {sql}");
                actual
            }
        };

        // Q08 with ORDER BY / LIMIT wrapper (admitted by FusedDistinctRidersExec).
        let _ = run_parity(
            "SELECT region, COUNT(DISTINCT uid) AS d FROM t GROUP BY region ORDER BY d DESC, region ASC LIMIT 3",
            true,
        )
        .await;

        // Q09 with ORDER BY / LIMIT wrapper (admitted by FusedDistinctRidersExec).
        let _ = run_parity(
            "SELECT region, SUM(val) AS s, COUNT(*) AS c, AVG(val) AS a, COUNT(DISTINCT uid) AS d FROM t GROUP BY region ORDER BY c DESC, region ASC LIMIT 4",
            true,
        )
        .await;

        // Q11 declined shape fallback execution parity.
        let _ = run_parity(
            "SELECT region, uid, COUNT(DISTINCT phrase) AS d FROM t GROUP BY region, uid ORDER BY region ASC, uid ASC",
            false,
        )
        .await;

        // Q22 declined shape fallback execution parity.
        let _ = run_parity(
            "SELECT region, COUNT(DISTINCT uid) AS d, MIN(phrase) AS m FROM t GROUP BY region ORDER BY region ASC",
            false,
        )
        .await;

        // Empty-input nested SUM(COUNT(...)) (two-level SingleDistinctToGroupBy
        // shape: outer COUNT(uid), SUM(count(*)) over inner GROUP BY uid, COUNT(*))
        // must be admitted by FusedDistinctRidersExec and preserve SQL NULL
        // (not 0), while direct COUNT(*) still emits 0.
        let nested_empty = run_parity(
            "SELECT COUNT(uid), SUM(\"count(*)\") FROM (SELECT uid, COUNT(*) FROM t WHERE region = 999 GROUP BY uid) sub",
            true,
        )
        .await;
        assert_eq!(nested_empty.len(), 1);
        assert_eq!(nested_empty[0].num_rows(), 1);
        assert!(
            !nested_empty[0].column(0).is_null(0),
            "COUNT(DISTINCT uid) on empty input must be non-null 0"
        );
        assert!(
            nested_empty[0].column(1).is_null(0),
            "nested SUM(COUNT(*)) on empty input must be SQL NULL, not 0"
        );

        let direct_empty = run_parity(
            "SELECT COUNT(DISTINCT uid), COUNT(*) FROM t WHERE region = 999",
            true,
        )
        .await;
        assert_eq!(direct_empty.len(), 1);
        assert_eq!(direct_empty[0].num_rows(), 1);
        assert_eq!(
            direct_empty[0]
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("count(*)")
                .value(0),
            0
        );
        assert_eq!(pool_sql.reserved(), 0);

        // Exact worker bound: 1 small file (1 morsel) with target_partitions=4
        // must spawn exactly 1 worker, never idle workers.
        let single_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let single_batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![1_i64, 2, 1])) as ArrayRef,
                Arc::new(Int64Array::from(vec![Some(10_i64), Some(20), Some(10)])) as ArrayRef,
                Arc::new(Int64Array::from(vec![5_i64, 6, 7])) as ArrayRef,
                Arc::new(StringArray::from(vec![Some("a"), Some("b"), Some("a")])) as ArrayRef,
            ],
        )
        .expect("single batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(single_batch.clone(), &single_batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from("single_morsel/part-0.vortex");
        let mut writer = ObjectStoreWrite::new(Arc::clone(&single_store), &path)
            .await
            .expect("open writer");
        session
            .write_options()
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown");

        let single_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
        let single_rt = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&single_pool))
            .build_arc()
            .expect("rt");
        single_rt.register_object_store(
            &Url::parse("memory://single-morsel/").expect("url"),
            Arc::clone(&single_store),
        );
        let single_ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(4),
            single_rt,
        );
        let single_table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(
                    ListingTableUrl::parse("memory://single-morsel/single_morsel/").expect("url"),
                )
                .with_listing_options(
                    ListingOptions::new(Arc::new(VortexFormat::new(session)))
                        .with_file_extension(".vortex"),
                )
                .with_schema(schema),
            )
            .expect("table"),
        );
        single_ctx
            .register_table("t", single_table)
            .expect("register");
        let single_plan = single_ctx
            .sql("SELECT COUNT(DISTINCT uid) FROM t")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let single_fused = fuse_vortex_plans(single_plan);
        let single_probe = ParallelScanProbe::with_overlap_barrier(0);
        let single_probed = attach_scan_probe(single_fused, &single_probe);
        let _ = collect(single_probed, single_ctx.task_ctx())
            .await
            .expect("execute single morsel");
        assert_eq!(
            single_probe.workers_spawned(),
            1,
            "1-morsel scan with target_partitions=4 must spawn exactly W=1 worker"
        );
        assert_eq!(single_pool.reserved(), 0);
    }

    /// Finds the first [`FusedDistinctRidersExec`] node in `plan`.
    fn find_fused_distinct(
        plan: &Arc<dyn datafusion::physical_plan::ExecutionPlan>,
    ) -> Option<&FusedDistinctRidersExec> {
        if let Some(exec) = plan.downcast_ref::<FusedDistinctRidersExec>() {
            return Some(exec);
        }
        for child in plan.children() {
            if let Some(found) = find_fused_distinct(child) {
                return Some(found);
            }
        }
        None
    }

    /// Proves [`FusedDistinctRidersExec::with_top_k`] (and `with_top_k_cloned`,
    /// `top_k`, `spec`) emits `output_rows == limit` in exact ordering and
    /// tie-break order over real Vortex files (covering specialized primitive
    /// `Int32`/`Int64` keys, `COUNT(*)`/`SUM`/`AVG` riders, and `OFFSET`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fused_distinct_riders_exec_with_top_k_emits_exact_limit_and_preserves_order() {
        use arrow::array::Int32Array;
        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::physical_plan::{ExecutionPlan, collect};
        use datafusion::prelude::{SessionConfig, SessionContext};
        use object_store::ObjectStore;
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use url::Url;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::io::object_store::ObjectStoreWrite;
        use vortex_datafusion::VortexFormat;

        use crate::oracle::fused::merge::{DistinctTopKOrderBy, DistinctTopKSpec};
        use crate::oracle::fused::planner::fuse_vortex_plans;
        use crate::oracle::fused::test_support::PeakTrackingPool;

        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let schema = Arc::new(Schema::new(vec![
            Field::new("grp", DataType::Int32, false),
            Field::new("uid", DataType::Int64, false),
            Field::new("val", DataType::Int64, false),
        ]));

        // Write 4 Vortex files covering 200 primitive Int32 groups with known
        // distinct counts and rider sums.
        for file_idx in 0..4usize {
            let mut grps = Vec::new();
            let mut uids = Vec::new();
            let mut vals = Vec::new();
            for g in (file_idx * 50)..((file_idx + 1) * 50) {
                let uniq = (g % 13) + 1;
                for u in 0..uniq {
                    grps.push(i32::try_from(g).expect("fits"));
                    uids.push(i64::try_from(u).expect("fits"));
                    vals.push(i64::try_from((g % 5) + 1).expect("fits"));
                }
                // Duplicate distinct pair to verify rider multiplicity.
                grps.push(i32::try_from(g).expect("fits"));
                uids.push(0);
                vals.push(10);
            }
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int32Array::from(grps)) as ArrayRef,
                    Arc::new(Int64Array::from(uids)) as ArrayRef,
                    Arc::new(Int64Array::from(vals)) as ArrayRef,
                ],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from(format!("topk/part-{file_idx}.vortex"));
            let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
                .await
                .expect("writer");
            session
                .write_options()
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown");
        }

        let inner_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let tracker = Arc::new(PeakTrackingPool::new(inner_pool));
        let pool: Arc<dyn MemoryPool> = tracker.clone();
        let rt = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("rt");
        rt.register_object_store(
            &Url::parse("memory://topk-exec/").expect("url"),
            Arc::clone(&store),
        );
        let ctx =
            SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(4), rt);
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(
                    ListingTableUrl::parse("memory://topk-exec/topk/").expect("url"),
                )
                .with_listing_options(
                    ListingOptions::new(Arc::new(VortexFormat::new(session)))
                        .with_file_extension(".vortex"),
                )
                .with_schema(schema),
            )
            .expect("table"),
        );
        ctx.register_table("t", table).expect("register");

        let plan = ctx
            .sql("SELECT grp, COUNT(DISTINCT uid) AS d, SUM(val) AS s, COUNT(*) AS c, AVG(val) AS a FROM t GROUP BY grp")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(plan);
        let exec = find_fused_distinct(&fused).expect("fused into FusedDistinctRidersExec");
        assert!(exec.top_k().is_none());
        assert_eq!(exec.spec().distinct_spec.distincts.len(), 1);
        assert_eq!(exec.spec().distinct_spec.riders.len(), 3);

        let tk = DistinctTopKSpec {
            limit: 5,
            offset: 2,
            order_by: DistinctTopKOrderBy::DistinctCount(0),
            descending: true,
            nulls_first: false,
            key_tie_break: Some((false, false)),
        };
        let cloned_exec = exec.with_top_k_cloned(Some(tk));
        assert_eq!(cloned_exec.top_k(), Some(tk));
        let exec_with_tk: Arc<dyn ExecutionPlan> = Arc::new(cloned_exec.with_top_k(Some(tk)));
        let batches = collect(exec_with_tk, ctx.task_ctx())
            .await
            .expect("execute with top_k");
        let total_rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(total_rows, 5, "fused Top-K must emit exactly limit=5 rows");

        // Groups with max distinct count (13) are g = 12, 25, 38, 51, 64, 77, 90, ...
        // With OFFSET 2, LIMIT 5 and grp ASC tie-break, winners are 38, 51, 64, 77, 90.
        let batch = &batches[0];
        let g_col = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int32Array>()
            .expect("grp");
        let d_col = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("distinct");
        let c_col = batch
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count(*)");
        let got_groups: Vec<i32> = (0..5).map(|r| g_col.value(r)).collect();
        assert_eq!(got_groups, vec![38, 51, 64, 77, 90]);
        for r in 0..5 {
            assert_eq!(d_col.value(r), 13);
            assert_eq!(c_col.value(r), 14);
        }
        assert!(tracker.peak_reserved() > 0);
        assert_eq!(pool.reserved(), 0);
    }

    /// Proves live in-flight cancellation (while `>= 2` workers are actively
    /// overlapping inside [`ControlledObjectStore`] holding live reservations)
    /// and live boundary OOM under fused Top-K both settle `current_active == 0`
    /// and `pool.reserved() == 0`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn fused_distinct_riders_exec_top_k_live_oom_and_in_flight_cancel_settle_to_zero() {
        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        use datafusion::error::DataFusionError;
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::physical_plan::{ExecutionPlan, collect};
        use datafusion::prelude::{SessionConfig, SessionContext};
        use object_store::ObjectStore;
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use tokio::sync::{Notify, watch};
        use url::Url;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::io::object_store::ObjectStoreWrite;
        use vortex_datafusion::VortexFormat;

        use crate::oracle::fused::merge::{DistinctTopKOrderBy, DistinctTopKSpec};
        use crate::oracle::fused::planner::fuse_vortex_plans;
        use crate::oracle::fused::test_support::{ControlledObjectStore, PeakTrackingPool};

        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let raw_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let schema = Arc::new(Schema::new(vec![
            Field::new("grp", DataType::Utf8, false),
            Field::new("uid", DataType::Int64, false),
            Field::new("val", DataType::Int64, false),
        ]));

        for file_idx in 0..4usize {
            let mut grps = Vec::new();
            let mut uids = Vec::new();
            let mut vals = Vec::new();
            for i in 0..500usize {
                grps.push(format!("g-{:04}", (file_idx * 100) + (i % 100)));
                uids.push(i64::try_from(i).expect("fits"));
                vals.push(i64::try_from(i % 17).expect("fits"));
            }
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(StringArray::from(grps)) as ArrayRef,
                    Arc::new(Int64Array::from(uids)) as ArrayRef,
                    Arc::new(Int64Array::from(vals)) as ArrayRef,
                ],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from(format!("live_cancel/part-{file_idx}.vortex"));
            let mut writer = ObjectStoreWrite::new(Arc::clone(&raw_store), &path)
                .await
                .expect("writer");
            session
                .write_options()
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown");
        }

        let tk = DistinctTopKSpec {
            limit: 10,
            offset: 0,
            order_by: DistinctTopKOrderBy::DistinctCount(0),
            descending: true,
            nulls_first: false,
            key_tie_break: Some((false, false)),
        };

        // Plan against raw_store first so footer reads during planning never
        // trip ControlledObjectStore's execution-time barrier or park gate.
        let plan_rt = RuntimeEnvBuilder::new().build_arc().expect("plan rt");
        plan_rt.register_object_store(
            &Url::parse("memory://live-cancel/").expect("url"),
            Arc::clone(&raw_store),
        );
        let plan_ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(4),
            plan_rt,
        );
        let table_plan = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(
                    ListingTableUrl::parse("memory://live-cancel/live_cancel/").expect("url"),
                )
                .with_listing_options(
                    ListingOptions::new(Arc::new(VortexFormat::new(session.clone())))
                        .with_file_extension(".vortex"),
                )
                .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        plan_ctx.register_table("t", table_plan).expect("register");
        let plan_cancel = plan_ctx
            .sql("SELECT grp, COUNT(DISTINCT uid), SUM(val) FROM t GROUP BY grp")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused_cancel = fuse_vortex_plans(plan_cancel);
        let exec_cancel = find_fused_distinct(&fused_cancel)
            .expect("FusedDistinctRidersExec")
            .with_top_k_cloned(Some(tk));
        let exec_cancel_arc: Arc<dyn ExecutionPlan> = Arc::new(exec_cancel);

        // --- Part 1: Live in-flight cancellation while >= 2 workers are parked inside I/O ---
        let park_ready = Arc::new(Notify::new());
        let (park_tx, park_rx) = watch::channel(false);
        let controlled =
            Arc::new(
                ControlledObjectStore::with_overlap_barrier(Arc::clone(&raw_store), 2)
                    .with_park_gate(2, Arc::clone(&park_ready), park_rx),
            );
        let cancel_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let rt_cancel = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&cancel_pool))
            .build_arc()
            .expect("rt");
        rt_cancel.register_object_store(
            &Url::parse("memory://live-cancel/").expect("url"),
            Arc::clone(&controlled) as Arc<dyn ObjectStore>,
        );
        let ctx_cancel = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(4),
            rt_cancel,
        );
        let task_ctx_cancel = ctx_cancel.task_ctx();

        let handle = tokio::spawn(async move { collect(exec_cancel_arc, task_ctx_cancel).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), park_ready.notified())
            .await
            .expect("at least 2 workers must overlap and park inside ControlledObjectStore");
        assert!(
            controlled.peak_active() >= 2,
            "expected >= 2 overlapping workers, got {}",
            controlled.peak_active()
        );
        assert!(
            cancel_pool.reserved() > 0,
            "parked workers must hold live reservations before cancellation"
        );

        // Abort the running query task (simulating in-flight stream drop)
        // WITHOUT releasing `park_tx` or cancelling any external parent token:
        // inner workers must unwind and release all reservations solely from
        // future drop while the parked object-store I/O gate stays closed.
        handle.abort();
        let _ = handle.await;

        // Wait briefly for aborted worker Drop impls to finish unwinding while
        // `park_tx` remains alive and closed.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while (controlled.current_active() > 0 || cancel_pool.reserved() > 0)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            controlled.current_active(),
            0,
            "in-flight active drop must drain all parked store reads to 0 without releasing park_tx"
        );
        assert_eq!(
            cancel_pool.reserved(),
            0,
            "in-flight active drop must settle memory pool to 0 without releasing park_tx"
        );
        drop(park_tx);

        // --- Part 2: Live boundary OOM under fused Top-K with proven concurrent overlap ---
        let baseline_inner: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let baseline_tracker = Arc::new(PeakTrackingPool::new(baseline_inner));
        let baseline_pool: Arc<dyn MemoryPool> = baseline_tracker.clone();

        let oom_plan_rt = RuntimeEnvBuilder::new().build_arc().expect("oom plan rt");
        oom_plan_rt.register_object_store(
            &Url::parse("memory://live-oom/").expect("url"),
            Arc::clone(&raw_store),
        );
        let oom_plan_ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            oom_plan_rt,
        );
        let oom_table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(
                    ListingTableUrl::parse("memory://live-oom/live_cancel/").expect("url"),
                )
                .with_listing_options(
                    ListingOptions::new(Arc::new(VortexFormat::new(session)))
                        .with_file_extension(".vortex"),
                )
                .with_schema(schema),
            )
            .expect("table"),
        );
        oom_plan_ctx
            .register_table("t", oom_table)
            .expect("register");
        let oom_plan = oom_plan_ctx
            .sql("SELECT grp, COUNT(DISTINCT uid), SUM(val) FROM t GROUP BY grp")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let oom_fused = fuse_vortex_plans(oom_plan);
        let oom_exec_template = find_fused_distinct(&oom_fused)
            .expect("FusedDistinctRidersExec")
            .with_top_k_cloned(Some(tk));

        let run_topk_with_store_and_pool =
            |store: Arc<dyn ObjectStore>, pool: Arc<dyn MemoryPool>| {
                let exec: Arc<dyn ExecutionPlan> =
                    Arc::new(oom_exec_template.with_top_k_cloned(Some(tk)));
                async move {
                    let rt = RuntimeEnvBuilder::new()
                        .with_memory_pool(pool)
                        .build_arc()
                        .expect("rt");
                    rt.register_object_store(
                        &Url::parse("memory://live-oom/").expect("url"),
                        store,
                    );
                    let ctx = SessionContext::new_with_config_rt(
                        SessionConfig::new().with_target_partitions(2),
                        rt,
                    );
                    collect(exec, ctx.task_ctx()).await
                }
            };

        let ok_batches =
            run_topk_with_store_and_pool(Arc::clone(&raw_store), Arc::clone(&baseline_pool))
                .await
                .expect("baseline top-k run");
        assert_eq!(ok_batches[0].num_rows(), 10);
        assert_eq!(baseline_pool.reserved(), 0);
        let peak = baseline_tracker.peak_reserved();
        assert!(
            peak > 1024,
            "expected non-trivial peak reservation, got {peak}"
        );

        // Wire ControlledObjectStore(overlap_barrier = 2) with a boundary pool
        // (`peak * 3 / 4`) sized so both workers pass initial scratch admission
        // and genuinely overlap inside I/O before hitting live ResourcesExhausted
        // on dynamic growth / merge.
        let oom_controlled = Arc::new(ControlledObjectStore::with_overlap_barrier(
            Arc::clone(&raw_store),
            2,
        ));
        let tight_inner: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new((peak * 3) / 4));
        let oom_tracker = Arc::new(PeakTrackingPool::new(tight_inner));
        let tight_pool: Arc<dyn MemoryPool> = oom_tracker.clone();
        let err = run_topk_with_store_and_pool(
            Arc::clone(&oom_controlled) as Arc<dyn ObjectStore>,
            Arc::clone(&tight_pool),
        )
        .await
        .expect_err("tight pool must trigger ResourcesExhausted");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
        assert!(
            oom_controlled.peak_active() >= 2,
            "live OOM must occur after >= 2 workers genuinely overlapped in I/O (got {})",
            oom_controlled.peak_active()
        );
        assert!(
            oom_tracker.peak_reserved() > 0,
            "workers must have held live reservations before OOM"
        );
        assert_eq!(
            oom_controlled.current_active(),
            0,
            "live OOM must drain all active store reads to 0"
        );
        assert_eq!(
            tight_pool.reserved(),
            0,
            "live OOM must settle all reservations to 0"
        );
    }

    /// Proves:
    /// 1. [`TileColsScratch`] performs ZERO per-tile `Vec<Option<TileColumn>>`
    ///    heap allocations across a multi-tile span (`reallocs() == 0` and
    ///    identical backing pointer/capacity across all 1,024-row tiles).
    /// 2. Compressed [`vortex::encodings::fastlanes::BitPacked`] preparation
    ///    pre-admits `prepared_aux_bytes` BEFORE `PreparedPrimitive::try_new`
    ///    allocates, failing cleanly with `ResourcesExhausted` at a tight
    ///    preparation boundary and settling `pool.reserved() == 0`.
    /// 3. High-water scratch reservation stays monotonically non-decreasing
    ///    across repeated spans (zero per-span shrink+regrow thrash).
    #[test]
    fn zero_per_tile_alloc_and_compressed_preparation_boundary_oom() {
        use datafusion::error::DataFusionError;
        use vortex::encodings::fastlanes::bitpack_compress::bitpack_encode;

        use crate::oracle::fused::test_support::PeakTrackingPool;

        let vx_session = VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();

        // 65,536 rows = 64 tiles of 1,024 rows, BitPacked compressed with mixed
        // ancestor validity so `prepared_aux_bytes` is non-trivial (~25 KiB+).
        let n = 65_536usize;
        let grp_vals: Vec<i32> = (0..n)
            .map(|i| i32::try_from(i % 8).expect("fits"))
            .collect();
        let uid_vals: Vec<i64> = (0..n)
            .map(|i| i64::try_from(i % 32).expect("fits"))
            .collect();
        let grp_prim = PrimitiveArray::new(Buffer::from_iter(grp_vals), Validity::NonNullable);
        let uid_prim = PrimitiveArray::new(Buffer::from_iter(uid_vals), Validity::NonNullable);
        let grp_bp = bitpack_encode(&grp_prim, 4, None, &mut ctx)
            .expect("bitpack grp")
            .into_array();
        let uid_bp = bitpack_encode(&uid_prim, 6, None, &mut ctx)
            .expect("bitpack uid")
            .into_array();

        let struct_valid: Vec<bool> = (0..n).map(|i| i % 16 != 0).collect();
        let struct_validity = Validity::from_iter(struct_valid);
        let struct_arr = VortexStructArray::try_new(
            FieldNames::from(["grp", "uid"]),
            vec![grp_bp, uid_bp],
            n,
            struct_validity,
        )
        .expect("vortex struct")
        .into_array();

        let raw_schema = Arc::new(Schema::new(vec![
            Field::new("grp", DataType::Int32, true),
            Field::new("uid", DataType::Int64, true),
        ]));
        let spec = FusedDistinctSpec {
            group_col: Some((0, DataType::Int32)),
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            }],
            riders: vec![RiderColSpec {
                col_idx: None,
                kind: RiderKind::CountStar,
            }],
            output_mode: AggregateOutputMode::Single,
        };
        let needed_cols = collect_needed_columns(&spec);
        let initial_scratch = estimate_tile_scratch_bytes(&needed_cols, &raw_schema);

        // --- Part 1: Zero per-tile Vec<Option<TileColumn>> allocation + high-water ---
        let tracker = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
            32 * 1024 * 1024,
        ))));
        let pool: Arc<dyn MemoryPool> = tracker.clone();
        let mut scratch_res = FusedReservation::new("test_zero_alloc_scratch", &pool);
        scratch_res
            .sync_exact(initial_scratch)
            .expect("initial scratch");
        let mut col_scratches: Vec<ColTileScratch> = needed_cols
            .iter()
            .map(|_| ColTileScratch::default())
            .collect();
        let mut tile_cols = TileColsScratch::with_capacity(raw_schema.fields().len());
        let ptr_before = tile_cols.as_ptr();
        let cap_before = tile_cols.capacity();

        let mut agg = FusedDistinctAggregator::new(spec.clone(), Arc::clone(&pool), None);
        super::reset_prepared_entries();
        consume_distinct_scan_batch(
            VortexScanBatch::Vortex(struct_arr.clone()),
            &raw_schema,
            &needed_cols,
            &mut col_scratches,
            &mut tile_cols,
            &mut scratch_res,
            &mut agg,
            &mut ctx,
            None,
        )
        .expect("consume compressed span 1");
        assert!(
            super::prepared_entries() > 0,
            "Part 1 must enter PreparedPrimitive::try_new so prepared_entries counter is non-vacuous"
        );

        assert_eq!(tile_cols.reuses(), 64, "must serve all 64 1,024-row tiles");
        assert_eq!(
            tile_cols.reallocs(),
            0,
            "tile_cols must perform ZERO per-tile heap reallocations"
        );
        assert_eq!(tile_cols.as_ptr(), ptr_before);
        assert_eq!(tile_cols.capacity(), cap_before);

        // High-water reservation must exceed `initial_scratch` because
        // `prepared_aux_bytes` was pre-admitted for the compressed BitPacked spans,
        // and must NOT shrink after span 1 completes.
        let high_water_after_span1 = scratch_res.reserved();
        assert!(
            high_water_after_span1 > initial_scratch,
            "compressed preparation must pre-admit prepared_aux_bytes above initial_scratch ({high_water_after_span1} <= {initial_scratch})"
        );

        // Consuming a second identical span must preserve high-water without shrink+regrow.
        consume_distinct_scan_batch(
            VortexScanBatch::Vortex(struct_arr.clone()),
            &raw_schema,
            &needed_cols,
            &mut col_scratches,
            &mut tile_cols,
            &mut scratch_res,
            &mut agg,
            &mut ctx,
            None,
        )
        .expect("consume compressed span 2");
        assert_eq!(tile_cols.reuses(), 128);
        assert_eq!(tile_cols.reallocs(), 0);
        assert_eq!(
            scratch_res.reserved(),
            high_water_after_span1,
            "high-water scratch reservation must not shrink or thrash across spans"
        );

        drop(tile_cols);
        drop(col_scratches);
        drop(scratch_res);
        let out = agg.finish_final().expect("finish");
        assert_eq!(out.num_rows(), 9, "8 valid groups + 1 ancestor-NULL group");
        assert_eq!(pool.reserved(), 0);

        // --- Part 2: Compressed-preparation boundary-OOM ---
        // Budget admits `initial_scratch + 64 B` (so worker startup succeeds) but
        // rejects `initial_scratch + prepared_aux_bytes` BEFORE `PreparedPrimitive::try_new`.
        let tight_limit = initial_scratch + 64;
        assert!(
            tight_limit < high_water_after_span1,
            "tight_limit {tight_limit} must lie strictly below prepared high-water {high_water_after_span1}"
        );
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
        let mut tight_scratch_res = FusedReservation::new("test_tight_prep", &tight_pool);
        tight_scratch_res
            .sync_exact(initial_scratch)
            .expect("initial scratch fits in tight pool");
        let mut tight_col_scratches: Vec<ColTileScratch> = needed_cols
            .iter()
            .map(|_| ColTileScratch::default())
            .collect();
        let mut tight_tile_cols = TileColsScratch::with_capacity(raw_schema.fields().len());
        let mut tight_agg = FusedDistinctAggregator::new(spec, Arc::clone(&tight_pool), None);

        super::reset_prepared_entries();
        let err = consume_distinct_scan_batch(
            VortexScanBatch::Vortex(struct_arr),
            &raw_schema,
            &needed_cols,
            &mut tight_col_scratches,
            &mut tight_tile_cols,
            &mut tight_scratch_res,
            &mut tight_agg,
            &mut ctx,
            None,
        )
        .expect_err("compressed preparation exceeding tight pool must return ResourcesExhausted");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted during preparation, got {err:?}"
        );
        assert_eq!(
            super::prepared_entries(),
            0,
            "preparation boundary OOM must refuse strictly BEFORE PreparedPrimitive::try_new"
        );
        assert_eq!(
            tight_tile_cols.reuses(),
            0,
            "OOM must fire during preparation BEFORE decoding any tile"
        );
        drop(tight_agg);
        drop(tight_tile_cols);
        drop(tight_col_scratches);
        drop(tight_scratch_res);
        assert_eq!(
            tight_pool.reserved(),
            0,
            "all reservations must settle to 0 after preparation boundary OOM"
        );
    }

    /// Proves end-to-end SQL planning activates `try_push_distinct_top_k` for
    /// `ORDER BY u DESC LIMIT 10`, `ORDER BY u DESC, grp ASC LIMIT 10 OFFSET 2`,
    /// and a reordering/literal `ProjectionExec` between `AggregateExec` and
    /// `SortExec`, matches unfused DataFusion identically, AND retains the
    /// emitted output batch's [`FusedReservation`] in the stream state until
    /// drained or dropped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sql_planned_distinct_top_k_projection_and_stream_output_reservation() {
        use arrow::array::Int32Array;
        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::physical_plan::{ExecutionPlan, collect};
        use datafusion::prelude::{SessionConfig, SessionContext};
        use futures_util::StreamExt as _;
        use object_store::ObjectStore;
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use url::Url;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::io::object_store::ObjectStoreWrite;
        use vortex_datafusion::VortexFormat;

        use crate::oracle::fused::merge::DistinctTopKOrderBy;
        use crate::oracle::fused::planner::fuse_vortex_plans;

        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let schema = Arc::new(Schema::new(vec![
            Field::new("grp", DataType::Int32, false),
            Field::new("uid", DataType::Int64, false),
            Field::new("val", DataType::Int64, false),
        ]));

        // Write 2 Vortex files covering 60 groups with varying distinct counts.
        for file_idx in 0..2usize {
            let mut grps = Vec::new();
            let mut uids = Vec::new();
            let mut vals = Vec::new();
            for g in (file_idx * 30)..((file_idx + 1) * 30) {
                let uniq = (g % 19) + 1;
                for u in 0..uniq {
                    grps.push(i32::try_from(g).expect("fits"));
                    uids.push(i64::try_from(u).expect("fits"));
                    vals.push(i64::try_from((g % 7) + 1).expect("fits"));
                }
            }
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int32Array::from(grps)) as ArrayRef,
                    Arc::new(Int64Array::from(uids)) as ArrayRef,
                    Arc::new(Int64Array::from(vals)) as ArrayRef,
                ],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from(format!("sql_topk/part-{file_idx}.vortex"));
            let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
                .await
                .expect("writer");
            session
                .write_options()
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown");
        }

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let rt = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("rt");
        rt.register_object_store(
            &Url::parse("memory://sql-topk/").expect("url"),
            Arc::clone(&store),
        );
        let ctx =
            SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), rt);
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(
                    ListingTableUrl::parse("memory://sql-topk/sql_topk/").expect("url"),
                )
                .with_listing_options(
                    ListingOptions::new(Arc::new(VortexFormat::new(session)))
                        .with_file_extension(".vortex"),
                )
                .with_schema(schema),
            )
            .expect("table"),
        );
        ctx.register_table("t", table).expect("register");

        let cases: [(&str, usize, usize); 3] = [
            (
                "SELECT grp, COUNT(DISTINCT uid) AS u FROM t GROUP BY grp ORDER BY u DESC, grp ASC LIMIT 10",
                10,
                10,
            ),
            (
                "SELECT grp, COUNT(DISTINCT uid) AS u FROM t GROUP BY grp ORDER BY u DESC, grp ASC LIMIT 10 OFFSET 2",
                12,
                10,
            ),
            (
                "SELECT COUNT(DISTINCT uid) AS u, grp, 'tag' AS label FROM t GROUP BY grp ORDER BY u DESC, grp ASC LIMIT 10 OFFSET 2",
                12,
                10,
            ),
        ];

        for (sql, expected_pushed_limit, expected_out_rows) in cases {
            let base_plan = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("base plan");
            let fused_plan = fuse_vortex_plans(Arc::clone(&base_plan));
            let exec = find_fused_distinct(&fused_plan).unwrap_or_else(|| {
                panic!(
                    "expected FusedDistinctRidersExec for SQL: {sql}\nplan:\n{}",
                    datafusion::physical_plan::displayable(fused_plan.as_ref()).indent(true)
                )
            });
            let tk = exec.top_k().unwrap_or_else(|| {
                panic!(
                    "expected try_push_distinct_top_k to populate top_k for SQL: {sql}\nplan:\n{}",
                    datafusion::physical_plan::displayable(fused_plan.as_ref()).indent(true)
                )
            });
            assert_eq!(
                tk.limit, expected_pushed_limit,
                "unexpected pushed top_k limit for SQL: {sql}"
            );
            assert_eq!(tk.order_by, DistinctTopKOrderBy::DistinctCount(0));
            assert!(tk.descending);

            let expected = collect(base_plan, ctx.task_ctx())
                .await
                .expect("collect unfused");
            let actual = collect(fused_plan, ctx.task_ctx())
                .await
                .expect("collect fused");
            let actual_rows: usize = actual.iter().map(RecordBatch::num_rows).sum();
            assert_eq!(actual_rows, expected_out_rows);
            let exp_fmt = arrow::util::pretty::pretty_format_batches(&expected)
                .expect("format expected")
                .to_string();
            let act_fmt = arrow::util::pretty::pretty_format_batches(&actual)
                .expect("format actual")
                .to_string();
            assert_eq!(act_fmt, exp_fmt, "exact ordered output mismatch for: {sql}");
            assert_eq!(pool.reserved(), 0);
        }

        // Verify FusedDistinctRidersExec::execute retains its emitted output
        // batch FusedReservation in the stream state until the stream is
        // drained/dropped.
        let plan = ctx
            .sql("SELECT grp, COUNT(DISTINCT uid) AS u FROM t GROUP BY grp ORDER BY u DESC, grp ASC LIMIT 10")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(plan);
        let exec = find_fused_distinct(&fused).expect("FusedDistinctRidersExec");
        let mut stream = exec
            .execute(0, ctx.task_ctx())
            .expect("execute fused distinct stream");
        let batch = stream
            .next()
            .await
            .expect("stream yields one batch")
            .expect("batch ok");
        assert_eq!(batch.num_rows(), 10);
        assert!(
            batch.get_array_memory_size() > 0,
            "emitted batch must have non-zero Arrow memory size"
        );
        assert!(
            pool.reserved() >= batch.get_array_memory_size(),
            "stream state must retain emitted output batch FusedReservation until drained/dropped (reserved={}, batch={})",
            pool.reserved(),
            batch.get_array_memory_size()
        );
        assert!(stream.next().await.is_none());
        drop(stream);
        assert_eq!(
            pool.reserved(),
            0,
            "dropping/draining stream must settle output FusedReservation to 0"
        );
    }

    /// Non-vacuity self-test proving [`TileColsScratch::with_lanes`] executes
    /// both lane setup and lane recycling inside
    /// [`crate::oracle::fused::test_support::WorkerAllocScope`] (while keeping
    /// legitimate aggregator state growth inside the closure outside the scope)
    /// so any heap allocation injected into lane setup or recycling is caught.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tile_cols_scratch_worker_alloc_scope_catches_setup_and_recycle_allocations() {
        use crate::oracle::fused::test_support::WorkerAllocScope;

        // 1. Pre-sized scratch performs 0 allocations in setup & recycle, while
        //    aggregator growth inside the closure remains outside the scope.
        let mut sized = TileColsScratch::with_capacity(4);
        let scope = WorkerAllocScope::enter().await;
        sized.with_lanes(4, |lanes| {
            let _agg_growth = std::hint::black_box(Vec::<u8>::with_capacity(256));
            lanes[0] = None;
        });
        assert_eq!(scope.observed_spans(), 2, "setup + recycle spans must run");
        assert_eq!(
            scope.observed_allocs(),
            0,
            "pre-sized lane setup/recycle must perform 0 heap allocations"
        );
        drop(scope);

        // 2. Undersized scratch forces a heap allocation in lane setup
        //    (`resize_with`), which WorkerAllocScope MUST catch.
        let mut undersized = TileColsScratch::with_capacity(0);
        let scope = WorkerAllocScope::enter().await;
        undersized.with_lanes(4, |_lanes| {});
        assert!(
            scope.observed_allocs() > 0,
            "WorkerAllocScope must catch heap allocation inside TileColsScratch lane setup"
        );
        drop(scope);

        // 3. Fault-injected allocation inside lane recycling MUST be caught by
        //    WorkerAllocScope.
        let mut recycle_alloc = TileColsScratch::with_capacity(4).with_recycle_alloc_injection();
        let scope = WorkerAllocScope::enter().await;
        recycle_alloc.with_lanes(4, |_lanes| {});
        assert!(
            scope.observed_allocs() > 0,
            "WorkerAllocScope must catch heap allocation inside TileColsScratch lane recycling"
        );
        drop(scope);
    }

    /// Expansion-sensitive refusal test proving [`consume_distinct_scan_batch`]
    /// pre-admits a decoded-size bound against [`FusedReservation`] BEFORE
    /// invoking Vortex `execute_arrow` on compressed fallback input (tiny
    /// encoded `nbytes()`, huge decoded Arrow size), refuses with
    /// `ResourcesExhausted` at `execute_arrow_entries == 0`, and retains the
    /// reconciled decoded charge while the fallback chunk lives on a generous
    /// pool.
    #[test]
    fn arrow_fallback_refuses_compressed_expansion_before_execute_arrow() {
        use datafusion::error::DataFusionError;
        use vortex::array::arrays::ConstantArray;
        use vortex::encodings::fastlanes::bitpack_compress::bitpack_encode;
        use vortex::scalar::Scalar;

        let session = VortexSession::empty();
        let mut ctx = session.create_execution_ctx();

        // 65,536 rows: Constant 256-byte string (~256 B encoded -> >= 16 MiB
        // decoded via ArrowFallback) + 4-bit BitPacked i64 (~32 KiB encoded).
        let n = 65_536usize;
        let payload_str = "A".repeat(256);
        let str_const = ConstantArray::new(Scalar::from(payload_str.as_str()), n).into_array();
        let num_prim = PrimitiveArray::new(
            Buffer::from_iter((0..n).map(|i| i64::try_from(i % 16).expect("fits"))),
            Validity::NonNullable,
        );
        let num_bp = bitpack_encode(&num_prim, 4, None, &mut ctx)
            .expect("bitpack")
            .into_array();
        let struct_arr = VortexStructArray::try_new(
            FieldNames::from(["s", "v"]),
            vec![str_const, num_bp],
            n,
            Validity::NonNullable,
        )
        .expect("vortex struct")
        .into_array();

        let encoded_bytes = usize::try_from(struct_arr.nbytes()).expect("fits");
        assert!(
            encoded_bytes < 64 * 1024,
            "compressed Vortex struct must be tiny (< 64 KiB), got {encoded_bytes} B"
        );

        let raw_schema = Arc::new(Schema::new(vec![
            Field::new("s", DataType::Utf8, false),
            Field::new("v", DataType::Int64, false),
        ]));
        let spec = FusedDistinctSpec {
            group_col: Some((0, DataType::Utf8)),
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            }],
            riders: vec![RiderColSpec {
                col_idx: None,
                kind: RiderKind::CountStar,
            }],
            output_mode: AggregateOutputMode::Single,
        };
        let needed_cols = collect_needed_columns(&spec);
        let initial_scratch = estimate_tile_scratch_bytes(&needed_cols, &raw_schema);

        // 1. Tight pool: 4x larger than compressed `nbytes()` + initial scratch,
        //    but far below the >= 16 MiB decoded Arrow string buffer -> MUST
        //    fail with ResourcesExhausted strictly BEFORE `execute_arrow`.
        let tight_limit = initial_scratch + encoded_bytes * 4;
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
        let mut tight_scratch_res = FusedReservation::new("test_tight_fallback", &tight_pool);
        tight_scratch_res
            .sync_exact(initial_scratch)
            .expect("initial scratch fits");
        let mut tight_col_scratches: Vec<ColTileScratch> = needed_cols
            .iter()
            .map(|_| ColTileScratch::default())
            .collect();
        let mut tight_tile_cols = TileColsScratch::with_capacity(raw_schema.fields().len());
        let mut tight_agg =
            FusedDistinctAggregator::new(spec.clone(), Arc::clone(&tight_pool), None);

        super::reset_execute_arrow_entries();
        let err = consume_distinct_scan_batch(
            VortexScanBatch::Vortex(struct_arr.clone()),
            &raw_schema,
            &needed_cols,
            &mut tight_col_scratches,
            &mut tight_tile_cols,
            &mut tight_scratch_res,
            &mut tight_agg,
            &mut ctx,
            None,
        )
        .expect_err("expanded fallback chunk exceeding tight pool must return ResourcesExhausted");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
        assert_eq!(
            super::execute_arrow_entries(),
            0,
            "ResourcesExhausted must fire strictly BEFORE execute_arrow allocates"
        );
        drop((
            tight_agg,
            tight_tile_cols,
            tight_col_scratches,
            tight_scratch_res,
        ));
        assert_eq!(tight_pool.reserved(), 0);

        // 2. Generous pool: succeeds, enters `execute_arrow` once for the
        //    fallback chunk, retains the decoded reservation, and settles to 0.
        let generous_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
        let mut gen_scratch_res = FusedReservation::new("test_gen_fallback", &generous_pool);
        gen_scratch_res
            .sync_exact(initial_scratch)
            .expect("initial scratch fits");
        let mut gen_col_scratches: Vec<ColTileScratch> = needed_cols
            .iter()
            .map(|_| ColTileScratch::default())
            .collect();
        let mut gen_tile_cols = TileColsScratch::with_capacity(raw_schema.fields().len());
        let mut gen_agg = FusedDistinctAggregator::new(spec, Arc::clone(&generous_pool), None);

        super::reset_execute_arrow_entries();
        consume_distinct_scan_batch(
            VortexScanBatch::Vortex(struct_arr),
            &raw_schema,
            &needed_cols,
            &mut gen_col_scratches,
            &mut gen_tile_cols,
            &mut gen_scratch_res,
            &mut gen_agg,
            &mut ctx,
            None,
        )
        .expect("generous pool fallback consume succeeds");
        assert_eq!(
            super::execute_arrow_entries(),
            1,
            "fallback chunk must enter execute_arrow once on generous pool"
        );
        assert!(
            gen_scratch_res.reserved() >= n * 256,
            "scratch reservation must retain decoded Arrow string payload ({} < {})",
            gen_scratch_res.reserved(),
            n * 256
        );
        drop((gen_tile_cols, gen_col_scratches, gen_scratch_res));
        let out = gen_agg.finish_final().expect("finish");
        assert_eq!(out.num_rows(), 1);
        assert_eq!(generous_pool.reserved(), 0);
    }

    /// Skewed-dictionary refusal test proving [`estimate_vortex_decoded_array_bytes`]
    /// bounds `DictArray` expansion by `max_value_bytes * num_rows` rather than
    /// average dictionary width: 16,384 rows selecting mostly one 4 KiB entry
    /// among 256 dictionary values (255 x 1-byte entries + 1 x 4 KiB entry)
    /// must refuse with `ResourcesExhausted` at `execute_arrow_entries() == 0`
    /// under a pool larger than the average-width estimate, and succeed with
    /// `execute_arrow_entries() > 0` on a generous pool.
    #[test]
    fn arrow_fallback_refuses_skewed_dictionary_expansion_before_execute_arrow() {
        use datafusion::error::DataFusionError;
        use vortex::array::arrays::VarBinViewArray;

        let session = VortexSession::empty();
        let mut ctx = session.create_execution_ctx();

        // 256 dictionary entries: entry 0 is 4,096 bytes, entries 1..256 are
        // distinct 2-byte hex strings. 16,384 rows: first 255 rows reference
        // entries 1..=255, remaining 16,129 rows reference entry 0 (~63 MiB
        // decoded Arrow string payload vs ~20 KiB encoded Vortex DictArray and
        // ~800 KiB naive average-width estimate).
        let n = 16_384usize;
        let big_val = "X".repeat(4_096);
        let mut dict_entries: Vec<String> = Vec::with_capacity(256);
        dict_entries.push(big_val);
        for i in 1..256usize {
            dict_entries.push(format!("{i:02x}"));
        }
        let dict_values =
            VarBinViewArray::from_iter_str(dict_entries.iter().map(String::as_str)).into_array();
        // Use `u64` codes so this test exercises the `ArrowFallback` skewed-dict
        // pre-admission guard (`u8`/`u16`/`u32` string dicts stay on the native
        // zero-copy `DictVarBinView*` path without calling `execute_arrow`).
        let codes: Vec<u64> = (0..n)
            .map(|i| {
                if i < 255 {
                    u64::try_from(i + 1).expect("fits")
                } else {
                    0
                }
            })
            .collect();
        let codes_arr = PrimitiveArray::new(Buffer::from_iter(codes), Validity::NonNullable);
        let skewed_dict = DictArray::try_new(codes_arr.into_array(), dict_values)
            .expect("skewed dict")
            .into_array();

        let num_col = PrimitiveArray::new(
            Buffer::from_iter((0..n).map(|i| i64::try_from(i % 8).expect("fits"))),
            Validity::NonNullable,
        )
        .into_array();
        let struct_arr = VortexStructArray::try_new(
            FieldNames::from(["s", "v"]),
            vec![skewed_dict, num_col],
            n,
            Validity::NonNullable,
        )
        .expect("vortex struct")
        .into_array();

        let raw_schema = Arc::new(Schema::new(vec![
            Field::new("s", DataType::Utf8, false),
            Field::new("v", DataType::Int64, false),
        ]));
        let spec = FusedDistinctSpec {
            group_col: Some((0, DataType::Utf8)),
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            }],
            riders: vec![RiderColSpec {
                col_idx: None,
                kind: RiderKind::CountStar,
            }],
            output_mode: AggregateOutputMode::Single,
        };
        let needed_cols = collect_needed_columns(&spec);
        let initial_scratch = estimate_tile_scratch_bytes(&needed_cols, &raw_schema);

        // 1. Tight pool: 4 MiB above initial scratch — far larger than the
        //    average-width estimate (~800 KiB), but strictly below the
        //    ~64 MiB max_value_bytes * n upper bound -> MUST refuse with
        //    ResourcesExhausted strictly BEFORE execute_arrow.
        let tight_limit = initial_scratch + 4 * 1024 * 1024;
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
        let mut tight_scratch_res = FusedReservation::new("test_tight_skewed_dict", &tight_pool);
        tight_scratch_res
            .sync_exact(initial_scratch)
            .expect("initial scratch fits");
        let mut tight_col_scratches: Vec<ColTileScratch> = needed_cols
            .iter()
            .map(|_| ColTileScratch::default())
            .collect();
        let mut tight_tile_cols = TileColsScratch::with_capacity(raw_schema.fields().len());
        let mut tight_agg =
            FusedDistinctAggregator::new(spec.clone(), Arc::clone(&tight_pool), None);

        super::reset_execute_arrow_entries();
        let err = consume_distinct_scan_batch(
            VortexScanBatch::Vortex(struct_arr.clone()),
            &raw_schema,
            &needed_cols,
            &mut tight_col_scratches,
            &mut tight_tile_cols,
            &mut tight_scratch_res,
            &mut tight_agg,
            &mut ctx,
            None,
        )
        .expect_err("skewed dictionary exceeding tight pool must return ResourcesExhausted");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
        assert_eq!(
            super::execute_arrow_entries(),
            0,
            "ResourcesExhausted must fire strictly BEFORE execute_arrow allocates"
        );
        drop((
            tight_agg,
            tight_tile_cols,
            tight_col_scratches,
            tight_scratch_res,
        ));
        assert_eq!(tight_pool.reserved(), 0);

        // 2. Generous pool control: succeeds, invokes execute_arrow (> 0),
        //    produces exact group count (256), and settles to 0.
        let generous_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
        let mut gen_scratch_res = FusedReservation::new("test_gen_skewed_dict", &generous_pool);
        gen_scratch_res
            .sync_exact(initial_scratch)
            .expect("initial scratch fits");
        let mut gen_col_scratches: Vec<ColTileScratch> = needed_cols
            .iter()
            .map(|_| ColTileScratch::default())
            .collect();
        let mut gen_tile_cols = TileColsScratch::with_capacity(raw_schema.fields().len());
        let mut gen_agg = FusedDistinctAggregator::new(spec, Arc::clone(&generous_pool), None);

        super::reset_execute_arrow_entries();
        consume_distinct_scan_batch(
            VortexScanBatch::Vortex(struct_arr),
            &raw_schema,
            &needed_cols,
            &mut gen_col_scratches,
            &mut gen_tile_cols,
            &mut gen_scratch_res,
            &mut gen_agg,
            &mut ctx,
            None,
        )
        .expect("generous pool skewed-dict consume succeeds");
        assert!(
            super::execute_arrow_entries() > 0,
            "skewed dictionary fallback must enter execute_arrow on generous pool"
        );
        drop((gen_tile_cols, gen_col_scratches, gen_scratch_res));
        let out = gen_agg.finish_final().expect("finish");
        assert_eq!(out.num_rows(), 256);
        assert_eq!(generous_pool.reserved(), 0);
    }

    /// Proves `Q05` global `COUNT(DISTINCT str)` across multiple Vortex
    /// dictionary slices with overlapping strings, empty strings, nulls, and
    /// unreferenced phantom dictionary entries produces exact results on both
    /// the full-dictionary fast path and the `u64` bitmap fallback path.
    #[test]
    fn q05_global_dict_distinct_exact_across_full_and_unreferenced_slices_with_nulls_and_empty() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let raw_schema = Arc::new(Schema::new(vec![Field::new(
            "phrase",
            DataType::Utf8,
            true,
        )]));
        let spec = FusedDistinctSpec {
            group_col: None,
            distincts: vec![DistinctColSpec {
                col_idx: 0,
                data_type: DataType::Utf8,
                val_kind: DistinctValKind::Bytes,
            }],
            riders: Vec::new(),
            output_mode: AggregateOutputMode::Single,
        };
        let needed_cols = collect_needed_columns(&spec);
        let mut scratch_res = FusedReservation::new("test_q05_dict", &pool);
        scratch_res
            .sync_exact(estimate_tile_scratch_bytes(&needed_cols, &raw_schema))
            .expect("scratch reserve");
        let mut col_scratches: Vec<ColTileScratch> = needed_cols
            .iter()
            .map(|_| ColTileScratch::default())
            .collect();
        let mut tile_cols = TileColsScratch::with_capacity(raw_schema.fields().len());
        let mut agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
        let vx_session = VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();

        // Slice 1: ["", "alpha", "beta", "gamma"] with all entries referenced ->
        // exercises unfiltered full-dictionary fast path directly AND pointer-skip.
        let dict1 = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
            flat: FlatDict {
                offsets: Buffer::from_iter([0u32, 0, 5, 9, 14]),
                bytes: b"alphabetagamma".to_vec(),
                is_binary: false,
                is_sorted: true,
                empty_code: Some(0),
            },
            reservation: None,
        }));
        agg.ingest_global_full_dict(0, &dict1, 400)
            .expect("ingest slice1 full dict");

        // Slice 2: ["gamma", "phantom_unreferenced", "delta", ""] with
        // all_values_referenced=false, code 1 NEVER referenced, and NULL rows ->
        // exercises u64 bitmap path and proves phantom entries and NULLs are excluded.
        let dict2 = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
            flat: FlatDict {
                offsets: Buffer::from_iter([0u32, 5, 25, 30, 30]),
                bytes: b"gammaphantom_unreferenceddelta".to_vec(),
                is_binary: false,
                is_sorted: false,
                empty_code: Some(3),
            },
            reservation: None,
        }));
        let vals2 =
            varbin_array_from_retained_flat_dict(dict2, DType::Utf8(Nullability::NonNullable));
        let raw_codes2: Vec<u32> = (0..300)
            .map(|i| match i % 3 {
                0 => 0, // "gamma" (overlap)
                1 => 2, // "delta" (new)
                _ => 3, // "" (overlap)
            })
            .collect();
        let validity2 = Validity::from_iter((0..300).map(|i| i % 5 != 0));
        let codes2 = PrimitiveArray::new(Buffer::from_iter(raw_codes2), validity2).into_array();
        let dict_arr2 = DictArray::try_new(codes2, vals2)
            .expect("dict2")
            .into_array();
        let struct2 = VortexStructArray::try_new(
            FieldNames::from(["phrase"]),
            vec![dict_arr2],
            300,
            Validity::NonNullable,
        )
        .expect("struct2")
        .into_array();

        consume_distinct_scan_batch(
            VortexScanBatch::Vortex(struct2),
            &raw_schema,
            &needed_cols,
            &mut col_scratches,
            &mut tile_cols,
            &mut scratch_res,
            &mut agg,
            &mut ctx,
            None,
        )
        .expect("consume slice2");
        // Re-ingest slice1 sharing the exact same RetainedFlatDict identity (pointer-skip).
        agg.ingest_global_full_dict(0, &dict1, 400)
            .expect("ingest slice1 repeat");

        drop((tile_cols, col_scratches, scratch_res));
        let out = agg.finish_final().expect("finish q05");
        let cnt = out
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt")
            .value(0);
        // Exact distinct set: {"", "alpha", "beta", "gamma", "delta"} = 5.
        assert_eq!(cnt, 5);
        assert_eq!(pool.reserved(), 0);
    }

    /// Section B end-to-end full-dictionary-domain admission and denial matrix:
    ///
    /// 1. **Admitted (multi-file, >65,536-row dict slices)**: real sorted
    ///    front-coded `DictLayout` files (`all_values_referenced == true`)
    ///    spanning 80,000 rows each (exceeding execution-batch boundaries),
    ///    with overlapping strings across files, empty string `""`, and NULL
    ///    codes -> proves `full_dict_files_admitted == 2`, `scan_fallback_files == 0`,
    ///    exact distinct count, and `pool.reserved() == 0`.
    /// 2. **Denied (filtered)**: `WHERE phrase <> ''` on the same files ->
    ///    proves `full_dict_files_admitted == 0`, `scan_fallback_files == 2`,
    ///    and exact filtered distinct count.
    /// 3. **Denied (partial `VortexAccessPlan` row range)**: selecting only
    ///    rows `0..5` that reference a strict subset of dictionary entries ->
    ///    proves `full_dict_files_admitted == 0`, `scan_fallback_files == 1`,
    ///    and unreferenced dictionary entries are NEVER counted.
    /// 4. **Denied (`file.range.is_some()` partial byte range)**: proves
    ///    `try_ingest_file_full_dict_domain` returns `Ok(false)` without
    ///    mutating aggregator state.
    /// 5. **Denied (`all_values_referenced == false` / flat layout / nullable
    ///    ancestor struct)**: proves conservative fallback on non-dict files
    ///    and `collect_column_full_dict_slices == false` when ancestor struct
    ///    nullability or absent `all_values_referenced` prevents proof.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn section_b_full_dict_domain_admission_and_denial_matrix() {
        use std::collections::HashSet;
        use std::sync::atomic::Ordering as AtomicOrdering;

        use datafusion::datasource::listing::{
            FileRange, ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
            PartitionedFile,
        };
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::physical_plan::collect;
        use datafusion::prelude::{SessionConfig, SessionContext};
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use object_store::{ObjectStore, ObjectStoreExt as _};
        use url::Url;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::io::object_store::ObjectStoreWrite;
        use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
        use vortex_datafusion::{VortexAccessPlan, VortexFormat};

        use crate::oracle::fused::planner::fuse_vortex_plans;

        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let schema = Arc::new(Schema::new(vec![Field::new(
            "phrase",
            DataType::Utf8,
            true,
        )]));

        let dict_strategy = vortex::file::WriteStrategyBuilder::from_session(&session)
            .with_row_block_size(8_192)
            .with_segment_row_multiple(8_192)
            .with_flat_strategy(Arc::new(FlatLayoutStrategy::default()))
            .with_dict_options(DictLayoutOptions {
                constraints: DictLayoutConstraints {
                    max_bytes: 64 << 20,
                    max_len: 8_192,
                },
                probe_len: 8_192,
                strings_only: true,
                max_ndv_ratio: Some(0.65),
                max_rows: Some(131_072),
                sort_values: true,
            })
            .build();

        let mut expected_all: HashSet<String> = HashSet::new();
        let mut expected_non_empty: HashSet<String> = HashSet::new();

        // Write 2 real Vortex files of 70,000 rows each (> 65,536-row execution
        // batch boundary) with overlapping vocabularies, empty string "", and NULLs.
        let vocab_file0 = ["", "alpha", "beta", "gamma", "shared_x", "shared_y"];
        let vocab_file1 = ["", "shared_x", "shared_y", "delta", "epsilon", "zeta"];
        for (file_idx, vocab) in [&vocab_file0[..], &vocab_file1[..]].into_iter().enumerate() {
            let n = 70_000usize;
            let mut vals: Vec<Option<&str>> = Vec::with_capacity(n);
            for i in 0..n {
                if i % 13 == 0 {
                    vals.push(None);
                } else {
                    // First 5 rows only reference vocab[1] ("alpha") so partial
                    // VortexAccessPlan 0..5 omits the remaining 5 dict entries!
                    let s = if file_idx == 0 && i < 5 {
                        vocab[1]
                    } else {
                        vocab[i % vocab.len()]
                    };
                    expected_all.insert(s.to_owned());
                    if !s.is_empty() {
                        expected_non_empty.insert(s.to_owned());
                    }
                    vals.push(Some(s));
                }
            }
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(StringArray::from(vals)) as ArrayRef],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from(format!("sec_b_dict/part-{file_idx}.vortex"));
            let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
                .await
                .expect("open writer");
            session
                .write_options()
                .with_strategy(Arc::clone(&dict_strategy))
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown");
        }

        // Write 1 flat-encoded (non-dict) file to verify conservative fallback.
        {
            let flat_strategy = vortex::file::WriteStrategyBuilder::from_session(&session)
                .with_flat_strategy(Arc::new(FlatLayoutStrategy::default()))
                .with_dict_options(DictLayoutOptions {
                    constraints: DictLayoutConstraints {
                        max_bytes: 0,
                        max_len: 0,
                    },
                    probe_len: 0,
                    strings_only: true,
                    max_ndv_ratio: Some(0.0),
                    max_rows: Some(0),
                    sort_values: false,
                })
                .build();
            let flat_vals: Vec<Option<String>> = (0..128)
                .map(|i| (i % 7 != 0).then(|| format!("flat_u_{}", i % 19)))
                .collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(StringArray::from(flat_vals)) as ArrayRef],
            )
            .expect("flat batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from("sec_b_flat/part-0.vortex");
            let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
                .await
                .expect("open flat writer");
            session
                .write_options()
                .with_strategy(flat_strategy)
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write flat vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown flat");
        }

        let make_ctx = |prefix: &str| {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
            let runtime = RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build_arc()
                .expect("runtime");
            runtime.register_object_store(
                &Url::parse("memory://sec-b/").expect("url"),
                Arc::clone(&store),
            );
            let ctx = SessionContext::new_with_config_rt(
                SessionConfig::new().with_target_partitions(2),
                runtime,
            );
            let format = Arc::new(VortexFormat::new(session.clone()));
            let opts = ListingOptions::new(format).with_file_extension(".vortex");
            let table_url =
                ListingTableUrl::parse(format!("memory://sec-b/{prefix}/")).expect("url");
            let table = Arc::new(
                ListingTable::try_new(
                    ListingTableConfig::new(table_url)
                        .with_listing_options(opts)
                        .with_schema(Arc::clone(&schema)),
                )
                .expect("table"),
            );
            ctx.register_table("t", table).expect("register");
            (ctx, pool)
        };

        // 1. Admitted: unfiltered global COUNT(DISTINCT phrase) over 2 DictLayout files.
        let (ctx_unfiltered, pool_unfiltered) = make_ctx("sec_b_dict");
        let plan_unfiltered = fuse_vortex_plans(
            ctx_unfiltered
                .sql("SELECT COUNT(DISTINCT phrase) FROM t")
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan"),
        );
        assert!(plan_contains_fused_distinct(&plan_unfiltered));
        let probe_admitted = ParallelScanProbe::with_overlap_barrier(1);
        let plan_unfiltered = attach_scan_probe(plan_unfiltered, &probe_admitted);
        let batches = collect(plan_unfiltered, ctx_unfiltered.task_ctx())
            .await
            .expect("execute unfiltered");
        let got_all = batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64")
            .value(0);
        assert_eq!(got_all, i64::try_from(expected_all.len()).expect("fits"));
        assert_eq!(
            probe_admitted
                .full_dict_files_admitted
                .load(AtomicOrdering::SeqCst),
            2,
            "both DictLayout files with all_values_referenced=true must use full-dictionary-domain admission"
        );
        assert_eq!(
            probe_admitted
                .scan_fallback_files
                .load(AtomicOrdering::SeqCst),
            0,
            "no file should fall back to code scan when full-dictionary-domain admission succeeds"
        );
        drop(batches);
        assert_eq!(pool_unfiltered.reserved(), 0);

        // 2. Denied: filtered global COUNT(DISTINCT phrase) WHERE phrase <> ''.
        let (ctx_filtered, pool_filtered) = make_ctx("sec_b_dict");
        let plan_filtered = fuse_vortex_plans(
            ctx_filtered
                .sql("SELECT COUNT(DISTINCT phrase) FROM t WHERE phrase <> ''")
                .await
                .expect("sql filtered")
                .create_physical_plan()
                .await
                .expect("plan filtered"),
        );
        assert!(plan_contains_fused_distinct(&plan_filtered));
        let probe_filtered = ParallelScanProbe::with_overlap_barrier(1);
        let plan_filtered = attach_scan_probe(plan_filtered, &probe_filtered);
        let batches_f = collect(plan_filtered, ctx_filtered.task_ctx())
            .await
            .expect("execute filtered");
        let got_non_empty = batches_f[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64")
            .value(0);
        assert_eq!(
            got_non_empty,
            i64::try_from(expected_non_empty.len()).expect("fits")
        );
        assert_eq!(
            probe_filtered
                .full_dict_files_admitted
                .load(AtomicOrdering::SeqCst),
            0,
            "filtered queries must deny full-dictionary-domain admission"
        );
        assert_eq!(
            probe_filtered
                .scan_fallback_files
                .load(AtomicOrdering::SeqCst),
            2
        );
        drop(batches_f);
        assert_eq!(pool_filtered.reserved(), 0);

        // 3. Denied: partial VortexAccessPlan row range (rows 0..5 of part-0.vortex,
        //    which only contain NULL at row 0 and "alpha" at rows 1..5 -> exact count = 1,
        //    proving omitted dictionary entries "", "beta", "gamma", "shared_x", "shared_y"
        //    are NEVER counted).
        let (ctx_range, pool_range) = make_ctx("sec_b_dict");
        let raw_plan = fuse_vortex_plans(
            ctx_range
                .sql("SELECT COUNT(DISTINCT phrase) FROM t")
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan"),
        );
        let orig_exec =
            find_fused_distinct(&raw_plan).expect("plan contains FusedDistinctRidersExec");
        let mut narrowed_spec = (**orig_exec.spec()).clone();
        let meta0 = store
            .head(&ObjPath::from("sec_b_dict/part-0.vortex"))
            .await
            .expect("head part-0");
        let mut pf_access = PartitionedFile::from(meta0.clone());
        pf_access
            .extensions
            .insert(VortexAccessPlan::default().with_row_ranges(std::iter::once(0..5).collect()));
        narrowed_spec.file_scan_config.file_groups = vec![
            datafusion::datasource::physical_plan::FileGroup::new(vec![pf_access.clone()]),
        ];
        let probe_access = ParallelScanProbe::with_overlap_barrier(1);
        let narrowed_exec: Arc<dyn datafusion::physical_plan::ExecutionPlan> =
            FusedDistinctRidersExec::from_spec(narrowed_spec)
                .with_scan_probe(Arc::clone(&probe_access));
        let batches_r = collect(narrowed_exec, ctx_range.task_ctx())
            .await
            .expect("execute narrowed");
        let got_narrow = batches_r[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64")
            .value(0);
        assert_eq!(
            got_narrow, 1,
            "partial VortexAccessPlan 0..5 must count only \"alpha\" (1), never unreferenced dict entries"
        );
        assert_eq!(
            probe_access
                .full_dict_files_admitted
                .load(AtomicOrdering::SeqCst),
            0
        );
        assert_eq!(
            probe_access
                .scan_fallback_files
                .load(AtomicOrdering::SeqCst),
            1
        );
        drop(batches_r);
        assert_eq!(pool_range.reserved(), 0);

        // 4. Denied: partial byte range (`file.range.is_some()`).
        let mut pf_byte_range = PartitionedFile::from(meta0);
        pf_byte_range.range = Some(FileRange { start: 0, end: 128 });
        let mut scratch_res = FusedReservation::new("test_byte_range", &pool_range);
        let mut agg_range = FusedDistinctAggregator::new(
            orig_exec.spec().distinct_spec.clone(),
            Arc::clone(&pool_range),
            None,
        );
        let mut exec_ctx = session.create_execution_ctx();
        let admission_byte_range = super::try_ingest_file_full_dict_domain(
            &pf_byte_range,
            schema.field(0),
            &session,
            &store,
            &mut scratch_res,
            &mut agg_range,
            &mut exec_ctx,
            None,
        )
        .await
        .expect("byte range check");
        assert!(
            !admission_byte_range.is_admitted(),
            "partial byte range must deny full-dictionary-domain admission"
        );
        drop((agg_range, scratch_res));
        assert_eq!(pool_range.reserved(), 0);

        // 5. Denied: flat-encoded (non-DictLayout) file conservatively falls back.
        let (ctx_flat, pool_flat) = make_ctx("sec_b_flat");
        let plan_flat = fuse_vortex_plans(
            ctx_flat
                .sql("SELECT COUNT(DISTINCT phrase) FROM t")
                .await
                .expect("sql flat")
                .create_physical_plan()
                .await
                .expect("plan flat"),
        );
        let probe_flat = ParallelScanProbe::with_overlap_barrier(1);
        let plan_flat = attach_scan_probe(plan_flat, &probe_flat);
        let batches_flat = collect(plan_flat, ctx_flat.task_ctx())
            .await
            .expect("execute flat");
        let got_flat = batches_flat[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64")
            .value(0);
        assert_eq!(got_flat, 19);
        assert_eq!(
            probe_flat
                .full_dict_files_admitted
                .load(AtomicOrdering::SeqCst),
            0
        );
        assert_eq!(
            probe_flat.scan_fallback_files.load(AtomicOrdering::SeqCst),
            1
        );
        drop(batches_flat);
        assert_eq!(pool_flat.reserved(), 0);

        // 6. Denied: nullable ancestor StructLayout in a real Vortex file must
        //    return false from `collect_column_full_dict_slices`.
        let nullable_phrase =
            vortex::array::arrays::VarBinViewArray::from_iter_str(["a", "b", "a", "b"])
                .into_array();
        let nullable_struct = VortexStructArray::try_new(
            FieldNames::from(["phrase"]),
            vec![nullable_phrase],
            4,
            Validity::from_iter([true, false, true, true]),
        )
        .expect("nullable struct")
        .into_array();
        let nullable_path = ObjPath::from("sec_b_nullable_struct/part-0.vortex");
        let mut null_writer = ObjectStoreWrite::new(Arc::clone(&store), &nullable_path)
            .await
            .expect("open nullable struct writer");
        session
            .write_options()
            .with_strategy(Arc::clone(&dict_strategy))
            .write(&mut null_writer, nullable_struct.to_array_stream())
            .await
            .expect("write nullable struct vortex");
        vortex::io::VortexWrite::shutdown(&mut null_writer)
            .await
            .expect("shutdown nullable struct");
        let nullable_meta = store.head(&nullable_path).await.expect("head nullable");
        let nullable_pf = PartitionedFile::from(nullable_meta);
        let opened_nullable =
            crate::oracle::vortex_scan::open_session_vortex_file(&session, &store, &nullable_pf)
                .await
                .expect("open nullable struct file");
        let mut out_slices = Vec::new();
        assert!(
            !super::collect_column_full_dict_slices(
                opened_nullable.footer().layout(),
                "phrase",
                &mut out_slices
            ),
            "nullable ancestor struct must deny full-dictionary-domain admission"
        );
        assert!(out_slices.is_empty());
    }

    /// Section B cache-refusal + tight-budget OOM test: attaches a 0-byte
    /// (refusal) [`crate::storage::DecodedOnPairCache`] to the `VortexSession`,
    /// runs `try_ingest_file_full_dict_domain` against a real `DictLayout`
    /// file (`all_values_referenced == true`, unsorted so `values` goes through
    /// the `DecodedOnPairCache` path rather than `FrontCodedDictSession`), and
    /// proves that a tight query memory pool refuses with
    /// `DataFusionError::ResourcesExhausted` BEFORE/DURING uncached decode and
    /// settles `pool.reserved() == 0`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn section_b_full_dict_domain_cache_refusal_tight_budget_oom_settles_zero() {
        use datafusion::datasource::listing::PartitionedFile;
        use datafusion::error::DataFusionError;
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use object_store::{ObjectStore, ObjectStoreExt as _};
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::io::object_store::ObjectStoreWrite;
        use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        // Attach a 0-byte DecodedOnPairCache so every decode is refused by the
        // cache and returns an uncached VarBinView payload.
        let zero_cache = Arc::new(crate::storage::DecodedOnPairCache::new(0, None));
        let session = crate::oracle::vortex_scan::with_session_decoded_onpair_cache(
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current()),
            Arc::clone(&zero_cache),
        );
        let schema = Arc::new(Schema::new(vec![Field::new(
            "phrase",
            DataType::Utf8,
            true,
        )]));

        // Unsorted DictLayout (sort_values=false) with 2,000 distinct 64-byte
        // strings (~128 KiB payload) across 16,384 rows -> exercises the
        // `onpair_cache` branch of `try_ingest_file_full_dict_domain`.
        let dict_strategy = vortex::file::WriteStrategyBuilder::from_session(&session)
            .with_row_block_size(8_192)
            .with_segment_row_multiple(8_192)
            .with_flat_strategy(Arc::new(FlatLayoutStrategy::default()))
            .with_dict_options(DictLayoutOptions {
                constraints: DictLayoutConstraints {
                    max_bytes: 64 << 20,
                    max_len: 8_192,
                },
                probe_len: 8_192,
                strings_only: true,
                max_ndv_ratio: Some(0.65),
                max_rows: Some(65_536),
                sort_values: false,
            })
            .build();

        let n = 16_384usize;
        let vals: Vec<Option<String>> = (0..n)
            .map(|i| Some(format!("payload_entry_{:04}_{:0>44}", i % 2_000, i % 2_000)))
            .collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(StringArray::from(vals)) as ArrayRef],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from("sec_b_oom/part-0.vortex");
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
            .await
            .expect("open writer");
        session
            .write_options()
            .with_strategy(dict_strategy)
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown");

        let meta = store.head(&path).await.expect("head");
        let pf = PartitionedFile::from(meta);
        let spec = FusedDistinctSpec {
            group_col: None,
            distincts: vec![DistinctColSpec {
                col_idx: 0,
                data_type: DataType::Utf8,
                val_kind: DistinctValKind::Bytes,
            }],
            riders: Vec::new(),
            output_mode: AggregateOutputMode::Single,
        };

        // Tight pool (4 KiB): strictly below the ~128 KiB uncached decoded
        // dictionary payload -> must refuse with ResourcesExhausted BEFORE
        // entering `DecodedOnPairCache` decode and settle pool.reserved() == 0!
        let stats_before_oom = zero_cache.stats();
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024));
        let mut tight_scratch = FusedReservation::new("test_sec_b_oom", &tight_pool);
        let mut tight_agg =
            FusedDistinctAggregator::new(spec.clone(), Arc::clone(&tight_pool), None);
        let mut exec_ctx = session.create_execution_ctx();
        let err = super::try_ingest_file_full_dict_domain(
            &pf,
            schema.field(0),
            &session,
            &store,
            &mut tight_scratch,
            &mut tight_agg,
            &mut exec_ctx,
            None,
        )
        .await
        .expect_err("cache refusal + tight query pool must fail with ResourcesExhausted");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
        let stats_after_oom = zero_cache.stats();
        assert_eq!(
            stats_after_oom.decoded_misses, stats_before_oom.decoded_misses,
            "pre-admission failure must refuse BEFORE entering DecodedOnPairCache decode (misses)"
        );
        assert_eq!(
            stats_after_oom.decoded_hits, stats_before_oom.decoded_hits,
            "pre-admission failure must refuse BEFORE entering DecodedOnPairCache decode (hits)"
        );
        drop((tight_agg, tight_scratch));
        assert_eq!(tight_pool.reserved(), 0);

        // Generous pool with the same 0-byte refusal cache: succeeds with exact
        // count = 2,000 and settles pool.reserved() == 0.
        let generous_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let mut gen_scratch = FusedReservation::new("test_sec_b_gen", &generous_pool);
        let mut gen_agg = FusedDistinctAggregator::new(spec, Arc::clone(&generous_pool), None);
        let admission = super::try_ingest_file_full_dict_domain(
            &pf,
            schema.field(0),
            &session,
            &store,
            &mut gen_scratch,
            &mut gen_agg,
            &mut exec_ctx,
            None,
        )
        .await
        .expect("generous pool succeeds even under cache refusal");
        assert!(
            admission.is_admitted(),
            "unsorted DictLayout with all_values_referenced=true must be admitted"
        );
        drop(gen_scratch);
        let out = gen_agg.finish_final().expect("finish");
        assert_eq!(
            out.column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64")
                .value(0),
            2_000
        );
        drop(out);
        assert_eq!(generous_pool.reserved(), 0);
    }

    /// Verifies that when DataFusion's `repartition_file_scans` splits a single
    /// `DictLayout` file into 4 contiguous `0..size` byte ranges (`0..a`,
    /// `a..b`, `b..c`, `c..size`), `FusedDistinctRidersExec` coalesces them
    /// back into one whole file (`range: None`) so Section B's
    /// `try_ingest_file_full_dict_domain` fires with `files_opened == 1` and
    /// `hashes_computed == dict_len` (not a full row scan).
    ///
    /// # Panics
    ///
    /// Panics if fixture construction, execution, or metric/count assertions fail.
    #[tokio::test]
    async fn coalesced_contiguous_byte_ranges_admit_full_dict_domain_single_open() {
        use std::sync::atomic::Ordering as AtomicOrdering;

        use datafusion::datasource::listing::{FileRange, PartitionedFile};
        use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder, FileSource};
        use datafusion::execution::SessionStateBuilder;
        use datafusion::execution::object_store::ObjectStoreUrl;
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::physical_plan::{ExecutionPlan, collect};
        use datafusion::prelude::{SessionConfig, SessionContext};
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use object_store::{ObjectStore, ObjectStoreExt as _};
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{
            DictArray, PrimitiveArray, StructArray as VxStruct, VarBinViewArray,
        };
        use vortex::array::validity::Validity;
        use vortex::buffer::Buffer;
        use vortex::dtype::FieldNames;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
        use vortex_datafusion::VortexSource;

        use super::FusedDistinctRidersSpec;
        use crate::oracle::fused::distinct::{DistinctColSpec, DistinctValKind, FusedDistinctSpec};
        use crate::oracle::fused::spec::AggregateOutputMode;
        use crate::oracle::profile::{
            FILES_OPENED_METRIC, HASHES_COMPUTED_METRIC, SCANS_BUILT_METRIC,
        };
        use crate::oracle::vortex_scan::oracle_vortex_session;

        let session = oracle_vortex_session();
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());

        let dict_len = 64_usize;
        let num_rows = 4_096_usize;
        let unique_vals: Vec<String> = (0..dict_len)
            .map(|i| format!("user_phrase_{i:04}"))
            .collect();
        let vals_arr =
            VarBinViewArray::from_iter_str(unique_vals.iter().map(String::as_str)).into_array();
        let codes: Vec<u32> = (0..num_rows)
            .map(|r| u32::try_from(r % dict_len).expect("fits u32"))
            .collect();
        let codes_arr =
            PrimitiveArray::new(Buffer::from_iter(codes), Validity::NonNullable).into_array();
        let dict_arr = DictArray::try_new(codes_arr, vals_arr)
            .expect("dict")
            .into_array();
        let struct_arr = VxStruct::try_new(
            FieldNames::from(["phrase"]),
            vec![dict_arr],
            num_rows,
            Validity::NonNullable,
        )
        .expect("struct")
        .into_array();

        let dict_strategy = vortex::file::WriteStrategyBuilder::from_session(&session)
            .with_row_block_size(4_096)
            .with_segment_row_multiple(4_096)
            .with_flat_strategy(Arc::new(FlatLayoutStrategy::default()))
            .with_dict_options(DictLayoutOptions {
                constraints: DictLayoutConstraints {
                    max_bytes: 64 << 20,
                    max_len: 8_192,
                },
                probe_len: 4_096,
                strings_only: true,
                max_ndv_ratio: Some(0.65),
                max_rows: Some(131_072),
                sort_values: true,
            })
            .build();

        let mut bytes = Vec::new();
        session
            .write_options()
            .with_strategy(dict_strategy)
            .write(&mut bytes, struct_arr.to_array_stream())
            .await
            .expect("write dict vortex");
        let file_size = u64::try_from(bytes.len()).expect("fits u64");
        let file_size_i64 = i64::try_from(file_size).expect("fits i64");
        assert!(file_size_i64 >= 4, "fixture file must be >= 4 bytes");

        let path = "coalesce_q05/part-0.vortex";
        store
            .put(&ObjPath::from(path), bytes.into())
            .await
            .expect("put");

        let a = file_size_i64 / 4;
        let b = file_size_i64 / 2;
        let c = (file_size_i64 * 3) / 4;
        let make_slice = |start: i64, end: i64| {
            let mut pf = PartitionedFile::new(path, file_size);
            pf.range = Some(FileRange { start, end });
            pf
        };
        let file_groups = vec![
            FileGroup::new(vec![make_slice(0, a)]),
            FileGroup::new(vec![make_slice(a, b)]),
            FileGroup::new(vec![make_slice(b, c)]),
            FileGroup::new(vec![make_slice(c, file_size_i64)]),
        ];

        let raw_schema = Arc::new(Schema::new(vec![Field::new(
            "phrase",
            DataType::Utf8,
            false,
        )]));
        let vortex_source = Arc::new(VortexSource::new(Arc::clone(&raw_schema).into(), session));
        let fsc = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://coalesce-q05").expect("url"),
            Arc::clone(&vortex_source) as Arc<dyn FileSource>,
        )
        .with_file_groups(file_groups)
        .build();

        let out_schema = Arc::new(Schema::new(vec![Field::new("cnt", DataType::Int64, false)]));
        let distinct_spec = FusedDistinctSpec {
            group_col: None,
            distincts: vec![DistinctColSpec {
                col_idx: 0,
                val_kind: DistinctValKind::Bytes,
                data_type: DataType::Utf8,
            }],
            riders: Vec::new(),
            output_mode: AggregateOutputMode::Single,
        };
        let probe = ParallelScanProbe::with_overlap_barrier(1);
        let exec = FusedDistinctRidersExec::from_spec(FusedDistinctRidersSpec {
            file_scan_config: fsc,
            vortex_source,
            raw_schema,
            distinct_spec,
            output_col_remap: vec![0],
            rider_empty_is_null: Vec::new(),
            output_schema: out_schema,
            has_filter: false,
        })
        .with_scan_probe(Arc::clone(&probe));

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
        let runtime = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build()
                .expect("runtime"),
        );
        runtime.register_object_store(
            ObjectStoreUrl::parse("memory://coalesce-q05")
                .expect("url")
                .as_ref(),
            store,
        );
        let state = SessionStateBuilder::new()
            .with_default_features()
            .with_config(SessionConfig::new().with_target_partitions(4))
            .with_runtime_env(runtime)
            .build();
        let ctx = SessionContext::new_with_state(state);

        let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, ctx.task_ctx())
            .await
            .expect("collect");
        assert_eq!(batches.len(), 1);
        let got = batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64")
            .value(0);
        assert_eq!(
            got,
            i64::try_from(dict_len).expect("fits i64"),
            "exact COUNT(DISTINCT phrase) must equal dict_len"
        );
        assert_eq!(
            probe.full_dict_files_admitted.load(AtomicOrdering::SeqCst),
            1,
            "4 contiguous byte ranges covering 0..size must coalesce and admit full-dict-domain"
        );
        assert_eq!(
            probe.scan_fallback_files.load(AtomicOrdering::SeqCst),
            0,
            "coalesced DictLayout file must not fall back to full row scan"
        );

        let metrics = exec.metrics().expect("metrics");
        assert_eq!(
            metrics
                .sum_by_name(FILES_OPENED_METRIC)
                .map(|m| m.as_usize()),
            Some(1),
            "coalesced file must be opened exactly once"
        );
        assert_eq!(
            metrics
                .sum_by_name(SCANS_BUILT_METRIC)
                .map(|m| m.as_usize()),
            Some(1),
            "coalesced file must build exactly one scan"
        );
        assert_eq!(
            metrics
                .sum_by_name(HASHES_COMPUTED_METRIC)
                .map(|m| m.as_usize()),
            Some(dict_len),
            "full-dict-domain must hash only dict_len ({dict_len}) entries, not all {num_rows} rows"
        );

        drop(batches);
        assert_eq!(pool.reserved(), 0);
    }

    /// Regression test verifying that a single multi-morsel file
    /// (`total_files == 1`) with `target_partitions = 4` spawns a worker for
    /// every seeded morsel (both byte-range morsels on an `> 8 MiB` file and
    /// `VortexAccessPlan` row-range morsels) and never drops rows from
    /// unconsumed seeds.
    ///
    /// # Panics
    ///
    /// Panics if fixture construction, execution, or exact distinct-count
    /// assertions fail.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn single_multi_morsel_file_consumes_all_seeded_morsels_without_dropping_rows() {
        use datafusion::datasource::listing::PartitionedFile;
        use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder, FileSource};
        use datafusion::execution::SessionStateBuilder;
        use datafusion::execution::object_store::ObjectStoreUrl;
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::physical_plan::{ExecutionPlan, collect};
        use datafusion::prelude::{SessionConfig, SessionContext};
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use object_store::{ObjectStore, ObjectStoreExt as _};
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{PrimitiveArray, StructArray as VxStruct};
        use vortex::array::validity::Validity;
        use vortex::buffer::Buffer;
        use vortex::dtype::FieldNames;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::layout::LayoutStrategy;
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
        use vortex::layout::layouts::struct_::writer::StructStrategy;
        use vortex_datafusion::{VortexAccessPlan, VortexSource};

        use super::FusedDistinctRidersSpec;
        use crate::oracle::fused::distinct::{DistinctColSpec, DistinctValKind, FusedDistinctSpec};
        use crate::oracle::fused::spec::AggregateOutputMode;
        use crate::oracle::vortex_scan::oracle_vortex_session;

        let session = oracle_vortex_session();
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());

        // 1,050,000 unique i64 values stored uncompressed in a single FlatLayout
        // file (~8.4 MiB > 2 * MIN_BYTE_MORSEL_SIZE and 4 * MIN_ROW_MORSEL_SIZE).
        let num_rows = 1_050_000_usize;
        let ids: Vec<i64> = (0..i64::try_from(num_rows).expect("fits i64")).collect();
        let col_arr =
            PrimitiveArray::new(Buffer::from_iter(ids), Validity::NonNullable).into_array();
        let struct_arr = VxStruct::try_new(
            FieldNames::from(["user_id"]),
            vec![col_arr],
            num_rows,
            Validity::NonNullable,
        )
        .expect("struct")
        .into_array();

        let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
        let root_strat: Arc<dyn LayoutStrategy> =
            Arc::new(StructStrategy::new(Arc::clone(&flat), Arc::clone(&flat)));
        let mut bytes = Vec::new();
        session
            .write_options()
            .with_strategy(root_strat)
            .write(&mut bytes, struct_arr.to_array_stream())
            .await
            .expect("write flat vortex");
        let file_size = u64::try_from(bytes.len()).expect("fits u64");
        assert!(
            file_size >= 8 * 1024 * 1024,
            "fixture file ({file_size} B) must exceed 2 * MIN_BYTE_MORSEL_SIZE (8 MiB)"
        );

        let path = "multi_morsel_single/part-0.vortex";
        store
            .put(&ObjPath::from(path), bytes.into())
            .await
            .expect("put");

        let raw_schema = Arc::new(Schema::new(vec![Field::new(
            "user_id",
            DataType::Int64,
            false,
        )]));
        let vortex_source = Arc::new(VortexSource::new(Arc::clone(&raw_schema).into(), session));
        let out_schema = Arc::new(Schema::new(vec![Field::new("cnt", DataType::Int64, false)]));
        let distinct_spec = FusedDistinctSpec {
            group_col: None,
            distincts: vec![DistinctColSpec {
                col_idx: 0,
                val_kind: DistinctValKind::I64,
                data_type: DataType::Int64,
            }],
            riders: Vec::new(),
            output_mode: AggregateOutputMode::Single,
        };

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
        let runtime = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build()
                .expect("runtime"),
        );
        runtime.register_object_store(
            ObjectStoreUrl::parse("memory://multi-morsel-single")
                .expect("url")
                .as_ref(),
            store,
        );
        let state = SessionStateBuilder::new()
            .with_default_features()
            .with_config(SessionConfig::new().with_target_partitions(4))
            .with_runtime_env(runtime)
            .build();
        let ctx = SessionContext::new_with_state(state);

        // Case 1: Single unsliced > 8 MiB file -> ByteRange multi-morsel split (>= 2 seeds).
        let fsc_byte = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://multi-morsel-single").expect("url"),
            Arc::clone(&vortex_source) as Arc<dyn FileSource>,
        )
        .with_file_groups(vec![FileGroup::new(vec![PartitionedFile::new(
            path, file_size,
        )])])
        .build();
        let probe_byte = ParallelScanProbe::with_overlap_barrier(1);
        let exec_byte = FusedDistinctRidersExec::from_spec(FusedDistinctRidersSpec {
            file_scan_config: fsc_byte,
            vortex_source: Arc::clone(&vortex_source),
            raw_schema: Arc::clone(&raw_schema),
            distinct_spec: distinct_spec.clone(),
            output_col_remap: vec![0],
            rider_empty_is_null: Vec::new(),
            output_schema: Arc::clone(&out_schema),
            has_filter: false,
        })
        .with_scan_probe(Arc::clone(&probe_byte));

        let batches_byte = collect(exec_byte as Arc<dyn ExecutionPlan>, ctx.task_ctx())
            .await
            .expect("collect byte-range multi-morsel");
        let got_byte = batches_byte[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64")
            .value(0);
        assert_eq!(
            got_byte,
            i64::try_from(num_rows).expect("fits i64"),
            "all byte-range seeded morsels must be consumed with zero dropped rows"
        );
        assert!(
            probe_byte.workers_spawned() >= 2,
            "single >8 MiB file must spawn >= 2 workers (got {})",
            probe_byte.workers_spawned()
        );
        drop(batches_byte);
        assert_eq!(pool.reserved(), 0);

        // Case 2: Single file with VortexAccessPlan row range -> 4 RowRange seeds.
        let mut pf_row = PartitionedFile::new(path, file_size);
        pf_row.extensions.insert(
            VortexAccessPlan::default().with_row_range(0..u64::try_from(num_rows).expect("u64")),
        );
        let fsc_row = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://multi-morsel-single").expect("url"),
            Arc::clone(&vortex_source) as Arc<dyn FileSource>,
        )
        .with_file_groups(vec![FileGroup::new(vec![pf_row])])
        .build();
        let probe_row = ParallelScanProbe::with_overlap_barrier(1);
        let exec_row = FusedDistinctRidersExec::from_spec(FusedDistinctRidersSpec {
            file_scan_config: fsc_row,
            vortex_source,
            raw_schema,
            distinct_spec,
            output_col_remap: vec![0],
            rider_empty_is_null: Vec::new(),
            output_schema: out_schema,
            has_filter: false,
        })
        .with_scan_probe(Arc::clone(&probe_row));

        let batches_row = collect(exec_row as Arc<dyn ExecutionPlan>, ctx.task_ctx())
            .await
            .expect("collect row-range multi-morsel");
        let got_row = batches_row[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64")
            .value(0);
        assert_eq!(
            got_row,
            i64::try_from(num_rows).expect("fits i64"),
            "all 4 VortexAccessPlan row-range seeds must be consumed with zero dropped rows"
        );
        assert_eq!(
            probe_row.workers_spawned(),
            4,
            "single 4-unit VortexAccessPlan file under target_partitions=4 must spawn 4 workers"
        );
        drop(batches_row);
        assert_eq!(pool.reserved(), 0);
    }

    /// Regression test proving [`resolve_dict_values_backing`] preserves SQL
    /// `NULL` dictionary entries when a cached or uncached [`RetainedFlatDict`]
    /// carries nulls (`has_nulls() == true`) by routing to
    /// [`ResolvedDictBacking::VarBinView`] instead of all-valid `Flat`.
    ///
    /// # Panics
    ///
    /// Panics if fixture construction, backing resolution, nullability checks,
    /// or memory pool settlement assertions fail.
    #[test]
    fn resolve_dict_values_backing_preserves_nulls_for_nullable_flat_dict() {
        use vortex::array::arrays::VarBin;
        use vortex::buffer::{BitBuffer, Buffer};
        use vortex::dtype::Nullability;

        use super::{ResolvedDictBacking, resolve_dict_values_backing};
        use crate::oracle::vortex_scan::{
            oracle_vortex_session, with_session_decoded_onpair_cache,
        };
        use crate::storage::DecodedOnPairCache;
        use crate::storage::file_cache::{
            FlatDict, NullableFlatDict, RetainedFlatDict, UncachedNullableFlatDictReservation,
            varbin_array_from_retained_flat_dict,
        };

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024 * 1024));
        let onpair_cache = Arc::new(DecodedOnPairCache::new(4 * 1024 * 1024, None));
        let session = with_session_decoded_onpair_cache(oracle_vortex_session(), onpair_cache);
        let mut ctx = session.create_execution_ctx();

        // Build a nullable RetainedFlatDict where entry 0 is NULL and entries
        // 1..3 are "alpha", "beta".
        let flat = FlatDict {
            offsets: Buffer::from_iter([0u32, 0, 5, 9]),
            bytes: b"alphabeta".to_vec(),
            is_sorted: false,
            empty_code: None,
            is_binary: false,
        };
        let validity = BitBuffer::from_iter([false, true, true]);
        let nullable_retained =
            RetainedFlatDict::UncachedNullable(Arc::new(UncachedNullableFlatDictReservation {
                dict: NullableFlatDict {
                    flat,
                    validity: Some(validity),
                },
                reservation: None,
            }));
        assert!(nullable_retained.has_nulls());

        let values_arr = varbin_array_from_retained_flat_dict(
            nullable_retained,
            DType::Utf8(Nullability::Nullable),
        );
        assert!(values_arr.as_opt::<VarBin>().is_some());
        let target_field = Field::new("phrase", DataType::Utf8, true);

        let mut scratch_res = FusedReservation::new("test_nullable_flat_dict_resolver", &pool);
        let mut prepared_aux = 0usize;
        let backing = resolve_dict_values_backing(
            &values_arr,
            &target_field,
            0,
            &mut prepared_aux,
            &mut scratch_res,
            &mut ctx,
            None,
        )
        .expect("resolve nullable dict backing")
        .expect("utf8 dict values must resolve");

        match backing {
            ResolvedDictBacking::VarBinView { dict, validity } => {
                assert_eq!(dict.len(), 3);
                assert!(!validity.value(0), "entry 0 must remain NULL");
                assert!(validity.value(1), "entry 1 must remain valid");
                assert!(validity.value(2), "entry 2 must remain valid");
                assert_eq!(dict.bytes_at(1), b"alpha");
                assert_eq!(dict.bytes_at(2), b"beta");
            }
            ResolvedDictBacking::Flat(_) => {
                panic!("nullable RetainedFlatDict must not select all-valid Flat backing");
            }
        }
        drop(scratch_res);
        assert_eq!(pool.reserved(), 0);
    }
}
